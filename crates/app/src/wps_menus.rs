//! WPS 高频下拉菜单扩展能力与交互窗口：
//! - 12 种「粘贴 ▾」直达模式（数值 / 值和数字格式 / 值和源格式 / 仅公式 / 公式和数字格式 / 格式 / 无边框 / 列宽 / 转置 / 粘贴链接 / 粘贴为图片）
//! - 「复制 ▾」选区转高清 PNG 位图（复制为图片 / 粘贴为图片 / 仅复制数值）
//! - 升级版「选择性粘贴…」与右键粘贴图标条联动
//! - 向上/向左填充与「填充 ▾」序列生成对话框（等差 / 等比 / 工作日 / 按月 / 按年）
//! - 「查找和选择 ▾」定位 / 定位条件（公式 / 常量 / 空值 / 错误值 / 批注 / 条件格式 / 数据验证）
//! - 「条件格式 ▾」「套用表格格式 ▾」「单元格样式 ▾」「清除 ▾」「格式 ▾」「图表 ▾」「符号 ▾」「数据验证 ▾」级联动作与聚焦对话框

use std::io::Cursor;

use eframe::egui::{self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, Vec2};
use sheetcore::cell_name;
use sheetcore::cf::{CfKind, CfOp, Cfvo, CfvoKind};
use sheetcore::charts::ChartKind;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::style::BorderSide;

use crate::{col_label, ui_kit, Clip, LastPasteState, SheetApp};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PasteMode {
    All,
    Values,
    ValuesVisible,
    ValuesNumFmt,
    ValuesSourceFmt,
    Formulas,
    FormulasNumFmt,
    Formats,
    NoBorders,
    ColWidths,
    Transpose,
    Link,
    AsPicture,
}

enum VariantTarget {
    Single { top: u32, left: u32, rows: crate::clipboard::PasteRows, tile_r: u32, tile_c: u32 },
    Multi(sheetcore::transfer::MultiPasteTarget),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SeriesPreset {
    Linear,
    Weekday,
    Month,
    Year,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SpecialTarget {
    /// WPS「数据」：常量与公式可同时勾选，再按数字/文本/逻辑值/错误过滤。
    Data,
    Formulas,
    Constants,
    Blanks,
    Errors,
    MergedCells,
    Comments,
    CondFormats,
    DataValidation,
    VisibleCells,
    CurrentRegion,
    RowDifferences,
    ColDifferences,
    Precedents,
    Dependents,
    LastCell,
    CurrentArray,
    Objects,
}

impl SpecialTarget {
    pub(crate) fn label(self) -> &'static str {
        let tr = crate::i18n::pick;
        match self {
            SpecialTarget::Data => tr("数据", "Data"),
            SpecialTarget::Formulas => tr("公式", "Formulas"),
            SpecialTarget::Constants => tr("常量", "Constants"),
            SpecialTarget::Blanks => tr("空值", "Blanks"),
            SpecialTarget::Errors => tr("错误值", "Errors"),
            SpecialTarget::MergedCells => tr("合并单元格", "Merged cells"),
            SpecialTarget::Comments => tr("批注", "Comments"),
            SpecialTarget::CondFormats => tr("条件格式", "Conditional formats"),
            SpecialTarget::DataValidation => tr("数据验证", "Data validation"),
            SpecialTarget::VisibleCells => tr("可见单元格", "Visible cells only"),
            SpecialTarget::CurrentRegion => tr("当前区域", "Current region"),
            SpecialTarget::RowDifferences => tr("行内容差异单元格", "Row differences"),
            SpecialTarget::ColDifferences => tr("列内容差异单元格", "Column differences"),
            SpecialTarget::Precedents => tr("引用单元格", "Precedents"),
            SpecialTarget::Dependents => tr("从属单元格", "Dependents"),
            SpecialTarget::LastCell => tr("最后一个单元格", "Last cell"),
            SpecialTarget::CurrentArray => tr("当前数组", "Current array"),
            SpecialTarget::Objects => tr("对象", "Objects"),
        }
    }

    /// 结果是本表单元格集合、可与其他条件取并集（定位条件对话框左栏可勾选多项）。
    /// 当前区域 / 最后一个单元格 / 当前数组的结果是单个区域，对象是画布对象，
    /// 行列差异依赖活动格，引用 / 从属单元格可能跳到别的工作表，因此只能单独定位。
    pub(crate) fn combinable(self) -> bool {
        matches!(
            self,
            SpecialTarget::Data
                | SpecialTarget::Formulas
                | SpecialTarget::Constants
                | SpecialTarget::Blanks
                | SpecialTarget::Errors
                | SpecialTarget::MergedCells
                | SpecialTarget::Comments
                | SpecialTarget::CondFormats
                | SpecialTarget::DataValidation
                | SpecialTarget::VisibleCells
        )
    }
}

/// 定位条件对话框左栏：可多选（勾选取并集）的条件，按显示顺序。
pub(crate) const GOTO_MULTI_TARGETS: [SpecialTarget; 8] = [
    SpecialTarget::Data,
    SpecialTarget::Blanks,
    SpecialTarget::Errors,
    SpecialTarget::MergedCells,
    SpecialTarget::VisibleCells,
    SpecialTarget::Comments,
    SpecialTarget::CondFormats,
    SpecialTarget::DataValidation,
];

/// 定位条件对话框右栏：只能单独定位的条件，按显示顺序。
pub(crate) const GOTO_SINGLE_TARGETS: [SpecialTarget; 8] = [
    SpecialTarget::CurrentRegion,
    SpecialTarget::LastCell,
    SpecialTarget::CurrentArray,
    SpecialTarget::Objects,
    SpecialTarget::RowDifferences,
    SpecialTarget::ColDifferences,
    SpecialTarget::Precedents,
    SpecialTarget::Dependents,
];

type GotoRect = (u32, u32, u32, u32);

/// 定位条件对话框里的行文字（数据附类别说明、可见单元格附快捷键，其余同条件名）。
fn goto_special_row_label(t: SpecialTarget) -> &'static str {
    let tr = crate::i18n::pick;
    match t {
        SpecialTarget::Data => tr("数据（常量 / 公式）", "Data (constants / formulas)"),
        SpecialTarget::VisibleCells => tr("可见单元格 (Alt+;)", "Visible cells only (Alt+;)"),
        _ => t.label(),
    }
}

/// 单个定位条件在本表的扫描结果（不改动选区）。
enum SpecialScan {
    /// `presorted`：结果已按行列排好且无需再纵向合并（单矩形「空值」稀疏扫描）。
    Found { rects: Vec<GotoRect>, count: usize, presorted: bool },
    /// 没有命中（附单条件时的提示语）；多条件并集时视为该条件 0 个。
    NotFound(String),
    /// 条件本身无法执行（漏勾类别 / 子类型、范围过大、内存不足），整次定位中止。
    Invalid(String),
}

/// 定位条件的细分过滤选项（对应 WPS / Excel 的子复选框与级别/相同单选）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SpecialOptions {
    /// 「数据」：是否包含常量 / 公式（单独的「常量」「公式」条件忽略这两项）
    pub constants: bool,
    pub formulas: bool,
    pub numbers: bool,
    pub text: bool,
    pub bools: bool,
    pub errors: bool,
    /// 引用/从属单元格：false = 仅直接，true = 所有级别
    pub all_levels: bool,
    /// 条件格式/数据验证：false = 全部，true = 与当前单元格相同
    pub same_only: bool,
}

impl Default for SpecialOptions {
    fn default() -> Self {
        Self {
            constants: true,
            formulas: true,
            numbers: true,
            text: true,
            bools: true,
            errors: true,
            all_levels: false,
            same_only: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GotoDlgState {
    /// 0 = 按引用位置定位，1 = 按定位条件定位（一体化 WPS 窗口中两者同屏可见，点击即切）
    pub tab: u8,
    pub target_ref: String,
    /// Only the unedited prefill or a picked history row follows the source
    /// sheet. Explicit text, defined names and table names use normal lookup.
    history_ref: Option<((u64, u32, u32), String)>,
    /// 已选定位条件（按对话框显示顺序）。左栏可组合条件可同时勾选多项、取并集；
    /// 右栏单独条件只能单选，选中时清掉其他条件。
    pub picked: Vec<SpecialTarget>,
    /// `picked` 仍是打开时的默认项：第一次勾选会替换它而不是叠加，
    /// 保证「打开 → 点某项 → 回车」与原来的单选习惯一致。
    pub picked_is_default: bool,
    /// 「数据」包含的类别：常量 / 公式（可同时勾选）
    pub data_constants: bool,
    pub data_formulas: bool,
    /// 数据子类型过滤（数字/文本/逻辑值/错误值）
    pub sub_numbers: bool,
    pub sub_text: bool,
    pub sub_bools: bool,
    pub sub_errors: bool,
    /// 引用/从属单元格级别：false = 仅直接，true = 所有级别
    pub all_levels: bool,
    /// 条件格式/数据验证范围：false = 全部，true = 相同
    pub same_only: bool,
    /// 弹窗首帧自动聚焦并全选「引用位置」输入框
    pub focus_ref: bool,
    /// 内联错误提示（引用无效时不静默关窗、也不误建定义名称）
    pub err: String,
}

impl GotoDlgState {
    fn order_key(t: SpecialTarget) -> usize {
        GOTO_MULTI_TARGETS
            .iter()
            .chain(GOTO_SINGLE_TARGETS.iter())
            .position(|&x| x == t)
            .unwrap_or(usize::MAX)
    }

    /// 只选这一项。
    pub(crate) fn pick_only(&mut self, t: SpecialTarget) {
        self.picked = vec![t];
        self.picked_is_default = false;
    }

    /// 勾选 / 取消一项：可组合条件在已勾选的可组合条件间增减；单独条件等同于只选它。
    /// 打开时的默认项不参与叠加，第一次勾选直接替换它。
    pub(crate) fn toggle(&mut self, t: SpecialTarget) {
        if self.picked_is_default || !t.combinable() || self.picked.iter().any(|p| !p.combinable()) {
            self.pick_only(t);
            return;
        }
        if let Some(i) = self.picked.iter().position(|&p| p == t) {
            self.picked.remove(i);
        } else {
            self.picked.push(t);
            self.picked.sort_by_key(|&p| Self::order_key(p));
        }
    }

    /// 确保已勾选这一项（如改动「数据」的复选框时自动勾上「数据」）。
    pub(crate) fn ensure_picked(&mut self, t: SpecialTarget) {
        if !self.picked.contains(&t) {
            self.toggle(t);
        }
    }

    pub(crate) fn special_options(&self) -> SpecialOptions {
        SpecialOptions {
            constants: self.data_constants,
            formulas: self.data_formulas,
            numbers: self.sub_numbers,
            text: self.sub_text,
            bools: self.sub_bools,
            errors: self.sub_errors,
            all_levels: self.all_levels,
            same_only: self.same_only,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FillSeriesDlgState {
    pub by_row: bool,
    pub kind: u8,      // 0 = 等差，1 = 等比，2 = 日期，3 = 自动填充
    pub date_unit: u8, // 0 = 日，1 = 工作日，2 = 月，3 = 年
    pub step: String,
    pub stop: String,
}

fn series_number(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    let n = match raw.strip_suffix('%').or_else(|| raw.strip_suffix('％')) {
        Some(percent) => percent.trim().parse::<f64>().ok()? / 100.0,
        None => raw.parse().ok()?,
    };
    n.is_finite().then_some(n)
}

impl FillSeriesDlgState {
    fn parameters(&self, system: sheetcore::DateSystem) -> Result<(f64, Option<f64>), &'static str> {
        let tr = crate::i18n::pick;
        let step = series_number(&self.step)
            .ok_or_else(|| tr("请输入有效步长，例如 1 或 10%", "Enter a valid step such as 1 or 10%"))?;
        if self.kind == 2 && (step.fract() != 0.0 || step.abs() > 2_958_465.0) {
            return Err(tr("日期步长须为有效整数", "Enter a whole step within the date range"));
        }
        let raw = self.stop.trim();
        let stop = if raw.is_empty() {
            None
        } else if let Some(n) = series_number(raw) {
            Some(n)
        } else if self.kind == 2 {
            let parsed = sheetcore::input_parse::parse_cell_input(raw, "", system);
            match parsed.value {
                Value::Number(n) if n.is_finite() && parsed.auto_format.is_some() => Some(n),
                _ => return Err(tr("请输入有效终止日期", "Enter a valid stop date")),
            }
        } else {
            return Err(tr("请输入有效终止值", "Enter a valid stop value"));
        };
        if self.kind == 1 && step < 0.0 && stop.is_some() {
            return Err(tr("等比步长为负时请框选范围并留空终止值", "For a negative growth factor, select a range and leave Stop blank"));
        }
        if self.kind == 2 && stop.is_some_and(|n| sheetcore::formula::serial_to_date_in(system, n).is_none()) {
            return Err(tr("请输入有效终止日期", "Enter a valid stop date"));
        }
        Ok((step, stop))
    }
}

/// Find the first value that reaches or passes Stop, using the very same
/// arithmetic as the writer. In particular 30% / 10% rounds below three.
fn series_prefix_len(
    cap: u32,
    stop: f64,
    descending: bool,
    tolerance: f64,
    value_at: impl Fn(u32) -> f64,
) -> u32 {
    let mut lo = 0;
    let mut hi = cap;
    let reached = |v: f64| (v - stop).abs() <= tolerance;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let v = value_at(mid);
        let before = if descending { v > stop } else { v < stop };
        if before && !reached(v) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo + u32::from(lo < cap && reached(value_at(lo)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CfRuleOp {
    Greater,
    Less,
    GreaterEq,
    LessEq,
    Between,
    NotBetween,
    Equal,
    NotEqual,
    TextContains,
    TextNotContains,
    TextBeginsWith,
    TextEndsWith,
    TimePeriod,
    TopN,
    BottomN,
    AboveAvg,
    BelowAvg,
    Duplicate,
    Unique,
    Blanks,
    NoBlanks,
    Errors,
    NoErrors,
    Formula,
    DataBar,
    ColorScale,
    IconSet,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CfRuleCategory {
    Compare,
    TextDate,
    RankSpecial,
    Formula,
    Visual,
}

impl CfRuleOp {
    #[allow(dead_code)]
    pub(crate) const ALL: [CfRuleOp; 27] = [
        CfRuleOp::Greater,
        CfRuleOp::Less,
        CfRuleOp::GreaterEq,
        CfRuleOp::LessEq,
        CfRuleOp::Between,
        CfRuleOp::NotBetween,
        CfRuleOp::Equal,
        CfRuleOp::NotEqual,
        CfRuleOp::TextContains,
        CfRuleOp::TextNotContains,
        CfRuleOp::TextBeginsWith,
        CfRuleOp::TextEndsWith,
        CfRuleOp::TimePeriod,
        CfRuleOp::TopN,
        CfRuleOp::BottomN,
        CfRuleOp::AboveAvg,
        CfRuleOp::BelowAvg,
        CfRuleOp::Duplicate,
        CfRuleOp::Unique,
        CfRuleOp::Blanks,
        CfRuleOp::NoBlanks,
        CfRuleOp::Errors,
        CfRuleOp::NoErrors,
        CfRuleOp::Formula,
        CfRuleOp::DataBar,
        CfRuleOp::ColorScale,
        CfRuleOp::IconSet,
    ];
    fn category(self) -> CfRuleCategory {
        match self {
            CfRuleOp::Greater
            | CfRuleOp::Less
            | CfRuleOp::GreaterEq
            | CfRuleOp::LessEq
            | CfRuleOp::Between
            | CfRuleOp::NotBetween
            | CfRuleOp::Equal
            | CfRuleOp::NotEqual => CfRuleCategory::Compare,
            CfRuleOp::TextContains
            | CfRuleOp::TextNotContains
            | CfRuleOp::TextBeginsWith
            | CfRuleOp::TextEndsWith
            | CfRuleOp::TimePeriod => CfRuleCategory::TextDate,
            CfRuleOp::TopN
            | CfRuleOp::BottomN
            | CfRuleOp::AboveAvg
            | CfRuleOp::BelowAvg
            | CfRuleOp::Duplicate
            | CfRuleOp::Unique
            | CfRuleOp::Blanks
            | CfRuleOp::NoBlanks
            | CfRuleOp::Errors
            | CfRuleOp::NoErrors => CfRuleCategory::RankSpecial,
            CfRuleOp::Formula => CfRuleCategory::Formula,
            CfRuleOp::DataBar | CfRuleOp::ColorScale | CfRuleOp::IconSet => CfRuleCategory::Visual,
        }
    }
    fn ops_in_category(cat: CfRuleCategory) -> &'static [CfRuleOp] {
        match cat {
            CfRuleCategory::Compare => &[
                CfRuleOp::Greater,
                CfRuleOp::Less,
                CfRuleOp::GreaterEq,
                CfRuleOp::LessEq,
                CfRuleOp::Between,
                CfRuleOp::NotBetween,
                CfRuleOp::Equal,
                CfRuleOp::NotEqual,
            ],
            CfRuleCategory::TextDate => &[
                CfRuleOp::TextContains,
                CfRuleOp::TextNotContains,
                CfRuleOp::TextBeginsWith,
                CfRuleOp::TextEndsWith,
                CfRuleOp::TimePeriod,
            ],
            CfRuleCategory::RankSpecial => &[
                CfRuleOp::TopN,
                CfRuleOp::BottomN,
                CfRuleOp::AboveAvg,
                CfRuleOp::BelowAvg,
                CfRuleOp::Duplicate,
                CfRuleOp::Unique,
                CfRuleOp::Blanks,
                CfRuleOp::NoBlanks,
                CfRuleOp::Errors,
                CfRuleOp::NoErrors,
            ],
            CfRuleCategory::Formula => &[CfRuleOp::Formula],
            CfRuleCategory::Visual => &[
                CfRuleOp::DataBar,
                CfRuleOp::ColorScale,
                CfRuleOp::IconSet,
            ],
        }
    }
    pub(crate) fn title(self) -> &'static str {
        let tr = crate::i18n::pick;
        match self {
            CfRuleOp::Greater => tr("大于", "Greater Than"),
            CfRuleOp::Less => tr("小于", "Less Than"),
            CfRuleOp::GreaterEq => tr("大于等于", "Greater Than or Equal To"),
            CfRuleOp::LessEq => tr("小于等于", "Less Than or Equal To"),
            CfRuleOp::Between => tr("介于", "Between"),
            CfRuleOp::NotBetween => tr("不介于", "Not Between"),
            CfRuleOp::Equal => tr("等于", "Equal To"),
            CfRuleOp::NotEqual => tr("不等于", "Not Equal To"),
            CfRuleOp::TextContains => tr("文本包含", "Text Contains"),
            CfRuleOp::TextNotContains => tr("文本不包含", "Text Does Not Contain"),
            CfRuleOp::TextBeginsWith => tr("文本开头为", "Text Begins With"),
            CfRuleOp::TextEndsWith => tr("文本结尾为", "Text Ends With"),
            CfRuleOp::TimePeriod => tr("发生日期", "Date Occurring"),
            CfRuleOp::TopN => tr("前 N 项 / 前 N%", "Top N / Top N%"),
            CfRuleOp::BottomN => tr("后 N 项 / 后 N%", "Bottom N / Bottom N%"),
            CfRuleOp::AboveAvg => tr("高于平均值", "Above Average"),
            CfRuleOp::BelowAvg => tr("低于平均值", "Below Average"),
            CfRuleOp::Duplicate => tr("重复值", "Duplicate Values"),
            CfRuleOp::Unique => tr("唯一值", "Unique Values"),
            CfRuleOp::Blanks => tr("空值", "Blanks"),
            CfRuleOp::NoBlanks => tr("非空值", "No Blanks"),
            CfRuleOp::Errors => tr("错误值", "Errors"),
            CfRuleOp::NoErrors => tr("无错误", "No Errors"),
            CfRuleOp::Formula => tr("自定义公式", "Custom Formula"),
            CfRuleOp::DataBar => tr("数据条（支持负值）", "Data Bar (Negative Values)"),
            CfRuleOp::ColorScale => tr("色阶", "Color Scale"),
            CfRuleOp::IconSet => tr("图标集", "Icon Set"),
        }
    }
    fn uses_dxf(self) -> bool {
        !matches!(self, CfRuleOp::DataBar | CfRuleOp::ColorScale | CfRuleOp::IconSet)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CfRuleDlgState {
    pub edit_target: Option<(usize, usize)>,
    source: Option<crate::data_dialogs_ui::CfDraftSource>,
    pub edit_extra_members: Vec<(usize, usize)>,
    pub sqref: String,
    pub op: CfRuleOp,
    pub v1: String,
    pub v2: String,
    pub top_n: u32,
    pub top_percent: bool,
    pub period: sheetcore::cf::TimePeriod,
    pub style_idx: u8,
    pub use_custom_style: bool,
    pub custom_fill_on: bool,
    pub custom_fill: [u8; 3],
    pub custom_color_on: bool,
    pub custom_color: [u8; 3],
    pub custom_border_on: bool,
    pub custom_border_color: [u8; 3],
    pub custom_border_edited: bool,
    pub preserved_border: Option<sheetcore::cf::DxfBorder>,
    pub preserved_font: Option<String>,
    pub preserved_num_fmt: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub stop: bool,
    pub bar_color: [u8; 3],
    pub bar_neg_on: bool,
    pub bar_neg_color: [u8; 3],
    pub bar_min: sheetcore::cf::Cfvo,
    pub bar_max: sheetcore::cf::Cfvo,
    pub bar_show_value: bool,
    pub scale_preset: u8,
    pub scale_points: Vec<(sheetcore::cf::Cfvo, [u8; 3])>,
    pub icon_set: String,
    pub icon_reverse: bool,
    pub icon_show_value: bool,
    pub icon_thresholds: Vec<sheetcore::cf::Cfvo>,
}

const CF_ICON_SET_OPTIONS: &[&str] = &[
    "3TrafficLights1",
    "3TrafficLights2",
    "3Arrows",
    "3ArrowsGray",
    "4Arrows",
    "4ArrowsGray",
    "5Arrows",
    "5ArrowsGray",
    "3Flags",
    "3Symbols",
    "3Symbols2",
    "3Signs",
    "4Rating",
    "5Rating",
    "4RedToBlack",
    "4TrafficLights",
    "5Quarters",
    "5Boxes",
];

fn cf_default_icon_thresholds(set: &str) -> Vec<sheetcore::cf::Cfvo> {
    let levels = set
        .chars()
        .next()
        .and_then(|c| c.to_digit(10))
        .unwrap_or(3)
        .clamp(2, 5) as usize;
    let mut th = vec![sheetcore::cf::Cfvo::min()];
    for i in 1..levels {
        th.push(sheetcore::cf::Cfvo::new(
            sheetcore::cf::CfvoKind::Percent,
            (i as f64) * 100.0 / levels as f64,
        ));
    }
    th
}

fn cf_scale_preset_points(preset: u8) -> Vec<(sheetcore::cf::Cfvo, [u8; 3])> {
    use sheetcore::cf::{Cfvo, CfvoKind};
    match preset {
        0 => vec![
            (Cfvo::min(), [248, 105, 107]),
            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 235, 132]),
            (Cfvo::max(), [99, 190, 123]),
        ],
        2 => vec![
            (Cfvo::min(), [93, 135, 202]),
            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 255, 255]),
            (Cfvo::max(), [248, 105, 107]),
        ],
        3 => vec![
            (Cfvo::min(), [248, 105, 107]),
            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 255, 255]),
            (Cfvo::max(), [93, 135, 202]),
        ],
        4 => vec![
            (Cfvo::min(), [99, 190, 123]),
            (Cfvo::max(), [255, 255, 255]),
        ],
        5 => vec![
            (Cfvo::min(), [255, 255, 255]),
            (Cfvo::max(), [99, 190, 123]),
        ],
        _ => vec![
            (Cfvo::min(), [99, 190, 123]),
            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 235, 132]),
            (Cfvo::max(), [248, 105, 107]),
        ],
    }
}

fn cf_match_scale_preset(points: &[(sheetcore::cf::Cfvo, [u8; 3])]) -> Option<u8> {
    (0u8..=5).find(|&idx| {
        let preset = cf_scale_preset_points(idx);
        preset.len() == points.len()
            && preset
                .iter()
                .zip(points.iter())
                .all(|((_, a), (_, b))| a == b)
    })
}

fn cf_build_dxf_from_dlg(st: &CfRuleDlgState) -> sheetcore::cf::Dxf {
    if !st.use_custom_style {
        return preset_cf_dxf(st.style_idx, st.bold, st.italic);
    }
    let border = if st.custom_border_on {
        if !st.custom_border_edited && st.preserved_border.is_some() {
            st.preserved_border.clone()
        } else {
            let side = Some(("thin".to_string(), st.custom_border_color));
            Some(sheetcore::cf::DxfBorder {
                sides: [side.clone(), side.clone(), side.clone(), side],
            })
        }
    } else {
        None
    };
    sheetcore::cf::Dxf {
        bold: st.bold,
        italic: st.italic,
        color: st.custom_color_on.then_some(st.custom_color),
        fill: st.custom_fill_on.then_some(st.custom_fill),
        font: st.preserved_font.clone(),
        num_fmt: st.preserved_num_fmt.clone(),
        border,
    }
}

fn cf_sync_custom_from_preset(st: &mut CfRuleDlgState) {
    let p = preset_cf_dxf(st.style_idx, st.bold, st.italic);
    st.custom_fill_on = p.fill.is_some();
    if let Some(f) = p.fill {
        st.custom_fill = f;
    }
    st.custom_color_on = p.color.is_some();
    if let Some(c) = p.color {
        st.custom_color = c;
    }
}

/// Transient zero-mutation live style preview state stored in `egui::Context` temp data.
///
/// Hovering a color swatch, cell style preset, or table style writes a `LiveStylePreview`
/// stamped with the current egui pass number (`ctx.cumulative_pass_nr()`). It auto-expires
/// whenever `pass` is stale by more than 1 pass, so mouse-leave immediately restores the grid
/// cleanly with zero `SheetApp` fields and zero `Workbook` / `UndoStack` / `dirty` / `Net`
/// mutation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveStylePreview {
    pub fill: Option<[u8; 3]>,
    pub clear_fill: bool,
    pub font_color: Option<[u8; 3]>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub table_style_name: Option<String>,
    pub pass: u64,
}

impl LiveStylePreview {
    pub(crate) fn is_empty(&self) -> bool {
        self.fill.is_none()
            && !self.clear_fill
            && self.font_color.is_none()
            && self.bold.is_none()
            && self.italic.is_none()
            && self.table_style_name.is_none()
    }

    pub(crate) fn same_visual(&self, other: &Self) -> bool {
        self.fill == other.fill
            && self.clear_fill == other.clear_fill
            && self.font_color == other.font_color
            && self.bold == other.bold
            && self.italic == other.italic
            && self.table_style_name == other.table_style_name
    }

    pub(crate) fn for_fill(rgb: [u8; 3], pass: u64) -> Self {
        Self {
            fill: Some(rgb),
            pass,
            ..Default::default()
        }
    }

    pub(crate) fn for_clear_fill(pass: u64) -> Self {
        Self {
            clear_fill: true,
            pass,
            ..Default::default()
        }
    }

    pub(crate) fn for_font_color(rgb: [u8; 3], pass: u64) -> Self {
        Self {
            font_color: Some(rgb),
            pass,
            ..Default::default()
        }
    }

    /// Map a WPS cell-style action ID to its pure transient `LiveStylePreview`.
    pub(crate) fn for_cell_style(id: &str, pass: u64) -> Option<Self> {
        let preview = match id {
            "StyleNormal" => Self {
                clear_fill: true,
                font_color: Some([0, 0, 0]),
                bold: Some(false),
                italic: Some(false),
                pass,
                ..Default::default()
            },
            "StyleTitle" => Self {
                clear_fill: true,
                font_color: Some([31, 78, 121]),
                bold: Some(true),
                italic: Some(false),
                pass,
                ..Default::default()
            },
            "StyleHeading" => Self {
                fill: Some([217, 226, 243]),
                font_color: Some([31, 56, 100]),
                bold: Some(true),
                pass,
                ..Default::default()
            },
            "StyleGood" => Self {
                fill: Some([198, 239, 206]),
                font_color: Some([0, 97, 0]),
                bold: Some(false),
                pass,
                ..Default::default()
            },
            "StyleBad" => Self {
                fill: Some([255, 199, 206]),
                font_color: Some([156, 0, 6]),
                bold: Some(false),
                pass,
                ..Default::default()
            },
            "StyleNeutral" => Self {
                fill: Some([255, 235, 156]),
                font_color: Some([156, 101, 0]),
                bold: Some(false),
                pass,
                ..Default::default()
            },
            "StyleInput" => Self {
                fill: Some([255, 204, 153]),
                font_color: Some([63, 63, 118]),
                bold: Some(false),
                pass,
                ..Default::default()
            },
            "StyleOutput" => Self {
                fill: Some([242, 242, 242]),
                font_color: Some([63, 63, 63]),
                bold: Some(true),
                pass,
                ..Default::default()
            },
            "StyleCalc" => Self {
                fill: Some([242, 242, 242]),
                font_color: Some([250, 125, 0]),
                bold: Some(true),
                pass,
                ..Default::default()
            },
            "StyleWarning" => Self {
                font_color: Some([255, 0, 0]),
                pass,
                ..Default::default()
            },
            "StyleNote" => Self {
                font_color: Some([127, 127, 127]),
                italic: Some(true),
                pass,
                ..Default::default()
            },
            "StyleH1" | "StyleH2" | "StyleH3" => Self {
                font_color: Some([31, 78, 121]),
                bold: Some(true),
                pass,
                ..Default::default()
            },
            "StyleTotal" => Self {
                font_color: Some([0, 0, 0]),
                bold: Some(true),
                pass,
                ..Default::default()
            },
            "StyleAccentBlue20" => Self {
                fill: Some([217, 225, 242]),
                font_color: Some([0, 0, 0]),
                pass,
                ..Default::default()
            },
            "StyleAccentGreen20" => Self {
                fill: Some([226, 239, 218]),
                font_color: Some([0, 0, 0]),
                pass,
                ..Default::default()
            },
            "StyleAccentOrange20" => Self {
                fill: Some([252, 228, 214]),
                font_color: Some([0, 0, 0]),
                pass,
                ..Default::default()
            },
            _ => return None,
        };
        Some(preview)
    }

    /// Map a WPS Format-as-Table action ID (e.g. `TableThemeGreen`) or OOXML table style name
    /// (e.g. `TableStyleMedium7`) to a `LiveStylePreview`.
    pub(crate) fn for_table_style(theme_or_ooxml: &str, pass: u64) -> Option<Self> {
        let name = table_theme_ooxml_name(theme_or_ooxml)
            .map(str::to_owned)
            .or_else(|| theme_or_ooxml.starts_with("TableStyle").then(|| theme_or_ooxml.to_owned()))?;
        Some(Self {
            table_style_name: Some(name),
            pass,
            ..Default::default()
        })
    }

    /// Pure render-time overlay onto a temporary cloned `CellStyle` (never mutates `Workbook`).
    #[allow(dead_code)]
    pub(crate) fn apply_to_style(&self, style: &mut sheetcore::style::CellStyle) {
        if self.clear_fill {
            style.fill = None;
        } else if let Some(rgb) = self.fill {
            style.fill = Some(rgb);
        }
        if let Some(rgb) = self.font_color {
            style.color = rgb;
        }
        if let Some(b) = self.bold {
            style.bold = b;
        }
        if let Some(it) = self.italic {
            style.italic = it;
        }
    }
}

fn live_style_preview_id() -> egui::Id {
    egui::Id::new("cellan_live_style_preview")
}

/// Store a transient live style preview in `egui::Context` temp data.
///
/// Automatically stamps `preview.pass` with `ctx.cumulative_pass_nr()` when `preview.pass == 0`,
/// and requests a repaint only when the visual preview actually changes.
pub(crate) fn set_live_style_preview(ctx: &egui::Context, mut preview: LiveStylePreview) {
    let cur_pass = ctx.cumulative_pass_nr();
    if preview.pass == 0 {
        preview.pass = cur_pass;
    }
    let id = live_style_preview_id();
    let changed = ctx.data(|d| {
        d.get_temp::<LiveStylePreview>(id)
            .is_none_or(|prev| {
                !prev.same_visual(&preview)
                    || cur_pass < prev.pass
                    || cur_pass.saturating_sub(prev.pass) > 1
            })
    });
    ctx.data_mut(|d| d.insert_temp(id, preview));
    if changed {
        ctx.request_repaint();
    }
}

/// Read the active transient live style preview, automatically expiring entries whose `pass`
/// is stale by more than 1 pass.
#[allow(dead_code)]
pub(crate) fn active_live_style_preview(ctx: &egui::Context) -> Option<LiveStylePreview> {
    let cur_pass = ctx.cumulative_pass_nr();
    let preview = ctx.data(|d| d.get_temp::<LiveStylePreview>(live_style_preview_id()))?;
    if !preview.is_empty() && cur_pass >= preview.pass && cur_pass - preview.pass <= 1 {
        Some(preview)
    } else {
        None
    }
}

/// Immediately clear any active transient live style preview (e.g. on click commit or popup close).
pub(crate) fn clear_live_style_preview(ctx: &egui::Context) {
    let id = live_style_preview_id();
    let had = ctx.data(|d| d.get_temp::<LiveStylePreview>(id).is_some());
    if had {
        ctx.data_mut(|d| d.remove_temp::<LiveStylePreview>(id));
        ctx.request_repaint();
    }
}

/// When a hover-capable palette or gallery sees no hovered swatch on the current pass,
/// schedule one follow-up pass if a preview from the previous pass is still lingering so
/// it auto-expires cleanly without manual state tracking.
pub(crate) fn request_live_style_preview_expire_if_stale(ctx: &egui::Context) {
    let cur_pass = ctx.cumulative_pass_nr();
    let stale_next_pass = ctx.data(|d| {
        d.get_temp::<LiveStylePreview>(live_style_preview_id())
            .is_some_and(|p| !p.is_empty() && cur_pass > p.pass && cur_pass - p.pass <= 1)
    });
    if stale_next_pass {
        ctx.request_repaint();
    }
}

/// Emit a live style preview for a hovered Cell Style (`Style*`) or Table Style (`TableTheme*` / `TableStyle*`) ID.
#[allow(dead_code)]
pub(crate) fn emit_style_gallery_hover(ctx: &egui::Context, id: &str) -> bool {
    let pass = ctx.cumulative_pass_nr();
    if let Some(preview) = LiveStylePreview::for_cell_style(id, pass)
        .or_else(|| LiveStylePreview::for_table_style(id, pass))
    {
        set_live_style_preview(ctx, preview);
        true
    } else {
        false
    }
}

/// Map a WPS Format-as-Table menu action ID to its OOXML table style name.
pub(crate) fn table_theme_ooxml_name(theme: &str) -> Option<&'static str> {
    match theme {
        "TableThemeBlue" => Some("TableStyleMedium2"),
        "TableThemeGreen" => Some("TableStyleMedium7"),
        "TableThemeOrange" => Some("TableStyleMedium3"),
        "TableThemeGray" => Some("TableStyleMedium1"),
        "TableThemeNavy" => Some("TableStyleMedium9"),
        "TableThemeForest" => Some("TableStyleDark4"),
        _ => None,
    }
}

/// Standard Cell Styles gallery presets `(action_id, zh_label, en_label)`.
#[allow(dead_code)]
pub(crate) const CELL_STYLE_GALLERY_ITEMS: &[(&str, &str, &str)] = &[
    ("StyleNormal", "常规", "Normal"),
    ("StyleBad", "差", "Bad"),
    ("StyleGood", "好", "Good"),
    ("StyleNeutral", "适中", "Neutral"),
    ("StyleTitle", "标题", "Title"),
    ("StyleHeading", "标题行", "Heading"),
    ("StyleH1", "标题 1", "Heading 1"),
    ("StyleH2", "标题 2", "Heading 2"),
    ("StyleH3", "标题 3", "Heading 3"),
    ("StyleTotal", "汇总", "Total"),
    ("StyleInput", "输入", "Input"),
    ("StyleOutput", "输出", "Output"),
    ("StyleCalc", "计算", "Calculation"),
    ("StyleWarning", "警告文本", "Warning Text"),
    ("StyleNote", "解释性文本", "Explanatory"),
    ("StyleAccentBlue20", "20% - 强调文字颜色 1", "20% - Accent1"),
    ("StyleAccentGreen20", "20% - 强调文字颜色 6", "20% - Accent6"),
    ("StyleAccentOrange20", "20% - 强调文字颜色 2", "20% - Accent2"),
    ("StyleComma0", "千位分隔 [0]", "Comma [0]"),
    ("StyleCurrency0", "货币 [0]", "Currency [0]"),
];

/// Standard Format-as-Table gallery presets `(action_id, zh_label, en_label)`.
#[allow(dead_code)]
pub(crate) const TABLE_STYLE_GALLERY_ITEMS: &[(&str, &str, &str)] = &[
    ("TableThemeBlue", "中度商务蓝", "Medium Blue"),
    ("TableThemeGreen", "中度清新绿", "Medium Green"),
    ("TableThemeOrange", "中度活力橙", "Medium Orange"),
    ("TableThemeGray", "中度经典灰", "Medium Gray"),
    ("TableThemeNavy", "中度深海蓝", "Medium Navy"),
    ("TableThemeForest", "深色森林绿", "Dark Forest Green"),
];

pub(crate) fn style_preset_visuals(id: &str) -> (Color32, Color32, bool) {
    let pal = crate::theme::palette();
    let dark = pal.theme.is_dark();
    let no_fill_bg = pal.grid_bg;
    let heading_fg = if dark {
        Color32::from_rgb(130, 182, 248)
    } else {
        Color32::from_rgb(31, 78, 121)
    };
    match id {
        "StyleTitle" => (no_fill_bg, heading_fg, true),
        "StyleHeading" => (
            Color32::from_rgb(217, 226, 243),
            Color32::from_rgb(31, 56, 100),
            true,
        ),
        "StyleGood" => (Color32::from_rgb(198, 239, 206), Color32::from_rgb(0, 97, 0), false),
        "StyleBad" => (Color32::from_rgb(255, 199, 206), Color32::from_rgb(156, 0, 6), false),
        "StyleNeutral" => (Color32::from_rgb(255, 235, 156), Color32::from_rgb(156, 101, 0), false),
        "StyleInput" => (Color32::from_rgb(255, 204, 153), Color32::from_rgb(63, 63, 118), false),
        "StyleOutput" => (Color32::from_rgb(242, 242, 242), Color32::from_rgb(63, 63, 63), true),
        "StyleCalc" => (Color32::from_rgb(242, 242, 242), Color32::from_rgb(176, 74, 0), true),
        "StyleWarning" => (
            no_fill_bg,
            if dark { pal.err_fg } else { Color32::from_rgb(220, 38, 38) },
            false,
        ),
        "StyleNote" => (no_fill_bg, pal.text_weak, false),
        "StyleH1" | "StyleH2" | "StyleH3" => (no_fill_bg, heading_fg, true),
        "StyleTotal" => (no_fill_bg, pal.text, true),
        "StyleAccentBlue20" => (Color32::from_rgb(217, 225, 242), Color32::from_rgb(31, 78, 121), false),
        "StyleAccentGreen20" => (Color32::from_rgb(226, 239, 218), Color32::from_rgb(56, 87, 35), false),
        "StyleAccentOrange20" => (Color32::from_rgb(252, 228, 214), Color32::from_rgb(198, 89, 17), false),
        "StyleComma0" | "StyleCurrency0" => (pal.surface_subtle(), pal.text, false),
        _ => (no_fill_bg, pal.text, false),
    }
}

/// Theme-aware Cell Styles gallery list with Fluent hover feedback and zero-mutation
/// `LiveStylePreview` emission on swatch hover.
#[allow(dead_code)]
pub(crate) fn draw_cell_styles_gallery_popup(
    ui: &mut egui::Ui,
    items: &[(&str, &str)],
    inner_w: f32,
) -> Option<String> {
    let pal = crate::theme::palette();
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let mut picked: Option<String> = None;
    let mut hovered_preview: Option<LiveStylePreview> = None;

    ui.scope(|ui| {
        let base_widgets = ui.visuals().widgets.clone();
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("wps_cell_styles_gallery_scroll")
            .max_height(320.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.visuals_mut().widgets = base_widgets;
                ui.spacing_mut().item_spacing.y = 2.0;
                for &(id, label) in items {
                    let (bg, fg, bold) = style_preset_visuals(id);
                    let row_w = inner_w.max(ui.available_width()).max(140.0);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 28.0), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if let Some(preview) = LiveStylePreview::for_cell_style(id, cur_pass) {
                            hovered_preview = Some(preview);
                        }
                    }
                    let row_bg = ui_kit::anim_state_bg(
                        ui.ctx(),
                        resp.id,
                        true,
                        false,
                        resp.hovered(),
                        resp.is_pointer_button_down_on(),
                        pal.theme.is_dark(),
                    );
                    if row_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, 5.0, row_bg);
                    }
                    let sw = Rect::from_center_size(
                        egui::pos2(rect.left() + 20.0, rect.center().y),
                        Vec2::new(28.0, 18.0),
                    );
                    let sw_border = if resp.hovered() || resp.has_focus() {
                        pal.accent
                    } else if pal.theme == crate::theme::AppTheme::HighContrast {
                        pal.text_weak
                    } else {
                        pal.card_border
                    };
                    ui.painter().rect(
                        sw,
                        3.0,
                        bg,
                        Stroke::new(1.0_f32, sw_border),
                        egui::StrokeKind::Inside,
                    );
                    let font = if id == "StyleNote" {
                        ui_kit::ui_italic_in(ui.ctx(), 11.0)
                            .unwrap_or_else(|| FontId::proportional(11.0))
                    } else if bold {
                        ui_kit::ui_bold_in(ui.ctx(), 11.0)
                    } else {
                        FontId::proportional(11.0)
                    };
                    ui.painter().text(sw.center(), Align2::CENTER_CENTER, "Aa", font, fg);
                    ui.painter().text(
                        egui::pos2(rect.left() + 42.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        label,
                        FontId::proportional(ui_kit::T_BODY),
                        pal.text,
                    );
                    ui_kit::focus_ring(ui, &resp, rect, 5.0);
                    ui_kit::a11y_name(&resp, label, true, None);
                    if resp.clicked() {
                        picked = Some(id.to_owned());
                    }
                }
            });
    });

    if picked.is_some() {
        clear_live_style_preview(ui.ctx());
    } else if let Some(preview) = hovered_preview {
        set_live_style_preview(ui.ctx(), preview);
    } else {
        request_live_style_preview_expire_if_stale(ui.ctx());
    }
    picked
}

/// Theme-aware Format-as-Table gallery list with miniature banded-table previews and
/// zero-mutation `LiveStylePreview.table_style_name` emission on hover.
#[allow(dead_code)]
pub(crate) fn draw_table_styles_gallery_popup(
    ui: &mut egui::Ui,
    items: &[(&str, &str)],
    inner_w: f32,
) -> Option<String> {
    let pal = crate::theme::palette();
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let mut picked: Option<String> = None;
    let mut hovered_preview: Option<LiveStylePreview> = None;

    ui.scope(|ui| {
        let base_widgets = ui.visuals().widgets.clone();
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("wps_table_styles_gallery_scroll")
            .max_height(260.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.visuals_mut().widgets = base_widgets;
                ui.spacing_mut().item_spacing.y = 2.0;
                for &(id, label) in items {
                    let ooxml = table_theme_ooxml_name(id).unwrap_or("TableStyleMedium2");
                    let (hdr_fill, _hdr_fg, stripe_even, stripe_odd, border_col) =
                        sheetcore::table::table_style_palette(ooxml);
                    let row_w = inner_w.max(ui.available_width()).max(160.0);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 30.0), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if let Some(preview) = LiveStylePreview::for_table_style(id, cur_pass) {
                            hovered_preview = Some(preview);
                        }
                    }
                    let row_bg = ui_kit::anim_state_bg(
                        ui.ctx(),
                        resp.id,
                        true,
                        false,
                        resp.hovered(),
                        resp.is_pointer_button_down_on(),
                        pal.theme.is_dark(),
                    );
                    if row_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, 5.0, row_bg);
                    }

                    // Miniature 3-band table swatch (header + odd stripe + even stripe)
                    let sw = Rect::from_center_size(
                        egui::pos2(rect.left() + 24.0, rect.center().y),
                        Vec2::new(34.0, 20.0),
                    );
                    let band_h = sw.height() / 3.0;
                    let rgb32 = |c: [u8; 3]| Color32::from_rgb(c[0], c[1], c[2]);
                    let r_hdr = Rect::from_min_max(sw.min, egui::pos2(sw.right(), sw.top() + band_h));
                    let r_odd = Rect::from_min_max(
                        egui::pos2(sw.left(), sw.top() + band_h),
                        egui::pos2(sw.right(), sw.top() + band_h * 2.0),
                    );
                    let r_even = Rect::from_min_max(
                        egui::pos2(sw.left(), sw.top() + band_h * 2.0),
                        sw.max,
                    );
                    ui.painter().rect_filled(r_hdr, egui::CornerRadius { nw: 2, ne: 2, sw: 0, se: 0 }, rgb32(hdr_fill));
                    ui.painter().rect_filled(r_odd, 0.0, stripe_odd.map_or(pal.grid_bg, rgb32));
                    ui.painter().rect_filled(
                        r_even,
                        egui::CornerRadius { nw: 0, ne: 0, sw: 2, se: 2 },
                        stripe_even.map_or(pal.grid_bg, rgb32),
                    );
                    let sw_border = if resp.hovered() || resp.has_focus() {
                        pal.accent
                    } else {
                        rgb32(border_col)
                    };
                    ui.painter().rect_stroke(
                        sw,
                        2.0,
                        Stroke::new(1.0_f32, sw_border),
                        egui::StrokeKind::Inside,
                    );

                    ui.painter().text(
                        egui::pos2(rect.left() + 48.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        label,
                        FontId::proportional(ui_kit::T_BODY),
                        pal.text,
                    );
                    ui_kit::focus_ring(ui, &resp, rect, 5.0);
                    ui_kit::a11y_name(&resp, label, true, None);
                    if resp.clicked() {
                        picked = Some(id.to_owned());
                    }
                }
            });
    });

    if picked.is_some() {
        clear_live_style_preview(ui.ctx());
    } else if let Some(preview) = hovered_preview {
        set_live_style_preview(ui.ctx(), preview);
    } else {
        request_live_style_preview_expire_if_stale(ui.ctx());
    }
    picked
}

fn difference_formula_key(f: &str) -> String {
    let mut key = String::with_capacity(f.len());
    let mut quoted = None;
    let mut brackets = 0usize;
    let mut chars = f.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(delimiter) = quoted {
            key.push(if delimiter == '"' {
                c
            } else {
                c.to_ascii_uppercase()
            });
            if c == delimiter {
                if chars.peek() == Some(&delimiter) {
                    chars.next();
                    key.push(c);
                } else {
                    quoted = None;
                }
            }
            continue;
        }
        match c {
            '\'' | '"' if brackets == 0 => quoted = Some(c),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            c if brackets == 0 && c.is_whitespace() => continue,
            _ => {}
        }
        key.push(c.to_ascii_uppercase());
    }
    key
}

pub(crate) fn ensure_cf_dxf(cf: &mut sheetcore::cf::CfSheet, want: sheetcore::cf::Dxf) -> usize {
    if let Some(i) = cf.dxfs.iter().position(|d| *d == want) {
        return i;
    }
    let i = cf.dxfs.len();
    cf.dxfs.push(want);
    i
}

fn preset_cf_dxf(style_idx: u8, bold: bool, italic: bool) -> sheetcore::cf::Dxf {
    let (color, fill) = match style_idx {
        1 => (Some([156, 101, 0]), Some([255, 235, 156])), // 黄填充深黄文本
        2 => (Some([0, 97, 0]), Some([198, 239, 206])),     // 绿填充深绿文本
        3 => (None, Some([255, 199, 206])),                 // 仅浅红填充
        4 => (Some([192, 0, 0]), None),                     // 仅红色文本
        5 => (Some([31, 78, 121]), Some([217, 225, 242])),  // 浅蓝填充深蓝文本
        _ => (Some([156, 0, 6]), Some([255, 199, 206])),    // 浅红填充深红文本
    };
    sheetcore::cf::Dxf {
        bold,
        italic,
        color,
        fill,
        font: None,
        num_fmt: None,
        border: None,
    }
}

// ============================================================================
//  TTF 矢量字体栅格化 & 选区离屏绘图 -> RGBA/PNG
// ============================================================================

struct SegCollector {
    segs: Vec<(f32, f32, f32, f32)>,
    start: (f32, f32),
    cur: (f32, f32),
}

impl SegCollector {
    fn new() -> Self {
        Self {
            segs: Vec::new(),
            start: (0.0, 0.0),
            cur: (0.0, 0.0),
        }
    }
}

impl ttf_parser::OutlineBuilder for SegCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = (x, y);
        self.cur = (x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        if (x - self.cur.0).abs() > 1e-4 || (y - self.cur.1).abs() > 1e-4 {
            self.segs.push((self.cur.0, self.cur.1, x, y));
        }
        self.cur = (x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (x0, y0) = self.cur;
        let steps = 6;
        let mut prev = (x0, y0);
        for k in 1..=steps {
            let t = k as f32 / steps as f32;
            let mt = 1.0 - t;
            let px = mt * mt * x0 + 2.0 * mt * t * x1 + t * t * x;
            let py = mt * mt * y0 + 2.0 * mt * t * y1 + t * t * y;
            self.segs.push((prev.0, prev.1, px, py));
            prev = (px, py);
        }
        self.cur = (x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (x0, y0) = self.cur;
        let steps = 8;
        let mut prev = (x0, y0);
        for k in 1..=steps {
            let t = k as f32 / steps as f32;
            let mt = 1.0 - t;
            let px = mt * mt * mt * x0
                + 3.0 * mt * mt * t * x1
                + 3.0 * mt * t * t * x2
                + t * t * t * x;
            let py = mt * mt * mt * y0
                + 3.0 * mt * mt * t * y1
                + 3.0 * mt * t * t * y2
                + t * t * t * y;
            self.segs.push((prev.0, prev.1, px, py));
            prev = (px, py);
        }
        self.cur = (x, y);
    }

    fn close(&mut self) {
        if (self.start.0 - self.cur.0).abs() > 1e-4 || (self.start.1 - self.cur.1).abs() > 1e-4 {
            self.segs.push((self.cur.0, self.cur.1, self.start.0, self.start.1));
        }
        self.cur = self.start;
    }
}

struct Canvas<'a> {
    w: usize,
    h: usize,
    buf: &'a mut [u8],
}

impl<'a> Canvas<'a> {
    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], cov: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || cov <= 0.0 {
            return;
        }
        let a = cov.clamp(0.0, 1.0);
        let idx = (y as usize * self.w + x as usize) * 4;
        let inv = 1.0 - a;
        self.buf[idx] = (self.buf[idx] as f32 * inv + rgb[0] as f32 * a).round() as u8;
        self.buf[idx + 1] = (self.buf[idx + 1] as f32 * inv + rgb[1] as f32 * a).round() as u8;
        self.buf[idx + 2] = (self.buf[idx + 2] as f32 * inv + rgb[2] as f32 * a).round() as u8;
        self.buf[idx + 3] = 255;
    }

    fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, rgb: [u8; 3]) {
        let ix0 = x0.floor().max(0.0) as i32;
        let iy0 = y0.floor().max(0.0) as i32;
        let ix1 = x1.ceil().min(self.w as f32) as i32;
        let iy1 = y1.ceil().min(self.h as f32) as i32;
        for y in iy0..iy1 {
            for x in ix0..ix1 {
                let idx = (y as usize * self.w + x as usize) * 4;
                self.buf[idx] = rgb[0];
                self.buf[idx + 1] = rgb[1];
                self.buf[idx + 2] = rgb[2];
                self.buf[idx + 3] = 255;
            }
        }
    }

    fn fill_rect_clip(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, clip: [f32; 4], rgb: [u8; 3]) {
        self.fill_rect(
            x0.max(clip[0]),
            y0.max(clip[1]),
            x1.min(clip[2]),
            y1.min(clip[3]),
            rgb,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_border_stroke(
        &mut self,
        horizontal: bool,
        start: f32,
        end: f32,
        center: f32,
        thickness: f32,
        style: u8,
        scale: f32,
        clip: [f32; 4],
        rgb: [u8; 3],
    ) {
        let half = thickness * 0.5;
        let pattern: &[f32] = match style {
            5 | 10 => &[4.5, 2.5],
            6 => &[1.5, 2.0],
            7 => &[1.0, 1.5],
            8 | 11 | 13 => &[5.0, 2.0, 1.5, 2.0],
            9 | 12 => &[5.0, 2.0, 1.5, 2.0, 1.5, 2.0],
            _ => &[],
        };
        if pattern.is_empty() {
            if horizontal {
                self.fill_rect_clip(start, center - half, end + half, center + half, clip, rgb);
            } else {
                self.fill_rect_clip(center - half, start, center + half, end + half, clip, rgb);
            }
            return;
        }
        let mut pos = start;
        let mut idx = 0usize;
        while pos < end {
            let seg = (pattern[idx % pattern.len()] * scale).max(1.0);
            let next = (pos + seg).min(end);
            if idx % 2 == 0 {
                if horizontal {
                    self.fill_rect_clip(pos, center - half, next, center + half, clip, rgb);
                } else {
                    self.fill_rect_clip(center - half, pos, center + half, next, clip, rgb);
                }
            }
            pos = next;
            idx += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_border_side(
        &mut self,
        border: sheetcore::style::Border,
        horizontal: bool,
        start: f32,
        end: f32,
        edge: f32,
        inward_sign: f32,
        scale: f32,
        clip: [f32; 4],
    ) {
        if border.is_none() {
            return;
        }
        let t = (border.px() * scale).max(1.0);
        if border.style == 4 {
            self.draw_border_stroke(horizontal, start, end, edge, t, 1, scale, clip, border.color);
            self.draw_border_stroke(
                horizontal,
                start,
                end,
                edge + inward_sign * t * 2.0,
                t,
                1,
                scale,
                clip,
                border.color,
            );
        } else {
            self.draw_border_stroke(horizontal, start, end, edge, t, border.style, scale, clip, border.color);
        }
    }

    fn draw_glyph(
        &mut self,
        face: &ttf_parser::Face<'_>,
        gid: ttf_parser::GlyphId,
        pen_x: f32,
        baseline_y: f32,
        px_scale: f32,
        clip: [f32; 4],
        rgb: [u8; 3],
    ) {
        let mut col = SegCollector::new();
        if face.outline_glyph(gid, &mut col).is_none() || col.segs.is_empty() {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut edges: Vec<(f32, f32, f32, f32, i32)> = Vec::with_capacity(col.segs.len());
        for (ax, ay, bx, by) in col.segs {
            let x0 = pen_x + ax * px_scale;
            let y0 = baseline_y - ay * px_scale;
            let x1 = pen_x + bx * px_scale;
            let y1 = baseline_y - by * px_scale;
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
            min_y = min_y.min(y0).min(y1);
            max_y = max_y.max(y0).max(y1);
            if (y1 - y0).abs() > 1e-4 {
                if y0 < y1 {
                    edges.push((x0, y0, x1, y1, 1));
                } else {
                    edges.push((x1, y1, x0, y0, -1));
                }
            }
        }
        if edges.is_empty() {
            return;
        }
        let ix0 = (min_x.floor() as i32).max(clip[0].floor() as i32).max(0);
        let ix1 = (max_x.ceil() as i32).min(clip[2].ceil() as i32).min(self.w as i32);
        let iy0 = (min_y.floor() as i32).max(clip[1].floor() as i32).max(0);
        let iy1 = (max_y.ceil() as i32).min(clip[3].ceil() as i32).min(self.h as i32);
        if ix1 <= ix0 || iy1 <= iy0 {
            return;
        }
        let width_px = (ix1 - ix0) as usize;
        let mut row_cov = vec![0.0f32; width_px];
        let mut hits: Vec<(f32, i32)> = Vec::with_capacity(16);
        const SUB_Y: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
        for py in iy0..iy1 {
            row_cov.fill(0.0);
            for &sy_off in &SUB_Y {
                let sy = py as f32 + sy_off;
                hits.clear();
                for &(x0, y0, x1, y1, dir) in &edges {
                    if sy >= y0 && sy < y1 {
                        let t = (sy - y0) / (y1 - y0);
                        hits.push((x0 + (x1 - x0) * t, dir));
                    }
                }
                if hits.len() < 2 {
                    continue;
                }
                hits.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut winding = 0i32;
                let mut span_start = 0.0f32;
                for &(hx, dir) in &hits {
                    let prev = winding;
                    winding += dir;
                    if prev == 0 && winding != 0 {
                        span_start = hx;
                    } else if prev != 0 && winding == 0 {
                        let sx = span_start.max(ix0 as f32);
                        let ex = hx.min(ix1 as f32);
                        if ex > sx {
                            let c0 = sx.floor() as i32;
                            let c1 = ex.ceil() as i32;
                            for cx in c0..c1 {
                                let cov_x = (ex.min((cx + 1) as f32) - sx.max(cx as f32)).max(0.0);
                                row_cov[(cx - ix0) as usize] += cov_x * 0.25;
                            }
                        }
                    }
                }
            }
            for (k, &cov) in row_cov.iter().enumerate() {
                if cov > 0.01 {
                    self.blend_px(ix0 + k as i32, py, rgb, cov);
                }
            }
        }
    }
}

fn pick_face<'a>(
    ch: char,
    bold: bool,
    sans: &'a ttf_parser::Face<'a>,
    sans_b: &'a ttf_parser::Face<'a>,
    latin: &'a ttf_parser::Face<'a>,
    latin_b: &'a ttf_parser::Face<'a>,
) -> (&'a ttf_parser::Face<'a>, ttf_parser::GlyphId) {
    let is_ascii_like = ch.is_ascii() || matches!(ch, '¥' | '€' | '£' | '±' | '×' | '÷' | '≈' | '≠' | '≤' | '≥' | '‰' | '°' | '℃');
    if is_ascii_like {
        let primary = if bold { latin_b } else { latin };
        if let Some(gid) = primary.glyph_index(ch) {
            return (primary, gid);
        }
    }
    let fallback = if bold { sans_b } else { sans };
    if let Some(gid) = fallback.glyph_index(ch) {
        return (fallback, gid);
    }
    if let Some(gid) = latin.glyph_index(ch) {
        return (latin, gid);
    }
    (sans, sans.glyph_index(ch).unwrap_or(ttf_parser::GlyphId(0)))
}

fn measure_text_px(
    text: &str,
    font_px: f32,
    bold: bool,
    sans: &ttf_parser::Face<'_>,
    sans_b: &ttf_parser::Face<'_>,
    latin: &ttf_parser::Face<'_>,
    latin_b: &ttf_parser::Face<'_>,
) -> f32 {
    let mut w = 0.0f32;
    for ch in text.chars() {
        let (face, gid) = pick_face(ch, bold, sans, sans_b, latin, latin_b);
        let adv = face.glyph_hor_advance(gid).unwrap_or(face.units_per_em() / 2) as f32;
        w += adv * (font_px / face.units_per_em().max(1) as f32);
    }
    w
}

pub(crate) fn encode_rgba_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(Cursor::new(&mut out));
    if image::ImageEncoder::write_image(
        enc,
        rgba,
        w,
        h,
        image::ExtendedColorType::Rgba8,
    ).is_err() {
        return Vec::new();
    }
    out
}

fn selection_image_limit_message() -> String {
    crate::i18n::pick(
        "选区图片过大，请减少复制范围或缩小行高列宽",
        "Selection image is too large. Copy a smaller range or reduce row heights and column widths.",
    ).into()
}

/// A selection picture holds this many visible rows and columns. A larger one is refused, as a
/// picture without its last rows would pass for the whole selection.
pub(super) const PICTURE_ROWS: usize = 60;
pub(super) const PICTURE_COLS: usize = 30;

type SelectionImage = Result<(u32, u32, Vec<u8>), String>;

fn render_sheet_rect_to_rgba(wb: &Workbook, si: usize, rect: (u32, u32, u32, u32)) -> SelectionImage {
    render_sheet_lines_to_rgba(
        wb,
        si,
        rect.0.min(rect.2)..=rect.0.max(rect.2),
        rect.1.min(rect.3)..=rect.1.max(rect.3),
    )
}

/// `rows` and `cols` are absolute and may have gaps (several copied areas).
fn render_sheet_lines_to_rgba(
    wb: &Workbook,
    si: usize,
    rows: impl IntoIterator<Item = u32>,
    cols: impl IntoIterator<Item = u32>,
) -> SelectionImage {
    let sh = wb.sheet(si);
    let rows = picture_axis(rows, PICTURE_ROWS, 12., |r| {
        (sh.rows.size(r), sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r))
    })?;
    let cols = picture_axis(cols, PICTURE_COLS, 16., |c| {
        (sh.cols.size(c), sh.hidden_cols.contains(&c))
    })?;
    render_picture_grid(
        rows, cols, &wb.styles, wb.date_system, &sh.merges,
        |r, c| sh.get(r, c), |r, c| sh.style_of(r, c),
    )
}

struct PictureAxis {
    first: u32,
    visible: Vec<u32>,
    sizes: Vec<f32>,
}

fn picture_axis(
    indices: impl IntoIterator<Item = u32>,
    most: usize,
    minimum: f32,
    layout: impl Fn(u32) -> (f32, bool),
) -> Result<PictureAxis, String> {
    let mut indices = indices.into_iter().peekable();
    let first = indices.peek().copied().unwrap_or(0);
    let visible = indices.filter_map(|i| {
        let (size, hidden) = layout(i);
        (!hidden && size > 0.5).then_some((i, size))
    });
    visible_picture_axis(first, visible, most, minimum)
}

fn visible_picture_axis(
    first: u32,
    lines: impl Iterator<Item = (u32, f32)>,
    most: usize,
    minimum: f32,
) -> Result<PictureAxis, String> {
    let (visible, sizes): (Vec<_>, Vec<_>) = lines.take(most + 1)
        .map(|(i, size)| (i, size.max(minimum))).unzip();
    if visible.is_empty() {
        return Err(crate::i18n::pick("选区内没有可见单元格", "The selection has no visible cells").into());
    }
    if visible.len() > most {
        return Err(if crate::i18n::is_en() {
            format!("A picture holds up to {PICTURE_ROWS} visible rows and {PICTURE_COLS} visible columns. Select a smaller range.")
        } else {
            format!("一张图片最多放 {PICTURE_ROWS} 行、{PICTURE_COLS} 列可见单元格，请缩小选区")
        });
    }
    Ok(PictureAxis { first, visible, sizes })
}

// Read the original sheet or the copied cell matrix directly. Neither
// rendering path constructs a second workbook or writes cells.
fn render_picture_grid<'a>(
    rows: PictureAxis,
    cols: PictureAxis,
    styles: &sheetcore::style::StyleTable,
    dates: sheetcore::model::DateSystem,
    merges: &[(u32, u32, u32, u32)],
    cell_at: impl Fn(u32, u32) -> Option<std::borrow::Cow<'a, Cell>>,
    style_at: impl Fn(u32, u32) -> u16,
) -> SelectionImage {
    draw_picture_grid(rows, cols, styles, dates, merges, cell_at, style_at)
        .ok_or_else(selection_image_limit_message)
}

fn draw_picture_grid<'a>(
    rows: PictureAxis,
    cols: PictureAxis,
    styles: &sheetcore::style::StyleTable,
    dates: sheetcore::model::DateSystem,
    merges: &[(u32, u32, u32, u32)],
    cell_at: impl Fn(u32, u32) -> Option<std::borrow::Cow<'a, Cell>>,
    style_at: impl Fn(u32, u32) -> u16,
) -> Option<(u32, u32, Vec<u8>)> {
    let PictureAxis { first: r1, visible: rows, sizes: row_hs } = rows;
    let PictureAxis { first: c1, visible: cols, sizes: col_ws } = cols;
    let logical_w = col_ws.iter().sum::<f32>().max(24.0);
    let logical_h = row_hs.iter().sum::<f32>().max(18.0);

    let mut scale = 2.0f32;
    if logical_w * scale > 2400.0 {
        scale = (2400.0 / logical_w).clamp(1.0, 2.0);
    }
    if logical_h * scale > 1800.0 {
        scale = scale.min((1800.0 / logical_h).clamp(1.0, 2.0));
    }

    use crate::image_export::engine::{MAX_CLIPBOARD_PIXELS, MAX_IMG_HEIGHT_PX, MAX_IMG_WIDTH_PX};
    use sheetcore::capacity::checked_total;

    let px_w = ((logical_w * scale).ceil() as u32).checked_add(2)?.max(8);
    let px_h = ((logical_h * scale).ceil() as u32).checked_add(2)?.max(8);
    if px_w > MAX_IMG_WIDTH_PX || px_h > MAX_IMG_HEIGHT_PX {
        return None;
    }
    let limit = MAX_CLIPBOARD_PIXELS as usize * 4;
    #[cfg(test)]
    let limit = clip_pixel_tests::pixel_limit(limit);
    let rgba_len = checked_total(0, px_w as usize, px_h as usize * 4, limit)?;
    let mut buf = Vec::new();
    #[cfg(test)]
    clip_pixel_tests::allocating(px_w, px_h);
    buf.try_reserve_exact(rgba_len).ok()?;
    buf.resize(rgba_len, 255u8);
    let mut canvas = Canvas { w: px_w as usize, h: px_h as usize, buf: &mut buf };

    let mut xs = Vec::with_capacity(cols.len() + 1);
    let mut cur_x = 1.0f32;
    xs.push(cur_x);
    for w in &col_ws {
        cur_x += w * scale;
        xs.push(cur_x);
    }
    let mut ys = Vec::with_capacity(rows.len() + 1);
    let mut cur_y = 1.0f32;
    ys.push(cur_y);
    for h in &row_hs {
        cur_y += h * scale;
        ys.push(cur_y);
    }

    // The first visible line at or after `line`.
    let position = |list: &[u32], line: u32| {
        let i = list.partition_point(|&visible| visible < line);
        (i < list.len()).then_some(i)
    };
    let col_pos = |c: u32| position(&cols, c);
    let row_pos = |r: u32| position(&rows, r);

    // 1. 浅灰网格线（底图）
    let grid_col = [226u8, 232, 240];
    let x_min = xs[0];
    let x_max = *xs.last().unwrap();
    let y_min = ys[0];
    let y_max = *ys.last().unwrap();
    for &x in &xs {
        canvas.fill_rect(x, y_min, x + 1.0, y_max + 1.0, grid_col);
    }
    for &y in &ys {
        canvas.fill_rect(x_min, y, x_max + 1.0, y + 1.0, grid_col);
    }

    // 2. 单元格背景（先普通格，再合并区域覆盖内部网格线）
    for (ri, &r) in rows.iter().enumerate() {
        for (ci, &c) in cols.iter().enumerate() {
            let st = styles.get(style_at(r, c));
            if let Some(fill) = st.fill {
                canvas.fill_rect(xs[ci] + 0.5, ys[ri] + 0.5, xs[ci + 1], ys[ri + 1], fill);
            }
        }
    }
    for &(mr1, mc1, mr2, mc2) in merges {
        let (Some(ri1), Some(ci1)) = (row_pos(mr1.max(r1)), col_pos(mc1.max(c1))) else { continue };
        let Some(ri2) = rows.iter().rposition(|&r| r <= mr2) else { continue };
        let Some(ci2) = cols.iter().rposition(|&c| c <= mc2) else { continue };
        if ri2 < ri1 || ci2 < ci1 {
            continue;
        }
        let st = styles.get(style_at(mr1, mc1));
        let fill = st.fill.unwrap_or([255, 255, 255]);
        canvas.fill_rect(xs[ci1] + 0.5, ys[ri1] + 0.5, xs[ci2 + 1], ys[ri2 + 1], fill);
    }

    // 3. 文字栅格化
    let sans = ttf_parser::Face::parse(crate::FONT_SANS, 0).expect("FONT_SANS");
    let sans_b = ttf_parser::Face::parse(crate::FONT_SANS_BOLD, 0).expect("FONT_SANS_BOLD");
    let latin = ttf_parser::Face::parse(crate::FONT_LATIN, 0).expect("FONT_LATIN");
    let latin_b = ttf_parser::Face::parse(crate::FONT_LATIN_BOLD, 0).expect("FONT_LATIN_BOLD");

    let merge_of = |r: u32, c: u32| -> Option<(u32, u32, u32, u32)> {
        merges
            .iter()
            .find(|&&(a, b, cc, d)| r >= a && r <= cc && c >= b && c <= d)
            .copied()
    };

    for (ri, &r) in rows.iter().enumerate() {
        for (ci, &c) in cols.iter().enumerate() {
            let (box_x0, box_y0, box_x1, box_y1, src_r, src_c) = if let Some((mr1, mc1, mr2, mc2)) = merge_of(r, c) {
                // The text sits on the first visible part, as on the sheet, when a filter or the
                // selection leaves out the first row.
                let covered = |list: &[u32], i: usize, first: u32| i > 0 && list[i - 1] >= first;
                if covered(&rows, ri, mr1) || covered(&cols, ci, mc1) {
                    continue;
                }
                let ri2 = rows.iter().rposition(|&rr| rr <= mr2).unwrap_or(ri);
                let ci2 = cols.iter().rposition(|&cc| cc <= mc2).unwrap_or(ci);
                (xs[ci], ys[ri], xs[ci2 + 1], ys[ri2 + 1], mr1, mc1)
            } else {
                (xs[ci], ys[ri], xs[ci + 1], ys[ri + 1], r, c)
            };
            let Some(cell) = cell_at(src_r, src_c) else { continue };
            let sid = style_at(src_r, src_c);
            let st = styles.get(sid);
            let text = sheetcore::style::format_cell_value_display(&cell.value, sid, styles, dates);
            if text.is_empty() {
                continue;
            }
            let font_px = (st.size.clamp(7.0, 48.0) * 1.25 * scale).max(9.0);
            let text_w = measure_text_px(&text, font_px, st.bold, &sans, &sans_b, &latin, &latin_b);
            let pad = 4.0 * scale;
            let align = match st.halign {
                1 => 1,
                2 => 2,
                3 => 3,
                _ => {
                    if matches!(cell.value, Value::Number(_)) {
                        3
                    } else if matches!(cell.value, Value::Bool(_) | Value::Error(_)) {
                        2
                    } else {
                        1
                    }
                }
            };
            let mut pen_x = match align {
                2 => (box_x0 + box_x1 - text_w) * 0.5,
                3 => box_x1 - pad - text_w,
                _ => box_x0 + pad,
            };
            if pen_x < box_x0 + 2.0 * scale {
                pen_x = box_x0 + 2.0 * scale;
            }
            let baseline_y = match st.valign {
                1 => box_y0 + 3.0 * scale + font_px * 0.82,
                3 => box_y1 - 3.0 * scale - font_px * 0.16,
                _ => (box_y0 + box_y1) * 0.5 + font_px * 0.34,
            };
            let clip = [
                box_x0 + 1.0,
                box_y0 + 1.0,
                box_x1 - 1.0,
                box_y1 - 1.0,
            ];
            let rgb = sheetcore::style::format_color(&cell.value, &st.format).unwrap_or(st.color);
            for ch in text.chars() {
                let (face, gid) = pick_face(ch, st.bold, &sans, &sans_b, &latin, &latin_b);
                let px_scale = font_px / face.units_per_em().max(1) as f32;
                canvas.draw_glyph(face, gid, pen_x, baseline_y, px_scale, clip, rgb);
                let adv = face.glyph_hor_advance(gid).unwrap_or(face.units_per_em() / 2) as f32;
                pen_x += adv * px_scale;
                if pen_x > box_x1 {
                    break;
                }
            }
        }
    }

    // 4. 边框
    let clip_all = [0.0, 0.0, px_w as f32, px_h as f32];
    for (ri, &r) in rows.iter().enumerate() {
        for (ci, &c) in cols.iter().enumerate() {
            let st = styles.get(style_at(r, c));
            let x0 = xs[ci];
            let x1 = xs[ci + 1];
            let y0 = ys[ri];
            let y1 = ys[ri + 1];
            canvas.draw_border_side(st.border[BorderSide::Left.idx()], false, y0, y1, x0, 1.0, scale, clip_all);
            canvas.draw_border_side(st.border[BorderSide::Right.idx()], false, y0, y1, x1, -1.0, scale, clip_all);
            canvas.draw_border_side(st.border[BorderSide::Top.idx()], true, x0, x1, y0, 1.0, scale, clip_all);
            canvas.draw_border_side(st.border[BorderSide::Bottom.idx()], true, x0, x1, y1, -1.0, scale, clip_all);
        }
    }

    Some((px_w, px_h, buf))
}

/// 将 OOXML 条件格式图标集内部标识映射为用户可读名称。
pub(crate) fn cf_icon_set_label(id: &str) -> &str {
    let tr = crate::i18n::pick;
    match id {
        "3TrafficLights1" => tr("三色交通灯（无边框）", "3 Traffic Lights (Unrimmed)"),
        "3TrafficLights2" => tr("三色交通灯（带边框）", "3 Traffic Lights (Rimmed)"),
        "3Arrows" => tr("三向彩色箭头", "3 Arrows (Colored)"),
        "3ArrowsGray" => tr("三向灰色箭头", "3 Arrows (Gray)"),
        "4Arrows" => tr("四向彩色箭头", "4 Arrows (Colored)"),
        "4ArrowsGray" => tr("四向灰色箭头", "4 Arrows (Gray)"),
        "5Arrows" => tr("五向彩色箭头", "5 Arrows (Colored)"),
        "5ArrowsGray" => tr("五向灰色箭头", "5 Arrows (Gray)"),
        "3Flags" => tr("三色旗帜", "3 Flags"),
        "3Symbols" => tr("三色圆圈符号", "3 Symbols (Circled)"),
        "3Symbols2" => tr("三色简洁符号", "3 Symbols (Uncircled)"),
        "3Signs" => tr("三色交通标志", "3 Signs"),
        "3Triangles" => tr("三色三角", "3 Triangles"),
        "3Stars" => tr("三星评级", "3 Stars"),
        "4Rating" => tr("四格信号强度", "4 Ratings"),
        "5Rating" => tr("五格信号强度", "5 Ratings"),
        "4RedToBlack" => tr("四色红到黑圆点", "4 Red to Black"),
        "4TrafficLights" => tr("四色交通灯", "4 Traffic Lights"),
        "5Quarters" => tr("五级饼图进度", "5 Quarters"),
        "5Boxes" => tr("五格方块进度", "5 Boxes"),
        other => other,
    }
}

fn cf_time_period_label(p: sheetcore::cf::TimePeriod) -> &'static str {
    if !crate::i18n::is_en() {
        return p.label();
    }
    use sheetcore::cf::TimePeriod;
    match p {
        TimePeriod::Today => "Today",
        TimePeriod::Yesterday => "Yesterday",
        TimePeriod::Tomorrow => "Tomorrow",
        TimePeriod::Last7Days => "In the Last 7 Days",
        TimePeriod::ThisWeek => "This Week",
        TimePeriod::LastWeek => "Last Week",
        TimePeriod::NextWeek => "Next Week",
        TimePeriod::ThisMonth => "This Month",
        TimePeriod::LastMonth => "Last Month",
        TimePeriod::NextMonth => "Next Month",
    }
}

impl SheetApp {
    pub(crate) fn render_range_to_rgba(&self, si: usize, rect: (u32, u32, u32, u32)) -> SelectionImage {
        render_sheet_rect_to_rgba(&self.wb, si, rect)
    }

    fn render_matrix_to_rgba(&self, matrix: &[Vec<(Cell, u16)>], clip: Option<&Clip>) -> SelectionImage {
        let h = matrix.len().max(1) as u32;
        let w = matrix.iter().map(Vec::len).max().unwrap_or(1).max(1) as u32;
        let layout = clip.and(self.clipboard.clip_outline.picture.as_ref());
        let (rows, cols) = if let Some(layout) = layout {
            (
                visible_picture_axis(0, layout.rows.iter().copied(), PICTURE_ROWS, 12.)?,
                visible_picture_axis(0, layout.cols.iter().copied(), PICTURE_COLS, 16.)?,
            )
        } else {
            (
                picture_axis(0..h, PICTURE_ROWS, 12., |_| (sheetcore::layout::DEFAULT_ROW_H, false))?,
                picture_axis(0..w, PICTURE_COLS, 16., |_| (sheetcore::layout::DEFAULT_COL_W, false))?,
            )
        };
        let mut merges = Vec::new();
        if let Some(clip) = clip && layout.is_some() {
            let (top, left, ..) = clip.rect;
            merges.extend(clip.merges.iter().filter_map(|&(r, c, bottom, right)| {
                (r >= top && c >= left && r - top < h && c - left < w)
                    .then(|| (r - top, c - left, bottom - top, right - left))
            }));
        }
        let get = |r: u32, c: u32| matrix.get(r as usize)?.get(c as usize);
        render_picture_grid(
            rows, cols,
            layout.map_or(&self.wb.styles, |l| &l.styles),
            layout.map_or(self.wb.date_system, |l| l.dates),
            &merges,
            |r, c| get(r, c).map(|(cell, _)| std::borrow::Cow::Borrowed(cell)),
            |r, c| get(r, c).map_or(0, |(_, sid)| *sid),
        )
    }

    fn render_clip_cells_to_rgba(&self, clip: &Clip) -> Option<(u32, u32, Vec<u8>)> {
        if let Some(range) = &clip.deferred {
            let (r1, c1, r2, c2) = clip.rect;
            return render_sheet_lines_to_rgba(
                range.book(),
                0,
                crate::clipboard::picture_lines(clip.source_rows.as_deref(), r1..=r2),
                crate::clipboard::picture_lines(clip.source_cols.as_deref(), c1..=c2),
            ).ok();
        }
        self.render_matrix_to_rgba(clip.cells(), Some(clip)).ok()
    }

    pub(crate) fn copy_selection_as_picture(&mut self, _ctx: &egui::Context) {
        if !self.copy_selection_ready() {
            return;
        }
        if let Some(i) = self.interaction.selected_chart() {
            self.copy_chart_as_picture(i);
            return;
        }
        let rect = self.sel_rect();
        let (w, h, rgba) = match self.render_range_to_rgba(self.sheet_idx, rect) {
            Ok(image) => image,
            Err(message) => {
                self.status = message;
                return;
            }
        };
        let png = encode_rgba_png(w, h, &rgba);
        if png.is_empty() {
            self.status = crate::i18n::pick("图片生成失败", "Failed to generate picture").into();
            return;
        }
        self.set_picture_clipboard(w, h, rgba, png, crate::i18n::pick("选区", "selection"));
    }

    pub(crate) fn copy_chart_as_picture(&mut self, i: usize) {
        let sh = self.wb.sheet(self.sheet_idx);
        let Some(ch) = sh.charts.get(i) else { return };
        let (w_px, h_px) = ch.size_px_on_sheet(sh);
        let w = (w_px as f32 * 0.75).clamp(72., 1600.);
        let h = (h_px as f32 * 0.75).clamp(54., 1200.);
        let mut ops = sheetcore::print::Out::default();
        sheetcore::print::draw_chart_in_bounds_in(
            ch,
            (0., 0., w, h),
            false,
            self.wb.date_system,
            &mut ops,
        );
        match crate::native_print::render_out_to_png_bytes(w, h, 144, &ops)
            .and_then(|png| Ok((image::load_from_memory(&png)?.to_rgba8(), png))) {
            Ok((img, png)) => self.set_picture_clipboard(
                img.width(),
                img.height(),
                img.into_raw(),
                png,
                crate::i18n::pick("图表", "chart"),
            ),
            Err(err) => {
                self.status = if crate::i18n::is_en() {
                    format!("Failed to copy chart as picture: {err}")
                } else {
                    format!("复制图表图片失败：{err}")
                };
            }
        }
    }

    fn set_picture_clipboard(&mut self, w: u32, h: u32, rgba: Vec<u8>, png: Vec<u8>, label: &str) {
        self.retire_previous_clipboard();
        self.clipboard.clip_pic = Some((w, h, png));
        self.clipboard.clip = None;
        self.clipboard.clip_stamp = None;
        self.clipboard.clip_seq = None;
        self.clipboard.clip_seq_pending_sync = false;
        self.clipboard.clip_copied_at = None;
        #[cfg(test)]
        assert_eq!(rgba.len(), w as usize * h as usize * 4, "剪贴板图片必须是完整的 RGBA 缓冲区");
        #[cfg(not(test))]
        {
            let img = arboard::ImageData {
                width: w as usize,
                height: h as usize,
                bytes: std::borrow::Cow::Borrowed(&rgba),
            };
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_image(img);
            }
        }
        self.clipboard.clip_seq = crate::current_os_clipboard_seq();
        self.status = if crate::i18n::is_en() {
            format!("Copied {label} as picture ({w}×{h} px)")
        } else {
            format!("已将{label}复制为图片（{w}×{h} px，可直接粘贴到本表或聊天软件）")
        };
    }

    pub(crate) fn copy_values_text_only(&mut self, ctx: &egui::Context) {
        if !self.copy_selection_ready() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
            self.status = crate::i18n::pick(
                "选区太大（超过 20 万格），不复制",
                "Selection is too large (over 200,000 cells) to copy",
            )
            .into();
            return;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let mut encoded = Vec::new();
        let mut cells = Vec::new();
        let mut source_rows = Vec::new();
        for r in r1..=r2 {
            if sh.hidden_rows.contains(&r) {
                continue;
            }
            source_rows.push(r);
            let mut row_cells = Vec::with_capacity((c2 - c1 + 1) as usize);
            for c in c1..=c2 {
                let value = sh
                    .get(r, c)
                    .map(|cell| cell.value.without_character_formatting())
                    .unwrap_or(sheetcore::Value::Empty);
                let fmt = &self.wb.styles.get(sh.style_of(r, c)).format;
                let field = sheetcore::style::format_value_in(self.wb.date_system, &value, fmt);
                if c != c1 {
                    encoded.push(b'\t');
                }
                sheetcore::csv::write_csv_escaped_bytes(&mut encoded, &field, '\t');
                row_cells.push((
                    Cell {
                        value,
                        formula: None,
                    },
                    0u16,
                ));
            }
            encoded.push(b'\n');
            cells.push(row_cells);
        }
        if cells.is_empty() {
            self.status =
                crate::i18n::pick("选区没有可复制的可见行", "No visible rows to copy").into();
            return;
        }
        let source_rows = (source_rows.len() < (r2 - r1 + 1) as usize).then_some(source_rows);
        let tsv = String::from_utf8(encoded).expect("UTF-8 delimited fields");
        ctx.copy_text(tsv.clone());
        self.retire_previous_clipboard();
        #[cfg(not(test))]
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_text(tsv.clone());
        }
        self.clipboard.clip_pic = None;
        self.clipboard.clip_stamp = Some(tsv);
        self.clipboard.clip_seq = crate::current_os_clipboard_seq();
        self.clipboard.clip_seq_pending_sync = true;
        self.clipboard.clip_outline.set_source(self.doc_uid, self.wb.sheet(self.sheet_idx).identity);
        self.clipboard.clip_copied_at = Some(std::time::Instant::now());
        self.clipboard.clip_generation = self.clipboard.clip_generation.wrapping_add(1);
        // Freeze the empty metadata set for this typed copy. Later paste must not
        // read annotations, styles or character runs back from the live source.
        self.clipboard.clip_metadata_captured = true;
        self.clipboard.clip_outline.values_only = true;
        self.clipboard.clip = Some(Clip { deferred: None,
            source_rows,
            source_cols: None,
            sheet: self.sheet_idx,
            rect: (r1, c1, r2, c2),
            cells,
            merges: Vec::new(),
            cut: false,
        });
        self.status = crate::i18n::pick("已仅复制数值（纯文本）", "Copied values only (plain text)").into();
    }

    pub(crate) fn paste_as_picture(&mut self, _ctx: &egui::Context) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let tr = crate::i18n::pick;
        if self.edit_blocked() || !self.object_edit_allowed(tr("粘贴为图片", "Paste as Picture")) {
            return;
        }
        if self.clipboard.clip_pic.is_some()
            && self.clipboard.clip_seq != crate::current_os_clipboard_seq()
        {
            self.clipboard.clip_pic = None;
        }
        if self.clipboard.clip_pic.is_none()
            && self.paste_waits_for_clipboard(|| crate::clipboard::foreign::PasteCommand::Picture)
        {
            return;
        }
        let en = crate::i18n::is_en();
        let mut decoded: Option<(u32, u32, Vec<u8>)> = None;
        if let Some((w, h, png)) = self.clipboard.clip_pic.clone() {
            decoded = Some((w, h, png));
        } else if self.internal_clip_for(self.system_paste_text().as_deref(), true).is_some() {
            if !self.clipboard_values_ready() {
                return;
            }
            let Some(clip) = self.clipboard.clip.as_ref() else { return };
            if crate::office_clipboard::delayed::is_full_columns(clip.rect) {
                self.status = tr(
                    "请先选中要粘贴为图片的数据区域",
                    "Select a data range before pasting as a picture",
                )
                .into();
                return;
            }
            let Some((w, h, rgba)) = self.render_clip_cells_to_rgba(clip) else {
                self.status = if crate::i18n::is_en() {
                    format!("Cannot paste as a picture. Copy up to {PICTURE_ROWS} visible rows and {PICTURE_COLS} visible columns, or reduce their height and width.")
                } else {
                    format!("无法粘贴为图片，请复制可见单元格（最多 {PICTURE_ROWS} 行、{PICTURE_COLS} 列），或缩小行高列宽")
                };
                return;
            };
            let png = encode_rgba_png(w, h, &rgba);
            decoded = Some((w, h, png));
        }
        if decoded.is_none() {
            decoded = crate::office_clipboard::read_picture();
        }
        if decoded.is_none() {
            let ext = crate::read_system_clip().text;
            if !ext.trim().is_empty() {
                let mat = Self::parse_clip_text(&ext, self.wb.date_system).into_source_text();
                if !mat.is_empty() {
                    let (w, h, rgba) = match self.render_matrix_to_rgba(&mat, None) {
                        Ok(image) => image,
                        Err(message) => {
                            self.status = message;
                            return;
                        }
                    };
                    let png = encode_rgba_png(w, h, &rgba);
                    decoded = Some((w, h, png));
                }
            }
        }
        let Some((w, h, png)) = decoded else {
            self.status = tr(
                "剪贴板里没有可粘贴为图片的内容",
                "Nothing on the clipboard can be pasted as a picture",
            )
            .into();
            return;
        };
        if png.is_empty() || w == 0 || h == 0 {
            self.status = tr("图片生成失败", "Failed to generate picture").into();
            return;
        }
        // 渲染用 2x 缩放，实际锚点按逻辑像素换算成网格跨越行列
        let logical_w = (w as f32 / 2.0).ceil() as u32;
        let logical_h = (h as f32 / 2.0).ceil() as u32;
        let cols = ((logical_w + 63) / 64).max(2);
        let rows = ((logical_h + 18) / 19).max(2);
        let (r, c) = self.sel;
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        let name = if en {
            format!("Pasted Picture {}", before.len() + 1)
        } else {
            format!("粘贴图片 {}", before.len() + 1)
        };
        let part = sheetcore::pic_write::memory_part(&png, "png");
        let new_pic = sheetcore::pic::Picture {
            rect: (r, c, r + rows, c + cols),
            off: [0; 4],
            part,
            data: Some(std::sync::Arc::new(png)),
            ext: "png".into(),
            name,
            ..Default::default()
        };
        let ok_status = if en {
            format!("Pasted as picture ({w}×{h} px; press Delete to remove or Ctrl+Z to undo)")
        } else {
            format!("已粘贴为图片（{w}×{h} px，可用 Delete 删除或 Ctrl+Z 撤销）")
        };
        if self.net.is_some() {
            let mut after = before;
            after.push(new_pic);
            if self.submit_pictures_patch_in_room(
                tr("粘贴为图片", "Paste as Picture"),
                after,
                Vec::new(),
            ) {
                self.editor.last_paste = None;
            }
            return;
        }
        let mut after = before.clone();
        after.push(new_pic);
        self.wb.preview_sheet_pictures(self.sheet_idx, after);
        self.pic_commit(tr("粘贴为图片", "Paste as Picture"), before);
        self.editor.last_paste = None;
        self.status = ok_status;
    }

    // ========================================================================
    //  12 种 WPS 粘贴直达 + 升级版选择性粘贴
    // ========================================================================

    pub(crate) fn paste_mode_exec(&mut self, mode: PasteMode, ctx: &egui::Context) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        match mode {
            PasteMode::All => self.paste_clipboard(false, None),
            PasteMode::Values => self.apply_wps_paste_variant(ctx, PasteMode::Values),
            PasteMode::ValuesVisible => self.paste_values_visible(ctx),
            PasteMode::ValuesNumFmt => self.apply_wps_paste_variant(ctx, PasteMode::ValuesNumFmt),
            PasteMode::ValuesSourceFmt => self.apply_wps_paste_variant(ctx, PasteMode::ValuesSourceFmt),
            PasteMode::Formulas => self.apply_wps_paste_variant(ctx, PasteMode::Formulas),
            PasteMode::FormulasNumFmt => self.apply_wps_paste_variant(ctx, PasteMode::FormulasNumFmt),
            PasteMode::Formats => self.apply_wps_paste_variant(ctx, PasteMode::Formats),
            PasteMode::NoBorders => self.apply_wps_paste_variant(ctx, PasteMode::NoBorders),
            PasteMode::ColWidths => self.apply_wps_paste_variant(ctx, PasteMode::ColWidths),
            PasteMode::Transpose => {
                self.dialogs.cell_sheet.ps_kind = 0;
                self.dialogs.cell_sheet.ps_transpose = true;
                self.dialogs.cell_sheet.ps_op = 0;
                let prev_skip = self.dialogs.cell_sheet.ps_skip_blanks;
                self.dialogs.cell_sheet.ps_skip_blanks = false;
                self.paste_special_apply(ctx);
                self.dialogs.cell_sheet.ps_transpose = false;
                self.dialogs.cell_sheet.ps_skip_blanks = prev_skip;
            }
            PasteMode::Link => self.paste_link(),
            PasteMode::AsPicture => self.paste_as_picture(ctx),
        }
    }

    pub(crate) fn apply_wps_paste_variant(&mut self, _ctx: &egui::Context, mode: PasteMode) {
        if !self.finish_edit_for_selection_command()
            || (matches!(mode, PasteMode::Values | PasteMode::ValuesNumFmt | PasteMode::ValuesSourceFmt)
                && !self.clipboard_values_ready())
        {
            return;
        }
        if self.paste_waits_for_clipboard(|| crate::clipboard::foreign::PasteCommand::Variant(mode)) {
            return;
        }
        let ext_text = self.system_paste_text();
        self.apply_wps_paste_variant_impl(mode, ext_text, None, true);
    }

    #[cfg(test)]
    pub(crate) fn apply_wps_paste_variant_rich(
        &mut self,
        mode: PasteMode,
        ext_text: Option<String>,
        ext_rich: Option<crate::office_clipboard::RichClipboard>,
    ) {
        self.apply_wps_paste_variant_impl(mode, ext_text, ext_rich, false);
    }

    /// 先核算源矩阵，再按实际可见行和选区重排确定目标。延迟复制在此阶段只取尺寸。
    fn paste_variant_target(&self, (h, w): (u32, u32)) -> Result<VariantTarget, &'static str> {
        use sheetcore::transfer::{TilingOutcome, resolve_tiling};

        const LIMIT: usize = 200_000;
        const TOO_LARGE: &str = "粘贴范围过大（单次最多支持 20 万个单元格）";
        if h == 0 || w == 0 {
            return Err("剪贴板是空的");
        }
        if sheetcore::capacity::checked_total(0, h as usize, w as usize, LIMIT).is_none() {
            return Err(TOO_LARGE);
        }
        if !self.doc.view.extra_sel.is_empty() {
            return self.multi_paste_target(self.sheet_idx, h, w).map(VariantTarget::Multi);
        }
        let rect = self.sel_rect();
        let anchor = if rect.2 - rect.0 + 1 == h && rect.3 - rect.1 + 1 == w {
            (rect.0, rect.1)
        } else {
            self.sel
        };
        let (top, left, rows, tile_r, tile_c) = match resolve_tiling(
            self.wb.sheet(self.sheet_idx), h, w, rect, anchor, true, LIMIT,
        ) {
            TilingOutcome::NoVisibleCells => return Err("所选区域内没有可粘贴的可见单元格"),
            TilingOutcome::OutOfBounds => return Err("粘贴范围超出工作表行列上限"),
            TilingOutcome::OversizedTiled { .. } => return Err(TOO_LARGE),
            TilingOutcome::Tiled { dst_rows, dst_col, repeat_rows, repeat_cols, .. } =>
                (dst_rows.at(0), dst_col, dst_rows, repeat_rows, repeat_cols),
            TilingOutcome::ExactSelection { dst_rows, dst_col } =>
                (dst_rows.at(0), dst_col, dst_rows, 1, 1),
            TilingOutcome::AnchorOnly { dst_rows, dst_col } =>
                (anchor.0, dst_col, dst_rows, 1, 1),
        };
        Ok(VariantTarget::Single {
            top, left, rows: crate::clipboard::PasteRows::from_mapped(rows), tile_r, tile_c,
        })
    }

    fn apply_wps_paste_variant_impl(
        &mut self,
        mode: PasteMode,
        ext_text: Option<String>,
        ext_rich: Option<crate::office_clipboard::RichClipboard>,
        allow_os_rich: bool,
    ) {
        if !self.finish_edit_for_selection_command()
            || (matches!(mode, PasteMode::Values | PasteMode::ValuesNumFmt | PasteMode::ValuesSourceFmt)
                && !self.clipboard_values_ready())
        {
            return;
        }
        // The mapped format-only request below checks document gates, leases
        // and FormatCells. A content lock alone must not reject formatting.
        if mode != PasteMode::Formats && self.edit_blocked() {
            return;
        }
        let use_internal = self.paste_matrix_for(ext_text.as_deref(), true).is_some();
        if use_internal && !self.refresh_cut_sheet() { return; }
        let internal = self.clipboard.clip.as_ref().filter(|_| use_internal);
        let mode = if use_internal && self.clipboard.clip_outline.values_only {
            if matches!(mode, PasteMode::Formats | PasteMode::ColWidths) {
                self.status = "仅复制了数值，没有可粘贴的格式或列宽".into();
                return;
            }
            PasteMode::Values
        } else {
            mode
        };
        let deferred_remap = if self.is_cross_doc_clip() {
            internal.and_then(|clip| clip.deferred.clone())
        } else {
            None
        };
        let values_only_rich = matches!(
            mode,
            PasteMode::Values | PasteMode::ValuesNumFmt | PasteMode::ValuesSourceFmt
        );
        // Imported style IDs stay private until the entire paste passes preflight.
        let mut paste_styles = self.wb.styles.clone();
        let mut xmlss_formulas = false;
        let mut clip_text = crate::clipboard::text::ClipText::default();
        let mut planned = None;
        let (mut matrix, coords, src_col_widths) = if let Some(clip) = internal {
            if !self.doc.view.extra_sel.is_empty() && clip.cut {
                self.status = crate::i18n::pick(
                    "剪切内容不支持粘贴到多个不连续区域",
                    "Cut cells cannot be pasted into multiple non-contiguous selections",
                )
                .into();
                return;
            }
            if crate::office_clipboard::delayed::is_full_columns(clip.rect) {
                if !self.doc.view.extra_sel.is_empty() {
                    self.status = crate::i18n::pick(
                        "整列不支持粘贴到多个不连续区域，请先选中具体数据区域后再复制",
                        "Whole columns cannot be pasted into multiple non-contiguous selections",
                    )
                    .into();
                    return;
                }
                if matches!(mode, PasteMode::Values) {
                    self.clip_paste(true, ext_text);
                } else {
                    self.status = "整列支持普通粘贴和粘贴数值，其他选项请先选中数据区域".into();
                }
                return;
            }
            let shape = clip.matrix_dimensions();
            match self.paste_variant_target(shape) {
                Ok(target) => planned = Some(target),
                Err(message) => {
                    self.status = message.into();
                    return;
                }
            }
            let width = shape.1 as usize;
            let cells = clip.cells();
            let mut coords: Vec<Vec<(u32, u32)>> = Vec::with_capacity(cells.len());
            for (i, row) in cells.iter().enumerate() {
                coords.push((0..row.len()).map(|j| (clip.source_row(i), clip.source_col(j))).collect());
            }
            let source = clip.deferred.as_ref().map(|range| range.book().sheet(0))
                .or_else(|| self.wb.sheets.get(clip.sheet).filter(|_| !self.clipboard.clip_outline.values_only));
            let widths: Vec<f32> = if let Some(source) = source {
                (0..width).map(|i| source.cols.size(clip.source_col(i))).collect()
            } else {
                Vec::new()
            };
            (cells.to_vec(), Some(coords), widths)
        } else if let Some(rich) = ext_rich.or_else(|| {
            (allow_os_rich && crate::clipboard::foreign::readable() && crate::office_clipboard::has_rich_table_format())
                .then(|| crate::office_clipboard::read_rich_table_ext(values_only_rich))
                .flatten()
        }) {
            let shape = match &rich {
                crate::office_clipboard::RichClipboard::Sparse(sparse) => {
                    xmlss_formulas = true;
                    Some((sparse.rows, sparse.cols))
                }
                // 选择性粘贴不建立合并，但合并格盖住的位置照样占行列。
                crate::office_clipboard::RichClipboard::Block(block) => {
                    match crate::clipboard::office_block_shape(block) {
                        Ok(shape) => Some(shape),
                        Err(message) => {
                            self.status = message.into();
                            return;
                        }
                    }
                }
                // 保留 materialize_rich_clipboard_matrix 的超限通知。
                crate::office_clipboard::RichClipboard::HtmlTruncated(_) => None,
            };
            if let Some(shape) = shape {
                match self.paste_variant_target(shape) {
                    Ok(target) => planned = Some(target),
                    Err(message) => {
                        self.status = message.into();
                        return;
                    }
                }
            }
            let Some(table) = self.materialize_rich_clipboard_matrix(rich, &mut paste_styles) else {
                return;
            };
            clip_text = table.text;
            (table.rows, None, Vec::new())
        } else if let Some(t) = ext_text {
            let table = Self::parse_clip_text(&t, self.wb.date_system);
            clip_text = table.text;
            (table.rows, None, Vec::new())
        } else {
            self.status = "剪贴板是空的".into();
            return;
        };
        self.lock_clip_text_formats(&mut clip_text);
        let base_rows = matrix.len() as u32;
        let base_cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        let destination = match planned.map_or_else(|| self.paste_variant_target((base_rows, base_cols)), Ok) {
            Ok(target) => target,
            Err(message) => {
                self.status = message.into();
                return;
            }
        };
        if let Some(range) = deferred_remap.as_ref() {
            Self::remap_deferred_matrix_styles(&mut paste_styles, &mut matrix, range);
        }
        if let VariantTarget::Multi(target) = destination {
            use sheetcore::transfer::{
                AttributeTransferMode as AttrMode, CellTransferPolicy, TransferOpKind,
            };
            let policy = match mode {
                PasteMode::Values => CellTransferPolicy::for_op(TransferOpKind::PasteValues),
                PasteMode::ValuesNumFmt => {
                    CellTransferPolicy::for_op(TransferOpKind::PasteValuesAndNumberFormats)
                }
                PasteMode::ValuesSourceFmt => {
                    let mut p = CellTransferPolicy::for_op(TransferOpKind::PasteValues);
                    p.style = AttrMode::Copy;
                    p.conditional_format = AttrMode::Copy;
                    p.rich_text = AttrMode::Copy;
                    p
                }
                PasteMode::Formulas => CellTransferPolicy::for_op(TransferOpKind::PasteFormulas),
                PasteMode::FormulasNumFmt => {
                    CellTransferPolicy::for_op(TransferOpKind::PasteFormulasAndNumberFormats)
                }
                PasteMode::Formats => CellTransferPolicy::for_op(TransferOpKind::PasteFormats),
                PasteMode::NoBorders => {
                    let mut p = CellTransferPolicy::for_op(TransferOpKind::PasteAllExceptBorders);
                    p.comment = AttrMode::Preserve;
                    p
                }
                PasteMode::ColWidths => {
                    let mut p = CellTransferPolicy::for_op(TransferOpKind::PasteAll);
                    p.comment = AttrMode::Preserve;
                    p.merge = AttrMode::Preserve;
                    p
                }
                _ => CellTransferPolicy::for_op(TransferOpKind::PasteAll),
            };
            let cross_book = if !values_only_rich && mode != PasteMode::Formats {
                deferred_remap
                    .as_ref()
                    .and_then(|range| self.cross_book_session_for_deferred(range))
                    .or_else(|| (xmlss_formulas || clip_text.has_book_candidates()).then(|| self.cross_book_session_for_xmlss()))
            } else {
                None
            };
            let clip_dynamic = coords.is_some().then(|| self.clipboard.clip_dynamic.clone());
            let clip_runs = (coords.is_some() && self.clipboard.clip_metadata_captured)
                .then(|| self.clipboard.clip_runs.clone());
            let clip_cf = (coords.is_some() && policy.writes_conditional_format())
                .then(|| self.clipboard.clip_cf.clone());
            let clip_dv = (use_internal
                && self.clipboard.clip_metadata_captured
                && policy.writes_data_validation())
            .then(|| self.clipboard.clip_dv.clone());
            let widths_slice: &[f32] = if mode == PasteMode::ColWidths {
                &src_col_widths
            } else {
                &[]
            };
            let source = crate::clipboard::multi_paste::MultiPasteSource {
                sheet: self.sheet_idx,
                policy,
                matrix: &matrix,
                text: Some(&clip_text),
                pre_transpose_tile: (base_rows, base_cols),
                source_styles: &paste_styles,
                styles_already_in_wb: use_internal && deferred_remap.is_none(),
                coords: coords.as_deref(),
                xmlss_formulas,
                ps_op: 0,
                transpose: false,
                skip_blanks: false,
                handle_merges: false,
                compact_merges: &[],
                clear_added_merge_interiors: false,
                dynamic_anchors: clip_dynamic.as_ref(),
                copied_runs: clip_runs.as_ref(),
                clip_cf: clip_cf.as_ref(),
                clip_dv: clip_dv.as_ref(),
                clip_notes: &[],
                clip_threads: &[],
                comments_only_notes: None,
                comments_only_threads: None,
                src_col_widths: widths_slice,
            };
            let (label_zh, label_en) = match mode {
                PasteMode::Values => ("粘贴为数值", "Paste Values"),
                PasteMode::ValuesNumFmt => ("粘贴值和数字格式", "Paste Values & Number Formatting"),
                PasteMode::ValuesSourceFmt => ("粘贴值和源格式", "Paste Values & Source Formatting"),
                PasteMode::Formulas => ("仅粘贴公式", "Paste Formulas"),
                PasteMode::FormulasNumFmt => {
                    ("粘贴公式和数字格式", "Paste Formulas & Number Formatting")
                }
                PasteMode::Formats => ("仅粘贴格式", "Paste Formatting"),
                PasteMode::NoBorders => ("无边框粘贴", "Paste Without Borders"),
                PasteMode::ColWidths => ("保留源列宽粘贴", "Paste Keeping Source Column Widths"),
                _ => ("粘贴", "Paste"),
            };
            let label = crate::i18n::pick(label_zh, label_en);
            let _ = self.paste_multi_selection_to(
                target,
                source,
                cross_book,
                label,
                &format!("已{label_zh}"),
                label_en,
            );
            return;
        }
        let si = self.sheet_idx;
        let VariantTarget::Single { top: r0, left: c0, rows: dst_rows, tile_r, tile_c } = destination else {
            unreachable!("多区粘贴已由统一入口处理")
        };
        let mut coords = coords;
        if tile_r > 1 || tile_c > 1 {
            let orig_m = std::mem::take(&mut matrix);
            let orig_co = coords.take();
            let mut tiled_m = Vec::with_capacity((base_rows * tile_r) as usize);
            let mut tiled_co = orig_co.as_ref().map(|_| Vec::with_capacity((base_rows * tile_r) as usize));
            for _tr in 0..tile_r {
                for (i, row) in orig_m.iter().enumerate() {
                    let mut out_r = Vec::with_capacity((base_cols * tile_c) as usize);
                    let mut out_c = orig_co.as_ref().map(|_| Vec::with_capacity((base_cols * tile_c) as usize));
                    for _tc in 0..tile_c {
                        for j in 0..(base_cols as usize) {
                            out_r.push(row.get(j).cloned().unwrap_or_else(|| (Cell::default(), 0)));
                            if let (Some(co_src), Some(oc)) = (&orig_co, &mut out_c) {
                                oc.push(co_src.get(i).and_then(|r| r.get(j)).copied().unwrap_or((0, 0)));
                            }
                        }
                    }
                    tiled_m.push(out_r);
                    if let (Some(tco), Some(oc)) = (&mut tiled_co, out_c) {
                        tco.push(oc);
                    }
                }
            }
            matrix = tiled_m;
            coords = tiled_co;
        }
        let rows = matrix.len() as u32;
        let cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        let target_sheet_name = self.wb.sheet(si).name.clone();
        let last_row = dst_rows.at(rows - 1);
        let keys = dst_rows.keys(c0, c0 + cols - 1);
        use sheetcore::transfer::AttributeTransferMode as StyleMode;
        let style_mode = match mode {
            PasteMode::FormulasNumFmt | PasteMode::ValuesNumFmt => StyleMode::CopyNumberFormatOnly,
            PasteMode::NoBorders => StyleMode::CopyWithoutBorders,
            PasteMode::ValuesSourceFmt | PasteMode::ColWidths | PasteMode::Formats => StyleMode::Copy,
            _ => StyleMode::Preserve,
        };
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        if mode == PasteMode::Formats {
            req.format_cell_rects.extend(dst_rows.as_mapped().rects(c0, c0 + cols - 1));
        } else {
            req.content_rects.extend(dst_rows.as_mapped().rects(c0, c0 + cols - 1));
        }
        if !self.preflight_paste_access(&req, "粘贴")
            || (mode != PasteMode::Formats
                && !self.paste_matrix_formats_allowed(&matrix, dst_rows.as_mapped(), c0, style_mode, false, Some(&paste_styles)))
        {
            return;
        }
        {
            let sh = self.wb.sheet(si);
            let writes_cells = mode != PasteMode::Formats;
            let scalar = (base_rows, base_cols) == (1, 1);
            if scalar && writes_cells {
                crate::clipboard::blank_merge_slaves(sh, &mut matrix, |i| dst_rows.at(i as u32), c0);
            }
            let cuts: Vec<_> = dst_rows.as_mapped().rects(c0, c0 + cols - 1).collect();
            let writes_slave = || matrix.iter().enumerate().any(|(i, row)| {
                row.iter().enumerate().any(|(j, (cell, _))| {
                    !cell.is_blank()
                        && crate::clipboard::is_merge_slave(sh, dst_rows.at(i as u32), c0 + j as u32)
                })
            });
            if let Err(msg) = crate::clipboard::validate_intact_destination_merges(
                sh, &cuts, writes_cells, writes_slave,
            ) {
                self.status = msg.into();
                return;
            }
        }
        let mut width_deltas = Vec::new();
        if mode == PasteMode::ColWidths {
            let sh = self.wb.sheet(si);
            for j in 0..cols {
                let old = sh.cols.size(c0 + j);
                let Some(&width) = src_col_widths.get((j % base_cols) as usize) else { continue; };
                if !width.is_finite() || width < 0.0 { continue; }
                let default = sh.cols.default_size();
                let new = if (width - default).abs() < 0.01 { default } else { width };
                if old != new {
                    width_deltas.push((c0 + j, Some(old), Some(new)));
                }
            }
        }
        let change_widths = !width_deltas.is_empty();
        if change_widths && !self.preflight_paste_widths(c0, cols) {
            return;
        }
        let paste_before: Vec<(u32, u32, Option<Cell>, u16)> = keys
            .iter()
            .map(|&(rr, cc)| {
                let sh = self.wb.sheet(si);
                (rr, cc, sh.authored_input(rr, cc).map(|c| c.into_owned()), sh.style_of(rr, cc))
            })
            .collect();
        let tile = (base_rows, base_cols);
        let size = (rows, cols);
        let carry_cf = coords.is_some() && matches!(mode,PasteMode::Formats | PasteMode::ValuesSourceFmt | PasteMode::NoBorders | PasteMode::ColWidths)
            && self.clipboard.clip_cf.touches(&self.wb.sheet(si).cf,c0,tile,size,|i|dst_rows.at(i),false,None);
        let carry_dv = use_internal && self.clipboard.clip_metadata_captured && matches!(mode, PasteMode::NoBorders | PasteMode::ColWidths)
            && self.clipboard.clip_dv.touches(self.wb.sheet(si), c0, tile, size, |i| dst_rows.at(i), false, None);
        if !self.can_paste_rules(carry_cf) || !self.can_paste_validations_for_paste(carry_dv) { return; }
        let mut last_rules = self.last_paste_rules(coords.is_some(),tile);
        let mut last_dv = self.last_paste_validations(use_internal, tile);
        let declarations = crate::clipboard::PasteDeclarations::new(self, coords.is_some(), tile);
        let before_declarations = self.wb.sheet(si).dynamic_formula_declarations().clone();
        let carry_runs = mode != PasteMode::Formats && declarations.touches_runs(
            self.wb.sheet(si), &keys,
            matches!(mode, PasteMode::ValuesSourceFmt | PasteMode::NoBorders | PasteMode::ColWidths),
        );
        let badge_mode = match mode {
            PasteMode::Values => 1,
            PasteMode::Formulas | PasteMode::FormulasNumFmt => 2,
            PasteMode::Formats => 3,
            PasteMode::ValuesNumFmt => 5,
            PasteMode::ValuesSourceFmt => 6,
            PasteMode::NoBorders => 7,
            PasteMode::ColWidths => 8,
            _ => 0,
        };
        if carry_runs && !self.paste_formats_allowed(si, |sheet, _| {
            declarations.option_runs(si, dst_rows.as_mapped(), c0, cols, badge_mode)
                .is_some_and(|(plan, runs)| plan.changes_copied_runs(sheet, runs))
        }) {
            return;
        }
        let carries_cell_images = !values_only_rich
            && mode != PasteMode::Formats
            && deferred_remap.as_ref().is_some_and(|range| !range.cell_images().is_empty());
        let room_original = self.room_paste_original(
            carry_cf || carry_dv || carry_runs || change_widths || carries_cell_images
                || (!values_only_rich && mode != PasteMode::Formats
                    && (clip_text.has_book_candidates() || xmlss_formulas || deferred_remap.is_some())
                    && matrix.iter().flatten().any(|(cell, _)| cell.formula.as_deref()
                        .is_some_and(|f| f.contains('!')))),
        );
        self.wb.styles = paste_styles;
        let before_rules = (carry_cf || carry_dv || change_widths).then(|| self.wb.sheet(si).clone());
        let txn = self.txn_begin(&keys);
        let mut before_runs = crate::clipboard::PasteRunHistory::capture(&self.wb,txn.iter());
        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut cross_book = if !values_only_rich && mode != PasteMode::Formats {
            deferred_remap
                .as_ref()
                .and_then(|range| self.cross_book_session_for_deferred(range))
                .or_else(|| (xmlss_formulas || clip_text.has_book_candidates()).then(|| self.cross_book_session_for_xmlss()))
        } else {
            None
        };
        let mut fill_cache = sheetcore::refs::FillFormulas::default();
        let mut wire_styles = Vec::new();
        let mut touched_cells = Vec::new();
        for (i, row) in matrix.iter_mut().enumerate() {
            for (j, (src, sid)) in row.iter_mut().enumerate() {
                let (r, c) = (dst_rows.at(i as u32), c0 + j as u32);
                if let Some(f) = &src.formula {
                    if let Some(co) = &coords {
                        let (sr, sc) = co[i][j];
                        let dr = i64::from(r) - i64::from(sr);
                        let dc = i64::from(c) - i64::from(sc);
                        let nf = if let Some(cb) = cross_book.as_mut() {
                            cb.translate_and_rewrite(f, dr, dc, &target_sheet_name, &mut fill_cache)
                        } else {
                            sheetcore::refs::translate(f, dr, dc, &target_sheet_name)
                        };
                        src.formula = Some(nf.into());
                    } else if xmlss_formulas {
                        let a1 = sheetcore::clipboard_xmlss::r1c1_to_a1(f, r, c);
                        let nf = if let Some(cb) = cross_book.as_mut() {
                            cb.normalize_xmlss_formula(&a1)
                        } else {
                            a1
                        };
                        src.formula = Some(nf.into());
                    }
                }
                let dst_sid = self.wb.sheet(si).style_of(r, c);
                let mut cell = self.wb.sheet(si).get(r, c).map(|c| c.into_owned()).unwrap_or_default();
                let mut write_cell = false;
                let mut new_style_id: Option<u16> = None;

                match mode {
                    PasteMode::Values => {
                        cell.value = src.value.without_character_formatting();
                        cell.formula = None;
                        write_cell = true;
                    }
                    PasteMode::ValuesNumFmt => {
                        cell.value = src.value.without_character_formatting();
                        cell.formula = None;
                        write_cell = true;
                        new_style_id = Some(crate::clipboard::paste_style(&mut self.wb.styles, style_mode, dst_sid, *sid));
                    }
                    PasteMode::ValuesSourceFmt => {
                        cell.value = src.value.clone();
                        cell.formula = None;
                        write_cell = true;
                        new_style_id = Some(*sid);
                    }
                    PasteMode::Formulas | PasteMode::FormulasNumFmt => {
                        cell = src.clone();
                        cell.value = src.value.without_character_formatting();
                        write_cell = true;
                        if matches!(mode, PasteMode::FormulasNumFmt) {
                            new_style_id = Some(crate::clipboard::paste_style(&mut self.wb.styles, style_mode, dst_sid, *sid));
                        }
                    }
                    PasteMode::Formats => {
                        new_style_id = Some(self.paste_only_format_id(dst_sid, *sid));
                    }
                    PasteMode::NoBorders => {
                        cell = src.clone();
                        write_cell = true;
                        new_style_id = Some(crate::clipboard::paste_style(&mut self.wb.styles, style_mode, dst_sid, *sid));
                    }
                    PasteMode::ColWidths => {
                        cell = src.clone();
                        write_cell = true;
                        new_style_id = Some(*sid);
                    }
                    _ => {}
                }

                if write_cell && (clip_text.plain || new_style_id.is_none()) {
                    new_style_id = clip_text.land((i, j), &mut cell, dst_sid, &mut self.wb.styles);
                }
                if write_cell {
                    clip_text.bind_landed_formula(&mut cell, cross_book.as_mut());
                }
                if write_cell && self.wb.sheet(si).is_redundant_spill_clear(r, c, &cell) {
                    write_cell = false;
                }
                if write_cell {
                    self.wb.sheet_mut(si).set_with_dynamic_declaration(r, c, cell, declarations.at(i, j));
                    touched_cells.push((si, r, c));
                }
                if let Some(nsid) = new_style_id {
                    let nsid = self.paste_only_format_id_on(si, dst_sid, nsid);
                    self.wb.sheet_mut(si).set_style(r, c, nsid);
                    if self.net.is_some() || self.doc.collab.room_lost {
                        wire_styles.push((r, c, self.wb.styles.get(nsid).clone()));
                        if !write_cell { touched_cells.push((si, r, c)); }
                    }
                }
            }
        }
        if change_widths {
            let sh = self.wb.sheet_mut(si);
            sh.cols.set_many(width_deltas.iter().filter_map(|&(c, _, new)| new.map(|w| (c, w))));
            sh.layout_dirty = true;
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let label = match mode {
            PasteMode::Values => tr("粘贴为数值", "Paste Values"),
            PasteMode::ValuesNumFmt => tr("粘贴值和数字格式", "Paste Values & Number Formatting"),
            PasteMode::ValuesSourceFmt => tr("粘贴值和源格式", "Paste Values & Source Formatting"),
            PasteMode::Formulas => tr("仅粘贴公式", "Paste Formulas"),
            PasteMode::FormulasNumFmt => tr("粘贴公式和数字格式", "Paste Formulas & Number Formatting"),
            PasteMode::Formats => tr("仅粘贴格式", "Paste Formatting"),
            PasteMode::NoBorders => tr("无边框粘贴", "Paste Without Borders"),
            PasteMode::ColWidths => tr("保留源列宽粘贴", "Paste Keeping Source Column Widths"),
            _ => tr("粘贴", "Paste"),
        };
        if carry_cf {
            self.clipboard.clip_cf.paste(self.wb.sheet_mut(si),c0,tile,size,|i|dst_rows.at(i),false,None);
        }
        if carry_dv {
            let sh = self.wb.sheet_mut(si);
            self.clipboard.clip_dv.paste(sh, c0, tile, size, |i| dst_rows.at(i), false, None);
            if let Some(dv) = &mut last_dv { dv.record_applied(sh); }
        }
        if carry_cf && let Some(rules) = &mut last_rules {
            rules.expected = std::sync::Arc::new(self.wb.sheet(si).cf.clone());
        }
        if carry_runs {
            declarations.apply_option_runs(&mut self.wb, si, &dst_rows, c0, cols, badge_mode);
        }
        before_runs.complete_deltas(&self.wb,txn.iter());
        let badge = (!(use_internal && (self.clipboard.clip_outline.values_only || self.clipboard.clip_outline.inputs_only))).then(|| LastPasteState {
            before_runs: before_runs.clone(), declarations,
            before_declarations,
            cf: last_rules,
            dv: last_dv,
            target: crate::sheet_edit_target::SheetEditTarget::current(self, (r0,c0)),
            generation: self.doc_gen,
            selection: self.paste_selection_stamp(),
            rect: (dst_rows.at(0), c0, last_row, c0 + cols - 1),
            original_rows: dst_rows,
            cells: matrix,
            text: clip_text,
            mode: badge_mode,
            before: paste_before,
            popup_open: false,
        });
        let img_stage = cross_book.as_ref().and_then(|cb| self.stage_cross_book_cell_images(cb));
        if let Some(original) = room_original {
            self.submit_room_paste_with_sources(original, false, badge, [], cross_book);
            return;
        }
        let undo_id_before = self.undo.top_undo_id();
        if let Some(before) = before_rules {
            let entry = self.commit_cow_batch_tx(
                label, si, &before, (si, r0, c0), sheetcore::tx::RecalcScope::None, true,
            );
            if change_widths {
                if let Some(id) = entry {
                    let attached = self.undo.attach_column_widths(id, si, width_deltas);
                    debug_assert!(attached, "new paste CoW history must own its column widths");
                } else {
                    self.commit_meta_tx(
                        label, (si, r0, c0),
                        sheetcore::undo::MetaEdit {
                            sheet: si, col_widths: width_deltas, ..Default::default()
                        },
                        sheetcore::tx::RecalcScope::None, true, Vec::new(),
                    );
                }
            }
        } else {
            let changes = sheetcore::undo::finish(txn,self.wb.sheet(si));
            before_runs.record(self,label,changes);
        }
        let committed = self.undo.top_undo_id();
        if let Some(stage) = img_stage {
            if committed != undo_id_before {
                self.finalize_staged_cell_images(committed.unwrap_or(0), stage);
            } else {
                self.rollback_staged_cell_images(stage);
            }
        }
        if committed != undo_id_before {
            if let Some(cb) = cross_book {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            if !wire_styles.is_empty() {
                self.queue_or_broadcast_style(si, wire_styles);
            }
            if !touched_cells.is_empty() {
                self.recalc_and_broadcast(&touched_cells);
            }
        }
        self.sel_end = (last_row, c0 + cols - 1);
        self.install_last_paste(badge);
        self.status = if en {
            format!("{label}: {rows} rows × {cols} cols")
        } else {
            format!("已{label} {rows} 行 × {cols} 列")
        };
    }

    pub(crate) fn paste_link(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        if self.clipboard.clip.is_some()
            && self.paste_waits_for_clipboard(|| crate::clipboard::foreign::PasteCommand::Link)
        {
            return;
        }
        let Some(clip) = self.internal_clip_for(self.system_paste_text().as_deref(), true).cloned() else {
            self.status = tr(
                "请先在工作簿内复制单元格区域，再使用「粘贴链接」",
                "Copy a cell range in this workbook before using Paste Link",
            )
            .into();
            return;
        };
        let Some(source_sheet) = clip.live_sheet_index(&self.wb) else {
            self.status = tr("源工作表已不存在", "Source worksheet no longer exists").into();
            return;
        };
        let (rows, cols) = clip.matrix_dimensions();
        if rows == 0 || cols == 0 {
            return;
        }
        if (rows as u64) * (cols as u64) > 200_000 {
            self.status = "粘贴链接范围过大（最多 20 万格）".into();
            return;
        }
        let si = self.sheet_idx;
        let src_sheet_name = self.wb.sheet(source_sheet).name.clone();
        if !self.doc.view.extra_sel.is_empty() {
            if clip.cut {
                self.status = tr(
                    "剪切内容不支持粘贴到多个不连续区域",
                    "Cut cells cannot be pasted into multiple non-contiguous selections",
                )
                .into();
                return;
            }
            let sel_rects = self.sel_rects();
            let target = match sheetcore::transfer::resolve_multi_selection_paste(
                self.wb.sheet(si),
                rows,
                cols,
                &sel_rects,
                sheetcore::transfer::RowFilterMode::FilterHiddenOnly,
                200_000,
            ) {
                sheetcore::transfer::MultiPasteOutcome::Target(t) => t,
                sheetcore::transfer::MultiPasteOutcome::NoVisibleCells => {
                    self.status = "所选区域内没有可粘贴的可见单元格".into();
                    return;
                }
                sheetcore::transfer::MultiPasteOutcome::OutOfBounds => {
                    self.status = "粘贴链接超出工作表边界".into();
                    return;
                }
                sheetcore::transfer::MultiPasteOutcome::Oversized { .. } => {
                    self.status = "粘贴链接范围过大（最多 20 万格）".into();
                    return;
                }
                sheetcore::transfer::MultiPasteOutcome::IncompatibleMultiSelection => {
                    self.status = tr(
                        "多重选区与剪贴板尺寸不匹配，无法粘贴链接",
                        "Multi-selection dimensions do not match clipboard size for Paste Link",
                    )
                    .into();
                    return;
                }
            };
            let cuts = target.physical_rects();
            if cuts
                .iter()
                .any(|&rect| self.rect_overlaps_any_pivot(si, rect))
            {
                self.status = "不能粘贴覆盖数据透视表区域".into();
                return;
            }
            let mut intent = sheetcore::tx::SheetPasteIntent::new(si);
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            let mut rich_change = false;
            {
                let dst_sh = self.wb.sheet(si);
                let src_sh = self.wb.sheet(source_sheet);
                target.for_each_cell(rows, cols, |dr, dc, i, j| {
                    let (sr, sc) = (clip.source_row(i as usize), clip.source_col(j as usize));
                    let target_ref = if source_sheet == si {
                        format!("={}", cell_name(sr, sc))
                    } else {
                        format!(
                            "={}!{}",
                            crate::sheet_ref_name(&src_sheet_name),
                            cell_name(sr, sc)
                        )
                    };
                    let src_val = src_sh
                        .get(sr, sc)
                        .map(|c| c.value.clone())
                        .unwrap_or(Value::Number(0.0));
                    if !dst_sh.rich.is_empty() && dst_sh.rich.contains_key(&(dr, dc)) {
                        rich_change = true;
                    }
                    req.content_cells.push((dr, dc));
                    intent.writes.push(sheetcore::tx::PasteCellWrite {
                        row: dr,
                        col: dc,
                        cell: Some(Cell {
                            value: src_val,
                            formula: Some(target_ref.into()),
                        }),
                        dynamic: Some(false),
                        style: None,
                        rich: sheetcore::tx::PasteRichWrite::Clear,
                    });
                });
            }
            req.content_cells.sort_unstable();
            req.content_cells.dedup();
            let dst = self.wb.sheet(si);
            if let Err(reason) =
                crate::clipboard::validate_intact_destination_merges(dst, &cuts, true, || {
                    req.content_cells
                        .iter()
                        .any(|&(r, c)| crate::clipboard::is_merge_slave(dst, r, c))
                })
            {
                self.status = reason.into();
                return;
            }
            if rich_change {
                req = req.with_format_cells();
            }
            let first_pos = target.bounds().map_or(self.sel, |(first, _)| first);
            match self.execute_sheet_paste_edit(intent, &req, "粘贴链接", (si, first_pos.0, first_pos.1)) {
                Ok(
                    crate::tx_exec::ValuesBatchOutcome::Committed(_)
                    | crate::tx_exec::ValuesBatchOutcome::QueuedInRoom,
                ) => {
                    self.editor.last_paste = None;
                    let n = target.cell_count();
                    self.status = if en {
                        format!("Pasted link to {n} cells")
                    } else {
                        format!("已粘贴链接到 {n} 个单元格")
                    };
                }
                Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                    self.editor.last_paste = None;
                    self.status = tr("所选单元格内容无变化", "Selected cells unchanged").into();
                }
                Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => {}
                Err(err) => {
                    self.status = err.message().into();
                }
            }
            return;
        }
        let (top, left, bottom, right) = self.sel_rect();
        // Tile within the visible selection. A filter gap never contributes a repetition.
        let sh = self.wb.sheet(si);
        let visible_runs = if sh.hidden_rows.intersects_range(top, bottom) {
            sheetcore::layout::HiddenIndices::from_intervals(
                sh.hidden_rows.intervals().iter().chain(sh.hidden_rows_user.intervals()).copied()
            ).complement_in(top, bottom)
        } else {
            vec![(top, bottom)]
        };
        let visible_height: u32 = visible_runs.iter().map(|(a, b)| b - a + 1).sum();
        if visible_height == 0 {
            self.status = "所选区域内没有可粘贴的可见单元格".into();
            return;
        }
        let width = right - left + 1;
        let tile = visible_height % rows == 0 && width % cols == 0
            && u64::from(visible_height) * u64::from(width) <= 200_000;
        let (r0, c0, total_rows, total_cols) = if tile {
            (visible_runs[0].0, left, visible_height, width)
        } else {
            (self.sel.0, self.sel.1, rows, cols)
        };
        let dst_rows = if tile {
            Some(crate::clipboard::PasteRows::from_runs(&visible_runs))
        } else {
            crate::clipboard::PasteRows::new(sh, r0, total_rows)
        };
        let Some(dst_rows) = dst_rows.filter(|_| c0.saturating_add(total_cols) <= sheetcore::sync::MAX_COLS) else {
            self.status = "粘贴链接超出工作表边界".into();
            return;
        };
        let keys = dst_rows.keys(c0, c0 + total_cols - 1);
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_rects.extend(dst_rows.as_mapped().rects(c0, c0 + total_cols - 1));
        if let Err(reason) = crate::clipboard::validate_intact_destination_merges(
            sh,
            &req.content_rects,
            true,
            || {
                keys.iter()
                    .any(|&(r, c)| crate::clipboard::is_merge_slave(sh, r, c))
            },
        ) {
            self.status = reason.into();
            return;
        }
        let rich_change = !self.wb.sheet(si).rich.is_empty()
            && keys.iter().any(|key| self.wb.sheet(si).rich.contains_key(key));
        req.format_cells = rich_change;
        if !self.preflight_paste_access(&req, "粘贴链接") {
            return;
        }
        let room_original = self.room_paste_original(rich_change);
        let txn = self.txn_begin(&keys);
        let runs = crate::clipboard::PasteRunHistory::capture(&self.wb, txn.iter());
        let mut touched = Vec::with_capacity(keys.len());
        for ti in 0..total_rows {
            let dr = dst_rows.at(ti);
            let i = ti % rows;
            for tj in 0..total_cols {
                let j = tj % cols;
                let (sr, sc) = (clip.source_row(i as usize), clip.source_col(j as usize));
                let dc = c0 + tj;
                let target_ref = if source_sheet == si {
                    format!("={}", cell_name(sr, sc))
                } else {
                    format!(
                        "={}!{}",
                        crate::sheet_ref_name(&src_sheet_name),
                        cell_name(sr, sc)
                    )
                };
                let src_val = self
                    .wb
                    .sheet(source_sheet)
                    .get(sr, sc)
                    .map(|c| c.value.clone())
                    .unwrap_or(Value::Number(0.0));
                self.wb.sheet_mut(si).set(
                    dr,
                    dc,
                    Cell {
                        value: src_val,
                        formula: Some(target_ref.into()),
                    },
                );
                touched.push((si, dr, dc));
            }
        }
        if let Some(original) = room_original {
            self.submit_room_paste(original, false, false);
            return;
        }
        let undo_id_before = self.undo.top_undo_id();
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        runs.record(self, "粘贴链接", deltas);
        self.editor.last_paste = None;
        if self.undo.top_undo_id() != undo_id_before {
            self.recalc_and_broadcast(&touched);
        }
        self.sel_end = (dst_rows.at(total_rows - 1), c0 + total_cols - 1);
        self.status = if en {
            format!("Pasted link: {total_rows} rows × {total_cols} cols")
        } else {
            format!("已粘贴链接 {total_rows} 行 × {total_cols} 列")
        };
    }

    pub(crate) fn draw_paste_special_wps(&mut self, ctx: &egui::Context) {
        if !self.dialogs.cell_sheet.paste_special {
            return;
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = crate::theme::palette();
        let mut open = true;
        let mut apply = false;
        let mut link = false;
        let mut close = false;
        ui_kit::window(
            ctx,
            tr("选择性粘贴", "Paste Special"),
            if en { 496.0_f32 } else { 448.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;

            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("粘贴内容", "Paste"));
                ui.add_space(4.0);
                ui.columns(2, |cols| {
                    let left_w = cols[0].available_width();
                    cols[0].spacing_mut().item_spacing.y = 2.0;
                    for &(v, lbl) in &[
                        (0u8, tr("全部", "All")),
                        (1, tr("数值", "Values")),
                        (2, tr("公式", "Formulas")),
                        (3, tr("格式", "Formats")),
                        (8, tr("批注", "Comments")),
                    ] {
                        let sel = self.dialogs.cell_sheet.ps_kind == v;
                        if ui_kit::dialog_nav_row(&mut cols[0], left_w, 24.0, sel, lbl).clicked() {
                            self.dialogs.cell_sheet.ps_kind = v;
                        }
                    }
                    let right_w = cols[1].available_width();
                    cols[1].spacing_mut().item_spacing.y = 2.0;
                    for &(v, lbl) in &[
                        (9u8, tr("数据验证", "Validation")),
                        (4, tr("除边框外全部", "All except borders")),
                        (5, tr("列宽", "Column widths")),
                        (6, tr("值和数字格式", "Values and number formats")),
                        (7, tr("公式和数字格式", "Formulas and number formats")),
                    ] {
                        let sel = self.dialogs.cell_sheet.ps_kind == v;
                        if ui_kit::dialog_nav_row(&mut cols[1], right_w, 24.0, sel, lbl).clicked() {
                            self.dialogs.cell_sheet.ps_kind = v;
                        }
                    }
                });
            });

            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("数值运算", "Operation"));
                ui.add_space(4.0);
                if let Some(op) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(self.dialogs.cell_sheet.ps_op),
                    &[
                        (0u8, tr("无", "None")),
                        (1, tr("加", "Add")),
                        (2, tr("减", "Subtract")),
                        (3, tr("乘", "Multiply")),
                        (4, tr("除", "Divide")),
                    ],
                ) {
                    self.dialogs.cell_sheet.ps_op = op;
                }
            });

            ui_kit::dialog_card_frame(pal)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(ui, tr("选项", "Options"));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.dialogs.cell_sheet.ps_skip_blanks,
                            tr("跳过空单元格", "Skip blanks"),
                        );
                        ui.add_space(16.0);
                        ui.checkbox(
                            &mut self.dialogs.cell_sheet.ps_transpose,
                            tr("转置（行列互换）", "Transpose"),
                        );
                    });
                });

            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_kit::secondary_button(ui, tr("粘贴链接", "Paste Link")).clicked() {
                        link = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                        close = true;
                    }
                    if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                        apply = true;
                    }
                },
            );
        });

        if link {
            self.paste_link();
            close = true;
        } else if apply {
            self.paste_special_apply(ctx);
            close = true;
        }
        if close {
            open = false;
        }
        self.dialogs.cell_sheet.paste_special = open;
    }

    // ========================================================================
    //  向上 / 向左填充 & 序列对话框
    // ========================================================================

    pub(crate) fn fill_up(&mut self) {
        if self.edit_blocked() || !self.finish_edit_for_selection_command() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        if r2 == r1 {
            self.status = "请选中两行以上再向上填充".into();
            return;
        }
        let manual = self.doc.calc.manual_calc || self.wb.calc_manual;
        let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
        let max_area = if self.net.is_none() {
            sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        } else {
            200_000
        };
        if area > max_area {
            self.status = format!(
                "填充范围过大（单次最多支持 {} 万个单元格）",
                max_area / 10_000
            );
            return;
        }
        let si = self.sheet_idx;
        let has_hidden = !self.wb.sheet(si).hidden_rows.is_empty()
            && self.wb.sheet(si).hidden_rows.intersects_range(r1, r2);
        let src_row = if has_hidden {
            let sh = self.wb.sheet(si);
            match (r1..=r2).rev().find(|r| !sh.hidden_rows.contains(r)) {
                Some(r) if r > r1 => r,
                _ => {
                    self.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
                    return;
                }
            }
        } else {
            r2
        };
        let vis_rows = if has_hidden {
            crate::visible_row_intervals_in_range(&self.wb.sheet(si).hidden_rows, r1, src_row - 1)
        } else {
            vec![(r1, src_row - 1)]
        };
        if vis_rows.is_empty() {
            self.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
            return;
        }
        let sh = self.wb.sheet(si);
        let rich_change = crate::fill_ops::fill_runs_change(sh, &vis_rows, c1, c2, src_row, true);
        let formats = rich_change || crate::fill_ops::fill_down_rect_styles_change(&self.wb.styles, sh, src_row, c1, c2, &vis_rows);
        let req = crate::fill_ops::fill_access_requirements(si, &vis_rows, c1, c2, true, formats);
        if self.preflight_access(&req, "向上填充").is_err() {
            return;
        }
        let sh = self.wb.sheet(si);
        if sh.copy_reveals_hidden_formula(&self.wb.styles, (src_row, c1, src_row, c2), (r1, c1, src_row - 1, c2)) {
            self.status = crate::fill_ops::HIDDEN_FORMULA_COPY_MSG.into();
            return;
        }
        // 受保护的表要逐格保留目标原有的锁定和隐藏属性，走逐格写入。
        let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
        if self.net.is_none() && !protected && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
            let w = c2 - c1 + 1;
            let dv_clip = crate::clipboard::CopiedValidations::capture(
                self.wb.sheet(si),
                (src_row, c1, src_row, c2),
                None,
                None,
            );
            let carry_dv = dv_clip.touches_row_intervals(self.wb.sheet(si), c1, w, &vis_rows);
            if !self.can_paste_validations(carry_dv) {
                return;
            }
            let before_sheet = self.wb.sheet(si).clone();
            let mut formulas = sheetcore::refs::FillFormulas::default();
            let mut changed = 0usize;
            let mut style_changed = false;
            let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
            let mut has_formula = false;
            {
                let sh = self.wb.sheet_mut(si);
                for c in c1..=c2 {
                    let src = sh.authored_input(src_row, c).map(|cell| cell.into_owned());
                    let sid = sh.style_of(src_row, c);
                    if let Some(source) = src {
                        has_formula |= source.formula.is_some();
                        for &(vr1, vr2) in &vis_rows {
                            for r in vr1..=vr2 {
                                let mut after = Cell {
                                    value: source.value.clone(),
                                    formula: source.formula.as_deref().map(|f| {
                                        formulas.translate(f, r as i64 - src_row as i64, 0).into()
                                    }),
                                };
                                crate::fill_ops::settle_fill(sh.authored_input(r, c).as_deref(), &mut after, manual);
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    let before = sh.authored_input(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                    let before_style = sh.style_of(r, c);
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row: r,
                                        col: c,
                                        before,
                                        after: after.clone(),
                                        before_style,
                                        after_style: sid,
                                    });
                                }
                                sh.set(r, c, after);
                                crate::fill_ops::copy_fill_metadata(sh, (src_row, c), (r, c), true);
                                changed += 1;
                            }
                            sh.set_style_rect(vr1, c, vr2, c, sid);
                        }
                    } else {
                        for &(vr1, vr2) in &vis_rows {
                            for r in vr1..=vr2 {
                                if sh.authored_input(r, c).is_some() {
                                    if sample.len() < sheetcore::revision::MAX_CELLS {
                                        let before = sh.authored_input(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                        let before_style = sh.style_of(r, c);
                                        sample.push(sheetcore::undo::CellDelta {
                                            dynamic: None,
                                            sheet: si,
                                            row: r,
                                            col: c,
                                            before,
                                            after: Cell::default(),
                                            before_style,
                                            after_style: sid,
                                        });
                                    }
                                    sh.remove(r, c);
                                    changed += 1;
                                }
                                if !style_changed && sh.style_of(r, c) != sid {
                                    style_changed = true;
                                }
                            }
                            sh.set_style_rect(vr1, c, vr2, c, sid);
                        }
                    }
                }
                if carry_dv {
                    dv_clip.paste_row_intervals(sh, c1, w, w, &vis_rows);
                }
            }
            let dv_changed = before_sheet.dv != self.wb.sheet(si).dv;
            if changed > 0 || style_changed || dv_changed {
                self.wb.calc_manual |= self.doc.calc.manual_calc;
                let recalc = if has_formula || !self.doc.calc.deps.is_empty() {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                if self
                    .commit_cow_batch_tx(
                        "向上填充",
                        si,
                        &before_sheet,
                        (si, self.sel.0, self.sel.1),
                        recalc,
                        dv_changed || style_changed,
                    )
                    .is_some()
                {
                    self.record_cow_batch_revision_and_audit(
                        "向上填充",
                        si,
                        &before_sheet,
                        &sample,
                        changed.max(1),
                    );
                }
            }
            self.set_repeat_action(crate::RepeatAction::FillUp);
            crate::recalc_sched::dispose_large_value(before_sheet);
            self.status = format!("已用底行向上填充 {}-{} 行", r1 + 1, r2 + 1);
            return;
        }
        let mut gate = sheetcore::undo::rect_keys(r1, c1, src_row - 1, c2);
        if has_hidden {
            let sh = self.wb.sheet(si);
            gate.retain(|&(r, _)| !sh.hidden_rows.contains(&r));
        }
        let dst_vis_rows: Option<Vec<u32>> = has_hidden.then(|| {
            let mut vr: Vec<u32> = gate.iter().map(|&(r, _)| r).collect();
            vr.sort_unstable();
            vr.dedup();
            vr
        });
        let w = c2 - c1 + 1;
        let dst_h = dst_vis_rows.as_ref().map_or(src_row - r1, |v| v.len() as u32);
        let dv_clip = crate::clipboard::CopiedValidations::capture(
            self.wb.sheet(si),
            (src_row, c1, src_row, c2),
            None,
            None,
        );
        let dv_at = |i: u32| dst_vis_rows.as_ref().map_or(r1 + i, |v| v[i as usize]);
        let carry_dv = dv_clip.touches(self.wb.sheet(si), c1, (1, w), (dst_h, w), dv_at, false, None);
        if !self.can_paste_validations(carry_dv) {
            return;
        }
        let room_original = self.room_paste_original(carry_dv || rich_change);
        let before_dv = carry_dv.then(|| self.wb.sheet(si).dv.clone());
        let mut formulas = sheetcore::refs::FillFormulas::default();
        let txn = self.txn_begin(&gate);
        let mut before_runs = crate::clipboard::PasteRunHistory::capture(&self.wb, txn.iter());
        let mut touched = Vec::new();
        for c in c1..=c2 {
            let src = self.wb.sheet(self.sheet_idx).authored_input(src_row, c).map(|c| c.into_owned());
            let sid = self.wb.sheet(self.sheet_idx).style_of(src_row, c);
            for r in r1..src_row {
                if has_hidden && self.wb.sheet(self.sheet_idx).hidden_rows.contains(&r) {
                    continue;
                }
                let sid = self.paste_only_format_id_on(si, self.wb.sheet(si).style_of(r, c), sid);
                let sh = self.wb.sheet_mut(si);
                if let Some(ref s) = src {
                    let mut cell = s.clone();
                    if let Some(ref f) = s.formula {
                        cell.formula = Some(formulas.translate(f, r as i64 - src_row as i64, 0).into());
                        crate::fill_ops::settle_fill(sh.authored_input(r, c).as_deref(), &mut cell, manual);
                    }
                    sh.set(r, c, cell);
                } else if sh.authored_input(r, c).is_some() {
                    sh.remove(r, c);
                }
                crate::fill_ops::copy_fill_metadata(sh, (src_row, c), (r, c), true);
                sh.set_style(r, c, sid);
                touched.push((self.sheet_idx, r, c));
            }
        }
        if carry_dv {
            dv_clip.paste(self.wb.sheet_mut(si), c1, (1, w), (dst_h, w), dv_at, false, None);
        }
        if let Some(original) = room_original {
            if self.submit_room_paste(original, false, false) {
                self.set_repeat_action(crate::RepeatAction::FillUp);
            }
            return;
        }
        before_runs.complete_deltas(&self.wb, txn.iter());
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        let mut refs = sheetcore::undo::MoveReferences::default();
        before_runs.attach(&mut self.wb, &mut refs, Vec::new());
        let dv_changed = if let Some(old_dv) = before_dv.filter(|old| *old != self.wb.sheet(si).dv) {
            refs.record_pasted_dv(self.wb.sheet(si), old_dv);
            true
        } else {
            false
        };
        let action = sheetcore::undo::Action {
            label: "向上填充".into(),
            deltas,
            focus: (si, self.sel.0, self.sel.1),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        };
        self.commit_fill_move_references_tx(
            action,
            None,
            refs,
            true,
            sheetcore::tx::RecalcScope::Cells(touched.clone()),
            dv_changed,
            &touched,
            false,
        );
        self.set_repeat_action(crate::RepeatAction::FillUp);
        self.status = format!("已用底行向上填充 {}-{} 行", r1 + 1, r2 + 1);
    }

    pub(crate) fn fill_left(&mut self) {
        if self.edit_blocked() || !self.finish_edit_for_selection_command() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        if c2 == c1 {
            self.status = "请选中两列以上再向左填充".into();
            return;
        }
        let manual = self.doc.calc.manual_calc || self.wb.calc_manual;
        let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
        let max_area = if self.net.is_none() {
            sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        } else {
            200_000
        };
        if area > max_area {
            self.status = format!(
                "填充范围过大（单次最多支持 {} 万个单元格）",
                max_area / 10_000
            );
            return;
        }
        let si = self.sheet_idx;
        let has_hidden = !self.wb.sheet(si).hidden_rows.is_empty()
            && self.wb.sheet(si).hidden_rows.intersects_range(r1, r2);
        let vis_rows = if has_hidden {
            crate::visible_row_intervals_in_range(&self.wb.sheet(si).hidden_rows, r1, r2)
        } else {
            vec![(r1, r2)]
        };
        if vis_rows.is_empty() {
            self.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
            return;
        }
        let sh = self.wb.sheet(si);
        let rich_change = crate::fill_ops::fill_runs_change(sh, &vis_rows, c1, c2 - 1, c2, false);
        let formats = rich_change || crate::fill_ops::multi_col_fill_right_styles_change(&self.wb.styles, sh, c2, c1, c2 - 1, &vis_rows);
        let req = crate::fill_ops::fill_access_requirements(si, &vis_rows, c1, c2 - 1, true, formats);
        if self.preflight_access(&req, "向左填充").is_err() {
            return;
        }
        let sh = self.wb.sheet(si);
        if sh.copy_reveals_hidden_formula(&self.wb.styles, (r1, c2, r2, c2), (r1, c1, r2, c2 - 1)) {
            self.status = crate::fill_ops::HIDDEN_FORMULA_COPY_MSG.into();
            return;
        }
        // 受保护的表要逐格保留目标原有的锁定和隐藏属性，走逐格写入。
        let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
        if self.net.is_none() && !protected && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
            let carry_dv = crate::clipboard::CopiedValidations::touches_horizontal_intervals(
                self.wb.sheet(si),
                c2,
                c1,
                c2 - 1,
                &vis_rows,
            );
            if !self.can_paste_validations(carry_dv) {
                return;
            }
            let before_sheet = self.wb.sheet(si).clone();
            let mut formulas = sheetcore::refs::FillFormulas::default();
            let mut changed = 0usize;
            let mut style_changed = false;
            let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
            let mut has_formula = false;
            {
                let sh = self.wb.sheet_mut(si);
                for &(vr1, vr2) in &vis_rows {
                    for r in vr1..=vr2 {
                        let src = sh.authored_input(r, c2).map(|cell| cell.into_owned());
                        let sid = sh.style_of(r, c2);
                        if let Some(source) = src {
                            has_formula |= source.formula.is_some();
                            for c in c1..c2 {
                                let mut after = Cell {
                                    value: source.value.clone(),
                                    formula: source.formula.as_deref().map(|f| {
                                        formulas.translate(f, 0, c as i64 - c2 as i64).into()
                                    }),
                                };
                                crate::fill_ops::settle_fill(sh.authored_input(r, c).as_deref(), &mut after, manual);
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    let before = sh.authored_input(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                    let before_style = sh.style_of(r, c);
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row: r,
                                        col: c,
                                        before,
                                        after: after.clone(),
                                        before_style,
                                        after_style: sid,
                                    });
                                }
                                sh.set(r, c, after);
                                crate::fill_ops::copy_fill_metadata(sh, (r, c2), (r, c), true);
                                changed += 1;
                            }
                        } else {
                            for c in c1..c2 {
                                if sh.authored_input(r, c).is_some() {
                                    if sample.len() < sheetcore::revision::MAX_CELLS {
                                        let before = sh.authored_input(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                        let before_style = sh.style_of(r, c);
                                        sample.push(sheetcore::undo::CellDelta {
                                            dynamic: None,
                                            sheet: si,
                                            row: r,
                                            col: c,
                                            before,
                                            after: Cell::default(),
                                            before_style,
                                            after_style: sid,
                                        });
                                    }
                                    sh.remove(r, c);
                                    changed += 1;
                                }
                                if !style_changed && sh.style_of(r, c) != sid {
                                    style_changed = true;
                                }
                            }
                        }
                        sh.set_style_rect(r, c1, r, c2 - 1, sid);
                    }
                }
                if carry_dv {
                    crate::clipboard::CopiedValidations::fill_horizontal_intervals(sh, c2, c1, c2 - 1, &vis_rows);
                }
            }
            let dv_changed = before_sheet.dv != self.wb.sheet(si).dv;
            if changed > 0 || style_changed || dv_changed {
                self.wb.calc_manual |= self.doc.calc.manual_calc;
                let recalc = if has_formula || !self.doc.calc.deps.is_empty() {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                if self
                    .commit_cow_batch_tx(
                        "向左填充",
                        si,
                        &before_sheet,
                        (si, self.sel.0, self.sel.1),
                        recalc,
                        dv_changed || style_changed,
                    )
                    .is_some()
                {
                    self.record_cow_batch_revision_and_audit(
                        "向左填充",
                        si,
                        &before_sheet,
                        &sample,
                        changed.max(1),
                    );
                }
            }
            self.set_repeat_action(crate::RepeatAction::FillLeft);
            crate::recalc_sched::dispose_large_value(before_sheet);
            self.status = format!("已用最右列向左填充至 {} 列", col_label(c1));
            return;
        }
        let mut gate = sheetcore::undo::rect_keys(r1, c1, r2, c2 - 1);
        if has_hidden {
            let sh = self.wb.sheet(si);
            gate.retain(|&(r, _)| !sh.hidden_rows.contains(&r));
        }
        let dst_vis_rows: Option<Vec<u32>> = has_hidden.then(|| {
            let mut vr: Vec<u32> = gate.iter().map(|&(r, _)| r).collect();
            vr.sort_unstable();
            vr.dedup();
            vr
        });
        let dst_h = dst_vis_rows.as_ref().map_or(r2 - r1 + 1, |v| v.len() as u32);
        let dv_clip = crate::clipboard::CopiedValidations::capture(
            self.wb.sheet(si),
            (r1, c2, r2, c2),
            dst_vis_rows.as_deref(),
            None,
        );
        let dv_at = |i: u32| dst_vis_rows.as_ref().map_or(r1 + i, |v| v[i as usize]);
        let carry_dv = dv_clip.touches(self.wb.sheet(si), c1, (dst_h, 1), (dst_h, c2 - c1), dv_at, false, None);
        if !self.can_paste_validations(carry_dv) {
            return;
        }
        let room_original = self.room_paste_original(carry_dv || rich_change);
        let before_dv = carry_dv.then(|| self.wb.sheet(si).dv.clone());
        let mut formulas = sheetcore::refs::FillFormulas::default();
        let txn = self.txn_begin(&gate);
        let mut before_runs = crate::clipboard::PasteRunHistory::capture(&self.wb, txn.iter());
        let mut touched = Vec::new();
        for r in r1..=r2 {
            if has_hidden && self.wb.sheet(self.sheet_idx).hidden_rows.contains(&r) {
                continue;
            }
            let src = self.wb.sheet(self.sheet_idx).authored_input(r, c2).map(|c| c.into_owned());
            let sid = self.wb.sheet(self.sheet_idx).style_of(r, c2);
            for c in c1..c2 {
                let sid = self.paste_only_format_id_on(si, self.wb.sheet(si).style_of(r, c), sid);
                let sh = self.wb.sheet_mut(si);
                if let Some(ref s) = src {
                    let mut cell = s.clone();
                    if let Some(ref f) = s.formula {
                        cell.formula = Some(formulas.translate(f, 0, c as i64 - c2 as i64).into());
                        crate::fill_ops::settle_fill(sh.authored_input(r, c).as_deref(), &mut cell, manual);
                    }
                    sh.set(r, c, cell);
                } else if sh.authored_input(r, c).is_some() {
                    sh.remove(r, c);
                }
                crate::fill_ops::copy_fill_metadata(sh, (r, c2), (r, c), true);
                sh.set_style(r, c, sid);
                touched.push((self.sheet_idx, r, c));
            }
        }
        if carry_dv {
            dv_clip.paste(self.wb.sheet_mut(si), c1, (dst_h, 1), (dst_h, c2 - c1), dv_at, false, None);
        }
        if let Some(original) = room_original {
            if self.submit_room_paste(original, false, false) {
                self.set_repeat_action(crate::RepeatAction::FillLeft);
            }
            return;
        }
        before_runs.complete_deltas(&self.wb, txn.iter());
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        let mut refs = sheetcore::undo::MoveReferences::default();
        before_runs.attach(&mut self.wb, &mut refs, Vec::new());
        let dv_changed = if let Some(old_dv) = before_dv.filter(|old| *old != self.wb.sheet(si).dv) {
            refs.record_pasted_dv(self.wb.sheet(si), old_dv);
            true
        } else {
            false
        };
        let action = sheetcore::undo::Action {
            label: "向左填充".into(),
            deltas,
            focus: (si, self.sel.0, self.sel.1),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        };
        self.commit_fill_move_references_tx(
            action,
            None,
            refs,
            true,
            sheetcore::tx::RecalcScope::Cells(touched.clone()),
            dv_changed,
            &touched,
            false,
        );
        self.set_repeat_action(crate::RepeatAction::FillLeft);
        self.status = format!("已用最右列向左填充至 {} 列", col_label(c1));
    }

    pub(crate) fn open_fill_series_dlg(&mut self) {
        let (r1, c1, r2, c2) = self.sel_rect();
        let by_row = c2 - c1 > r2 - r1;
        self.dialogs.cell_sheet.fill_series_dlg = Some(FillSeriesDlgState {
            by_row,
            kind: 0,
            date_unit: 0,
            step: "1".into(),
            stop: String::new(),
        });
    }

    pub(crate) fn fill_quick_series(&mut self, preset: SeriesPreset) {
        let (r1, c1, r2, c2) = self.sel_rect();
        if r1 == r2 && c1 == c2 {
            self.dialogs.cell_sheet.fill_series_dlg = Some(FillSeriesDlgState {
                by_row: false,
                kind: match preset {
                    SeriesPreset::Linear => 0,
                    _ => 2,
                },
                date_unit: match preset {
                    SeriesPreset::Weekday => 1,
                    SeriesPreset::Month => 2,
                    SeriesPreset::Year => 3,
                    _ => 0,
                },
                step: "1".into(),
                stop: String::new(),
            });
            self.status = crate::i18n::pick(
                "当前仅选中一格：请输入终止值或先框选要填充的区域",
                "Only one cell is selected: enter a Stop value or select the target range first",
            )
            .into();
            return;
        }
        let by_row = c2 - c1 > r2 - r1;
        let cfg = FillSeriesDlgState {
            by_row,
            kind: match preset {
                SeriesPreset::Linear => 0,
                _ => 2,
            },
            date_unit: match preset {
                SeriesPreset::Weekday => 1,
                SeriesPreset::Month => 2,
                SeriesPreset::Year => 3,
                _ => 0,
            },
            step: "1".into(),
            stop: String::new(),
        };
        self.apply_fill_series(&cfg);
    }

    pub(crate) fn apply_fill_series(&mut self, cfg: &FillSeriesDlgState) {
        let (step, stop) = match cfg.parameters(self.wb.date_system) {
            Ok(values) => values,
            Err(err) => {
                self.set_status_warn(err);
                return;
            }
        };
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let is_date = cfg.kind == 2;
        let date_sys = self.wb.date_system;
        let parse_val = |raw: &str| -> Option<f64> {
            let t = raw.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(n) = t.parse::<f64>() {
                return Some(n);
            }
            if is_date {
                let p = sheetcore::input_parse::parse_cell_input(t, "", date_sys);
                if let Value::Number(serial) = p.value {
                    if p.auto_format.is_some() {
                        return Some(serial);
                    }
                }
            }
            None
        };
        let (r1, c1, mut r2, mut c2) = self.sel_rect();
        let start_val = self
            .wb
            .sheet(self.sheet_idx)
            .get(r1, c1)
            .and_then(|c| match c.value {
                Value::Number(n) => Some(n),
                Value::Text(ref t) => parse_val(t),
                _ => None,
            })
            .unwrap_or_else(|| if is_date { 45658.0 } else { 1.0 });

        let step_i = step.round() as i64;
        let advance_serial = |idx: u32, base: f64| -> f64 {
            if !is_date {
                match cfg.kind {
                    1 if base == 0.0 => 0.0,
                    1 => base * step.powi(idx as i32),
                    _ => base + step * idx as f64,
                }
            } else {
                match cfg.date_unit {
                    1 => {
                        let dir = if step_i >= 0 { 1 } else { -1 };
                        let total = (idx as i64) * step_i.abs();
                        if total == 0 {
                            base
                        } else {
                            crate::fill_seq::next_date_serial(
                                base,
                                crate::fill_seq::FillMode::Weekdays,
                                dir,
                                total,
                                date_sys,
                            )
                        }
                    }
                    2 => {
                        if idx == 0 || step_i == 0 {
                            base
                        } else {
                            let dir = if step_i >= 0 { 1 } else { -1 };
                            crate::fill_seq::next_date_serial(
                                base,
                                crate::fill_seq::FillMode::Months,
                                dir,
                                (idx as i64) * step_i.abs(),
                                date_sys,
                            )
                        }
                    }
                    3 => {
                        if idx == 0 || step_i == 0 {
                            base
                        } else {
                            let dir = if step_i >= 0 { 1 } else { -1 };
                            crate::fill_seq::next_date_serial(
                                base,
                                crate::fill_seq::FillMode::Years,
                                dir,
                                (idx as i64) * step_i.abs(),
                                date_sys,
                            )
                        }
                    }
                    _ => base + step * idx as f64,
                }
            }
        };

        let overflow = crate::i18n::pick(
            "序列结果超出有效范围，请缩小选区或调整步长",
            "Series exceeds the valid range. Reduce the selection or change the step.",
        );
        let valid = |v: f64| v.is_finite()
            && (!is_date || sheetcore::formula::serial_to_date_in(date_sys, v).is_some());
        let plan_line = |base: f64, cap: u32| {
            if !valid(base) {
                return None;
            }
            let descending = if cfg.kind == 1 {
                (step < 1.0) != (base < 0.0)
            } else {
                step < 0.0
            };
            // Guard date arithmetic before converting a distant year back to i32.
            let value_at = |i: u32| {
                if is_date && i64::from(i) * step_i.abs() > 2_958_465 {
                    return if descending { f64::NEG_INFINITY } else { f64::INFINITY };
                }
                advance_serial(i, base)
            };
            let count = stop.map_or(cap, |limit| {
                // Allow cancellation near zero (0.3 - 3 * 0.1), but never
                // merge adjacent terms when a large seed has a small step.
                let (scale, gap) = if cfg.kind == 1 {
                    (limit.abs(), (limit * (step - 1.0)).abs())
                } else {
                    (base.abs().max(limit.abs()), step.abs())
                };
                let tolerance = (8.0 * f64::EPSILON * scale).min(gap * 0.25);
                series_prefix_len(cap, limit, descending, tolerance, value_at)
            });
            // Linear and date sequences are monotone. The absolute values in a
            // geometric sequence are monotone even when the sign alternates.
            (count == 0 || valid(value_at(count - 1))).then_some((base, count))
        };
        if r1 == r2 && c1 == c2 && stop.is_some() {
            let available = if cfg.by_row { 16_384 - c1 } else { 1_048_576 - r1 };
            let cap = if step == 0.0 || (cfg.kind == 1 && (start_val == 0.0 || step == 1.0)) {
                1
            } else if self.net.is_some() {
                available.min(5_000)
            } else {
                available
            };
            let Some((_, count)) = plan_line(start_val, cap) else {
                self.set_status_warn(overflow);
                return;
            };
            if cfg.by_row {
                c2 = c1 + count.saturating_sub(1);
            } else {
                r2 = r1 + count.saturating_sub(1);
                let sh = self.wb.sheet(self.sheet_idx);
                if count > 0 && sh.hidden_rows.intersects_range(r1, r2) {
                    let rows = sheetcore::transfer::MappedRows::visible_in_range(
                        sh,
                        r1,
                        sheetcore::sync::MAX_ROWS - 1,
                        sheetcore::transfer::RowFilterMode::FilterHiddenOnly,
                    );
                    if rows.len() < count {
                        self.set_status_warn(crate::i18n::pick(
                            "剩余可见行不足，未填充序列。",
                            "Not enough visible rows to fill the series.",
                        ));
                        return;
                    }
                    r2 = rows.at(count - 1);
                }
            }
        }
        let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
        if area > 200_000 {
            self.status = crate::i18n::pick(
                "序列填充区域超过 20 万格，请缩小选区或指定终止值",
                "Fill Series range exceeds 200,000 cells; shrink selection or set a Stop value",
            )
            .into();
            return;
        }
        if self.rect_overlaps_any_pivot(self.sheet_idx, (r1, c1, r2, c2)) {
            self.status = crate::i18n::pick(
                "不能在数据透视表区域内填充序列",
                "Cannot fill a series inside a PivotTable range",
            )
            .into();
            return;
        }

        let si = self.sheet_idx;
        let has_hidden = !self.wb.sheet(si).hidden_rows.is_empty()
            && self.wb.sheet(si).hidden_rows.intersects_range(r1, r2);
        let vis_rows = if has_hidden {
            crate::visible_row_intervals_in_range(&self.wb.sheet(si).hidden_rows, r1, r2)
        } else {
            vec![(r1, r2)]
        };
        if vis_rows.is_empty() {
            self.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
            return;
        }
        // Validate every independent row/column before either commit path writes
        // anything. Store only its seed and length, never a second cell matrix.
        let visible_rows = || vis_rows.iter().flat_map(|&(first, last)| first..=last);
        let sh = self.wb.sheet(si);
        let seed = |r, c| match sh.get(r, c).as_deref().map(|cell| &cell.value) {
            Some(Value::Number(n)) => *n,
            _ => start_val,
        };
        let lines: Option<Vec<_>> = if cfg.by_row {
            visible_rows().map(|r| plan_line(seed(r, c1), c2 - c1 + 1)).collect()
        } else {
            let rows = vis_rows.iter().map(|&(a, b)| b - a + 1).sum();
            (c1..=c2).map(|c| plan_line(seed(vis_rows[0].0, c), rows)).collect()
        };
        let Some(lines) = lines else {
            self.set_status_warn(overflow);
            return;
        };
        if lines.iter().all(|&(_, n)| n == 0) {
            self.set_status_warn(crate::i18n::pick(
                "终止值与填充方向不符", "The stop value is in the wrong direction.",
            ));
            return;
        }
        let src_sid = self.wb.sheet(si).style_of(r1, c1);
        let target_sid = if is_date && self.wb.styles.get(src_sid).format.is_empty() {
            let mut st = self.wb.styles.get(src_sid).clone();
            st.format = "yyyy-mm-dd".into();
            self.wb.styles.intern(st) as u16
        } else {
            src_sid
        };
        let protected = self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let need_fmt_check = self.wb.sheet(si).protection.as_ref().is_some_and(|p| {
            p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells)
        });
        let styles_change = need_fmt_check && target_sid != 0 && {
            let sh = self.wb.sheet(si);
            let target_st = self.wb.styles.get(target_sid);
            let mut cmp = target_st.clone();
            vis_rows.iter().any(|&(vr1, vr2)| {
                (vr1..=vr2).any(|r| {
                    (c1..=c2).any(|c| {
                        let old_sid = sh.style_of(r, c);
                        if old_sid == target_sid {
                            return false;
                        }
                        let old_st = self.wb.styles.get(old_sid);
                        (cmp.locked, cmp.hidden) = (old_st.locked, old_st.hidden);
                        &cmp != old_st
                    })
                })
            })
        };
        let mut fill_req = crate::tx_exec::AccessRequirements::for_sheet(si);
        for &(vr1, vr2) in &vis_rows {
            fill_req = fill_req.with_content_rect((vr1, c1, vr2, c2));
            if styles_change {
                fill_req = fill_req.with_format_rect((vr1, c1, vr2, c2));
            }
        }
        if self.preflight_access(&fill_req, "序列填充").is_err() {
            return;
        }

        if self.net.is_none() && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
            let before_sheet = self.wb.sheet(si).clone();
            let mut written = 0usize;
            let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
            let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
                std::collections::HashMap::new();
            let mut styles =
                std::mem::replace(&mut self.wb.styles, sheetcore::style::StyleTable::new());
            {
                let sh = self.wb.sheet_mut(si);
                if cfg.by_row {
                    let mut lines = lines.into_iter();
                    for &(vr1, vr2) in &vis_rows {
                        for (r, (base, count)) in (vr1..=vr2).zip(lines.by_ref()) {
                            let mut last_c = None;
                            for c in c1..c1 + count {
                                let v = advance_serial(c - c1, base);
                                let after = Cell {
                                    value: Value::Number(v),
                                    formula: None,
                                };
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    let before = sh.get(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                    let before_style = sh.style_of(r, c);
                                    let after_style = if target_sid != 0 {
                                        if protected {
                                            styles.protected_format_id(
                                                before_style,
                                                target_sid,
                                                &mut prot_cache,
                                            )
                                        } else {
                                            target_sid
                                        }
                                    } else {
                                        before_style
                                    };
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row: r,
                                        col: c,
                                        before,
                                        after: after.clone(),
                                        before_style,
                                        after_style,
                                    });
                                }
                                sh.set(r, c, after);
                                last_c = Some(c);
                                written += 1;
                            }
                            if target_sid != 0
                                && let Some(lc) = last_c
                            {
                                if protected {
                                    sheetcore::model::Workbook::apply_style_id_rect_preserving_protection_on(
                                        sh,
                                        &mut styles,
                                        (r, c1, r, lc),
                                        target_sid,
                                        &mut prot_cache,
                                    );
                                } else {
                                    sh.set_style_rect(r, c1, r, lc, target_sid);
                                }
                            }
                        }
                    }
                } else {
                    for (c, (base, count)) in (c1..=c2).zip(lines) {
                        let mut step_idx = 0u32;
                        for &(vr1, vr2) in &vis_rows {
                            if step_idx >= count {
                                break;
                            }
                            let mut last_r = None;
                            for r in vr1..=vr2.min(vr1 + (count - step_idx) - 1) {
                                let v = advance_serial(step_idx, base);
                                step_idx += 1;
                                let after = Cell {
                                    value: Value::Number(v),
                                    formula: None,
                                };
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    let before = sh.get(r, c).map(|x| x.into_owned()).unwrap_or_default();
                                    let before_style = sh.style_of(r, c);
                                    let after_style = if target_sid != 0 {
                                        if protected {
                                            styles.protected_format_id(
                                                before_style,
                                                target_sid,
                                                &mut prot_cache,
                                            )
                                        } else {
                                            target_sid
                                        }
                                    } else {
                                        before_style
                                    };
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row: r,
                                        col: c,
                                        before,
                                        after: after.clone(),
                                        before_style,
                                        after_style,
                                    });
                                }
                                sh.set(r, c, after);
                                last_r = Some(r);
                                written += 1;
                            }
                            if target_sid != 0
                                && let Some(lr) = last_r
                            {
                                if protected {
                                    sheetcore::model::Workbook::apply_style_id_rect_preserving_protection_on(
                                        sh,
                                        &mut styles,
                                        (vr1, c, lr, c),
                                        target_sid,
                                        &mut prot_cache,
                                    );
                                } else {
                                    sh.set_style_rect(vr1, c, lr, c, target_sid);
                                }
                            }
                        }
                    }
                }
            }
            self.wb.styles = styles;
            if written > 0 {
                self.wb.calc_manual |= self.doc.calc.manual_calc;
                let recalc = if !self.doc.calc.deps.is_empty() {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                if self
                    .commit_cow_batch_tx(
                        "序列填充",
                        si,
                        &before_sheet,
                        (si, self.sel.0, self.sel.1),
                        recalc,
                        false,
                    )
                    .is_some()
                {
                    self.record_cow_batch_revision_and_audit(
                        "序列填充",
                        si,
                        &before_sheet,
                        &sample,
                        written,
                    );
                }
            } else {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
            }
            crate::recalc_sched::dispose_large_value(before_sheet);
            if !self.rect_sel_blocked(self.sel, (r2, c2)) {
                self.sel_end = (r2, c2);
            }
            self.status = if crate::i18n::is_en() {
                format!("Filled series ({written} cells)")
            } else {
                format!("已完成序列填充（{written} 格）")
            };
            return;
        }

        let mut keys = sheetcore::undo::rect_keys(r1, c1, r2, c2);
        if has_hidden {
            let sh = self.wb.sheet(si);
            keys.retain(|&(r, _)| !sh.hidden_rows.contains(&r));
        }
        if keys.is_empty() {
            self.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
            return;
        }
        let txn = self.txn_begin(&keys);
        let mut touched = Vec::new();
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();

        if cfg.by_row {
            for (r, (base, count)) in visible_rows().zip(lines) {
                for c in c1..c1 + count {
                    let v = advance_serial(c - c1, base);
                    let target_sid = if target_sid != 0 && protected {
                        let old_sid = self.wb.sheet(self.sheet_idx).style_of(r, c);
                        self.wb
                            .protected_format_id(old_sid, target_sid, &mut prot_cache)
                    } else {
                        target_sid
                    };
                    self.wb.sheet_mut(self.sheet_idx).set(
                        r,
                        c,
                        Cell {
                            value: Value::Number(v),
                            formula: None,
                        },
                    );
                    if target_sid != 0 {
                        self.wb.sheet_mut(self.sheet_idx).set_style(r, c, target_sid);
                    }
                    touched.push((self.sheet_idx, r, c));
                }
            }
        } else {
            for (c, (base, count)) in (c1..=c2).zip(lines) {
                for (step_idx, r) in visible_rows().take(count as usize).enumerate() {
                    let v = advance_serial(step_idx as u32, base);
                    let target_sid = if target_sid != 0 && protected {
                        let old_sid = self.wb.sheet(self.sheet_idx).style_of(r, c);
                        self.wb
                            .protected_format_id(old_sid, target_sid, &mut prot_cache)
                    } else {
                        target_sid
                    };
                    self.wb.sheet_mut(self.sheet_idx).set(
                        r,
                        c,
                        Cell {
                            value: Value::Number(v),
                            formula: None,
                        },
                    );
                    if target_sid != 0 {
                        self.wb.sheet_mut(self.sheet_idx).set_style(r, c, target_sid);
                    }
                    touched.push((self.sheet_idx, r, c));
                }
            }
        }

        let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
        self.txn_end("序列填充", txn);
        self.recalc_and_broadcast(&touched);
        if target_sid != 0 && !touched.is_empty() {
            self.sync_collab_cell_styles(&touched);
        }
        if !self.rect_sel_blocked(self.sel, (r2, c2)) {
            self.sel_end = (r2, c2);
        }
        self.status = if crate::i18n::is_en() {
            format!("Filled series ({} cells)", touched.len())
        } else {
            format!("已完成序列填充（{} 格）", touched.len())
        };
    }

    pub(crate) fn draw_fill_series_dlg(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.dialogs.cell_sheet.fill_series_dlg.take() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = crate::theme::palette();
        let mut open = true;
        let mut apply = false;
        let mut close = false;
        ui_kit::window(
            ctx,
            tr("序列", "Series"),
            if en { 448.0_f32 } else { 404.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;

            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("序列方向与类型", "Direction & Type"));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr("序列产生在:", "Series in:"))
                            .size(ui_kit::T_BODY)
                            .color(pal.text_weak),
                    );
                    if let Some(by_row) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(st.by_row),
                        &[(true, tr("行 (R)", "Rows")), (false, tr("列 (C)", "Columns"))],
                    ) {
                        st.by_row = by_row;
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr("类型:", "Type:"))
                            .size(ui_kit::T_BODY)
                            .color(pal.text_weak),
                    );
                    if let Some(kind) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(st.kind),
                        &[
                            (0u8, tr("等差序列", "Linear")),
                            (1, tr("等比序列", "Growth")),
                            (2, tr("日期", "Date")),
                        ],
                    ) {
                        st.kind = kind;
                    }
                });
                ui.add_space(6.0);
                ui.add_enabled_ui(st.kind == 2, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr("日期单位:", "Date unit:"))
                                .size(ui_kit::T_BODY)
                                .color(pal.text_weak),
                        );
                        if let Some(unit) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(st.date_unit),
                            &[
                                (0u8, tr("日", "Day")),
                                (1, tr("工作日", "Weekday")),
                                (2, tr("月", "Month")),
                                (3, tr("年", "Year")),
                            ],
                        ) {
                            if st.kind == 2 {
                                st.date_unit = unit;
                            }
                        }
                    });
                });
            });

            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("步长与终止值", "Step & Stop Values"));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr("步长值:", "Step value:"))
                            .size(ui_kit::T_BODY)
                            .color(pal.text_weak),
                    );
                    let step_resp = ui_kit::singleline_edit(ui, &mut st.step, |te| {
                        te.desired_width(88.0)
                    });
                    ui_kit::autofocus(ui, &step_resp);
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(tr("终止值:", "Stop value:"))
                            .size(ui_kit::T_BODY)
                            .color(pal.text_weak),
                    );
                    let _ = ui_kit::singleline_input(
                        ui,
                        &mut st.stop,
                        100.0,
                        tr("可选", "Optional"),
                    );
                });
            });

            let params = st.parameters(self.wb.date_system);
            if let Err(err) = params {
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, err, "");
            }
            let (ok, canc) = ui_kit::footer_ok_cancel(
                ui,
                tr("确定", "OK"),
                params.is_ok(),
                tr("取消", "Cancel"),
            );
            if ok {
                apply = true;
            }
            if canc {
                close = true;
            }
        });
        if apply {
            self.apply_fill_series(&st);
            close = true;
        }
        if open && !close {
            self.dialogs.cell_sheet.fill_series_dlg = Some(st);
        }
    }

    // ========================================================================
    //  定位 / 定位条件（WPS 一体化体验：引用 + 历史/名称/表格 + 全部 17 项条件同屏直达）
    // ========================================================================

    fn format_goto_history_ref(&self, sheet: u64, r: u32, c: u32) -> Option<String> {
        let (si, sh) = self.wb.sheets.iter().enumerate().find(|(_, sh)| sh.identity == sheet && !sh.is_hidden())?;
        let addr = cell_name(r, c);
        if si == self.sheet_idx {
            Some(addr)
        } else {
            let needs_quote = sh.name.chars().any(|ch| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '\'' | '!' | ',' | '，' | ':' | ';' | '[' | ']' | '(' | ')' | '+' | '-' | '*' | '/'
                    )
            });
            if needs_quote {
                let escaped = sh.name.replace('\'', "''");
                Some(format!("'{escaped}'!{addr}"))
            } else {
                Some(format!("{}!{addr}", sh.name))
            }
        }
    }

    pub(crate) fn open_goto_dlg(&mut self, tab: u8) {
        if self.find_jobs.find_scan.is_some() {
            return;
        }
        self.find_jobs.find_navigation = None;
        self.find.find_all_open = false;
        self.find.scroll_to_hit = None;
        self.find.replace_formula_results = false;
        // 优先预填最近一次跳转前位置（goto_history 栈顶），使 F5 / Ctrl+G 直接回车可返回原位
        let current = (self.wb.sheet(self.sheet_idx).identity, self.sel.0, self.sel.1);
        let (location, default_ref) = self
            .doc.analysis.goto_history
            .iter()
            .rev()
            .copied()
            .filter(|&hit| hit != current)
            .find_map(|hit @ (id, r, c)| self.format_goto_history_ref(id, r, c).map(|text| (hit, text)))
            .unwrap_or_else(|| (current, cell_name(self.sel.0, self.sel.1)));
        self.dialogs.cell_sheet.goto_dlg = Some(GotoDlgState {
            tab,
            history_ref: Some((location, default_ref.clone())),
            target_ref: default_ref,
            picked: vec![SpecialTarget::Blanks],
            picked_is_default: true,
            data_constants: true,
            data_formulas: true,
            sub_numbers: true,
            sub_text: true,
            sub_bools: true,
            sub_errors: true,
            all_levels: false,
            same_only: false,
            focus_ref: tab == 0,
            err: String::new(),
        });
    }

    pub(crate) fn select_special(&mut self, target: SpecialTarget) {
        self.select_special_with_options(target, SpecialOptions::default());
    }

    pub(crate) fn select_special_with_subtypes(
        &mut self,
        target: SpecialTarget,
        subs: (bool, bool, bool, bool),
    ) {
        self.select_special_with_options(
            target,
            SpecialOptions {
                numbers: subs.0,
                text: subs.1,
                bools: subs.2,
                errors: subs.3,
                ..SpecialOptions::default()
            },
        );
    }

    pub(crate) fn select_special_with_options(
        &mut self,
        target: SpecialTarget,
        opts: SpecialOptions,
    ) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        // 反向拖选时 nav_rect 保存了跨合并块的完整范围。只有定位成功并
        // 替换选区时才能清除它，否则未命中也会截断用户的原选区。
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let si = self.sheet_idx;
        // 特殊快捷目标：直接求目标区域/对象，无需逐格扫描
        match target {
            SpecialTarget::CurrentRegion => {
                let (r1, c1, r2, c2) = self.current_region_rect(self.sel.0, self.sel.1);
                let (ar, ac) = self.sel;
                if !self.rect_sel_blocked((r1, c1), (r2, c2)) {
                    self.push_goto_history(si, ar, ac);
                    self.interaction.nav_rect = None;
                    self.sel = (r1, c1);
                    self.sel_end = (r2, c2);
                    self.doc.view.extra_sel.clear();
                    self.doc.view.bump_extra_sel_rev();
                    self.ensure_visible();
                    self.status = if en {
                        format!("Selected current region {}:{}", cell_name(r1, c1), cell_name(r2, c2))
                    } else {
                        format!("已选中当前区域 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
                    };
                } else if let Some((total, _)) =
                    self.apply_special_selection(si, ar, ac, vec![(r1, c1, r2, c2)])
                {
                    self.status = if en {
                        format!("Selected {total} selectable cell(s) in current region")
                    } else {
                        format!("已选中当前区域中 {total} 个允许选择的单元格")
                    };
                }
                return;
            }
            SpecialTarget::LastCell => {
                let sh = self.wb.sheet(si);
                let (mut mr, mut mc) = self.used_end();
                if let Some(emr) = sh.max_merge_row() {
                    mr = mr.max(emr);
                }
                if let Some(emc) = sh.max_merge_col() {
                    mc = mc.max(emc);
                }
                for k in sh.notes.keys() {
                    mr = mr.max(k.row);
                    mc = mc.max(k.col);
                }
                if self.sel_blocked_at(mr, mc) {
                    self.block_selection();
                    return;
                }
                self.push_goto_history(si, self.sel.0, self.sel.1);
                self.interaction.nav_rect = None;
                self.sel = (mr, mc);
                self.sel_end = (mr, mc);
                self.doc.view.extra_sel.clear();
                self.doc.view.bump_extra_sel_rev();
                self.ensure_visible();
                self.status = if en {
                    format!("Moved to last cell {}", cell_name(mr, mc))
                } else {
                    format!("已定位到最后一个单元格 {}", cell_name(mr, mc))
                };
                return;
            }
            SpecialTarget::CurrentArray => {
                let (ar, ac) = self.sel;
                let sh = self.wb.sheet(si);
                let found = sh
                    .arrays
                    .iter()
                    .find_map(|&(_, rect)| {
                        (ar >= rect.0 && ar <= rect.2 && ac >= rect.1 && ac <= rect.3).then_some(rect)
                    })
                    .or_else(|| {
                        sh.spill_shapes.iter().find_map(|(&anchor, &(h, w))| {
                            let r2 = anchor.row.saturating_add(h.saturating_sub(1));
                            let c2 = anchor.col.saturating_add(w.saturating_sub(1));
                            (ar >= anchor.row && ar <= r2 && ac >= anchor.col && ac <= c2)
                                .then_some((anchor.row, anchor.col, r2, c2))
                        })
                    });
                if let Some((r1, c1, r2, c2)) = found {
                    if !self.rect_sel_blocked((r1, c1), (r2, c2)) {
                        self.push_goto_history(si, ar, ac);
                        self.interaction.nav_rect = None;
                        self.sel = (r1, c1);
                        self.sel_end = (r2, c2);
                        self.doc.view.extra_sel.clear();
                        self.doc.view.bump_extra_sel_rev();
                        self.ensure_visible();
                        self.status = if en {
                            format!("Selected current array {}:{}", cell_name(r1, c1), cell_name(r2, c2))
                        } else {
                            format!("已选中当前数组 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
                        };
                    } else if let Some((total, _)) =
                        self.apply_special_selection(si, ar, ac, vec![(r1, c1, r2, c2)])
                    {
                        self.status = if en {
                            format!("Selected {total} selectable cell(s) in current array")
                        } else {
                            format!("已选中当前数组中 {total} 个允许选择的单元格")
                        };
                    }
                } else {
                    self.status = tr(
                        "当前单元格不属于任何数组或溢出区域",
                        "Active cell is not part of an array or spill range",
                    )
                    .into();
                }
                return;
            }
            SpecialTarget::Objects => {
                let (np, nt, nc) = {
                    let sh = self.wb.sheet(si);
                    (sh.pictures.len(), sh.textboxes.len(), sh.charts.len())
                };
                let total = np + nt + nc;
                if total == 0 {
                    self.status = tr("当前工作表未找到任何对象", "No objects found on this worksheet").into();
                    return;
                }
                self.set_canvas_focus(crate::app_state::CanvasFocus::from_objects(
                    (0..nc).collect(),
                    (0..np).collect(),
                    (0..nt).collect(),
                ));
                self.status = if en {
                    format!(
                        "Selected all {total} object(s) on this sheet: {nc} chart(s), {np} picture(s), {nt} shape(s). Press Delete to remove them"
                    )
                } else {
                    format!(
                        "已选中本表全部 {total} 个对象：图表 {nc}、图片 {np}、形状 {nt}，按 Delete 可一次删除"
                    )
                };
                return;
            }
            SpecialTarget::Precedents => {
                self.jump_precedents_or_dependents(true, opts.all_levels);
                return;
            }
            SpecialTarget::Dependents => {
                self.jump_precedents_or_dependents(false, opts.all_levels);
                return;
            }
            _ => {}
        }

        let (active_r, active_c) = self.sel;
        let (rects, count, presorted) = match self.special_cell_scan(target, opts) {
            SpecialScan::Found { rects, count, presorted } => (rects, count, presorted),
            SpecialScan::NotFound(msg) | SpecialScan::Invalid(msg) => {
                self.status = msg;
                return;
            }
        };
        if target == SpecialTarget::MergedCells {
            let (filtered, partial) = self.filter_selectable_rects_on(si, rects);
            let merge_cnt = filtered.len();
            if self.apply_special_selection(si, active_r, active_c, filtered).is_none() {
                return;
            }
            self.status = if en {
                format!("Selected {merge_cnt} merged cell area(s)")
            } else {
                format!("已选中 {merge_cnt} 个「合并单元格」区域")
            };
            if partial {
                self.note_partial_selection();
            }
            return;
        }
        // 按同列区段垂直合并相邻矩形，大幅减少多选区碎片；再按行列顺序排好使活动格落在最左上命中处。
        let merged = if presorted { rects } else { coalesce_special_rects(rects) };
        let Some(selected_count) = self.apply_special_selection(si, active_r, active_c, merged) else {
            return;
        };
        let (selected_count, partial) = selected_count;
        let shown_count = selected_count.min(count as u64);
        self.status = if en {
            format!("Selected {shown_count} \"{}\" cell(s)", target.label())
        } else {
            format!("已选中 {shown_count} 个「{}」单元格", target.label())
        };
        if partial {
            self.note_partial_selection();
        }
    }

    /// 「定位条件」多选：对勾选的可组合条件分别扫描，取并集（去掉重叠）后一次替换选区。
    /// 只有一项时走单条件路径（提示语与行为不变）；任何一项无法执行时整次中止、选区不变。
    pub(crate) fn select_special_many(&mut self, targets: &[SpecialTarget], opts: SpecialOptions) {
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut list: Vec<SpecialTarget> = Vec::with_capacity(targets.len());
        for &t in targets {
            if !list.contains(&t) {
                list.push(t);
            }
        }
        match list.as_slice() {
            [] => {
                self.status = tr("请至少选择一个定位条件", "Select at least one condition").into();
                return;
            }
            [one] => {
                self.select_special_with_options(*one, opts);
                return;
            }
            _ => {}
        }
        if let Some(t) = list.iter().find(|t| !t.combinable()) {
            self.status = if en {
                format!("\"{}\" can only be used on its own", t.label())
            } else {
                format!("「{}」只能单独定位，不能与其他条件同时勾选", t.label())
            };
            return;
        }
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let si = self.sheet_idx;
        let (active_r, active_c) = self.sel;
        let mut all: Vec<GotoRect> = Vec::new();
        let mut parts: Vec<(SpecialTarget, usize)> = Vec::with_capacity(list.len());
        for &t in &list {
            match self.special_cell_scan(t, opts) {
                SpecialScan::Found { rects, count, .. } => {
                    parts.push((t, count));
                    all.extend(rects);
                }
                SpecialScan::NotFound(_) => parts.push((t, 0)),
                SpecialScan::Invalid(msg) => {
                    self.status = msg;
                    return;
                }
            }
        }
        if all.is_empty() {
            self.status = if en {
                let names: Vec<String> = list.iter().map(|t| format!("\"{}\"", t.label())).collect();
                format!("No cells found for {}", names.join(", "))
            } else {
                let names: String = list.iter().map(|t| format!("「{}」", t.label())).collect();
                format!("未找到任何{names}单元格")
            };
            return;
        }
        let union = union_disjoint_rects(all);
        let Some((total, partial)) =
            self.apply_special_selection(si, active_r, active_c, coalesce_special_rects(union))
        else {
            return;
        };
        let detail: Vec<String> = parts.iter().map(|(t, n)| format!("{} {n}", t.label())).collect();
        self.status = if en {
            format!("Selected {total} cell(s) ({})", detail.join(", "))
        } else {
            format!("已选中 {total} 个单元格（{}）", detail.join("、"))
        };
        if partial {
            self.note_partial_selection();
        }
    }

    fn note_partial_selection(&mut self) {
        self.status = format!("{}。{}", self.status, crate::structural_ops::PARTIAL_SELECTION_MSG);
    }

    /// 用定位结果替换选区（首个矩形为主选区，其余进入 `extra_sel`），过滤禁止选择的单元格并写入返回栈。
    /// 返回实际选中的单元格总数；若全被工作表选择权限拦截则提示并返回 `None`。
    fn apply_special_selection(
        &mut self,
        si: usize,
        active_r: u32,
        active_c: u32,
        rects: Vec<GotoRect>,
    ) -> Option<(u64, bool)> {
        if rects.is_empty() {
            return None;
        }
        let (mut filtered, partial) = self.filter_selectable_rects_on(si, rects);
        if filtered.is_empty() {
            self.block_selection();
            return None;
        }
        let total = filtered
            .iter()
            .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
            .fold(0u64, u64::saturating_add);
        self.push_goto_history(si, active_r, active_c);
        self.interaction.nav_rect = None;
        let rest = filtered.split_off(1);
        let first = filtered[0];
        self.sel = (first.0, first.1);
        self.sel_end = (first.2, first.3);
        self.doc.view.extra_sel = rest;
        self.doc.view.bump_extra_sel_rev();
        self.ensure_visible();
        Some((total, partial))
    }

    /// 扫描单个可组合定位条件在本表的命中区域，不改动选区与状态栏。
    fn special_cell_scan(&self, target: SpecialTarget, opts: SpecialOptions) -> SpecialScan {
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let si = self.sheet_idx;
        if target == SpecialTarget::Data && !opts.constants && !opts.formulas {
            return SpecialScan::Invalid(
                tr(
                    "定位「数据」时请至少勾选「常量」或「公式」",
                    "Check Constants or Formulas to go to \"Data\"",
                )
                .into(),
            );
        }
        if matches!(
            target,
            SpecialTarget::Data | SpecialTarget::Formulas | SpecialTarget::Constants
        ) && !opts.numbers
            && !opts.text
            && !opts.bools
            && !opts.errors
        {
            return SpecialScan::Invalid(if en {
                format!("Select at least one subtype for \"{}\"", target.label())
            } else {
                format!("定位「{}」时请至少勾选一个子类型", target.label())
            });
        }

        let sh = self.wb.sheet(si);
        let sel_rects = self.sel_rects();
        let multi = sel_rects.len() > 1
            || sel_rects.first().is_some_and(|&rect| {
                (rect.0 != rect.2 || rect.1 != rect.3) && sh.merge_at(rect.0, rect.1) != Some(rect)
            });
        let (mut used_mr, mut used_mc) = self.used_end();
        if let Some(emr) = sh.max_merge_row() {
            used_mr = used_mr.max(emr);
        }
        if let Some(emc) = sh.max_merge_col() {
            used_mc = used_mc.max(emc);
        }
        let mut search_rects: Vec<(u32, u32, u32, u32)> = if multi {
            sel_rects
        } else {
            let (mut mr, mut mc) = (used_mr, used_mc);
            for k in sh.notes.keys().chain(sh.threads.keys()) {
                mr = mr.max(k.row);
                mc = mc.max(k.col);
            }
            for blk in &sh.cf.blocks {
                for &(_, _, cc, d) in &blk.ranges {
                    mr = mr.max(cc.min(2000));
                    mc = mc.max(d.min(200));
                }
            }
            for dv in &sh.dv {
                for &(_, _, cc, d) in &dv.ranges {
                    mr = mr.max(cc.min(2000));
                    mc = mc.max(d.min(200));
                }
            }
            vec![(0, 0, mr, mc)]
        };

        // 对「空值 / 行差异 / 列差异」，若用户选了整列（如 A:A）、直到底部的半列（如 A2:A1048576）
        // 或整行/直至右端的半行，按 Excel/WPS 惯例自动裁剪到工作表已用边界，避免 104 万行直接超限报错。
        if multi
            && matches!(
                target,
                SpecialTarget::Blanks
                    | SpecialTarget::RowDifferences
                    | SpecialTarget::ColDifferences
            )
        {
            let mut clipped = Vec::with_capacity(search_rects.len());
            for (r1, c1, r2, c2) in search_rects {
                let (r1, r2) = (r1.min(r2), r1.max(r2));
                let (c1, c2) = (c1.min(c2), c1.max(c2));
                let full_col = r1 < r2 && r2 == sheetcore::sync::MAX_ROWS - 1;
                let full_row = c1 < c2 && c2 == sheetcore::sync::MAX_COLS - 1;
                let nr2 = if full_col { r2.min(used_mr) } else { r2 };
                let nc2 = if full_row { c2.min(used_mc) } else { c2 };
                if r1 <= nr2 && c1 <= nc2 {
                    clipped.push((r1, c1, nr2, nc2));
                }
            }
            search_rects = clipped;
        }
        if search_rects.len() > 1 {
            search_rects = normalize_disjoint_search_rects(search_rects);
        }

        let total_area: u64 = search_rects
            .iter()
            .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
            .fold(0u64, u64::saturating_add);
        let supports_sparse = matches!(
            target,
            SpecialTarget::Blanks
                | SpecialTarget::VisibleCells
                | SpecialTarget::Data
                | SpecialTarget::Formulas
                | SpecialTarget::Constants
                | SpecialTarget::Errors
                | SpecialTarget::MergedCells
                | SpecialTarget::Comments
                | SpecialTarget::CondFormats
                | SpecialTarget::DataValidation
        );
        if !supports_sparse && total_area > 500_000 {
            return SpecialScan::Invalid(
                tr(
                    "搜索范围超过 50 万格，请先框选需要定位的区域",
                    "Search range exceeds 500,000 cells; please select a smaller range first",
                )
                .into(),
            );
        }
        let in_search = |r: u32, c: u32| -> bool {
            search_rects
                .iter()
                .any(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        };
        let matches_sub = |v: &Value| -> bool {
            match v {
                Value::Number(_) => opts.numbers,
                Value::Text(_) => opts.text,
                Value::Bool(_) => opts.bools,
                Value::Error(_) => opts.errors,
                Value::Empty => opts.numbers,
            }
        };
        let active_r = self.sel.0;
        let active_c = self.sel.1;

        let mut count = 0usize;
        let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
        let pack_points = |pts: &mut Vec<(u32, u32)>, out: &mut Vec<(u32, u32, u32, u32)>| {
            pts.sort_unstable();
            pts.dedup();
            for &(r, c) in pts.iter() {
                if let Some(last) = out.last_mut() {
                    if last.0 == r && last.2 == r && last.3.saturating_add(1) == c {
                        last.3 = c;
                        continue;
                    }
                }
                out.push((r, c, r, c));
            }
        };

        if target == SpecialTarget::MergedCells {
            for &(mr1, mc1, mr2, mc2) in sh.merges.iter() {
                let hit = !multi
                    || search_rects.iter().any(|&(sr1, sc1, sr2, sc2)| {
                        mr1 <= sr2 && mr2 >= sr1 && mc1 <= sc2 && mc2 >= sc1
                    });
                if hit {
                    rects.push((mr1, mc1, mr2, mc2));
                }
            }
            rects.sort_unstable();
            rects.dedup();
            if rects.is_empty() {
                return SpecialScan::NotFound(tr("未找到任何「合并单元格」", "No merged cells found").into());
            }
            let cells = rects
                .iter()
                .map(|&(r1, c1, r2, c2)| (r2 - r1 + 1) as usize * (c2 - c1 + 1) as usize)
                .fold(0usize, usize::saturating_add);
            // 合并区域互不重叠，保持原样（不做纵向合并），单条件时按「区域」计数。
            return SpecialScan::Found { rects, count: cells, presorted: true };
        } else if target == SpecialTarget::VisibleCells {
            let hidden_rows = sheetcore::layout::HiddenIndices::from_intervals(
                sh.hidden_rows
                    .intervals()
                    .iter()
                    .chain(sh.hidden_rows_user.intervals())
                    .copied(),
            );
            for &(r1, c1, r2, c2) in &search_rects {
                let vis_cols = sh.hidden_cols.complement_in(c1, c2);
                let vis_rows = hidden_rows.complement_in(r1, r2);
                if rects
                    .try_reserve(vis_cols.len().saturating_mul(vis_rows.len()))
                    .is_err()
                {
                    return SpecialScan::Invalid(
                        tr(
                            "内存不足以选中全部可见区域，请缩小定位范围",
                            "Not enough memory to select every visible area; narrow the range",
                        )
                        .into(),
                    );
                }
                for &(vr1, vr2) in &vis_rows {
                    for &(vc1, vc2) in &vis_cols {
                        count = count.saturating_add(
                            (vr2 - vr1 + 1) as usize * (vc2 - vc1 + 1) as usize,
                        );
                        rects.push((vr1, vc1, vr2, vc2));
                    }
                }
            }
        } else if matches!(
            target,
            SpecialTarget::Data
                | SpecialTarget::Formulas
                | SpecialTarget::Constants
                | SpecialTarget::Errors
                | SpecialTarget::Comments
        ) {
            let mut pts: Vec<(u32, u32)> = Vec::new();
            match target {
                SpecialTarget::Data | SpecialTarget::Formulas | SpecialTarget::Constants => {
                    // 「数据」= 勾选的常量 ∪ 勾选的公式；两类格子互斥，各扫一遍即可。
                    let (want_formulas, want_constants) = match target {
                        SpecialTarget::Formulas => (true, false),
                        SpecialTarget::Constants => (false, true),
                        _ => (opts.formulas, opts.constants),
                    };
                    if want_formulas {
                        for (cr, view) in sh.formula_cells() {
                            if in_search(cr.row, cr.col) && matches_sub(view.value_cow().as_ref()) {
                                pts.push((cr.row, cr.col));
                            }
                        }
                    }
                    if want_constants {
                        for (cr, cell) in sh.iter() {
                            if cell.formula.is_none()
                                && !matches!(cell.value, Value::Empty)
                                && in_search(cr.row, cr.col)
                                && matches_sub(&cell.value)
                            {
                                pts.push((cr.row, cr.col));
                            }
                        }
                    }
                }
                SpecialTarget::Errors => {
                    for (cr, cell) in sh.iter() {
                        if matches!(cell.value, Value::Error(_)) && in_search(cr.row, cr.col) {
                            pts.push((cr.row, cr.col));
                        }
                    }
                }
                SpecialTarget::Comments => {
                    for cr in sh.notes.keys().chain(
                        sh.threads.keys().filter(|cr| !sh.notes.contains_key(cr)),
                    ) {
                        if in_search(cr.row, cr.col) {
                            pts.push((cr.row, cr.col));
                        }
                    }
                }
                _ => {}
            }
            count = pts.len();
            pack_points(&mut pts, &mut rects);
        } else if matches!(target, SpecialTarget::CondFormats | SpecialTarget::DataValidation) {
            let iter_rects: Vec<(u32, u32, u32, u32)> = if target == SpecialTarget::CondFormats {
                if opts.same_only {
                    let active_blocks: Vec<&sheetcore::cf::CfBlock> = sh
                        .cf
                        .blocks
                        .iter()
                        .filter(|b| {
                            b.ranges.iter().any(|&(a, b1, c, d)| {
                                active_r >= a && active_r <= c && active_c >= b1 && active_c <= d
                            })
                        })
                        .collect();
                    if active_blocks.is_empty() {
                        return SpecialScan::NotFound(
                            tr(
                                "当前单元格没有条件格式",
                                "Active cell has no conditional formatting",
                            )
                            .into(),
                        );
                    }
                    sh.cf
                        .blocks
                        .iter()
                        .filter(|blk| active_blocks.iter().any(|ab| ab.rules == blk.rules))
                        .flat_map(|b| b.ranges.iter().copied())
                        .collect()
                } else {
                    sh.cf
                        .blocks
                        .iter()
                        .flat_map(|b| b.ranges.iter().copied())
                        .collect()
                }
            } else if opts.same_only {
                let Some(active_dv) = sheetcore::dv::find(&sh.dv, active_r, active_c) else {
                    return SpecialScan::NotFound(
                        tr(
                            "当前单元格没有数据验证",
                            "Active cell has no data validation",
                        )
                        .into(),
                    );
                };
                sh.dv
                    .iter()
                    .filter(|d| {
                        d.kind == active_dv.kind
                            && d.op == active_dv.op
                            && d.f1 == active_dv.f1
                            && d.f2 == active_dv.f2
                            && d.allow_blank == active_dv.allow_blank
                    })
                    .flat_map(|d| d.ranges.iter().copied())
                    .collect()
            } else {
                sh.dv
                    .iter()
                    .flat_map(|d| d.ranges.iter().copied())
                    .collect()
            };
            let mut raw_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
            for (a1, b1, a2, b2) in iter_rects {
                for &(sr1, sc1, sr2, sc2) in &search_rects {
                    let ir1 = a1.max(sr1);
                    let ic1 = b1.max(sc1);
                    let ir2 = a2.min(sr2);
                    let ic2 = b2.min(sc2);
                    if ir1 <= ir2 && ic1 <= ic2 {
                        raw_rects.push((ir1, ic1, ir2, ic2));
                        count = count.saturating_add(
                            (ir2 - ir1 + 1) as usize * (ic2 - ic1 + 1) as usize,
                        );
                    }
                }
            }
            rects = raw_rects;
        } else if target == SpecialTarget::Blanks {
            for &(r1, c1, r2, c2) in &search_rects {
                let (part, part_count) = sh.blank_rects_in_rect(r1, c1, r2, c2);
                count = count.saturating_add(part_count);
                if rects.is_empty() {
                    rects = part;
                } else {
                    rects.extend(part);
                }
            }
        } else {
            let has_merges = !sh.merges.is_empty();
            let mut fill_formulas = sheetcore::refs::FillFormulas::default();
            let cells_same = |r: u32,
                              c: u32,
                              br: u32,
                              bc: u32,
                              ff: &mut sheetcore::refs::FillFormulas|
             -> bool {
                let ca = sh.get(r, c);
                let cb = sh.get(br, bc);
                match (
                    ca.as_ref().and_then(|x| x.formula.as_deref()),
                    cb.as_ref().and_then(|x| x.formula.as_deref()),
                ) {
                    (Some(fa), Some(fb)) => {
                        let shifted = ff.translate(fa, i64::from(br) - i64::from(r), i64::from(bc) - i64::from(c));
                        difference_formula_key(&shifted) == difference_formula_key(fb)
                    }
                    (Some(_), None) | (None, Some(_)) => false,
                    (None, None) => {
                        let va = sh.value(r, c);
                        let vb = sh.value(br, bc);
                        match (&va, &vb) {
                            (Value::Text(a), Value::Text(b)) => a.eq_ignore_ascii_case(b),
                            _ => va == vb,
                        }
                    }
                }
            };

            for &(r1, c1, r2, c2) in &search_rects {
                let cmp_c = if active_c >= c1 && active_c <= c2 {
                    active_c
                } else {
                    c1
                };
                let cmp_r = if active_r >= r1 && active_r <= r2 {
                    active_r
                } else {
                    r1
                };
                for r in r1..=r2 {
                    let mut run_start: Option<u32> = None;
                    for c in c1..=c2 {
                        let is_merge_interior = has_merges
                            && sh
                                .merges
                                .at(r, c)
                                .is_some_and(|(mr1, mc1, _, _)| (r, c) != (mr1, mc1));
                        let hit = if is_merge_interior {
                            false
                        } else {
                            match target {
                                SpecialTarget::RowDifferences => {
                                    c != cmp_c && !cells_same(r, c, r, cmp_c, &mut fill_formulas)
                                }
                                SpecialTarget::ColDifferences => {
                                    r != cmp_r && !cells_same(r, c, cmp_r, c, &mut fill_formulas)
                                }
                                _ => false,
                            }
                        };
                        if hit {
                            count += 1;
                            if run_start.is_none() {
                                run_start = Some(c);
                            }
                        } else if let Some(cs) = run_start.take() {
                            rects.push((r, cs, r, c - 1));
                        }
                    }
                    if let Some(cs) = run_start {
                        rects.push((r, cs, r, c2));
                    }
                }
            }
        }

        if rects.is_empty() {
            return SpecialScan::NotFound(if en {
                format!("No \"{}\" cells found", target.label())
            } else {
                format!("未找到任何「{}」单元格", target.label())
            });
        }
        // 单矩形 `SpecialTarget::Blanks` 已由 `Sheet::blank_rects_in_rect` 稀疏归并并按行列排好序，直接复用。
        let presorted = target == SpecialTarget::Blanks && search_rects.len() == 1;
        SpecialScan::Found { rects, count, presorted }
    }

    pub(crate) fn draw_goto_dlg(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.dialogs.cell_sheet.goto_dlg.take() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut close = false;
        let mut exec_ref = false;
        let mut exec_special: Option<Vec<SpecialTarget>> = None;

        // 统一键盘控制：Esc 立即关闭，Enter 按当前模式（引用位置 / 定位条件）立即执行，防止穿透到底层网格
        let ref_id_key = egui::Id::new("goto_dlg_ref_widget_id");
        let cached_ref_id = ctx.data(|d| d.get_temp::<egui::Id>(ref_id_key));
        let ime_or_menu_busy = cached_ref_id.is_some_and(|id| {
            ui_kit::text_edit_ime_busy(ctx, id) || ui_kit::text_edit_context_menu_open(ctx, id)
        });
        let release_dlg_focus = |ctx: &egui::Context, id: Option<egui::Id>| {
            if let Some(id) = id {
                if ctx.memory(|m| m.has_focus(id)) {
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
            }
            ctx.memory_mut(|m| m.stop_text_input());
        };
        if !ime_or_menu_busy && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            release_dlg_focus(ctx, cached_ref_id);
            self.find.open = false;
            return;
        }
        let enter_pressed = !ime_or_menu_busy
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));

        // 收集历史记录、已定义名称与表格名供一键点击/双击定位
        if let Some(((id, row, col), label)) = &mut st.history_ref {
            if st.target_ref != *label {
                st.history_ref = None;
            } else if !ime_or_menu_busy
                && let Some(current) = self.format_goto_history_ref(*id, *row, *col)
                && *label != current
            {
                label.clone_from(&current);
                st.target_ref = current;
            }
        }
        let mut quick_items = Vec::new();
        for &(hsi, hr, hc) in self.doc.analysis.goto_history.iter().rev().take(8) {
            if let Some(rtxt) = self.format_goto_history_ref(hsi, hr, hc) {
                if !quick_items.iter().any(|(v, _, _)| v == &rtxt) {
                    let lbl = if en {
                        format!("[History] {rtxt}")
                    } else {
                        format!("[历史] {rtxt}")
                    };
                    quick_items.push((rtxt, lbl, Some((hsi, hr, hc))));
                }
            }
        }
        for (name, scope, refers) in &self.wb.names {
            let (val, display_name) = match *scope {
                Some(si) if si != self.sheet_idx => {
                    let Some(sh) = self.wb.sheets.get(si) else {
                        continue;
                    };
                    let qualified = format!("{}!{name}", crate::sheet_ref_name(&sh.name));
                    (qualified.clone(), qualified)
                }
                _ => (name.clone(), name.clone()),
            };
            let lbl = if en {
                format!("[Name] {display_name}  ({refers})")
            } else {
                format!("[名称] {display_name}  ({refers})")
            };
            quick_items.push((val, lbl, None));
        }
        for sh in &self.wb.sheets {
            for tb in &sh.tables {
                let lbl = if en {
                    format!(
                        "[Table] {}  ({}!{}:{})",
                        tb.name,
                        sh.name,
                        cell_name(tb.range.0, tb.range.1),
                        cell_name(tb.range.2, tb.range.3)
                    )
                } else {
                    format!(
                        "[表格] {}  ({}!{}:{})",
                        tb.name,
                        sh.name,
                        cell_name(tb.range.0, tb.range.1),
                        cell_name(tb.range.2, tb.range.3)
                    )
                };
                quick_items.push((tb.name.clone(), lbl, None));
            }
        }

        let pal = crate::theme::palette();
        let mut active_ref_id = cached_ref_id;
        let mut page = crate::find_replace::GOTO_TAB;
        crate::find_replace::navigation_window(ctx, true)
        .open(&mut open)
        .show(ctx, |ui| {
            crate::find_replace::navigation_tabs(ui, &mut page, true);
            if page != crate::find_replace::GOTO_TAB {
                return;
            }
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;

            // 1) 引用位置输入区（首帧自动聚焦并全选，打字即覆盖，回车直接跳转）
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("引用位置", "Reference"));
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    let input_w = (ui.available_width() - 62.0).max(140.0);
                    let resp = ui_kit::singleline_edit(ui, &mut st.target_ref, |te| {
                        te.desired_width(input_w).hint_text(tr(
                            "如 B12、A1:D20,F1:F20、Sheet2!A1、R5C3 或名称/表名",
                            "e.g. B12, A1:D20,F1:F20, Sheet2!A1, R5C3, or name/table",
                        ))
                    });
                    active_ref_id = Some(resp.id);
                    ctx.data_mut(|d| d.insert_temp(ref_id_key, resp.id));
                    if st.focus_ref {
                        resp.request_focus();
                        let char_len = st.target_ref.chars().count();
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), resp.id) {
                            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(char_len),
                            )));
                            egui::TextEdit::store_state(ui.ctx(), resp.id, state);
                        }
                        st.focus_ref = false;
                    }
                    if resp.changed() {
                        st.history_ref = None;
                        st.tab = 0;
                        st.err.clear();
                    } else if resp.gained_focus() {
                        st.tab = 0;
                    }
                    if ui_kit::compact_button(ui, tr("清空", "Clear")).clicked() {
                        st.target_ref.clear();
                        st.history_ref = None;
                        st.tab = 0;
                        st.err.clear();
                        st.focus_ref = true;
                    }
                });

                if !quick_items.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(tr(
                            "定位历史 / 名称 / 表格（单击填入，双击直接跳转）",
                            "History / Names / Tables (click to fill, double-click to go)",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    ui.add_space(3.0);
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.scope(|ui| {
                            let base_widgets = ui.visuals().widgets.clone();
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("goto_quick_list")
                                .max_height(88.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = base_widgets;
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    let row_w = ui.available_width();
                                    for (val, label, history) in &quick_items {
                                        let selected = st.tab == 0 && st.target_ref == *val;
                                        let r = ui_kit::dialog_nav_row(ui, row_w, 24.0, selected, label);
                                        if r.clicked() || r.double_clicked() {
                                            st.target_ref = val.clone();
                                            st.history_ref = history.map(|hit| (hit, val.clone()));
                                            st.tab = 0;
                                            st.err.clear();
                                            exec_ref = r.double_clicked();
                                        }
                                    }
                                });
                        });
                    });
                }
            });

            // 2) WPS 风格同屏「定位条件」：左栏可勾选多项取并集，右栏单独定位；双击任一项直接定位该项
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui_kit::dialog_section_title(ui, tr("定位条件", "Go To Special"));
                    ui.add_space(4.0);
                    let hint: String = if st.tab == 1 && !st.picked.is_empty() {
                        if en {
                            let names: Vec<String> =
                                st.picked.iter().map(|t| format!("\"{}\"", t.label())).collect();
                            format!("Enter selects {} (double-click to go)", names.join(" + "))
                        } else {
                            let names: String =
                                st.picked.iter().map(|t| format!("「{}」", t.label())).collect();
                            format!("回车定位{names}（双击直达）")
                        }
                    } else {
                        tr(
                            "左栏可勾选多项取并集，右栏单选；双击直接定位",
                            "Tick several on the left or one on the right; double-click to go",
                        )
                        .into()
                    };
                    ui.label(RichText::new(hint).size(ui_kit::T_SMALL).color(pal.text_weak));
                });
                ui.add_space(5.0);

                let mut row_clicked: Option<SpecialTarget> = None;
                let mut row_double: Option<SpecialTarget> = None;
                ui.columns(2, |cols| {
                    for (col, (caption, targets)) in cols.iter_mut().zip([
                        (tr("可多选（结果取并集）", "Combine (tick several)"), &GOTO_MULTI_TARGETS),
                        (tr("单独定位", "On its own"), &GOTO_SINGLE_TARGETS),
                    ]) {
                        let w = col.available_width();
                        col.spacing_mut().item_spacing.y = 2.0;
                        col.label(RichText::new(caption).size(ui_kit::T_SMALL).color(pal.text_weak));
                        for &t in targets.iter() {
                            let text = goto_special_row_label(t);
                            let r = if t.combinable() {
                                let checked = st.tab == 1 && st.picked.contains(&t);
                                ui_kit::dialog_check_row(col, w, 23.0, checked, text)
                            } else {
                                let selected = st.tab == 1 && st.picked == [t];
                                ui_kit::dialog_nav_row(col, w, 23.0, selected, text)
                            };
                            if r.clicked() {
                                row_clicked = Some(t);
                            }
                            if r.double_clicked() {
                                row_double = Some(t);
                            }
                        }
                    }
                });
                let mut take_focus = false;
                if let Some(t) = row_clicked {
                    // 从「引用位置」切过来时重新开始选；已在定位条件里时左栏勾选/取消、右栏单选。
                    if st.tab == 1 {
                        st.toggle(t);
                    } else {
                        st.pick_only(t);
                    }
                    st.tab = 1;
                    st.err.clear();
                    take_focus = true;
                }
                if let Some(t) = row_double {
                    st.tab = 1;
                    take_focus = true;
                    exec_special = Some(vec![t]);
                }

                // 3) 「数据」选项常显（同 WPS）：未勾选「数据」时变灰，改动任一项自动勾上「数据」
                // 横向分隔线（`ui_kit::hairline` 是功能区组间的竖线，放在纵向布局里会留出整段空白）
                let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, pal.chrome_separator());
                let data_on = st.tab == 1 && st.picked.contains(&SpecialTarget::Data);
                let mut data_touched = false;
                ui.scope(|ui| {
                    if !data_on {
                        ui.visuals_mut().override_text_color = Some(pal.text_weak);
                    }
                    // 两行标题等宽，复选框左缘对齐
                    let caption = |ui: &mut egui::Ui, text: &str| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(if en { 104.0 } else { 96.0 }, 18.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| ui.label(RichText::new(text).size(ui_kit::T_BODY).color(pal.text_weak)),
                        );
                    };
                    ui.horizontal(|ui| {
                        caption(ui, tr("「数据」包含:", "Data includes:"));
                        data_touched |= ui.checkbox(&mut st.data_constants, tr("常量", "Constants")).changed();
                        data_touched |= ui.checkbox(&mut st.data_formulas, tr("公式", "Formulas")).changed();
                    });
                    ui.horizontal(|ui| {
                        caption(ui, tr("数据类型:", "Data types:"));
                        data_touched |= ui.checkbox(&mut st.sub_numbers, tr("数字", "Numbers")).changed();
                        data_touched |= ui.checkbox(&mut st.sub_text, tr("文本", "Text")).changed();
                        data_touched |= ui.checkbox(&mut st.sub_bools, tr("逻辑值", "Logicals")).changed();
                        data_touched |= ui.checkbox(&mut st.sub_errors, tr("错误", "Errors")).changed();
                    });
                });
                if data_touched {
                    if st.tab == 1 {
                        st.ensure_picked(SpecialTarget::Data);
                    } else {
                        st.pick_only(SpecialTarget::Data);
                    }
                    st.tab = 1;
                    st.err.clear();
                    take_focus = true;
                }
                if take_focus {
                    if let Some(id) = active_ref_id {
                        ui.ctx().memory_mut(|m| m.surrender_focus(id));
                    }
                }

                // 4) 其余条件的细分选项（勾选了对应条件才显示）
                let picked_any = |ts: &[SpecialTarget]| st.tab == 1 && st.picked.iter().any(|p| ts.contains(p));
                if picked_any(&[SpecialTarget::Precedents, SpecialTarget::Dependents]) {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr("追踪级别:", "Levels:"))
                                .size(ui_kit::T_BODY)
                                .color(pal.text_weak),
                        );
                        if let Some(all_lv) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(st.all_levels),
                            &[
                                (false, tr("仅直接", "Direct only")),
                                (true, tr("所有级别", "All levels")),
                            ],
                        ) {
                            st.all_levels = all_lv;
                        }
                    });
                }
                if picked_any(&[SpecialTarget::CondFormats, SpecialTarget::DataValidation]) {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr("条件格式 / 数据验证:", "Conditional formats / validation:"))
                                .size(ui_kit::T_BODY)
                                .color(pal.text_weak),
                        );
                        if let Some(same) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(st.same_only),
                            &[
                                (false, tr("全部", "All")),
                                (true, tr("与当前单元格相同", "Same as active cell")),
                            ],
                        ) {
                            st.same_only = same;
                        }
                    });
                }
            });

            if !st.err.is_empty() {
                egui::Frame::NONE
                    .fill(pal.err_bg)
                    .stroke(Stroke::new(1.0_f32, pal.err_border()))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(&st.err)
                                .size(ui_kit::T_SMALL)
                                .color(pal.err_fg),
                        );
                    });
            }

            let (ok, canc) = ui_kit::footer_ok_cancel(
                ui,
                tr("定位", "Go To"),
                st.tab == 0 || !st.picked.is_empty(),
                tr("取消", "Cancel"),
            );
            if ok {
                if st.tab == 0 {
                    exec_ref = true;
                } else {
                    exec_special = Some(st.picked.clone());
                }
            }
            if canc {
                close = true;
            }
        });

        if page != crate::find_replace::GOTO_TAB {
            release_dlg_focus(ctx, active_ref_id);
            crate::find_replace::set_compact_find_bar(ctx, false);
            self.find.tab = page;
            if self.find.open {
                self.find.dialog_kb_active = true;
                self.find.focus_select_query = true;
                self.find.results_dirty = self.find.has_query();
            } else {
                self.find_open_new_session();
            }
            ctx.request_repaint();
            return;
        }

        if enter_pressed && !exec_ref && exec_special.is_none() {
            if st.tab == 0 {
                exec_ref = true;
            } else if st.picked.is_empty() {
                st.err = tr("请至少勾选一个定位条件", "Tick at least one condition").into();
            } else {
                exec_special = Some(st.picked.clone());
            }
        }

        if exec_ref {
            let result = if let Some(((id, row, col), _)) = &st.history_ref {
                let cell = (*row, *col);
                self.wb.sheets.iter().position(|s| s.identity == *id && !s.is_hidden())
                    .ok_or_else(|| tr(
                        "原工作表已删除或已隐藏，请重新选择引用位置",
                        "The original sheet was removed or hidden. Choose a new reference.",
                    ).to_owned())
                    .and_then(|si| self.apply_goto_ranges(Some(si), &[(cell, cell)]))
                    .map(|()| self.status = format!("已定位到 {}", st.target_ref))
            } else {
                self.goto_ref_from_dialog(&st.target_ref)
            };
            match result {
                Ok(()) => close = true,
                Err(msg) => {
                    st.err = msg;
                    st.focus_ref = true;
                }
            }
        } else if let Some(targets) = exec_special {
            self.select_special_many(&targets, st.special_options());
            close = true;
        }
        if open && !close {
            self.dialogs.cell_sheet.goto_dlg = Some(st);
        } else {
            self.find.open = false;
            release_dlg_focus(ctx, active_ref_id);
        }
    }

    // ========================================================================
    //  条件格式快捷预设 + 聚焦规则对话框
    // ========================================================================

    fn sel_sqref_string(&self) -> String {
        crate::data_dialogs_ui::format_cf_union_ranges(&self.sel_rects())
    }

    pub(crate) fn open_cf_rule_dlg(&mut self, op: CfRuleOp) {
        let (r, c) = self.sel;
        let is_text_op = matches!(
            op,
            CfRuleOp::TextContains
                | CfRuleOp::TextNotContains
                | CfRuleOp::TextBeginsWith
                | CfRuleOp::TextEndsWith
        );
        let cur_txt = if is_text_op {
            self.wb.display_cell(self.sheet_idx, r, c)
        } else {
            sheetcore::style::format_value(&self.wb.sheet(self.sheet_idx).value(r, c), "")
        };
        let v1 = if cur_txt.is_empty() {
            match op {
                CfRuleOp::TextContains
                | CfRuleOp::TextNotContains
                | CfRuleOp::TextBeginsWith
                | CfRuleOp::TextEndsWith => String::new(),
                CfRuleOp::Formula => format!("={}{}>0", sheetcore::model::col_label(c), r + 1),
                _ => "0".into(),
            }
        } else if op == CfRuleOp::Formula {
            format!("={}{}>0", sheetcore::model::col_label(c), r + 1)
        } else {
            cur_txt
        };
        self.dialogs.cell_sheet.cf_rule_dlg = Some(Box::new(CfRuleDlgState {
            edit_target: None,
            source: None,
            edit_extra_members: Vec::new(),
            sqref: self.sel_sqref_string(),
            op,
            v1,
            v2: "100".into(),
            top_n: 10,
            top_percent: false,
            period: sheetcore::cf::TimePeriod::Today,
            style_idx: 0,
            use_custom_style: false,
            custom_fill_on: true,
            custom_fill: [255, 199, 206],
            custom_color_on: true,
            custom_color: [156, 0, 6],
            custom_border_on: false,
            custom_border_color: [156, 0, 6],
            custom_border_edited: false,
            preserved_border: None,
            preserved_font: None,
            preserved_num_fmt: None,
            bold: false,
            italic: false,
            stop: false,
            bar_color: [99, 142, 198],
            bar_neg_on: true,
            bar_neg_color: [220, 53, 69],
            bar_min: Cfvo::min(),
            bar_max: Cfvo::max(),
            bar_show_value: true,
            scale_preset: 0,
            scale_points: cf_scale_preset_points(0),
            icon_set: "3TrafficLights1".into(),
            icon_reverse: false,
            icon_show_value: true,
            icon_thresholds: cf_default_icon_thresholds("3TrafficLights1"),
        }));
    }

    pub(crate) fn open_cf_new_rule_dlg(&mut self) {
        self.open_cf_rule_dlg(CfRuleOp::Greater);
    }

    pub(crate) fn open_cf_edit_rule_dlg(&mut self, bi: usize, ri: usize) {
        self.open_cf_edit_rule_group_dlg(&[(bi, ri)]);
    }

    pub(crate) fn open_cf_edit_rule_group_dlg(&mut self, members: &[(usize, usize)]) {
        let Some(&(bi, ri)) = members.first() else { return };
        let sh = self.wb.sheet(self.sheet_idx);
        let Some(blk) = sh.cf.blocks.get(bi) else { return };
        let Some(raw_rule) = blk.rules.get(ri) else { return };
        let mut all_ranges = Vec::new();
        let mut extra_members = Vec::new();
        for &(mbi, mri) in members {
            if let Some(mblk) = sh.cf.blocks.get(mbi)
                && mri < mblk.rules.len()
            {
                all_ranges.extend_from_slice(&mblk.ranges);
                if (mbi, mri) != (bi, ri) {
                    extra_members.push((mbi, mri));
                }
            }
        }
        let coalesced = crate::data_dialogs_ui::coalesce_cf_ranges(&all_ranges);
        let p_anchor = blk
            .ranges
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or((0, 0));
        let u_anchor = coalesced
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or(p_anchor);
        let rule = crate::data_dialogs_ui::cf_rule_for_anchor(
            raw_rule,
            p_anchor,
            u_anchor,
            &sh.name,
        );
        let sqref = crate::data_dialogs_ui::format_cf_union_ranges(&coalesced);
        let mut st = CfRuleDlgState {
            edit_target: Some((bi, ri)),
            source: Some(crate::data_dialogs_ui::CfDraftSource::capture(
                self.doc_uid, sh.identity, &sh.cf.blocks, &sh.cf.dxfs, members,
            )),
            edit_extra_members: extra_members,
            sqref,
            op: CfRuleOp::Greater,
            v1: String::new(),
            v2: String::new(),
            top_n: 10,
            top_percent: false,
            period: sheetcore::cf::TimePeriod::Today,
            style_idx: 0,
            use_custom_style: false,
            custom_fill_on: true,
            custom_fill: [255, 199, 206],
            custom_color_on: true,
            custom_color: [156, 0, 6],
            custom_border_on: false,
            custom_border_color: [156, 0, 6],
            custom_border_edited: false,
            preserved_border: None,
            preserved_font: None,
            preserved_num_fmt: None,
            bold: false,
            italic: false,
            stop: rule.stop,
            bar_color: [99, 142, 198],
            bar_neg_on: true,
            bar_neg_color: [220, 53, 69],
            bar_min: Cfvo::min(),
            bar_max: Cfvo::max(),
            bar_show_value: true,
            scale_preset: 0,
            scale_points: cf_scale_preset_points(0),
            icon_set: "3TrafficLights1".into(),
            icon_reverse: false,
            icon_show_value: true,
            icon_thresholds: cf_default_icon_thresholds("3TrafficLights1"),
        };
        if let Some(dxf_id) = rule.kind.dxf_id()
            && let Some(dxf) = sh.cf.dxfs.get(dxf_id)
        {
            st.bold = dxf.bold;
            st.italic = dxf.italic;
            st.custom_fill_on = dxf.fill.is_some();
            if let Some(f) = dxf.fill {
                st.custom_fill = f;
            }
            st.custom_color_on = dxf.color.is_some();
            if let Some(c) = dxf.color {
                st.custom_color = c;
            }
            st.preserved_font = dxf.font.clone();
            st.preserved_num_fmt = dxf.num_fmt.clone();
            st.preserved_border = dxf.border.clone();
            if let Some(b) = &dxf.border {
                st.custom_border_on = b.sides.iter().any(Option::is_some);
                if let Some((_, col)) = b.sides.iter().flatten().next() {
                    st.custom_border_color = *col;
                }
            }
            let matched_preset = if dxf.font.is_none()
                && dxf.num_fmt.is_none()
                && dxf.border.is_none()
            {
                match (dxf.color, dxf.fill) {
                    (Some([156, 0, 6]), Some([255, 199, 206])) => Some(0),
                    (Some([156, 101, 0]), Some([255, 235, 156])) => Some(1),
                    (Some([0, 97, 0]), Some([198, 239, 206])) => Some(2),
                    (None, Some([255, 199, 206])) => Some(3),
                    (Some([192, 0, 0]), None) => Some(4),
                    (Some([31, 78, 121]), Some([217, 225, 242])) => Some(5),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(idx) = matched_preset {
                st.style_idx = idx;
                st.use_custom_style = false;
            } else {
                st.use_custom_style = true;
            }
        }
        match &rule.kind {
            CfKind::CellIs { op, a, b, .. } => {
                st.op = match op {
                    CfOp::Greater => CfRuleOp::Greater,
                    CfOp::Less => CfRuleOp::Less,
                    CfOp::GreaterEq => CfRuleOp::GreaterEq,
                    CfOp::LessEq => CfRuleOp::LessEq,
                    CfOp::Equal => CfRuleOp::Equal,
                    CfOp::NotEqual => CfRuleOp::NotEqual,
                    CfOp::Between => CfRuleOp::Between,
                    CfOp::NotBetween => CfRuleOp::NotBetween,
                };
                st.v1 = a.clone();
                st.v2 = b.clone();
            }
            CfKind::Text { contains, .. } => {
                st.op = CfRuleOp::TextContains;
                st.v1 = contains.clone();
            }
            CfKind::TextMatch { op, text, .. } => {
                st.op = match op {
                    sheetcore::cf::TextOp::Contains => CfRuleOp::TextContains,
                    sheetcore::cf::TextOp::NotContains => CfRuleOp::TextNotContains,
                    sheetcore::cf::TextOp::BeginsWith => CfRuleOp::TextBeginsWith,
                    sheetcore::cf::TextOp::EndsWith => CfRuleOp::TextEndsWith,
                };
                st.v1 = text.clone();
            }
            CfKind::TimePeriod { period, .. } => {
                st.op = CfRuleOp::TimePeriod;
                st.period = *period;
            }
            CfKind::Top { top, n, percent, .. } => {
                st.op = if *top { CfRuleOp::TopN } else { CfRuleOp::BottomN };
                st.top_n = (*n).max(1);
                st.top_percent = *percent;
            }
            CfKind::Avg { above, .. } => {
                st.op = if *above { CfRuleOp::AboveAvg } else { CfRuleOp::BelowAvg };
            }
            CfKind::Dup { unique, .. } => {
                st.op = if *unique { CfRuleOp::Unique } else { CfRuleOp::Duplicate };
            }
            CfKind::Blanks { blank, .. } => {
                st.op = if *blank { CfRuleOp::Blanks } else { CfRuleOp::NoBlanks };
            }
            CfKind::Errors { error, .. } => {
                st.op = if *error { CfRuleOp::Errors } else { CfRuleOp::NoErrors };
            }
            CfKind::Expr { formula, .. } => {
                st.op = CfRuleOp::Formula;
                st.v1 = formula.clone();
            }
            CfKind::Bar { color, neg_color, min, max, show_value } => {
                st.op = CfRuleOp::DataBar;
                st.bar_color = *color;
                st.bar_neg_on = neg_color.is_some();
                st.bar_neg_color = neg_color.unwrap_or([220, 53, 69]);
                st.bar_min = min.clone();
                st.bar_max = max.clone();
                st.bar_show_value = *show_value;
                st.stop = false;
            }
            CfKind::Scale { points } => {
                st.op = CfRuleOp::ColorScale;
                if points.len() >= 2 {
                    st.scale_points = points.clone();
                }
                st.scale_preset = cf_match_scale_preset(&st.scale_points).unwrap_or(255);
                st.stop = false;
            }
            CfKind::IconSet { set, reverse, thresholds, show_value } => {
                st.op = CfRuleOp::IconSet;
                st.icon_set = set.clone();
                st.icon_reverse = *reverse;
                st.icon_show_value = *show_value;
                st.icon_thresholds = if thresholds.is_empty() {
                    cf_default_icon_thresholds(set)
                } else {
                    thresholds.clone()
                };
                st.stop = false;
            }
        }
        self.dialogs.cell_sheet.cf_rule_dlg = Some(Box::new(st));
    }

    pub(crate) fn draw_cf_rule_dlg(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.dialogs.cell_sheet.cf_rule_dlg.take() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = crate::theme::palette();
        let current_sel_sqref = self.sel_sqref_string();
        let mut open = true;
        let mut apply = false;
        let mut close = false;
        if !ctx.memory(|m| m.any_popup_open())
            && !ctx.wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            close = true;
        }
        let title = if st.edit_target.is_some() {
            if en {
                format!("Edit Formatting Rule: {}", st.op.title())
            } else {
                format!("编辑条件格式规则：{}", st.op.title())
            }
        } else if en {
            format!("New Formatting Rule: {}", st.op.title())
        } else {
            format!("新建条件格式规则：{}", st.op.title())
        };

        let has_param_section = !matches!(
            st.op,
            CfRuleOp::AboveAvg
                | CfRuleOp::BelowAvg
                | CfRuleOp::Duplicate
                | CfRuleOp::Unique
                | CfRuleOp::Blanks
                | CfRuleOp::NoBlanks
                | CfRuleOp::Errors
                | CfRuleOp::NoErrors
        );
        let sqref_valid = !crate::data_dialogs_ui::parse_cf_sqref_input(&st.sqref).is_empty();

        ui_kit::window(ctx, &title, if en { 548.0_f32 } else { 496.0_f32 })
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.spacing_mut().interact_size.y = 24.0;

                let compact_card = || {
                    ui_kit::dialog_card_frame(pal)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                };

                // 1) 规则分类、类型与应用范围卡片
                compact_card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui_kit::dialog_section_title(ui, tr("规则与范围", "Rule & Scope"));
                    let cur_cat = st.op.category();
                    if let Some(next_cat) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(cur_cat),
                        &[
                            (CfRuleCategory::Compare, tr("数值比较", "Compare")),
                            (CfRuleCategory::TextDate, tr("文本/日期", "Text/Date")),
                            (CfRuleCategory::RankSpecial, tr("排名/特殊", "Rank/Special")),
                            (CfRuleCategory::Formula, tr("公式", "Formula")),
                            (CfRuleCategory::Visual, tr("条/色阶/图标", "Visuals")),
                        ],
                    ) && next_cat != cur_cat
                    {
                        if let Some(&first_op) = CfRuleOp::ops_in_category(next_cat).first() {
                            st.op = first_op;
                        }
                    }
                    let ops_in_cat = CfRuleOp::ops_in_category(st.op.category());
                    if ops_in_cat.len() > 1 {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(tr("规则类型:", "Rule Type:"))
                                    .size(ui_kit::T_BODY)
                                    .color(pal.text_weak),
                            );
                            let op_w = if en { 290.0_f32 } else { 256.0_f32 };
                            let op_row_w = if en { 278.0_f32 } else { 244.0_f32 };
                            let _ = ui_kit::combo_box_custom(
                                ui,
                                "cf_rule_op_combo",
                                st.op.title(),
                                op_w,
                                |ui, close_cb| {
                                    for &op in ops_in_cat {
                                        if ui_kit::combo_option_row(
                                            ui,
                                            op.title(),
                                            st.op == op,
                                            op_row_w,
                                        )
                                        .clicked()
                                        {
                                            st.op = op;
                                            *close_cb = true;
                                        }
                                    }
                                },
                            );
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr("应用区域:", "Applies to:"))
                                .size(ui_kit::T_BODY)
                                .color(pal.text_weak),
                        );
                        let sq_resp = ui_kit::singleline_input(
                            ui,
                            &mut st.sqref,
                            232.0,
                            tr("如 A1:D20 或 A1:A7 ∪ A13:A20", "e.g. A1:D20 or A1:A7 ∪ A13:A20"),
                        );
                        if !sqref_valid {
                            ui.painter().rect_stroke(
                                sq_resp.rect,
                                4.0,
                                Stroke::new(1.2_f32, pal.err_fg),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if ui_kit::compact_button(ui, tr("当前选区", "Selection")).clicked() {
                            st.sqref = current_sel_sqref.clone();
                        }
                    });
                    if !sqref_valid {
                        ui.label(
                            RichText::new(tr(
                                "请输入有效的单元格区域，例如 A1:D20 或 A1:A7 ∪ A13:A20",
                                "Enter a valid range such as A1:D20 or A1:A7 ∪ A13:A20.",
                            ))
                            .size(ui_kit::T_SMALL)
                            .color(pal.err_fg),
                        );
                    }
                });

                // 2) 条件参数卡片（仅在需要参数的规则类型展示）
                if has_param_section {
                    compact_card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui_kit::dialog_section_title(ui, tr("条件参数", "Rule Parameters"));
                        match st.op {
                            CfRuleOp::Greater
                            | CfRuleOp::Less
                            | CfRuleOp::GreaterEq
                            | CfRuleOp::LessEq
                            | CfRuleOp::Equal
                            | CfRuleOp::NotEqual => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("条件值/引用:", "Value / Ref:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let r = ui_kit::singleline_edit(ui, &mut st.v1, |te| {
                                        te.desired_width(210.0)
                                    });
                                    ui_kit::autofocus(ui, &r);
                                });
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new(tr(
                                        "支持数字、带引号文本或单元格引用（如 =$B$1）",
                                        "Supports numbers, quoted text, or cell references (e.g. =$B$1).",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                            }
                            CfRuleOp::Between | CfRuleOp::NotBetween => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("下限:", "Minimum:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let r = ui_kit::singleline_edit(ui, &mut st.v1, |te| {
                                        te.desired_width(120.0)
                                    });
                                    ui_kit::autofocus(ui, &r);
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(tr("上限:", "Maximum:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let _ = ui_kit::singleline_edit(ui, &mut st.v2, |te| {
                                        te.desired_width(120.0)
                                    });
                                });
                            }
                            CfRuleOp::TextContains
                            | CfRuleOp::TextNotContains
                            | CfRuleOp::TextBeginsWith
                            | CfRuleOp::TextEndsWith => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("匹配文本:", "Text:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let r = ui_kit::singleline_edit(ui, &mut st.v1, |te| {
                                        te.desired_width(248.0)
                                    });
                                    ui_kit::autofocus(ui, &r);
                                });
                            }
                            CfRuleOp::TimePeriod => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("发生日期:", "Date Occurring:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let tp_w = if en { 196.0_f32 } else { 172.0_f32 };
                                    let tp_row_w = if en { 184.0_f32 } else { 160.0_f32 };
                                    let _ = ui_kit::combo_box_custom(
                                        ui,
                                        "cf_time_period_combo",
                                        cf_time_period_label(st.period),
                                        tp_w,
                                        |ui, close_cb| {
                                            for p in sheetcore::cf::TimePeriod::ALL {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    cf_time_period_label(p),
                                                    st.period == p,
                                                    tp_row_w,
                                                )
                                                .clicked()
                                                {
                                                    st.period = p;
                                                    *close_cb = true;
                                                }
                                            }
                                        },
                                    );
                                });
                            }
                            CfRuleOp::TopN | CfRuleOp::BottomN => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("排名数量 N:", "Rank N:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let mut n = st.top_n as f64;
                                    if ui_kit::spin(ui, &mut n, 1.0, 1000.0, 1.0, 76.0) {
                                        st.top_n = n.round().clamp(1.0, 1000.0) as u32;
                                    }
                                    ui.add_space(8.0);
                                    ui.checkbox(
                                        &mut st.top_percent,
                                        tr("按百分比 (%)", "% of the selected range"),
                                    );
                                });
                            }
                            CfRuleOp::Formula => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("公式:", "Formula:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let r = ui_kit::singleline_edit(ui, &mut st.v1, |te| {
                                        te.desired_width(310.0)
                                    });
                                    ui_kit::autofocus(ui, &r);
                                });
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new(tr(
                                        "相对区域左上角书写，返回 TRUE 时命中（例如 =$B2>1000 或 =MOD(ROW(),2)=0）",
                                        "Written relative to the top-left cell; applies when TRUE (e.g. =$B2>1000 or =MOD(ROW(),2)=0).",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                            }
                            CfRuleOp::DataBar => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(tr("正值色:", "Positive:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    for (lbl, rgb) in [
                                        (tr("蓝", "Blue"), [99u8, 142, 198]),
                                        (tr("绿", "Green"), [99, 190, 123]),
                                        (tr("橙", "Orange"), [255, 166, 76]),
                                        (tr("紫", "Purple"), [147, 112, 219]),
                                    ] {
                                        if ui_kit::dialog_chip(
                                            ui,
                                            st.bar_color == rgb,
                                            lbl,
                                            false,
                                            23.0,
                                            "",
                                        )
                                        .clicked()
                                        {
                                            st.bar_color = rgb;
                                        }
                                    }
                                    ui_kit::color_swatch_picker(
                                        ui,
                                        "cf_bar_pos_custom",
                                        &mut st.bar_color,
                                        tr("自定义正值数据条颜色", "Custom positive bar color"),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.checkbox(&mut st.bar_neg_on, tr("负值色:", "Negative:"));
                                    ui.add_enabled_ui(st.bar_neg_on, |ui| {
                                        for (lbl, rgb) in [
                                            (tr("深红", "Crimson"), [220u8, 53, 69]),
                                            (tr("珊瑚红", "Coral"), [248, 105, 107]),
                                            (tr("琥珀", "Amber"), [217, 119, 6]),
                                        ] {
                                            if ui_kit::dialog_chip(
                                                ui,
                                                st.bar_neg_color == rgb,
                                                lbl,
                                                false,
                                                23.0,
                                                "",
                                            )
                                            .clicked()
                                            {
                                                st.bar_neg_color = rgb;
                                            }
                                        }
                                        ui_kit::color_swatch_picker(
                                            ui,
                                            "cf_bar_neg_custom",
                                            &mut st.bar_neg_color,
                                            tr("自定义负值数据条颜色", "Custom negative bar color"),
                                        );
                                    });
                                });
                                ui.add_space(4.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(ui.available_width(), 24.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let mut hide_val = !st.bar_show_value;
                                        if ui
                                            .checkbox(
                                                &mut hide_val,
                                                tr("仅显示数据条（隐藏单元格数值）", "Show Bar Only (hide cell values)"),
                                            )
                                            .changed()
                                        {
                                            st.bar_show_value = !hide_val;
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let (pr, _) = ui.allocate_exact_size(
                                                    Vec2::new(96.0, 22.0),
                                                    Sense::hover(),
                                                );
                                                let preview_kind = CfKind::Bar {
                                                    color: st.bar_color,
                                                    neg_color: st
                                                        .bar_neg_on
                                                        .then_some(st.bar_neg_color),
                                                    min: st.bar_min.clone(),
                                                    max: st.bar_max.clone(),
                                                    show_value: st.bar_show_value,
                                                };
                                                crate::data_dialogs_ui::draw_cf_format_preview(
                                                    ui,
                                                    pr,
                                                    &preview_kind,
                                                    &[],
                                                    pal,
                                                );
                                            },
                                        );
                                    },
                                );
                            }
                            CfRuleOp::ColorScale => {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let row_w = ui.available_width();
                                for (idx, lbl) in [
                                    (0u8, tr("绿-黄-红（高值绿）", "Green - Yellow - Red (High = Green)")),
                                    (1, tr("红-黄-绿（低值绿）", "Red - Yellow - Green (Low = Green)")),
                                    (2, tr("蓝-白-红", "Blue - White - Red")),
                                    (3, tr("红-白-蓝", "Red - White - Blue")),
                                    (4, tr("绿-白 2 色阶", "Green - White (2-Color)")),
                                    (5, tr("白-绿 2 色阶", "White - Green (2-Color)")),
                                ] {
                                    let selected = st.scale_preset == idx;
                                    let (rect, resp) =
                                        ui.allocate_exact_size(Vec2::new(row_w, 24.0), Sense::click());
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    ui_kit::paint_dialog_row_bg(ui, rect, &resp, selected, pal);
                                    let bar = Rect::from_center_size(
                                        egui::pos2(rect.left() + 34.0, rect.center().y),
                                        Vec2::new(48.0, 14.0),
                                    );
                                    let p_kind = CfKind::Scale {
                                        points: cf_scale_preset_points(idx),
                                    };
                                    crate::data_dialogs_ui::draw_cf_format_preview(
                                        ui,
                                        bar,
                                        &p_kind,
                                        &[],
                                        pal,
                                    );
                                    ui.painter().text(
                                        egui::pos2(bar.right() + 10.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        lbl,
                                        if selected {
                                            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                        } else {
                                            FontId::proportional(ui_kit::T_BODY)
                                        },
                                        pal.text,
                                    );
                                    ui_kit::focus_ring(ui, &resp, rect, 5.0);
                                    ui_kit::a11y_name(&resp, lbl, ui.is_enabled(), Some(selected));
                                    if resp.clicked() {
                                        st.scale_preset = idx;
                                        st.scale_points = cf_scale_preset_points(idx);
                                    }
                                }
                                ui.add_space(4.0);
                                ui_kit::hairline(ui);
                                ui.add_space(4.0);
                                // 自定义色阶节点颜色（保真展示与微调）
                                ui.allocate_ui_with_layout(
                                    Vec2::new(ui.available_width(), 26.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(tr("色阶配色:", "Scale Colors:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        let n = st.scale_points.len();
                                        for (pi, (_, rgb)) in st.scale_points.iter_mut().enumerate()
                                        {
                                            let stop_lbl = if pi == 0 {
                                                tr("低", "Min")
                                            } else if pi + 1 == n {
                                                tr("高", "Max")
                                            } else {
                                                tr("中", "Mid")
                                            };
                                            ui.label(
                                                RichText::new(stop_lbl)
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if ui_kit::color_swatch_picker(
                                                ui,
                                                ("cf_scale_stop", pi),
                                                rgb,
                                                stop_lbl,
                                            ) {
                                                st.scale_preset = 255;
                                            }
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let (pr, _) = ui.allocate_exact_size(
                                                    Vec2::new(88.0, 20.0),
                                                    Sense::hover(),
                                                );
                                                let cur_kind = CfKind::Scale {
                                                    points: st.scale_points.clone(),
                                                };
                                                crate::data_dialogs_ui::draw_cf_format_preview(
                                                    ui,
                                                    pr,
                                                    &cur_kind,
                                                    &[],
                                                    pal,
                                                );
                                            },
                                        );
                                    },
                                );
                            }
                            CfRuleOp::IconSet => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(tr("图标样式:", "Icon Style:"))
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                    );
                                    let cur_icon_label = cf_icon_set_label(&st.icon_set).to_string();
                                    let ic_w = if en { 244.0_f32 } else { 206.0_f32 };
                                    let ic_row_w = if en { 232.0_f32 } else { 194.0_f32 };
                                    let _ = ui_kit::combo_box_custom(
                                        ui,
                                        "cf_icon_set_combo",
                                        &cur_icon_label,
                                        ic_w,
                                        |ui, close_cb| {
                                            for &s in CF_ICON_SET_OPTIONS {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    cf_icon_set_label(s),
                                                    st.icon_set == s,
                                                    ic_row_w,
                                                )
                                                .clicked()
                                                {
                                                    let old_lv = st
                                                        .icon_set
                                                        .chars()
                                                        .next()
                                                        .and_then(|c| c.to_digit(10))
                                                        .unwrap_or(3);
                                                    let new_lv = s
                                                        .chars()
                                                        .next()
                                                        .and_then(|c| c.to_digit(10))
                                                        .unwrap_or(3);
                                                    st.icon_set = s.to_string();
                                                    if old_lv != new_lv
                                                        || st.icon_thresholds.len() != new_lv as usize
                                                    {
                                                        st.icon_thresholds =
                                                            cf_default_icon_thresholds(s);
                                                    }
                                                    *close_cb = true;
                                                }
                                            }
                                        },
                                    );
                                    let (pr, _) =
                                        ui.allocate_exact_size(Vec2::new(104.0, 24.0), Sense::hover());
                                    let preview_kind = CfKind::IconSet {
                                        set: st.icon_set.clone(),
                                        reverse: st.icon_reverse,
                                        thresholds: st.icon_thresholds.clone(),
                                        show_value: st.icon_show_value,
                                    };
                                    crate::data_dialogs_ui::draw_cf_format_preview(
                                        ui,
                                        pr,
                                        &preview_kind,
                                        &[],
                                        pal,
                                    );
                                });
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut st.icon_reverse,
                                    tr("反转图标次序", "Reverse Icon Order"),
                                );
                                let mut hide_val = !st.icon_show_value;
                                if ui
                                    .checkbox(
                                        &mut hide_val,
                                        tr("仅显示图标（隐藏单元格数值）", "Show Icon Only (hide cell values)"),
                                    )
                                    .changed()
                                {
                                    st.icon_show_value = !hide_val;
                                }
                            }
                            _ => {}
                        }
                    });
                }

                // 3) 突出显示格式卡片（支持快捷预设 + 自定义填充/字体/边框 + 实时预览）
                if st.op.uses_dxf() {
                    compact_card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui_kit::dialog_section_title(ui, tr("突出显示格式", "Format with"));
                                ui.add_space(6.0);
                                if ui_kit::dialog_chip(
                                    ui,
                                    !st.use_custom_style,
                                    tr("快捷预设", "Presets"),
                                    false,
                                    22.0,
                                    "",
                                )
                                .clicked()
                                {
                                    st.use_custom_style = false;
                                }
                                if ui_kit::dialog_chip(
                                    ui,
                                    st.use_custom_style,
                                    tr("自定义", "Custom"),
                                    false,
                                    22.0,
                                    "",
                                )
                                .clicked()
                                {
                                    st.use_custom_style = true;
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let preview_dxf = cf_build_dxf_from_dlg(&st);
                                        let preview_kind = CfKind::Blanks { blank: true, dxf: 0 };
                                        let (pr, _) = ui.allocate_exact_size(
                                            Vec2::new(88.0, 22.0),
                                            Sense::hover(),
                                        );
                                        crate::data_dialogs_ui::draw_cf_format_preview(
                                            ui,
                                            pr,
                                            &preview_kind,
                                            &[preview_dxf],
                                            pal,
                                        );
                                    },
                                );
                            },
                        );
                        if !st.use_custom_style {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            let gap = 6.0_f32;
                            let cell_w = ((ui.available_width() - gap) * 0.5).max(160.0);
                            let presets = [
                                (0u8, tr("浅红填充深红字", "Light Red Fill & Text")),
                                (1, tr("黄填充深黄字", "Yellow Fill & Text")),
                                (2, tr("绿填充深绿字", "Green Fill & Text")),
                                (3, tr("仅浅红填充", "Light Red Fill")),
                                (4, tr("仅红色文本", "Red Text")),
                                (5, tr("浅蓝填充深蓝字", "Light Blue Fill & Text")),
                            ];
                            for pair in presets.chunks(2) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    for &(idx, lbl) in pair {
                                        let selected = st.style_idx == idx;
                                        let dxf = preset_cf_dxf(idx, st.bold, st.italic);
                                        let (rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(cell_w, 26.0),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.ctx().set_cursor_icon(
                                                egui::CursorIcon::PointingHand,
                                            );
                                        }
                                        ui_kit::paint_dialog_row_bg(
                                            ui, rect, &resp, selected, pal,
                                        );
                                        let sw = Rect::from_center_size(
                                            egui::pos2(rect.left() + 20.0, rect.center().y),
                                            Vec2::new(28.0, 16.0),
                                        );
                                        let preview_kind = CfKind::Blanks { blank: true, dxf: 0 };
                                        crate::data_dialogs_ui::draw_cf_format_preview(
                                            ui,
                                            sw,
                                            &preview_kind,
                                            &[dxf],
                                            pal,
                                        );
                                        ui.painter().text(
                                            egui::pos2(sw.right() + 7.0, rect.center().y),
                                            Align2::LEFT_CENTER,
                                            lbl,
                                            if selected {
                                                ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL)
                                            } else {
                                                FontId::proportional(ui_kit::T_SMALL)
                                            },
                                            pal.text,
                                        );
                                        ui_kit::focus_ring(ui, &resp, rect, 5.0);
                                        ui_kit::a11y_name(
                                            &resp,
                                            lbl,
                                            ui.is_enabled(),
                                            Some(selected),
                                        );
                                        if resp.clicked() {
                                            st.style_idx = idx;
                                            cf_sync_custom_from_preset(&mut st);
                                        }
                                    }
                                });
                            }
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut st.custom_fill_on, tr("填充色", "Fill"));
                                ui.add_enabled_ui(st.custom_fill_on, |ui| {
                                    ui_kit::color_swatch_picker(
                                        ui,
                                        "cf_dxf_fill_pick",
                                        &mut st.custom_fill,
                                        tr("选择单元格填充色", "Choose fill color"),
                                    );
                                });
                                ui.add_space(10.0);
                                ui.checkbox(&mut st.custom_color_on, tr("字体色", "Font Color"));
                                ui.add_enabled_ui(st.custom_color_on, |ui| {
                                    ui_kit::color_swatch_picker(
                                        ui,
                                        "cf_dxf_font_pick",
                                        &mut st.custom_color,
                                        tr("选择字体颜色", "Choose font color"),
                                    );
                                });
                                ui.add_space(10.0);
                                if ui
                                    .checkbox(&mut st.custom_border_on, tr("外框线", "Border"))
                                    .changed()
                                {
                                    st.custom_border_edited = true;
                                }
                                ui.add_enabled_ui(st.custom_border_on, |ui| {
                                    if ui_kit::color_swatch_picker(
                                        ui,
                                        "cf_dxf_border_pick",
                                        &mut st.custom_border_color,
                                        tr("选择边框颜色", "Choose border color"),
                                    ) {
                                        st.custom_border_edited = true;
                                    }
                                });
                            });
                            if st.preserved_font.is_some() || st.preserved_num_fmt.is_some() {
                                ui.add_space(3.0);
                                let mut kept = Vec::new();
                                if let Some(f) = &st.preserved_font {
                                    kept.push(format!("{}: {f}", tr("保留字体", "Preserved font")));
                                }
                                if let Some(nf) = &st.preserved_num_fmt {
                                    kept.push(format!(
                                        "{}: {nf}",
                                        tr("保留数字格式", "Preserved format")
                                    ));
                                }
                                ui.label(
                                    RichText::new(kept.join(" · "))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                            }
                        }
                        ui.add_space(6.0);
                        ui_kit::hairline(ui);
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui_kit::dialog_chip(ui, st.bold, tr("加粗", "Bold"), false, 23.0, "")
                                .clicked()
                            {
                                st.bold = !st.bold;
                            }
                            if ui_kit::dialog_chip(
                                ui,
                                st.italic,
                                tr("斜体", "Italic"),
                                false,
                                23.0,
                                "",
                            )
                            .clicked()
                            {
                                st.italic = !st.italic;
                            }
                            ui.add_space(8.0);
                            ui.checkbox(
                                &mut st.stop,
                                tr("命中此规则后停止后续规则", "Stop If True"),
                            );
                        });
                    });
                }

                let (ok, canc) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    sqref_valid,
                    tr("取消", "Cancel"),
                );
                if ok && sqref_valid {
                    apply = true;
                }
                if canc {
                    close = true;
                }
            });

        if apply {
            let parsed_ranges = crate::data_dialogs_ui::coalesce_cf_ranges(
                &crate::data_dialogs_ui::parse_cf_sqref_input(&st.sqref),
            );
            if parsed_ranges.is_empty() {
                return;
            }
            let dxf_spec = st.op.uses_dxf().then(|| cf_build_dxf_from_dlg(&st));
            let dxf = 0usize;
            let mut kind = match st.op {
                CfRuleOp::Greater => CfKind::CellIs { op: CfOp::Greater, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::Less => CfKind::CellIs { op: CfOp::Less, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::GreaterEq => CfKind::CellIs { op: CfOp::GreaterEq, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::LessEq => CfKind::CellIs { op: CfOp::LessEq, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::Between => CfKind::CellIs { op: CfOp::Between, a: st.v1.clone(), b: st.v2.clone(), dxf },
                CfRuleOp::NotBetween => CfKind::CellIs { op: CfOp::NotBetween, a: st.v1.clone(), b: st.v2.clone(), dxf },
                CfRuleOp::Equal => CfKind::CellIs { op: CfOp::Equal, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::NotEqual => CfKind::CellIs { op: CfOp::NotEqual, a: st.v1.clone(), b: String::new(), dxf },
                CfRuleOp::TextContains => CfKind::Text { contains: st.v1.clone(), dxf },
                CfRuleOp::TextNotContains => CfKind::TextMatch { op: sheetcore::cf::TextOp::NotContains, text: st.v1.clone(), dxf },
                CfRuleOp::TextBeginsWith => CfKind::TextMatch { op: sheetcore::cf::TextOp::BeginsWith, text: st.v1.clone(), dxf },
                CfRuleOp::TextEndsWith => CfKind::TextMatch { op: sheetcore::cf::TextOp::EndsWith, text: st.v1.clone(), dxf },
                CfRuleOp::TimePeriod => CfKind::TimePeriod { period: st.period, dxf },
                CfRuleOp::TopN => CfKind::Top { top: true, n: st.top_n.max(1), percent: st.top_percent, dxf },
                CfRuleOp::BottomN => CfKind::Top { top: false, n: st.top_n.max(1), percent: st.top_percent, dxf },
                CfRuleOp::AboveAvg => CfKind::Avg { above: true, equal: false, std_dev: 0, dxf },
                CfRuleOp::BelowAvg => CfKind::Avg { above: false, equal: false, std_dev: 0, dxf },
                CfRuleOp::Duplicate => CfKind::Dup { unique: false, dxf },
                CfRuleOp::Unique => CfKind::Dup { unique: true, dxf },
                CfRuleOp::Blanks => CfKind::Blanks { blank: true, dxf },
                CfRuleOp::NoBlanks => CfKind::Blanks { blank: false, dxf },
                CfRuleOp::Errors => CfKind::Errors { error: true, dxf },
                CfRuleOp::NoErrors => CfKind::Errors { error: false, dxf },
                CfRuleOp::Formula => CfKind::Expr { formula: st.v1.clone(), dxf },
                CfRuleOp::DataBar => CfKind::Bar {
                    color: st.bar_color,
                    neg_color: st.bar_neg_on.then_some(st.bar_neg_color),
                    min: st.bar_min.clone(),
                    max: st.bar_max.clone(),
                    show_value: st.bar_show_value,
                },
                CfRuleOp::ColorScale => CfKind::Scale {
                    points: if st.scale_points.len() >= 2 {
                        st.scale_points.clone()
                    } else {
                        cf_scale_preset_points(st.scale_preset)
                    },
                },
                CfRuleOp::IconSet => CfKind::IconSet {
                    set: st.icon_set.clone(),
                    reverse: st.icon_reverse,
                    thresholds: if st.icon_thresholds.is_empty() {
                        cf_default_icon_thresholds(&st.icon_set)
                    } else {
                        st.icon_thresholds.clone()
                    },
                    show_value: st.icon_show_value,
                },
            };
            let stop_v = if st.op.uses_dxf() { st.stop } else { false };
            if let Some((bi, ri)) = st.edit_target {
                let sh_id = self.wb.sheet(self.sheet_idx).identity;
                let mut members = Vec::with_capacity(1 + st.edit_extra_members.len());
                members.push((bi, ri));
                members.extend(st.edit_extra_members.iter().copied());
                let cf = &self.wb.sheet(self.sheet_idx).cf;
                if !st.source.as_ref().is_some_and(|source| source.matches(
                    self.doc_uid, sh_id, &cf.blocks, &cf.dxfs, &members,
                )) {
                    self.set_status_warn(tr(
                        "原规则或应用范围已变化，已保留草稿。请核对并重新选择规则",
                        "The original rule or range changed. Draft retained. Review and reselect the rule.",
                    ));
                    self.dialogs.cell_sheet.cf_rule_dlg = Some(st);
                    return;
                }
                let mut next_sel = Some((bi, ri));
                if self.mutate_cf(tr("编辑条件格式规则", "Edit Conditional Formatting Rule"), |cf| {
                    if cf
                        .blocks
                        .get(bi)
                        .and_then(|b| b.rules.get(ri))
                        .is_none()
                    {
                        return false;
                    }
                    // The simple editor exposes direction only. Keep the original
                    // comparison boundary when only scope or appearance changed.
                    if let (
                        CfKind::Avg { equal, std_dev, .. },
                        CfKind::Avg { equal: old_eq, std_dev: old_dev, .. },
                    ) = (&mut kind, &cf.blocks[bi].rules[ri].kind) {
                        *equal = *old_eq;
                        *std_dev = *old_dev;
                    }
                    if let Some(want) = dxf_spec {
                        let idx = ensure_cf_dxf(cf, want);
                        kind.remap_dxf(&[idx]);
                    }
                    let updated = crate::data_dialogs_ui::update_cf_rule_group_in_sheet(
                        cf,
                        &members,
                        parsed_ranges,
                        kind,
                        stop_v,
                    );
                    if let Some(pos) = updated {
                        next_sel = Some(pos);
                        true
                    } else {
                        false
                    }
                }) {
                    crate::data_dialogs_ui::set_cf_manager_selected(ctx, sh_id, next_sel);
                    if self.net.is_none() {
                        self.status = tr(
                            "已更新条件格式规则",
                            "Updated conditional formatting rule",
                        )
                        .into();
                    }
                }
            } else {
                let sh_id = self.wb.sheet(self.sheet_idx).identity;
                let before_len = self.wb.sheet(self.sheet_idx).cf.blocks.len();
                if let Some(want) = dxf_spec {
                    self.add_cf_with_dxf_opts(parsed_ranges, want, kind, stop_v);
                } else {
                    self.add_cf_with_opts(parsed_ranges, kind, stop_v);
                }
                let after_len = self.wb.sheet(self.sheet_idx).cf.blocks.len();
                if after_len > before_len {
                    crate::data_dialogs_ui::set_cf_manager_selected(
                        ctx,
                        sh_id,
                        Some((after_len - 1, 0)),
                    );
                }
            }
            close = true;
        }
        if open && !close {
            self.dialogs.cell_sheet.cf_rule_dlg = Some(st);
        }
    }

    pub(crate) fn add_cf_with_dxf(&mut self, want: sheetcore::cf::Dxf, kind: CfKind) {
        let ranges = crate::data_dialogs_ui::coalesce_cf_ranges(&self.sel_rects());
        self.add_cf_with_dxf_opts(ranges, want, kind, false);
    }

    pub(crate) fn add_cf_with_dxf_opts(
        &mut self,
        ranges: Vec<(u32, u32, u32, u32)>,
        want: sheetcore::cf::Dxf,
        mut kind: CfKind,
        stop: bool,
    ) {
        if ranges.is_empty() {
            return;
        }
        if self.mutate_cf(crate::i18n::pick("添加条件格式", "Add Conditional Formatting"), |cf| {
            let idx = ensure_cf_dxf(cf, want);
            kind.remap_dxf(&[idx]);
            let next = cf
                .blocks
                .iter()
                .flat_map(|b| b.rules.iter().map(|r| r.priority))
                .max()
                .unwrap_or(0)
                + 1;
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges,
                rules: vec![sheetcore::cf::CfRule {
                    kind,
                    stop,
                    priority: next,
                }],
                ..Default::default()
            });
            true
        }) && self.net.is_none()
        {
            self.status = crate::i18n::pick("已添加条件格式", "Added conditional formatting").into();
        }
    }

    pub(crate) fn apply_cf_preset(&mut self, action: &str) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        match action {
            "CfDuplicate" => self.highlight_duplicates(),
            "CfUnique" => {
                self.add_cf_with_dxf(preset_cf_dxf(2, false, false), CfKind::Dup { unique: true, dxf: 0 });
            }
            "CfTop10" => {
                self.add_cf_with_dxf(preset_cf_dxf(0, false, false), CfKind::Top { top: true, n: 10, percent: false, dxf: 0 });
            }
            "CfTop10Pct" => {
                self.add_cf_with_dxf(preset_cf_dxf(0, false, false), CfKind::Top { top: true, n: 10, percent: true, dxf: 0 });
            }
            "CfBottom10" => {
                self.add_cf_with_dxf(preset_cf_dxf(0, false, false), CfKind::Top { top: false, n: 10, percent: false, dxf: 0 });
            }
            "CfBottom10Pct" => {
                self.add_cf_with_dxf(preset_cf_dxf(0, false, false), CfKind::Top { top: false, n: 10, percent: true, dxf: 0 });
            }
            "CfAboveAvg" => {
                self.add_cf_with_dxf(preset_cf_dxf(2, false, false), CfKind::Avg { above: true, equal: false, std_dev: 0, dxf: 0 });
            }
            "CfBelowAvg" => {
                self.add_cf_with_dxf(preset_cf_dxf(0, false, false), CfKind::Avg { above: false, equal: false, std_dev: 0, dxf: 0 });
            }
            "CfBarBlue" => self.add_cf_bar([99, 142, 198]),
            "CfBarGreen" => self.add_cf_bar([99, 190, 123]),
            "CfBarRed" => self.add_cf_bar([248, 105, 107]),
            "CfBarOrange" => self.add_cf_bar([255, 166, 76]),
            "CfBarPurple" => self.add_cf_bar([147, 112, 219]),
            "CfBarTeal" => self.add_cf_bar([45, 178, 160]),
            "CfScaleGYR" | "CfScaleRYG" => {
                let points = cf_scale_preset_points(u8::from(action == "CfScaleRYG"));
                self.add_cf_scale3(points[0].1, points[1].1, points[2].1);
            }
            "CfScaleBWR" => self.add_cf_scale3([93, 135, 202], [255, 255, 255], [248, 105, 107]),
            "CfScaleRWB" => self.add_cf_scale3([248, 105, 107], [255, 255, 255], [93, 135, 202]),
            "CfScaleGW" => self.add_cf_scale2([99, 190, 123], [255, 255, 255]),
            "CfScaleWG" => self.add_cf_scale2([255, 255, 255], [99, 190, 123]),
            "CfIconTraffic" => self.add_cf_iconset("3TrafficLights1", 3),
            "CfIcon3Arrows" => self.add_cf_iconset("3Arrows", 3),
            "CfIcon5Arrows" => self.add_cf_iconset("5Arrows", 5),
            "CfIcon3Flags" => self.add_cf_iconset("3Flags", 3),
            "CfIcon3Symbols" => self.add_cf_iconset("3Symbols", 3),
            "CfIcon4Rating" => self.add_cf_iconset("4Rating", 4),
            "CfIcon5Quarters" => self.add_cf_iconset("5Quarters", 5),
            "CfClearSel" => {
                let _ = self.clear_cf();
            }
            "CfClearSheet" => {
                let mut ran = false;
                if self.mutate_cf(
                    crate::i18n::pick("清除整表条件格式", "Clear Conditional Formatting from Sheet"),
                    |cf| {
                        ran = true;
                        if cf.blocks.is_empty() {
                            false
                        } else {
                            cf.blocks.clear();
                            true
                        }
                    },
                ) {
                    if self.net.is_none() {
                        self.status = crate::i18n::pick(
                            "已清除当前工作表的全部条件格式",
                            "Cleared all conditional formatting on this worksheet",
                        )
                        .into();
                    }
                } else if ran && self.wb.sheet(self.sheet_idx).cf.blocks.is_empty() {
                    self.status = crate::i18n::pick(
                        "当前工作表没有条件格式",
                        "No conditional formatting on this worksheet",
                    )
                    .into();
                }
            }
            _ => {}
        }
    }

    fn add_cf_bar(&mut self, color: [u8; 3]) {
        self.add_cf(CfKind::bar_default(color, Cfvo::min(), Cfvo::max()));
    }

    fn add_cf_scale3(&mut self, c_min: [u8; 3], c_mid: [u8; 3], c_max: [u8; 3]) {
        self.add_cf(CfKind::Scale {
            points: vec![
                (Cfvo::min(), c_min),
                (Cfvo::new(CfvoKind::Percentile, 50.0), c_mid),
                (Cfvo::max(), c_max),
            ],
        });
    }

    fn add_cf_scale2(&mut self, c_min: [u8; 3], c_max: [u8; 3]) {
        self.add_cf(CfKind::Scale {
            points: vec![(Cfvo::min(), c_min), (Cfvo::max(), c_max)],
        });
    }

    fn add_cf_iconset(&mut self, set: &str, levels: usize) {
        let mut th = vec![Cfvo::min()];
        for i in 1..levels {
            th.push(Cfvo::new(CfvoKind::Percent, (i as f64) * 100.0 / levels as f64));
        }
        self.add_cf(CfKind::IconSet {
            set: set.into(),
            reverse: false,
            thresholds: th,
            show_value: true,
        });
    }

    // ========================================================================
    //  套用表格格式（多配色主题） + 18 种 WPS 单元格样式
    // ========================================================================

    pub(crate) fn apply_table_theme(&mut self, theme: &str) {
        if self.waiting_for_shared_snapshot() {
            return;
        }
        let existing = self.table_at_sel();
        let (table_name, range) = if let Some(t) = existing {
            (Some(t.name), t.range)
        } else {
            let (r1, c1, r2, c2) = self.sel_rect();
            if r1 == r2 && c1 == c2 {
                let reg = sheetcore::sort_filter::current_region(
                    self.wb.sheet(self.sheet_idx),
                    r1,
                    c1,
                );
                if reg.2 > reg.0
                    && reg.3 > reg.1
                    && !self.rect_sel_blocked((reg.0, reg.1), (reg.2, reg.3))
                {
                    self.sel = (reg.0, reg.1);
                    self.sel_end = (reg.2, reg.3);
                }
            }
            let raw = self.sel_rect();
            let rect = self
                .clamp_rect_to_used(raw)
                .unwrap_or((raw.0, raw.1, raw.2.min(raw.0 + 1), raw.3.min(raw.1 + 1)));
            (None, rect)
        };
        let (style_name, style_label) = match theme {
            "TableThemeGreen" => ("TableStyleMedium7", crate::i18n::pick("中度清新绿", "Medium Green")),
            "TableThemeOrange" => ("TableStyleMedium3", crate::i18n::pick("中度活力橙", "Medium Orange")),
            "TableThemeGray" => ("TableStyleMedium1", crate::i18n::pick("中度经典灰", "Medium Gray")),
            "TableThemeNavy" => ("TableStyleMedium9", crate::i18n::pick("中度深海蓝", "Medium Navy")),
            "TableThemeForest" => ("TableStyleDark4", crate::i18n::pick("深色森林绿", "Dark Forest Green")),
            _ => ("TableStyleMedium2", crate::i18n::pick("中度商务蓝", "Medium Blue")),
        };
        let si = self.sheet_idx;
        if let Ok(true) =
            self.execute_table_intent(sheetcore::table_sync::TableIntent::ApplyTheme {
                sheet: si,
                table_name,
                range,
                style_name: style_name.to_string(),
            })
        {
            self.status = if crate::i18n::is_en() {
                format!("Applied table style ({style_label})")
            } else {
                format!("已套用表格样式（{style_label}）")
            };
        }
    }

    pub(crate) fn apply_wps_cell_style(&mut self, id: &str) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        match id {
            "StyleNormal" => self.apply_style_preset("normal"),
            "StyleTitle" => self.apply_style_preset("title"),
            "StyleHeading" => self.apply_style_preset("heading"),
            "StyleGood" => self.apply_style_preset("good"),
            "StyleBad" => self.apply_style_preset("bad"),
            "StyleNeutral" => self.apply_style(|s| {
                s.bold = false;
                s.color = [156, 101, 0];
                s.fill = Some([255, 235, 156]);
            }),
            "StyleInput" => self.apply_style(|s| {
                s.bold = false;
                s.color = [63, 63, 118];
                s.fill = Some([255, 204, 153]);
                s.set_all_borders(1, [127, 127, 127]);
            }),
            "StyleOutput" => self.apply_style(|s| {
                s.bold = true;
                s.color = [63, 63, 63];
                s.fill = Some([242, 242, 242]);
                s.set_all_borders(1, [63, 63, 63]);
            }),
            "StyleCalc" => self.apply_style(|s| {
                s.bold = true;
                s.color = [250, 125, 0];
                s.fill = Some([242, 242, 242]);
                s.set_all_borders(1, [127, 127, 127]);
            }),
            "StyleWarning" => self.apply_style(|s| {
                s.color = [255, 0, 0];
            }),
            "StyleNote" => self.apply_style(|s| {
                s.italic = true;
                s.color = [127, 127, 127];
            }),
            "StyleH1" => self.apply_style(|s| {
                s.bold = true;
                s.size = 15.0;
                s.color = [31, 78, 121];
                s.border[BorderSide::Bottom.idx()] = sheetcore::style::Border {
                    style: 2,
                    color: [68, 114, 196],
                };
            }),
            "StyleH2" => self.apply_style(|s| {
                s.bold = true;
                s.size = 13.0;
                s.color = [31, 78, 121];
                s.border[BorderSide::Bottom.idx()] = sheetcore::style::Border {
                    style: 2,
                    color: [142, 169, 219],
                };
            }),
            "StyleH3" => self.apply_style(|s| {
                s.bold = true;
                s.size = 11.0;
                s.color = [31, 78, 121];
                s.border[BorderSide::Bottom.idx()] = sheetcore::style::Border {
                    style: 1,
                    color: [142, 169, 219],
                };
            }),
            "StyleTotal" => self.apply_style(|s| {
                s.bold = true;
                s.color = [0, 0, 0];
                s.border[BorderSide::Top.idx()] = sheetcore::style::Border {
                    style: 1,
                    color: [68, 114, 196],
                };
                s.border[BorderSide::Bottom.idx()] = sheetcore::style::Border {
                    style: 4,
                    color: [68, 114, 196],
                };
            }),
            "StyleAccentBlue20" => self.apply_style(|s| {
                s.fill = Some([217, 225, 242]);
                s.color = [0, 0, 0];
            }),
            "StyleAccentGreen20" => self.apply_style(|s| {
                s.fill = Some([226, 239, 218]);
                s.color = [0, 0, 0];
            }),
            "StyleAccentOrange20" => self.apply_style(|s| {
                s.fill = Some([252, 228, 214]);
                s.color = [0, 0, 0];
            }),
            "StyleComma0" => self.apply_style(|s| s.format = "#,##0".into()),
            "StyleCurrency0" => self.apply_style(|s| s.format = "¥#,##0".into()),
            _ => {}
        }
    }

    // ========================================================================
    //  清除 / 删除 / 格式 / 图表 / 符号 / 数据验证补充动作
    // ========================================================================

    #[inline]
    fn extra_selection_pred_base_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let sh = self.wb.sheet(self.sheet_idx);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sh.identity.hash(&mut h);
        self.doc_uid.hash(&mut h);
        self.workspace.wb_epoch.hash(&mut h);
        self.doc_gen.hash(&mut h);
        self.sel.hash(&mut h);
        self.sel_end.hash(&mut h);
        self.doc.view.extra_sel_rev.hash(&mut h);
        self.doc.view.extra_sel.len().hash(&mut h);
        h.finish()
    }

    pub(crate) fn selection_has_dv(&self) -> bool {
        use std::hash::{Hash, Hasher};
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.dv.is_empty() {
            return false;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.extra_selection_pred_base_hash().hash(&mut h);
        sh.dv.len().hash(&mut h);
        (sh.dv.as_ptr() as usize).hash(&mut h);
        if let Some(first) = sh.dv.first() {
            first.ranges.len().hash(&mut h);
            first.ranges.first().hash(&mut h);
        }
        if let Some(last) = sh.dv.last() {
            last.ranges.len().hash(&mut h);
            last.ranges.last().hash(&mut h);
        }
        let key = h.finish();
        if let Some((prev, val)) = self.caches.cf_inputs.extra_selection_preds.borrow().has_dv
            && prev == key
        {
            return val;
        }
        let idx = self.selection_index();
        let found = sh.dv.iter().any(|d| {
            d.ranges
                .iter()
                .any(|&(a, b, c, d2)| idx.overlaps_rect(a, b, c, d2))
        });
        self.caches.cf_inputs.extra_selection_preds.borrow_mut().has_dv = Some((key, found));
        found
    }

    pub(crate) fn selection_has_hyperlink(&self) -> bool {
        use std::hash::{Hash, Hasher};
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.hyperlinks.is_empty() {
            return false;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.extra_selection_pred_base_hash().hash(&mut h);
        sh.hyperlinks.len().hash(&mut h);
        sh.merges_revision().hash(&mut h);
        let key = h.finish();
        if let Some((prev, val)) = self.caches.cf_inputs.extra_selection_preds.borrow().has_hyperlink
            && prev == key
        {
            return val;
        }
        let idx = self.selection_index();
        let found = sh.hyperlinks.iter().any(|(&pos, link)| {
            let (lr1, lc1, lr2, lc2) = link.rect(pos);
            idx.overlaps_rect(lr1, lc1, lr2, lc2)
        });
        self.caches.cf_inputs.extra_selection_preds.borrow_mut().has_hyperlink = Some((key, found));
        found
    }

    pub(crate) fn selection_has_pictures_or_textboxes(&self) -> bool {
        use std::hash::{Hash, Hasher};
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.pictures.is_empty() && sh.textboxes.is_empty() {
            return false;
        }
        if self.doc.view.extra_sel.is_empty() {
            let (r1, c1, r2, c2) = self.sel_rect();
            if r1 == r2 && c1 == c2 {
                return true;
            }
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.extra_selection_pred_base_hash().hash(&mut h);
        sh.pictures.len().hash(&mut h);
        (sh.pictures.as_ptr() as usize).hash(&mut h);
        sh.textboxes.len().hash(&mut h);
        (sh.textboxes.as_ptr() as usize).hash(&mut h);
        let key = h.finish();
        if let Some((prev, val)) = self.caches.cf_inputs.extra_selection_preds.borrow().has_objects
            && prev == key
        {
            return val;
        }
        let idx = self.selection_index();
        let found = sh.pictures
            .iter()
            .map(|p| p.covered_cells())
            .chain(sh.textboxes.iter().map(|tb| tb.covered_cells()))
            .any(|(r1, c1, r2, c2)| idx.overlaps_rect(r1, c1, r2, c2));
        self.caches.cf_inputs.extra_selection_preds.borrow_mut().has_objects = Some((key, found));
        found
    }

    pub(crate) fn clear_comments_in_sel(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        self.delete_comments_in_selection("清除批注");
    }

    pub(crate) fn clear_hyperlinks_in_sel(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let si = self.sheet_idx;
        let idx = self.selection_index();
        if self
            .excluded_pivot_rects_on_sheet(si)
            .into_iter()
            .any(|(pr1, pc1, pr2, pc2)| idx.overlaps_rect(pr1, pc1, pr2, pc2))
        {
            self.status = "不能直接修改数据透视表区域的超链接".into();
            return;
        }
        let mut matched: Vec<((u32, u32), sheetcore::hyperlinks::Hyperlink)> = {
            let sh = self.wb.sheet(si);
            if sh.hyperlinks.is_empty() {
                Vec::new()
            } else {
                sh.hyperlinks
                    .iter()
                    .filter_map(|(&pos, link)| {
                        let (lr1, lc1, lr2, lc2) = link.rect(pos);
                        idx.overlaps_rect(lr1, lc1, lr2, lc2)
                            .then(|| (pos, link.clone()))
                    })
                    .collect()
            }
        };
        if matched.is_empty() {
            self.status = "所选区域没有超链接".into();
            return;
        }
        matched.sort_by_key(|(pos, _)| *pos);
        let gate: Vec<(u32, u32)> = matched.iter().map(|&(pos, _)| pos).collect();
        if self.prot_denied(sheetcore::protection::ProtOp::InsertHyperlinks, "清除超链接") {
            return;
        }
        if !self.write_preflight(&gate, "清除超链接") {
            return;
        }
        let mut meta_changes = Vec::with_capacity(matched.len());
        let mut sync_kinds = Vec::with_capacity(matched.len());
        {
            let sh = self.wb.sheet_mut(si);
            for (pos, old_link) in matched {
                if sh.hyperlinks.remove(&pos).is_some() {
                    sh.hyperlinks_dirty = true;
                    meta_changes.push((pos, Some(old_link), None));
                    sync_kinds.push((
                        si,
                        sheetcore::sync::SheetMetaKind::Hyperlink {
                            row: pos.0,
                            col: pos.1,
                            target: None,
                            tooltip: String::new(),
                        },
                    ));
                }
            }
        }
        let removed = meta_changes.len();
        if removed > 0 {
            self.commit_meta_tx(
                "清除超链接",
                (si, self.sel.0, self.sel.1),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    hyperlinks: meta_changes,
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                sync_kinds,
            );
            self.status = format!("已清除 {removed} 个超链接");
        } else {
            self.status = "所选区域没有超链接".into();
        }
    }

    /// 清除数据(保留公式)：仅清空选区可见的非公式常量单元格，保留所有公式与单元格格式。
    pub(crate) fn clear_data_keep_formulas(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let rects = self.visible_rects_for_filter(&self.sel_rects());
        if rects.is_empty() {
            self.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
            return;
        }
        let si = self.sheet_idx;
        if rects.iter().any(|&r| self.rect_overlaps_any_pivot(si, r)) {
            self.status = "不能直接清除数据透视表的局部内容".into();
            return;
        }
        let mut keys: Vec<(u32, u32)> = Vec::new();
        {
            let sh = self.wb.sheet(si);
            for &rect in &rects {
                for (cr, cell) in sh.iter_rect(rect) {
                    if cell.formula.is_none() && !cell.is_blank() && !sh.spilled.contains(&cr) {
                        keys.push((cr.row, cr.col));
                    }
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        if keys.is_empty() {
            self.status = "选区内没有可清除的非公式数据".into();
            return;
        }
        let writes = keys.into_iter()
            .map(|(row, col)| sheetcore::tx::CellWrite::cell(row, col, Cell::default()))
            .collect();
        let intent = sheetcore::tx::CellBatchIntent::new(si, writes);
        let focus = (si, self.sel.0, self.sel.1);
        if let Ok(result) = self.execute_cell_batch_edit(intent, "清除数据(保留公式)", focus) {
            let cleared = result.effects.revision_deltas.len();
            self.status = if cleared > 0 {
                format!("已清除 {cleared} 个数据单元格（保留公式）")
            } else {
                "选区内没有可清除的非公式数据".into()
            };
        }
    }

    /// 清除公式(仅保留值)：将选区可见的公式单元格转为当前计算结果的静态值，保留格式。
    pub(crate) fn clear_formulas_keep_values(&mut self) {
        if !self.finish_edit_for_selection_command() || !self.current_values_ready() {
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let rects = self.visible_rects_for_filter(&self.sel_rects());
        if rects.is_empty() {
            self.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
            return;
        }
        let si = self.sheet_idx;
        if rects.iter().any(|&r| self.rect_overlaps_any_pivot(si, r)) {
            self.status = "不能直接修改数据透视表的局部内容".into();
            return;
        }
        let mut updates: std::collections::BTreeMap<(u32, u32), Value> =
            std::collections::BTreeMap::new();
        let mut formula_count = 0usize;
        {
            let sh = self.wb.sheet(si);
            let mut spill_boxes: Vec<(u32, u32, u32, u32)> = Vec::new();
            for &rect in &rects {
                for (cr, cell) in sh.iter_rect(rect) {
                    if cell.formula.is_some() {
                        if updates.insert((cr.row, cr.col), cell.value.clone()).is_none() {
                            formula_count += 1;
                        }
                        if let Some(&(rows, cols)) = sh.spill_shapes.get(&cr) {
                            if rows > 0 && cols > 0 {
                                spill_boxes.push((
                                    cr.row,
                                    cr.col,
                                    cr.row.saturating_add(rows - 1),
                                    cr.col.saturating_add(cols - 1),
                                ));
                            }
                        }
                    }
                }
            }
            // 若选区同时覆盖了被转静态值的动态数组溢出区，一并固化其缓存值以免重算清空
            for sb in spill_boxes {
                for (cr, cell) in sh.iter_rect(sb) {
                    if sh.spilled.contains(&cr)
                        && rects.iter().any(|&(r1, c1, r2, c2)| {
                            cr.row >= r1 && cr.row <= r2 && cr.col >= c1 && cr.col <= c2
                        })
                    {
                        updates.entry((cr.row, cr.col)).or_insert_with(|| cell.value.clone());
                    }
                }
            }
        }
        if updates.is_empty() {
            self.status = "选区内没有包含公式的单元格".into();
            return;
        }
        let keys: Vec<(u32, u32)> = updates.keys().copied().collect();
        if !self.write_preflight(&keys, "清除公式(仅保留值)") {
            return;
        }
        let before = sheetcore::undo::capture(self.wb.sheet(si), si, &keys);
        {
            let sh = self.wb.sheet_mut(si);
            for ((r, c), val) in updates {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: val,
                        formula: None,
                    },
                );
            }
        }
        let deltas = sheetcore::undo::finish(before, self.wb.sheet(si));
        if !deltas.is_empty() {
            let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
            self.record_deltas("清除公式(仅保留值)", deltas);
            let keys3: Vec<(usize, u32, u32)> = keys.iter().map(|&(r, c)| (si, r, c)).collect();
            self.recalc_and_broadcast(&keys3);
            self.status = format!("已将 {formula_count} 个公式转为静态值");
        } else {
            self.status = "选区内没有包含公式的单元格".into();
        }
    }

    /// 清除错误值：清空选区可见区域内计算结果为错误值（如 #DIV/0!、#N/A、#VALUE!）的单元格，保留格式。
    pub(crate) fn clear_errors_in_sel(&mut self) {
        if !self.finish_edit_for_selection_command() || !self.current_values_ready() {
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let rects = self.visible_rects_for_filter(&self.sel_rects());
        if rects.is_empty() {
            self.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
            return;
        }
        let si = self.sheet_idx;
        if rects.iter().any(|&r| self.rect_overlaps_any_pivot(si, r)) {
            self.status = "不能直接清除数据透视表的局部内容".into();
            return;
        }
        let mut keys: Vec<(u32, u32)> = Vec::new();
        {
            let sh = self.wb.sheet(si);
            for &rect in &rects {
                for (cr, cell) in sh.iter_rect(rect) {
                    if matches!(cell.value, Value::Error(_)) && !sh.spilled.contains(&cr) {
                        keys.push((cr.row, cr.col));
                    }
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        if keys.is_empty() {
            self.status = "选区内没有错误值单元格".into();
            return;
        }
        if !self.write_preflight(&keys, "清除错误值") {
            return;
        }
        let before = sheetcore::undo::capture(self.wb.sheet(si), si, &keys);
        {
            let sh = self.wb.sheet_mut(si);
            for &(r, c) in &keys {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: None,
                    },
                );
            }
        }
        let deltas = sheetcore::undo::finish(before, self.wb.sheet(si));
        let cleared = deltas.len();
        if cleared > 0 {
            let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
            self.record_deltas("清除错误值", deltas);
            let keys3: Vec<(usize, u32, u32)> = keys.iter().map(|&(r, c)| (si, r, c)).collect();
            self.recalc_and_broadcast(&keys3);
            self.status = format!("已清除 {cleared} 个错误值单元格");
        } else {
            self.status = "选区内没有错误值单元格".into();
        }
    }

    /// 删除空行：扫描选区（单格选区自动扫描当前表数据区 0..=末行），删除无数据的整空行。
    /// 自动保留筛选隐藏行、跨行合并单元格涉及行以及透视表区域，单人模式下合并为单步 Undo。
    pub(crate) fn delete_empty_rows_in_sel(&mut self) {
        if self.edit_blocked() {
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::DeleteRows, "删除空行") {
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        let idx = self.sheet_idx;
        let Some((_, _, used_r2, _)) = self.wb.sheet(idx).used_bounds() else {
            self.status = "当前工作表没有数据，无需删除空行".into();
            return;
        };
        let rects = self.sel_rects();
        let mut scan_ranges = if matches!(rects.as_slice(), [(r1, c1, r2, c2)] if r1 == r2 && c1 == c2) {
            vec![(0, used_r2)]
        } else {
            crate::ctx_menu_ops::selected_axis_intervals(&rects, false)
                .into_iter()
                .filter_map(|(lo, hi)| (lo <= used_r2).then_some((lo, hi.min(used_r2))))
                .collect()
        };
        if scan_ranges.is_empty() {
            self.status = "所选范围内没有可删除的空行".into();
            return;
        }
        let max_scan_r = scan_ranges.iter().map(|&(_, hi)| hi).max().unwrap_or(0);
        let intervals: Vec<(u32, u32)> = {
            let sh = self.wb.sheet(idx);
            let mut occupied = std::collections::HashSet::<u32>::new();
            for (cr, cell) in sh.iter() {
                if cr.row <= max_scan_r && (cell.formula.is_some() || !cell.is_blank()) {
                    occupied.insert(cr.row);
                }
            }
            // 批注、回复和超链接可以独立于单元格值存在。
            occupied.extend(sh.notes.keys().chain(sh.threads.keys())
                .map(|k| k.row).filter(|&v| v <= max_scan_r));
            occupied.extend(sh.hyperlinks.keys().map(|k| k.0).filter(|&v| v <= max_scan_r));
            // 保护跨行合并单元格，避免删除中间空行破坏纵向合并结构
            for &(mr1, _, mr2, _) in &sh.merges {
                if mr2 > mr1 && mr1 <= max_scan_r {
                    for r in mr1..=mr2.min(max_scan_r) {
                        occupied.insert(r);
                    }
                }
            }
            // 保护透视表区域行
            for p in &self.wb.pivots {
                if p.target_sheet == idx && p.rect.0 <= max_scan_r {
                    for r in p.rect.0..=p.rect.2.min(max_scan_r) {
                        occupied.insert(r);
                    }
                }
            }
            let sid = sh.identity;
            for ep in &self.wb.external_pivots {
                if ep.sheet_id == sid && ep.rect.0 <= max_scan_r {
                    for r in ep.rect.0..=ep.rect.2.min(max_scan_r) {
                        occupied.insert(r);
                    }
                }
            }
            let mut out: Vec<(u32, u32)> = Vec::new();
            for (lo, hi) in scan_ranges.drain(..) {
                let mut cur: Option<(u32, u32)> = None;
                for r in lo..=hi {
                    let is_empty = !occupied.contains(&r) && !sh.hidden_rows.contains(&r);
                    if is_empty {
                        match &mut cur {
                            Some((_, end)) => *end = r,
                            None => cur = Some((r, r)),
                        }
                    } else if let Some(iv) = cur.take() {
                        out.push(iv);
                    }
                }
                if let Some(iv) = cur.take() {
                    out.push(iv);
                }
            }
            out
        };
        if intervals.is_empty() {
            self.status = "所选范围内没有可删除的空行".into();
            return;
        }
        let total_deleted: u32 = intervals.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        if intervals.len() == 1 {
            let (lo, hi) = intervals[0];
            let gen_before = self.doc_gen;
            self.structural(sheetcore::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            });
            if self.doc_gen != gen_before {
                if self.net.is_some() {
                    self.set_status_info(format!(
                        "已删除 {total_deleted} 个空行（协作期间不支持结构撤销）"
                    ));
                } else {
                    self.set_status_info(format!("已删除 {total_deleted} 个空行（可 Ctrl+Z 撤销）"));
                }
            }
            return;
        }
        for &(lo, hi) in &intervals {
            let op = sheetcore::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            };
            if let Some((holder, r, c)) = self.structural_lease_conflict(idx, &op) {
                self.status = format!(
                    "{holder} 正在编辑受影响区域的 {}，请待其完成后再删除空行",
                    cell_name(r, c)
                );
                return;
            }
        }
        let pivots_before = self.wb.pivots.len();
        let label = format!("删除 {total_deleted} 个空行");
        match self.execute_delete_row_intervals(idx, intervals, label) {
            Ok(true) => {
                let removed_pivots = pivots_before.saturating_sub(self.wb.pivots.len());
                self.status = format!("已删除 {total_deleted} 个空行（可 Ctrl+Z 撤销）");
                if removed_pivots > 0 {
                    self.status.push_str(&format!(
                        "；已移除 {removed_pivots} 个源区域被删除的透视表定义"
                    ));
                }
            }
            Ok(false) => {}
            Err(msg) => {
                self.status = msg;
            }
        }
    }

    /// 删除空列：扫描选区（单列或单格选区自动扫描当前表数据区 0..=末列），删除无数据的整空列。
    /// 自动保留跨列合并单元格涉及列及透视表区域列，单人模式下合并为单步 Undo。
    pub(crate) fn delete_empty_cols_in_sel(&mut self) {
        if self.edit_blocked() {
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::DeleteColumns, "删除空列") {
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        let idx = self.sheet_idx;
        let Some((_, _, _, used_c2)) = self.wb.sheet(idx).used_bounds() else {
            self.status = "当前工作表没有数据，无需删除空列".into();
            return;
        };
        let rects = self.sel_rects();
        let scan_ranges = if matches!(rects.as_slice(), [(_, c1, _, c2)] if c1 == c2) {
            vec![(0, used_c2)]
        } else {
            crate::ctx_menu_ops::selected_axis_intervals(&rects, true)
                .into_iter()
                .filter_map(|(lo, hi)| (lo <= used_c2).then_some((lo, hi.min(used_c2))))
                .collect()
        };
        if scan_ranges.is_empty() {
            self.status = "所选范围内没有可删除的空列".into();
            return;
        }
        let max_scan_c = scan_ranges.iter().map(|&(_, hi)| hi).max().unwrap_or(0);
        let intervals: Vec<(u32, u32)> = {
            let sh = self.wb.sheet(idx);
            let mut occupied = std::collections::HashSet::<u32>::new();
            for (cr, cell) in sh.iter() {
                if cr.col <= max_scan_c && (cell.formula.is_some() || !cell.is_blank()) {
                    occupied.insert(cr.col);
                }
            }
            // 批注、回复和超链接可以独立于单元格值存在。
            occupied.extend(sh.notes.keys().chain(sh.threads.keys())
                .map(|k| k.col).filter(|&v| v <= max_scan_c));
            occupied.extend(sh.hyperlinks.keys().map(|k| k.1).filter(|&v| v <= max_scan_c));
            // 保护跨列合并单元格，避免删除中间空列破坏横向合并结构
            for &(_, mc1, _, mc2) in &sh.merges {
                if mc2 > mc1 && mc1 <= max_scan_c {
                    for c in mc1..=mc2.min(max_scan_c) {
                        occupied.insert(c);
                    }
                }
            }
            // 保护透视表区域列
            for p in &self.wb.pivots {
                if p.target_sheet == idx && p.rect.1 <= max_scan_c {
                    for c in p.rect.1..=p.rect.3.min(max_scan_c) {
                        occupied.insert(c);
                    }
                }
            }
            let sid = sh.identity;
            for ep in &self.wb.external_pivots {
                if ep.sheet_id == sid && ep.rect.1 <= max_scan_c {
                    for c in ep.rect.1..=ep.rect.3.min(max_scan_c) {
                        occupied.insert(c);
                    }
                }
            }
            let mut out: Vec<(u32, u32)> = Vec::new();
            for (lo, hi) in scan_ranges {
                let mut cur: Option<(u32, u32)> = None;
                for c in lo..=hi {
                    if !occupied.contains(&c) {
                        match &mut cur {
                            Some((_, end)) => *end = c,
                            None => cur = Some((c, c)),
                        }
                    } else if let Some(iv) = cur.take() {
                        out.push(iv);
                    }
                }
                if let Some(iv) = cur.take() {
                    out.push(iv);
                }
            }
            out
        };
        if intervals.is_empty() {
            self.status = "所选范围内没有可删除的空列".into();
            return;
        }
        let total_deleted: u32 = intervals.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        let gen_before = self.doc_gen;
        crate::structural_ops::delete_axis_intervals(self, true, intervals);
        if self.doc_gen != gen_before {
            if self.net.is_some() {
                self.set_status_info(format!(
                    "已删除 {total_deleted} 个空列（协作期间不支持结构撤销）"
                ));
            } else {
                self.set_status_info(format!("已删除 {total_deleted} 个空列（可 Ctrl+Z 撤销）"));
            }
        }
    }

    /// 删除图片及文本框：多格选区删除与选区重叠的对象，单格选区删除当前工作表全部图片与文本框（单步可撤销）。
    pub(crate) fn delete_pictures_and_textboxes_in_sel(&mut self) {
        if !self.object_edit_allowed("删除图片及文本框") {
            return;
        }
        let si = self.sheet_idx;
        let rects = self.sel_rects();
        let all_sheet = rects.len() == 1 && rects[0].0 == rects[0].2 && rects[0].1 == rects[0].3;
        let overlaps = |(or1, oc1, or2, oc2): (u32, u32, u32, u32)| -> bool {
            all_sheet
                || rects
                    .iter()
                    .any(|&(r1, c1, r2, c2)| or1 <= r2 && or2 >= r1 && oc1 <= c2 && oc2 >= c1)
        };
        let before_pics = self.wb.sheet(si).pictures.clone();
        let before_tbs = self.wb.sheet(si).textboxes.clone();
        let removed_pic_indices: Vec<usize> = before_pics
            .iter()
            .enumerate()
            .filter_map(|(i, p)| overlaps(p.covered_cells()).then_some(i))
            .collect();
        let removed_tb_indices: Vec<usize> = before_tbs
            .iter()
            .enumerate()
            .filter_map(|(i, tb)| overlaps(tb.covered_cells()).then_some(i))
            .collect();
        if removed_pic_indices.is_empty() && removed_tb_indices.is_empty() {
            self.status = "所选区域没有图片或文本框".into();
            return;
        }
        if self.net.is_some() {
            let mut after_pics = before_pics;
            let mut after_tbs = before_tbs;
            let mut after_charts = self.wb.sheet(si).charts.to_vec();
            if !removed_pic_indices.is_empty() {
                for chart in &mut after_charts {
                    let old = chart.picture_depth;
                    if old != usize::MAX {
                        let dec = removed_pic_indices.iter().filter(|&&i| i < old).count();
                        if dec > 0 {
                            chart.picture_depth = old - dec;
                        }
                    }
                }
                for &i in removed_pic_indices.iter().rev() {
                    after_pics.remove(i);
                }
            }
            let depths = sheetcore::canvas_sync::compute_chart_depth_changes(
                self.wb.sheet(si).charts.as_slice(),
                &after_charts,
            );
            for &i in removed_tb_indices.iter().rev() {
                after_tbs.remove(i);
            }
            match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures_and_textboxes(
                &self.wb,
                si,
                &after_pics,
                depths,
                &after_tbs,
                "删除图片及文本框",
            ) {
                Ok(patch) => match self.submit_canvas_objects_in_room(patch) {
                    Ok(_) => {
                        self.status = match (removed_pic_indices.len(), removed_tb_indices.len()) {
                            (p, 0) => format!("已删除 {p} 张图片（可撤销）"),
                            (0, t) => format!("已删除 {t} 个文本框（可撤销）"),
                            (p, t) => format!("已删除 {p} 张图片和 {t} 个文本框（可撤销）"),
                        };
                    }
                    Err(err) => self.set_status_warn(err),
                },
                Err(err) => self.set_status_warn(err.message()),
            }
            return;
        }
        let mut chart_depths = Vec::new();
        {
            let sh = self.wb.sheet_mut(si);
            if !removed_pic_indices.is_empty() {
                for chart in &mut sh.charts {
                    let old = chart.picture_depth;
                    if old != usize::MAX {
                        let dec = removed_pic_indices.iter().filter(|&&i| i < old).count();
                        if dec > 0 {
                            chart.picture_depth = old - dec;
                            chart_depths.push((chart.uid.raw(), old, chart.picture_depth));
                        }
                    }
                }
                sh.charts_dirty |= !chart_depths.is_empty();
                for &i in removed_pic_indices.iter().rev() {
                    sh.pictures.remove(i);
                }
                sh.pictures_dirty = true;
            }
            if !removed_tb_indices.is_empty() {
                for &i in removed_tb_indices.iter().rev() {
                    sh.textboxes.remove(i);
                }
                sh.textboxes_dirty = true;
            }
        }
        if !removed_pic_indices.is_empty() {
            if self.interaction.selected_picture().is_some() {
                self.clear_canvas_focus();
            }
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
        if !removed_tb_indices.is_empty() {
            if self.interaction.selected_shape().is_some() {
                self.clear_canvas_focus();
            }
            self.dialogs.collab_chart_app.tb_dlg = None;
        }
        let after_pics = self.wb.sheet(si).pictures.clone();
        let after_tbs = self.wb.sheet(si).textboxes.clone();
        let pic_edit = (!removed_pic_indices.is_empty()).then(|| sheetcore::undo::PictureEdit {
            sheet: si,
            before: before_pics,
            after: after_pics,
            chart_depths,
        });
        let shape_edit = (!removed_tb_indices.is_empty()).then(|| sheetcore::undo::ShapeEdit {
            sheet: si,
            before: before_tbs,
            after: after_tbs,
        });
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "删除图片及文本框".into(),
                merges: None,
                deltas: Vec::new(),
                focus: (si, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: pic_edit,
                shapes: shape_edit,
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        self.status = match (removed_pic_indices.len(), removed_tb_indices.len()) {
            (p, 0) => format!("已删除 {p} 张图片（可撤销）"),
            (0, t) => format!("已删除 {t} 个文本框（可撤销）"),
            (p, t) => format!("已删除 {p} 张图片和 {t} 个文本框（可撤销）"),
        };
    }

    pub(crate) fn insert_chart_of_kind(&mut self, kind: ChartKind) {
        self.open_chart_create_wizard(Some(kind));
    }

    pub(crate) fn insert_quick_symbol(&mut self, ch: char) {
        if self.editing.is_none() {
            let (r, c) = self.sel;
            let has_formula = self.wb.sheet(self.sheet_idx).formula_of(r, c).is_some();
            if has_formula && self.wb.is_formula_hidden(self.sheet_idx, r, c) {
                // 编辑框看不到隐藏的公式，直接提交会用符号把它整个换掉。
                self.status = "工作表受保护：此单元格的公式已隐藏，不能插入符号".into();
                return;
            }
        }
        self.insert_symbol(ch);
        if self.editing.is_none() {
            return;
        }
        if self.commit_edit(None) {
            self.status = format!("已插入符号 {ch}");
        }
    }

    pub(crate) fn clear_dv_in_sel(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let rects = self.sel_rects();
        if !self.can_paste_validations(true) {
            return;
        }
        let _prev_status = std::mem::take(&mut self.status);
        if self.clear_validation_rects(&rects) {
            if self.status.is_empty() {
                self.status = "已清除所选范围的数据验证".into();
            }
        } else if self.status.is_empty() {
            self.status = "所选范围没有数据验证".into();
        }
    }
}

fn advance_months_serial(base_serial: f64, delta_months: i64) -> f64 {
    // Excel 1900 epoch: serial 0 = 1899-12-30 (day_num offset from Unix 1970-01-01 = -25569)
    let serial_i = base_serial.round() as i64;
    let unix_days = serial_i - 25569;
    // Civil date from unix_days (Howard Hinnant algorithm)
    let z = unix_days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }

    let total_m = (y * 12 + (m - 1)) + delta_months;
    let ny = total_m.div_euclid(12);
    let nm = total_m.rem_euclid(12) + 1;
    let is_leap = (ny % 4 == 0 && ny % 100 != 0) || ny % 400 == 0;
    let max_d = match nm {
        2 => if is_leap { 29 } else { 28 },
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    let nd = d.min(max_d);

    let cy = ny - if nm <= 2 { 1 } else { 0 };
    let cera = cy.div_euclid(400);
    let cyoe = cy.rem_euclid(400);
    let cmp = nm + if nm > 2 { -3 } else { 9 };
    let cdoy = (153 * cmp + 2) / 5 + nd - 1;
    let cdoe = cyoe * 365 + cyoe / 4 - cyoe / 100 + cdoy;
    let new_unix_days = cera * 146097 + cdoe - 719468;
    (new_unix_days + 25569) as f64
}

/// Join vertically adjacent hits that share the same column span, then order by row/column so
/// the active cell lands on the top-left hit. Keeps the rects disjoint when they already are.
fn coalesce_special_rects(mut rects: Vec<GotoRect>) -> Vec<GotoRect> {
    rects.sort_unstable_by_key(|&(r1, c1, r2, c2)| (c1, c2, r1, r2));
    let mut out: Vec<GotoRect> = Vec::with_capacity(rects.len());
    for rect in rects {
        if let Some(last) = out.last_mut() {
            if last.1 == rect.1 && last.3 == rect.3 && last.2.saturating_add(1) >= rect.0 {
                last.2 = last.2.max(rect.2);
                continue;
            }
        }
        out.push(rect);
    }
    out.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, c1, r2, c2));
    out
}

/// Disjoint union of possibly overlapping rects (multi-condition Go To Special), via a row
/// sweep: rows are cut at every rect edge, each band's covering column intervals are merged,
/// and vertically adjacent bands with identical spans are joined. Cost is
/// `O(E log E + Σ band·active)` with no pairwise subtraction blow-up, so thousands of blank
/// fragments unioned with a large visible / validation range stay cheap.
fn union_disjoint_rects(raw: Vec<GotoRect>) -> Vec<GotoRect> {
    let mut rects: Vec<GotoRect> = raw
        .into_iter()
        .map(|(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
        .collect();
    rects.sort_unstable();
    rects.dedup();
    if rects.len() <= 1 || crate::selection_index::rects_are_pairwise_disjoint(&rects) {
        return rects;
    }
    let mut bounds: Vec<u64> = rects
        .iter()
        .flat_map(|&(r1, _, r2, _)| [u64::from(r1), u64::from(r2) + 1])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    // `rects` is sorted by r1, so starts are consumed in order.
    let mut next = 0usize;
    let mut active: Vec<usize> = Vec::new();
    let mut out: Vec<GotoRect> = Vec::new();
    // Previous band's merged column intervals with their indices in `out`, for vertical joins.
    let mut prev: Vec<((u32, u32), usize)> = Vec::new();
    let mut prev_end: Option<u64> = None;
    for w in bounds.windows(2) {
        let (b0, b1) = (w[0], w[1]);
        while next < rects.len() && u64::from(rects[next].0) == b0 {
            active.push(next);
            next += 1;
        }
        active.retain(|&i| u64::from(rects[i].2) >= b0);
        if active.is_empty() {
            prev.clear();
            prev_end = None;
            continue;
        }
        let ivs = crate::selection_index::merge_intervals(
            active.iter().map(|&i| (rects[i].1, rects[i].3)).collect(),
        );
        let (band_r1, band_r2) = (b0 as u32, (b1 - 1) as u32);
        let joins = prev_end == Some(b0)
            && prev.len() == ivs.len()
            && prev.iter().zip(&ivs).all(|((iv, _), jv)| iv == jv);
        if joins {
            for &(_, oi) in &prev {
                out[oi].2 = band_r2;
            }
        } else {
            prev = ivs
                .iter()
                .map(|&(c1, c2)| {
                    out.push((band_r1, c1, band_r2, c2));
                    ((c1, c2), out.len() - 1)
                })
                .collect();
        }
        prev_end = Some(b1);
    }
    out
}

/// Normalize `(r1, c1, r2, c2)` search rects and eliminate overlaps so sparse Go To Special
/// scans never double-count or emit duplicate blank cells. O(K log K) when already disjoint.
fn normalize_disjoint_search_rects(
    raw: Vec<(u32, u32, u32, u32)>,
) -> Vec<(u32, u32, u32, u32)> {
    if raw.is_empty() {
        return raw;
    }
    let mut rects: Vec<(u32, u32, u32, u32)> = raw
        .into_iter()
        .map(|(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
        .collect();
    if rects.len() == 1 {
        return rects;
    }
    rects.sort_unstable();
    rects.dedup();
    if crate::selection_index::rects_are_pairwise_disjoint(&rects) {
        return rects;
    }
    let mut disjoint: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    for rect in rects {
        let mut pieces = vec![rect];
        for &existing in &disjoint {
            if pieces.is_empty() {
                break;
            }
            if existing.2 < rect.0
                || existing.0 > rect.2
                || existing.3 < rect.1
                || existing.1 > rect.3
            {
                continue;
            }
            pieces = crate::grid::subtract_rect_from_all(&pieces, existing);
        }
        disjoint.extend(pieces);
    }
    disjoint
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series_number_cell(value: f64) -> Cell {
        Cell { value: Value::Number(value), formula: None }
    }

    #[test]
    fn variant_budget_counts_filtered_tiles_and_keeps_distinct_multi_limits() {
        let _env = crate::test_env::TestEnv::new("variant-filtered-tiles");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        // 反向选中 200002 行，筛选和手动隐藏各一行，有效平铺量刚好 20 万格。
        app.wb.sheet_mut(0).hidden_rows.insert(1);
        app.wb.sheet_mut(0).hidden_rows_user.insert(3);
        app.sel = (200_001, 0);
        app.sel_end = (0, 0);
        let Ok(VariantTarget::Single { top, left, rows, tile_r, tile_c }) = app.paste_variant_target((1000, 1)) else {
            panic!("可见的 20 万格应允许平铺");
        };
        assert_eq!((top, left, tile_r, tile_c), (0, 0, 200, 1));
        assert_eq!((rows.at(1), rows.at(2), rows.at(199_999)), (2, 4, 200_001));
        app.sel = (201_001, 0);
        assert!(app.paste_variant_target((1000, 1)).is_err());

        // 多区目标分别保留本地 50 万格和房间 20 万格，不把变体的单块预算套到并集。
        for (room, height, limit) in [(false, 1250, "50 万"), (true, 500, "20 万")] {
            app.doc.collab.room_lost = room;
            app.sel = (3000, 0);
            app.sel_end = (3000 + height - 1, 199);
            app.doc.view.extra_sel = vec![(5000, 0, 5000 + height - 1, 199)];
            assert!(matches!(app.paste_variant_target((1, 200)), Ok(VariantTarget::Multi(_))));
            app.sel_end.0 += 1;
            assert!(app.paste_variant_target((1, 200)).is_err_and(|message| message.contains(limit)));
        }
        app.doc.collab.room_lost = false;
    }

    #[test]
    fn series_stops_include_decimal_endpoints_and_follow_geometric_direction() {
        let _env = crate::test_env::TestEnv::new("series-decimal-stops");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut cfg = FillSeriesDlgState {
            by_row: false,
            kind: 0,
            date_unit: 0,
            step: "10%".into(),
            stop: "0.3".into(),
        };
        app.wb.sheet_mut(0).set(0, 0, series_number_cell(0.0));
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.apply_fill_series(&cfg);
        assert_eq!(app.sel_end, (3, 0));
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(3.0 * 0.1));
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
        cfg.step = "-0.1".into();
        cfg.stop = "0".into();
        app.wb.sheet_mut(0).set(0, 1, series_number_cell(0.3));
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.apply_fill_series(&cfg);
        assert_eq!(app.sel_end, (3, 1));
        assert_eq!(app.wb.sheet(0).value(4, 1), Value::Empty);
        cfg.kind = 1;
        cfg.step = "50%".into();
        cfg.by_row = true;
        for (r, base) in [(5, 100.0), (6, -100.0)] {
            app.wb.sheet_mut(0).set(r, 0, series_number_cell(base));
            app.sel = (r, 0);
            app.sel_end = app.sel;
            cfg.stop = (base / 8.0).to_string();
            app.apply_fill_series(&cfg);
            assert_eq!(app.sel_end, (r, 3));
            assert_eq!(app.wb.sheet(0).value(r, 1), Value::Number(base / 2.0));
            assert_eq!(app.wb.sheet(0).value(r, 3), Value::Number(base / 8.0));
            assert_eq!(app.wb.sheet(0).value(r, 4), Value::Empty);
        }
    }

    #[test]
    fn series_overflow_rejects_entire_range_before_small_or_cow_writes() {
        let _env = crate::test_env::TestEnv::new("series-overflow");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheet_mut(0).set(0, 0, series_number_cell(0.0));
        app.wb.sheet_mut(0).set(0, 1, series_number_cell(1.0));
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        let large = sheetcore::undo::COW_BATCH_THRESHOLD as u32 / 2;
        // The second column overflows even though every value in the first is finite.
        for (kind, step, end) in [(0, "1e308", (2, 0)), (1, "2", (large, 1))] {
            app.sel = (0, 0);
            app.sel_end = end;
            app.apply_fill_series(&FillSeriesDlgState {
                by_row: false,
                kind,
                date_unit: 0,
                step: step.into(),
                stop: String::new(),
            });
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
            assert_eq!(app.wb.sheet(0).value(end.0, end.1), Value::Empty);
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), before);
        }
    }

    #[test]
    fn series_cow_respects_protection_hidden_rows_and_stop() {
        let _env = crate::test_env::TestEnv::new("series-cow-stop");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let cfg = FillSeriesDlgState {
            by_row: false,
            kind: 1,
            date_unit: 0,
            step: "50%".into(),
            stop: "12.5".into(),
        };
        app.sel = (0, 0);
        app.sel_end = (sheetcore::undo::COW_BATCH_THRESHOLD as u32 + 1, 0);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, series_number_cell(100.0));
        sh.hidden_rows.insert(1);
        sh.protection = Some(sheetcore::protection::SheetProtection::default());
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        app.apply_fill_series(&cfg);
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
        assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), before);
        app.wb.sheet_mut(0).protection = None;
        app.apply_fill_series(&cfg);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(50.0));
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(12.5));
        assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    }

    fn rect_cells(rects: &[GotoRect]) -> Vec<(u32, u32)> {
        let mut cells: Vec<(u32, u32)> = rects
            .iter()
            .flat_map(|&(r1, c1, r2, c2)| (r1..=r2).flat_map(move |r| (c1..=c2).map(move |c| (r, c))))
            .collect();
        cells.sort_unstable();
        cells
    }

    #[test]
    fn goto_union_disjoint_rects_covers_each_cell_exactly_once() {
        // Deterministic pseudo-random rects, many overlapping, plus reversed corners.
        let mut seed = 0x9e37_79b9u32;
        let mut next = |m: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % m
        };
        for round in 0..200 {
            let n = 1 + (round % 9) as usize;
            let raw: Vec<GotoRect> = (0..n)
                .map(|_| {
                    let (a, b, c, d) = (next(12), next(8), next(12), next(8));
                    if round % 3 == 0 { (c, d, a, b) } else { (a.min(c), b.min(d), a.max(c), b.max(d)) }
                })
                .collect();
            let mut expected = rect_cells(
                &raw.iter()
                    .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                    .collect::<Vec<_>>(),
            );
            expected.dedup();
            let union = union_disjoint_rects(raw.clone());
            let cells = rect_cells(&union);
            assert_eq!(cells, expected, "round {round}: {raw:?} -> {union:?}");
            let coalesced = rect_cells(&coalesce_special_rects(union));
            assert_eq!(coalesced, expected, "round {round}: coalescing keeps the cells");
        }
    }

    #[test]
    fn goto_union_disjoint_rects_folds_fragments_under_a_large_range() {
        // 5,000 blank fragments inside a whole visible block collapse to the block,
        // and the output stays bounded instead of growing with pairwise subtraction.
        let mut raw: Vec<GotoRect> = (0..5_000u32).map(|i| (i * 2, i % 7, i * 2, i % 7 + 1)).collect();
        raw.push((0, 0, 9_999, 9));
        let union = union_disjoint_rects(raw);
        assert_eq!(union, vec![(0, 0, 9_999, 9)]);
        // Fragments that only touch: adjacent bands with equal spans are joined.
        let union = union_disjoint_rects(vec![(0, 0, 1, 3), (2, 0, 4, 3), (1, 2, 3, 5)]);
        assert_eq!(rect_cells(&union).len(), 5 * 4 + 3 * 2);
        assert!(crate::selection_index::rects_are_pairwise_disjoint(&union));
    }

    fn find_text_center(out: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        fn walk(shape: &egui::Shape, clip: Rect, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    clip.contains(rect.center()).then_some(rect.center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, clip, label)),
                _ => None,
            }
        }
        out.shapes
            .iter()
            .find_map(|s| walk(&s.shape, s.clip_rect, label))
    }

    #[test]
    fn live_style_preview_hover_sets_and_unhover_expires_without_mutating_workbook() {
        let _env = crate::test_env::TestEnv::new("live-style-preview-galleries");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let app = SheetApp::new_with_context(&ctx, None);
        let orig_dirty = app.wb.dirty;
        let orig_gen = app.doc_gen;
        let orig_style = app.current_style();
        assert!(!app.undo.can_undo());

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(600.0, 500.0));
        let cell_items: Vec<(&str, &str)> = vec![
            ("StyleGood", "Good"),
            ("StyleHeading", "Heading"),
            ("StyleNote", "Explanatory"),
            ("StyleNormal", "Normal"),
        ];
        let run_cell_gallery = |events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::Area::new(egui::Id::new("test_cell_styles_gallery"))
                        .fixed_pos(egui::pos2(20.0, 20.0))
                        .show(ctx, |ui| {
                            let _ = draw_cell_styles_gallery_popup(ui, &cell_items, 220.0);
                        });
                },
            )
        };

        // Settle Area + ScrollArea layout to locate the "Good" swatch row
        let _ = run_cell_gallery(vec![]);
        let out = run_cell_gallery(vec![]);
        assert!(active_live_style_preview(&ctx).is_none());
        let good_pos = find_text_center(&out, "Good").expect("Good swatch row visible");

        // Hover "Good" -> live preview becomes active with exact fill/font/bold
        let _ = run_cell_gallery(vec![egui::Event::PointerMoved(good_pos)]);
        let active = active_live_style_preview(&ctx).expect("hovering StyleGood must set preview");
        assert_eq!(active.fill, Some([198, 239, 206]));
        assert!(!active.clear_fill);
        assert_eq!(active.font_color, Some([0, 97, 0]));
        assert_eq!(active.bold, Some(false));
        assert!(active.table_style_name.is_none());

        // Hover "Normal" -> clear_fill=true, bold=false, italic=false
        let normal_pos = find_text_center(&out, "Normal").expect("Normal swatch row visible");
        let _ = run_cell_gallery(vec![egui::Event::PointerMoved(normal_pos)]);
        let active_norm = active_live_style_preview(&ctx).expect("hovering StyleNormal must set preview");
        assert!(active_norm.clear_fill);
        assert_eq!(active_norm.fill, None);
        assert_eq!(active_norm.bold, Some(false));
        assert_eq!(active_norm.italic, Some(false));

        // Unhover: move pointer outside gallery; after advancing past the 1-pass grace window it auto-expires
        let _ = run_cell_gallery(vec![egui::Event::PointerMoved(egui::pos2(550.0, 450.0))]);
        let _ = run_cell_gallery(vec![egui::Event::PointerMoved(egui::pos2(550.0, 450.0))]);
        assert!(
            active_live_style_preview(&ctx).is_none(),
            "unhovering cell style gallery must auto-expire LiveStylePreview cleanly"
        );

        // Now test Format-as-Table gallery hover -> table_style_name
        let table_items: Vec<(&str, &str)> = vec![
            ("TableThemeBlue", "Medium Blue"),
            ("TableThemeGreen", "Medium Green"),
            ("TableThemeForest", "Dark Forest Green"),
        ];
        let run_table_gallery = |events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::Area::new(egui::Id::new("test_table_styles_gallery"))
                        .fixed_pos(egui::pos2(20.0, 20.0))
                        .show(ctx, |ui| {
                            let _ = draw_table_styles_gallery_popup(ui, &table_items, 220.0);
                        });
                },
            )
        };
        let _ = run_table_gallery(vec![]);
        let tout = run_table_gallery(vec![]);
        let green_pos = find_text_center(&tout, "Medium Green").expect("Medium Green row visible");
        let _ = run_table_gallery(vec![egui::Event::PointerMoved(green_pos)]);
        let tprev = active_live_style_preview(&ctx).expect("hovering TableThemeGreen must set preview");
        assert_eq!(tprev.table_style_name.as_deref(), Some("TableStyleMedium7"));

        let forest_pos = find_text_center(&tout, "Dark Forest Green").expect("Forest row visible");
        let _ = run_table_gallery(vec![egui::Event::PointerMoved(forest_pos)]);
        let fprev = active_live_style_preview(&ctx).expect("hovering TableThemeForest must set preview");
        assert_eq!(fprev.table_style_name.as_deref(), Some("TableStyleDark4"));

        // Unhover table gallery -> expires on stale pass
        let _ = run_table_gallery(vec![egui::Event::PointerMoved(egui::pos2(550.0, 450.0))]);
        let _ = run_table_gallery(vec![egui::Event::PointerMoved(egui::pos2(550.0, 450.0))]);
        assert!(
            active_live_style_preview(&ctx).is_none(),
            "unhovering table style gallery must auto-expire LiveStylePreview cleanly"
        );

        // Zero mutation invariant on Workbook / dirty / doc_gen / UndoStack
        assert_eq!(app.wb.dirty, orig_dirty, "hover preview must never mark workbook dirty");
        assert_eq!(app.doc_gen, orig_gen, "hover preview must never bump doc_gen");
        assert_eq!(app.current_style(), orig_style, "hover preview must never mutate cell styles");
        assert!(!app.undo.can_undo(), "hover preview must never push undo entries");
    }

    #[test]
    fn live_style_preview_pass_staleness_and_apply_to_style_overlay() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320.0, 200.0));
        let step_pass = || {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {},
            );
        };

        step_pass();
        let p0 = ctx.cumulative_pass_nr();
        set_live_style_preview(
            &ctx,
            LiveStylePreview {
                fill: Some([255, 235, 156]),
                font_color: Some([156, 101, 0]),
                bold: Some(true),
                italic: Some(true),
                pass: p0,
                ..Default::default()
            },
        );
        // Same pass (delta 0): active
        assert!(active_live_style_preview(&ctx).is_some());
        // Next pass (delta 1): still active so grid rendered before popup sees preview
        step_pass();
        let p = active_live_style_preview(&ctx).expect("delta=1 pass remains active");
        assert_eq!(p.fill, Some([255, 235, 156]));
        // Delta 2 (> 1 pass stale): auto-expired!
        step_pass();
        assert!(
            active_live_style_preview(&ctx).is_none(),
            "preview stale by >1 pass must auto-expire"
        );

        // Pure CellStyle overlay test
        let mut style = sheetcore::style::CellStyle {
            fill: Some([10, 20, 30]),
            color: [1, 2, 3],
            bold: false,
            italic: false,
            ..Default::default()
        };
        p.apply_to_style(&mut style);
        assert_eq!(style.fill, Some([255, 235, 156]));
        assert_eq!(style.color, [156, 101, 0]);
        assert!(style.bold);
        assert!(style.italic);

        let clear = LiveStylePreview::for_clear_fill(0);
        clear.apply_to_style(&mut style);
        assert_eq!(style.fill, None);
    }

    #[test]
    fn style_preset_visuals_and_dialogs_adapt_across_all_themes() {
        let _env = crate::test_env::TestEnv::new("wps-menus-dialogs-themes");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));

        for theme in crate::theme::AppTheme::ALL {
            crate::theme::apply_app_theme(&ctx, theme);
            let pal = crate::theme::palette();
            let (norm_bg, norm_fg, _) = style_preset_visuals("StyleNormal");
            assert_eq!(norm_bg, pal.grid_bg, "StyleNormal background should follow theme grid_bg for {theme:?}");
            assert_eq!(norm_fg, pal.text, "StyleNormal text should follow theme text for {theme:?}");

            // Paste Special
            app.dialogs.cell_sheet.paste_special = true;
            let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |c| {
                app.draw_paste_special_wps(c);
            });
            app.dialogs.cell_sheet.paste_special = false;

            // Fill Series
            app.open_fill_series_dlg();
            let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |c| {
                app.draw_fill_series_dlg(c);
            });
            app.dialogs.cell_sheet.fill_series_dlg = None;

            // Go To / Go To Special
            app.open_goto_dlg(1);
            let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |c| {
                app.draw_goto_dlg(c);
            });
            app.dialogs.cell_sheet.goto_dlg = None;

            // CF Rule across representative ops
            for op in [CfRuleOp::Greater, CfRuleOp::Between, CfRuleOp::Formula, CfRuleOp::DataBar, CfRuleOp::ColorScale, CfRuleOp::IconSet] {
                app.open_cf_rule_dlg(op);
                let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |c| {
                    app.draw_cf_rule_dlg(c);
                });
                app.dialogs.cell_sheet.cf_rule_dlg = None;
            }
        }
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);

        // Verify CfRuleOp::ALL is an exact partition of CfRuleCategory buckets.
        let grouped: Vec<CfRuleOp> = [
            CfRuleCategory::Compare,
            CfRuleCategory::TextDate,
            CfRuleCategory::RankSpecial,
            CfRuleCategory::Formula,
            CfRuleCategory::Visual,
        ]
        .into_iter()
        .flat_map(|cat| {
            let ops = CfRuleOp::ops_in_category(cat);
            for &op in ops {
                assert_eq!(op.category(), cat);
            }
            ops.iter().copied()
        })
        .collect();
        assert_eq!(grouped.as_slice(), &CfRuleOp::ALL);
    }
}

#[cfg(test)]
mod clip_pixel_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use std::cell::Cell as Slot;

    thread_local! {
        static CASE: Slot<Option<(usize, usize)>> = const { Slot::new(None) };
    }

    // 只在合成样本中收紧既有字节额度。
    pub(super) fn pixel_limit(normal: usize) -> usize {
        CASE.get().map_or(normal, |(n, _)| normal.min(n))
    }

    pub(super) fn allocating(w: u32, h: u32) {
        if let Some((n, old)) = CASE.get() {
            let bytes = u64::from(w) * u64::from(h) * 4;
            assert!(bytes <= 512 * 1024, "本样本从不需要大图 {w}×{h}");
            CASE.set(Some((n, old.max(bytes as usize))));
        }
    }

    #[test]
    fn selection_picture_checks_visible_rounded_pixels_before_allocation_and_clipboard_replace() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CASE.set(None);
            }
        }
        let env = TestEnv::new("m1-copy-rgba");
        env.sc("SC_AUTO_SHARE", "0");
        let _reset = Reset;
        let ctx = egui::Context::default();
        crate::clear_test_clipboard();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.local_history = false;
        a.app.prefs.backup_enabled = false;
        a.sel = (0, 0);
        a.sel_end = (0, 1);
        a.wb.sheets[0].rows.set(0, 18.0);
        for c in 0..2 {
            a.wb.sheets[0].cols.set(c, 1500.0);
        }
        CASE.set(Some((usize::MAX, 0)));
        a.copy_selection_as_picture(&ctx);
        let (w, h, png) = a.clipboard.clip_pic.as_ref().unwrap();
        let decoded = image::load_from_memory(png).unwrap().to_rgba8();
        assert_eq!((*w, *h), decoded.dimensions());
        assert_eq!((*w, *h), (3002, 20), "两列在旧有支持范围，不能用缩放目标拒绝");
        let seen = CASE.get().unwrap().1;
        eprintln!("px={w}x{h} observed_rgba={seen} png={}", png.len());
        assert_eq!(seen, 3002 * 20 * 4);
        // 隐藏列和可视小数列宽的对照。先设定一个能与旧图区分的成功结果。
        a.wb.sheets[0].hidden_cols.insert(1);
        a.wb.sheets[0].cols.set(0, 30.25);
        CASE.set(Some((usize::MAX, 0)));
        a.copy_selection_as_picture(&ctx);
        let before = a.clipboard.clip_pic.clone().unwrap();
        assert_eq!((before.0, before.1), (63, 38));
        assert_eq!(CASE.get().unwrap().1, 63 * 38 * 4);

        // 即使允许等比缩小，3 字节也放不下一个 RGBA 像素。
        a.wb.sheets[0].cols.set(0, 1500.0);
        a.wb.sheets[0].hidden_cols.remove(&1);
        a.status.clear();
        CASE.set(Some((3, 0)));
        assert_eq!(pixel_limit(usize::MAX), 3);
        a.copy_selection_as_picture(&ctx);
        assert_eq!(CASE.get().unwrap().1, 0, "不可表示时不应分配原尺寸缓冲");
        assert_eq!(a.clipboard.clip_pic.as_ref(), Some(&before));
        assert!(!a.status.is_empty());

        // 正式 2500 万像素和单边限制都应在实际分配前停止。每边单独可用的
        // 3002×9602 以及仅一行的 18002×20 分别覆盖这两个分支。
        for (last, width, height) in [((59, 1), 1500., 160.), ((0, 11), 1500., 18.)] {
            a.sel_end = last;
            for r in 0..=last.0 {
                a.wb.sheets[0].rows.set(r, height);
            }
            for c in 0..=last.1 {
                a.wb.sheets[0].cols.set(c, width);
            }
            a.status.clear();
            CASE.set(Some((usize::MAX, 0)));
            a.copy_selection_as_picture(&ctx);
            assert_eq!(CASE.get().unwrap().1, 0);
            assert_eq!(a.clipboard.clip_pic.as_ref(), Some(&before));
            assert!(!a.status.is_empty());
        }

        // 粘贴为图时只需读矩阵的可见窗口。用同内容真实单元格独立核像素，
        // 包括格式化数字、空格背景、短行，且不能误用活动表的行高或合并区域。
        a.wb = Workbook::new_blank();
        let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([41, 157, 131]),
            format: "0.00".into(),
            bold: true,
            ..Default::default()
        });
        let matrix = vec![
            vec![(Cell { value: Value::Number(1.25), formula: None }, sid), (Cell::default(), sid)],
            vec![(Cell { value: Value::text("金额"), formula: None }, 0)],
        ];
        for (row, cells) in matrix.iter().enumerate() {
            for (col, (cell, style)) in cells.iter().enumerate() {
                a.wb.sheet_mut(0).set(row as u32, col as u32, cell.clone());
                a.wb.sheet_mut(0).set_style(row as u32, col as u32, *style);
            }
        }
        let expected = a.render_range_to_rgba(0, (0, 0, 1, 1)).unwrap();
        a.wb.sheet_mut(0).rows.set(0, 80.);
        a.wb.sheet_mut(0).merges.merge_ranges(vec![(0, 0, 0, 1)]);
        let actual = a.render_matrix_to_rgba(&matrix, None).unwrap();
        assert_eq!((actual.0, actual.1), (expected.0, expected.1));
        assert!(actual.2 == expected.2);

        // 同一张图经过普通复制后，换到样式表为空的新簿，逐像素核对。
        a.wb.sheet_mut(0).cols.set(0, 113.5);
        a.wb.sheet_mut(0).hidden_cols.insert(2);
        a.sel = (0, 0);
        a.sel_end = (1, 2);
        let expected = a.render_range_to_rgba(0, (0, 0, 1, 2)).unwrap();
        a.clip_copy(false, &ctx);
        a.wb = Workbook::new_blank();
        let clip = a.clipboard.clip.as_ref().unwrap();
        assert!(clip.deferred.is_none());
        assert_eq!(clip.merges, [(0, 0, 0, 1)]);
        let actual = a.render_clip_cells_to_rgba(clip).unwrap();
        assert_eq!((actual.0, actual.1), (expected.0, expected.1));
        assert!(actual.2 == expected.2);
        eprintln!("snapshot={}x{} identical_bytes={}", actual.0, actual.1, actual.2.len());
        CASE.set(Some((3, 0)));
        assert!(a.render_clip_cells_to_rgba(clip).is_none());
        assert_eq!(CASE.get().unwrap().1, 0);
        crate::clear_test_clipboard();
    }
}
