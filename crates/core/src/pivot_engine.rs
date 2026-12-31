//! 现代化数据透视表引擎（对象模型、全量聚合、排序/TopN、折叠展开、计算字段、
//! 13 种值显示方式、专业样式渲染、双击下钻明细、字段画像、智能推荐与源区自动扩展）。

use crate::capacity::checked_total;
use crate::model::{col_label, Cell, Sheet, Value};
use crate::pivot::{MemberSelection, group_key, member_caption, member_class, member_is_selected, member_key,
    member_matches, member_number, parse_date_ymd, typed_member_value, Agg, GroupBy};
use crate::pivot_multi::{
    AxisField, AxisSort, ItemOp, PivotGrid, PivotLayout,
    PivotSpec2, ShowAs, ValueField,
};
use crate::sort_filter::{FxHashMap, FxHashSet, data_pool, parallel_stable_sort, prefix_u64};
use crate::store::{ColSlab, PAGE_ROWS, StyleColumn};
use crate::style::{Border, BorderSide, CellStyle, StyleTable};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static NEXT_PIVOT_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_pivot_id() -> u64 {
    NEXT_PIVOT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Ensure subsequent locally generated pivot IDs never collide with an ID
/// received from another peer or loaded from an authoritative snapshot.
pub fn bump_pivot_id_past(id: u64) {
    NEXT_PIVOT_ID.fetch_max(id.saturating_add(1), Ordering::Relaxed);
}

mod sorted_u32_set_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashSet;

    pub fn serialize<S: Serializer>(set: &HashSet<u32>, s: S) -> Result<S::Ok, S::Error> {
        let mut items: Vec<u32> = set.iter().copied().collect();
        items.sort_unstable();
        items.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<HashSet<u32>, D::Error> {
        let items = Vec::<u32>::deserialize(d)?;
        Ok(items.into_iter().collect())
    }
}

mod style_overrides_serde {
    use super::PivotStyleKey;
    use crate::style::CellStyle;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<PivotStyleKey, CellStyle>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let pairs: Vec<(&PivotStyleKey, &CellStyle)> = map.iter().collect();
        pairs.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<PivotStyleKey, CellStyle>, D::Error> {
        let pairs = Vec::<(PivotStyleKey, CellStyle)>::deserialize(d)?;
        Ok(pairs.into_iter().collect())
    }
}

pub(crate) fn available_value_caption(base: &str, used: &HashSet<String>) -> String {
    let mut caption = base.to_owned();
    let mut suffix = 2;
    while used.contains(&caption.to_lowercase()) {
        caption = format!("{base}{suffix}");
        suffix += 1;
    }
    caption
}

/// 报表布局（对齐 Excel：压缩 / 大纲 / 表格）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ReportLayout {
    /// 压缩形式：所有行字段共用首列并逐层缩进
    Compact,
    /// 大纲形式：每层行字段占一列，父项单独占行
    Outline,
    /// 表格形式：每层行字段占一列，结构最清晰（默认）
    #[default]
    Tabular,
}

impl ReportLayout {
    pub fn label(self) -> &'static str {
        match self {
            ReportLayout::Compact => "压缩形式",
            ReportLayout::Outline => "大纲形式",
            ReportLayout::Tabular => "表格形式",
        }
    }
}

/// 分类汇总位置
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SubtotalPos {
    #[default]
    Bottom,
    Top,
    Off,
}

impl SubtotalPos {
    pub fn label(self) -> &'static str {
        match self {
            SubtotalPos::Bottom => "在组底部显示",
            SubtotalPos::Top => "在组顶部显示",
            SubtotalPos::Off => "不显示分类汇总",
        }
    }
}

/// 内置透视表配色主题（导出时映射到最接近的 Excel PivotStyle）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum PivotStyleTheme {
    #[default]
    Blue,
    Green,
    Slate,
    Amber,
    Dark,
    Minimal,
}

impl PivotStyleTheme {
    pub const ALL: &'static [PivotStyleTheme] = &[
        PivotStyleTheme::Blue,
        PivotStyleTheme::Green,
        PivotStyleTheme::Slate,
        PivotStyleTheme::Amber,
        PivotStyleTheme::Dark,
        PivotStyleTheme::Minimal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PivotStyleTheme::Blue => "经典蓝",
            PivotStyleTheme::Green => "商务绿",
            PivotStyleTheme::Slate => "优雅灰",
            PivotStyleTheme::Amber => "暖金橙",
            PivotStyleTheme::Dark => "深邃蓝",
            PivotStyleTheme::Minimal => "极简白",
        }
    }

    pub fn ooxml_name(self) -> &'static str {
        match self {
            PivotStyleTheme::Blue => "PivotStyleLight16",
            PivotStyleTheme::Green => "PivotStyleMedium7",
            PivotStyleTheme::Slate => "PivotStyleLight15",
            PivotStyleTheme::Amber => "PivotStyleMedium3",
            PivotStyleTheme::Dark => "PivotStyleDark2",
            PivotStyleTheme::Minimal => "PivotStyleLight1",
        }
    }

    pub fn from_ooxml_name(name: Option<&str>) -> Self {
        let Some(n) = name else {
            return PivotStyleTheme::Blue;
        };
        let low = n.to_ascii_lowercase();
        if low.contains("dark") {
            PivotStyleTheme::Dark
        } else if low.contains("7") || low.contains("14") || low.contains("21") || low.contains("green") {
            PivotStyleTheme::Green
        } else if low.contains("3") || low.contains("10") || low.contains("17") || low.contains("orange") {
            PivotStyleTheme::Amber
        } else if low.contains("15") || low.contains("8") || low.contains("gray") {
            PivotStyleTheme::Slate
        } else if low.ends_with("light1") || low.contains("none") {
            PivotStyleTheme::Minimal
        } else {
            PivotStyleTheme::Blue
        }
    }

    pub fn palette(self) -> PivotThemePalette {
        match self {
            PivotStyleTheme::Blue => PivotThemePalette {
                header_bg: [217, 229, 247],
                header_fg: [23, 54, 93],
                subtotal_bg: [238, 244, 252],
                subtotal_fg: [23, 54, 93],
                grand_bg: [217, 229, 247],
                grand_fg: [15, 36, 62],
                banded_bg: [247, 250, 254],
                border: [155, 187, 227],
                bar_color: [79, 129, 189],
                filter_bg: [241, 245, 251],
            },
            PivotStyleTheme::Green => PivotThemePalette {
                header_bg: [216, 238, 226],
                header_fg: [22, 82, 48],
                subtotal_bg: [237, 247, 241],
                subtotal_fg: [22, 82, 48],
                grand_bg: [216, 238, 226],
                grand_fg: [16, 62, 36],
                banded_bg: [246, 251, 248],
                border: [148, 206, 173],
                bar_color: [33, 115, 70],
                filter_bg: [240, 249, 244],
            },
            PivotStyleTheme::Slate => PivotThemePalette {
                header_bg: [226, 232, 240],
                header_fg: [30, 41, 59],
                subtotal_bg: [241, 245, 249],
                subtotal_fg: [30, 41, 59],
                grand_bg: [226, 232, 240],
                grand_fg: [15, 23, 42],
                banded_bg: [248, 250, 252],
                border: [176, 189, 205],
                bar_color: [100, 116, 139],
                filter_bg: [241, 245, 249],
            },
            PivotStyleTheme::Amber => PivotThemePalette {
                header_bg: [252, 232, 204],
                header_fg: [120, 53, 15],
                subtotal_bg: [254, 244, 230],
                subtotal_fg: [120, 53, 15],
                grand_bg: [252, 232, 204],
                grand_fg: [92, 39, 10],
                banded_bg: [255, 250, 243],
                border: [236, 189, 128],
                bar_color: [217, 119, 6],
                filter_bg: [254, 247, 237],
            },
            PivotStyleTheme::Dark => PivotThemePalette {
                header_bg: [31, 69, 138],
                header_fg: [255, 255, 255],
                subtotal_bg: [226, 234, 247],
                subtotal_fg: [23, 45, 92],
                grand_bg: [31, 69, 138],
                grand_fg: [255, 255, 255],
                banded_bg: [245, 248, 253],
                border: [115, 148, 204],
                bar_color: [59, 130, 246],
                filter_bg: [235, 241, 250],
            },
            PivotStyleTheme::Minimal => PivotThemePalette {
                header_bg: [248, 249, 251],
                header_fg: [30, 41, 59],
                subtotal_bg: [252, 252, 253],
                subtotal_fg: [30, 41, 59],
                grand_bg: [245, 247, 250],
                grand_fg: [15, 23, 42],
                banded_bg: [252, 253, 254],
                border: [203, 213, 225],
                bar_color: [71, 85, 105],
                filter_bg: [248, 250, 252],
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PivotThemePalette {
    pub header_bg: [u8; 3],
    pub header_fg: [u8; 3],
    pub subtotal_bg: [u8; 3],
    pub subtotal_fg: [u8; 3],
    pub grand_bg: [u8; 3],
    pub grand_fg: [u8; 3],
    pub banded_bg: [u8; 3],
    pub border: [u8; 3],
    pub bar_color: [u8; 3],
    pub filter_bg: [u8; 3],
}

impl PivotThemePalette {
    /// 分类汇总行底色。浅色样式取边框色的浅调，与隔行底纹、空白底拉开距离；
    /// 中等/深色样式（深色表头）原有的汇总色已足够醒目。
    pub const fn subtotal_row_bg(&self) -> [u8; 3] {
        if matches!(self.header_fg, [255, 255, 255]) {
            return self.subtotal_bg;
        }
        const fn soften(c: u8) -> u8 {
            (c as u16 + (255 - c as u16) * 13 / 20) as u8
        }
        [soften(self.border[0]), soften(self.border[1]), soften(self.border[2])]
    }
}

/// WPS / Excel 标准 21 套透视表样式目录 `(ooxml_name, category_idx 0=浅/1=中/2=深, 中文名, fallback_theme, palette)`
pub struct PivotStylePreset {
    pub ooxml_name: &'static str,
    pub group: u8,
    pub label: &'static str,
    pub theme: PivotStyleTheme,
    pub palette: PivotThemePalette,
}

const fn make_light_pal(accent: [u8; 3], hdr_bg: [u8; 3], hdr_fg: [u8; 3], sub_bg: [u8; 3], band: [u8; 3], border: [u8; 3]) -> PivotThemePalette {
    PivotThemePalette {
        header_bg: hdr_bg,
        header_fg: hdr_fg,
        subtotal_bg: sub_bg,
        subtotal_fg: hdr_fg,
        grand_bg: hdr_bg,
        grand_fg: hdr_fg,
        banded_bg: band,
        border,
        bar_color: accent,
        filter_bg: sub_bg,
    }
}

const fn make_med_pal(accent: [u8; 3], sub_bg: [u8; 3], sub_fg: [u8; 3], band: [u8; 3], border: [u8; 3]) -> PivotThemePalette {
    PivotThemePalette {
        header_bg: accent,
        header_fg: [255, 255, 255],
        subtotal_bg: sub_bg,
        subtotal_fg: sub_fg,
        grand_bg: accent,
        grand_fg: [255, 255, 255],
        banded_bg: band,
        border,
        bar_color: accent,
        filter_bg: sub_bg,
    }
}

const fn make_dark_pal(dark: [u8; 3], sub_bg: [u8; 3], band: [u8; 3], border: [u8; 3], bar: [u8; 3]) -> PivotThemePalette {
    PivotThemePalette {
        header_bg: dark,
        header_fg: [255, 255, 255],
        subtotal_bg: sub_bg,
        subtotal_fg: [255, 255, 255],
        grand_bg: dark,
        grand_fg: [255, 255, 255],
        banded_bg: band,
        border,
        bar_color: bar,
        filter_bg: band,
    }
}

pub const PIVOT_STYLE_GALLERY: &[PivotStylePreset] = &[
    // 浅色 (7)
    PivotStylePreset { ooxml_name: "PivotStyleLight1", group: 0, label: "浅色 1 · 极简灰", theme: PivotStyleTheme::Minimal, palette: make_light_pal([71, 85, 105], [248, 249, 251], [30, 41, 59], [252, 252, 253], [248, 250, 252], [203, 213, 225]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight16", group: 0, label: "浅色 16 · 商务蓝", theme: PivotStyleTheme::Blue, palette: make_light_pal([79, 129, 189], [217, 229, 247], [23, 54, 93], [238, 244, 252], [247, 250, 254], [155, 187, 227]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight17", group: 0, label: "浅色 17 · 暖橙", theme: PivotStyleTheme::Amber, palette: make_light_pal([237, 125, 49], [252, 228, 214], [131, 60, 12], [254, 242, 234], [255, 249, 245], [244, 176, 132]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight18", group: 0, label: "浅色 18 · 银灰", theme: PivotStyleTheme::Slate, palette: make_light_pal([128, 128, 128], [237, 237, 237], [51, 51, 51], [245, 245, 245], [250, 250, 250], [191, 191, 191]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight19", group: 0, label: "浅色 19 · 琥珀金", theme: PivotStyleTheme::Amber, palette: make_light_pal([255, 192, 0], [255, 242, 204], [128, 96, 0], [255, 249, 230], [255, 252, 242], [255, 217, 102]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight20", group: 0, label: "浅色 20 · 天空蓝", theme: PivotStyleTheme::Blue, palette: make_light_pal([91, 155, 213], [221, 235, 247], [31, 78, 120], [237, 244, 251], [246, 250, 254], [155, 194, 230]) },
    PivotStylePreset { ooxml_name: "PivotStyleLight21", group: 0, label: "浅色 21 · 翡翠绿", theme: PivotStyleTheme::Green, palette: make_light_pal([112, 173, 71], [226, 239, 218], [55, 86, 35], [240, 247, 236], [248, 251, 246], [169, 208, 142]) },
    // 中等深浅 (7)
    PivotStylePreset { ooxml_name: "PivotStyleMedium2", group: 1, label: "中等 2 · 经典蓝", theme: PivotStyleTheme::Blue, palette: make_med_pal([68, 114, 196], [217, 225, 242], [31, 56, 100], [242, 245, 251], [142, 169, 219]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium3", group: 1, label: "中等 3 · 暖金橙", theme: PivotStyleTheme::Amber, palette: make_med_pal([237, 125, 49], [252, 228, 214], [131, 60, 12], [254, 244, 236], [244, 176, 132]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium4", group: 1, label: "中等 4 · 石墨灰", theme: PivotStyleTheme::Slate, palette: make_med_pal([100, 116, 139], [226, 232, 240], [30, 41, 59], [244, 247, 250], [160, 174, 192]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium5", group: 1, label: "中等 5 · 黄金橙", theme: PivotStyleTheme::Amber, palette: make_med_pal([217, 150, 20], [255, 242, 204], [127, 96, 0], [255, 250, 235], [245, 204, 96]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium6", group: 1, label: "中等 6 · 湖水蓝", theme: PivotStyleTheme::Blue, palette: make_med_pal([46, 134, 193], [214, 234, 248], [27, 79, 114], [240, 248, 254], [133, 193, 233]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium7", group: 1, label: "中等 7 · 翡翠绿", theme: PivotStyleTheme::Green, palette: make_med_pal([33, 115, 70], [216, 238, 226], [22, 82, 48], [242, 249, 245], [148, 206, 173]) },
    PivotStylePreset { ooxml_name: "PivotStyleMedium9", group: 1, label: "中等 9 · 宝石蓝", theme: PivotStyleTheme::Blue, palette: make_med_pal([47, 85, 151], [217, 225, 242], [32, 55, 100], [242, 245, 252], [142, 169, 219]) },
    // 深色 (7)
    PivotStylePreset { ooxml_name: "PivotStyleDark1", group: 2, label: "深色 1 · 曜石黑", theme: PivotStyleTheme::Dark, palette: make_dark_pal([38, 38, 38], [89, 89, 89], [242, 242, 242], [128, 128, 128], [64, 64, 64]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark2", group: 2, label: "深色 2 · 深邃蓝", theme: PivotStyleTheme::Dark, palette: make_dark_pal([31, 69, 138], [68, 114, 196], [238, 243, 252], [115, 148, 204], [59, 130, 246]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark3", group: 2, label: "深色 3 · 深赤橙", theme: PivotStyleTheme::Amber, palette: make_dark_pal([131, 60, 12], [198, 89, 17], [253, 242, 234], [218, 136, 86], [237, 125, 49]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark4", group: 2, label: "深色 4 · 炭灰", theme: PivotStyleTheme::Slate, palette: make_dark_pal([51, 65, 85], [100, 116, 139], [241, 245, 249], [148, 163, 184], [100, 116, 139]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark5", group: 2, label: "深色 5 · 鎏金棕", theme: PivotStyleTheme::Amber, palette: make_dark_pal([128, 96, 0], [191, 143, 0], [255, 248, 226], [218, 182, 74], [217, 150, 20]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark6", group: 2, label: "深色 6 · 靛海蓝", theme: PivotStyleTheme::Dark, palette: make_dark_pal([27, 79, 114], [46, 134, 193], [235, 245, 251], [110, 168, 211], [46, 134, 193]) },
    PivotStylePreset { ooxml_name: "PivotStyleDark7", group: 2, label: "深色 7 · 森黛绿", theme: PivotStyleTheme::Green, palette: make_dark_pal([30, 86, 49], [56, 128, 78], [238, 247, 241], [122, 184, 142], [33, 115, 70]) },
];

pub fn pivot_style_palette(style_name: Option<&str>, fallback: PivotStyleTheme) -> PivotThemePalette {
    if let Some(name) = style_name {
        if name.is_empty() || name.eq_ignore_ascii_case("None") {
            return PivotStyleTheme::Minimal.palette();
        }
        if let Some(p) = PIVOT_STYLE_GALLERY
            .iter()
            .find(|p| p.ooxml_name.eq_ignore_ascii_case(name))
        {
            return p.palette;
        }
    }
    fallback.palette()
}

/// 轴字段分类汇总模式（自动 / 无 / 自定义多函数）
#[derive(Clone, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SubtotalMode {
    #[default]
    Auto,
    None,
    Custom(Vec<Agg>),
}

impl SubtotalMode {
    pub fn is_enabled(&self) -> bool {
        match self {
            Self::Auto => true,
            Self::None => false,
            Self::Custom(v) => !v.is_empty(),
        }
    }

    pub fn custom_aggs(&self) -> Option<&[Agg]> {
        match self {
            Self::Custom(v) if !v.is_empty() => Some(v.as_slice()),
            _ => None,
        }
    }
}

/// 多值字段（Σ 值）虚拟字段所在轴
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ValuesAxis {
    #[default]
    Col,
    Row,
}

/// 透视表单元格语义样式锚点（供「更新时保留单元格格式」跨刷新跟随数据项）
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum PivotStyleKey {
    PageLabel(usize),
    PageValue(usize),
    Header(usize, usize),
    LabelCell {
        row_path: Vec<String>,
        row_kind: u8,
        label_col: usize,
        val_idx: Option<usize>,
    },
    DataCell {
        row_path: Vec<String>,
        col_path: Vec<String>,
        row_kind: u8,
        val_idx: Option<usize>,
        is_grand_col: bool,
        is_sub_col: bool,
    },
}

/// 字段排序方式
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum FieldSortMode {
    #[default]
    PinyinAsc,
    PinyinDesc,
    /// 按第 N 个值字段汇总降序（最常用排行榜）
    ValueDesc(usize),
    /// 按第 N 个值字段汇总升序
    ValueAsc(usize),
    /// 源数据出现顺序
    Source,
    /// 用户手工拖拽/上移下移排序
    Manual,
}

impl FieldSortMode {
    pub fn label(self) -> &'static str {
        match self {
            FieldSortMode::PinyinAsc => "标签升序 (A→Z)",
            FieldSortMode::PinyinDesc => "标签降序 (Z→A)",
            FieldSortMode::ValueDesc(_) => "按值降序",
            FieldSortMode::ValueAsc(_) => "按值升序",
            FieldSortMode::Source => "数据源顺序",
            FieldSortMode::Manual => "手动排序",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TopNKind {
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TopNMode {
    Items,
    Percent,
    Sum,
}

impl TopNMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Items => "项数",
            Self::Percent => "百分比",
            Self::Sum => "求和",
        }
    }

    pub fn valid_threshold(self, value: f64) -> bool {
        match self {
            Self::Items => value.is_finite() && value >= 0.0,
            Self::Percent => value.is_finite() && (0.0..=100.0).contains(&value),
            Self::Sum => value.is_finite(),
        }
    }

    pub fn parse_threshold(self, text: &str) -> Option<f64> {
        text.trim().parse().ok().filter(|&n| self.valid_threshold(n))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TopNFilter {
    pub kind: TopNKind,
    pub mode: TopNMode,
    pub threshold: f64,
    pub value_idx: usize,
}

impl TopNFilter {
    pub fn items(kind: TopNKind, count: usize, value_idx: usize) -> Self {
        Self { kind, mode: TopNMode::Items, threshold: count as f64, value_idx }
    }

    /// WPS includes ties at the boundary. Blank measures follow all numeric
    /// measures in either direction and can be included if the target is unreachable.
    fn retain<T>(&self, group: &mut Vec<(T, Option<f64>)>) {
        group.sort_unstable_by(|(_, a), (_, b)| match (a, b) {
            (Some(a), Some(b)) => match self.kind {
                TopNKind::Top => b.total_cmp(a),
                TopNKind::Bottom => a.total_cmp(b),
            },
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        let mut end = match self.mode {
            TopNMode::Items => {
                if !self.threshold.is_finite() || self.threshold <= 0.0 {
                    0
                } else {
                    (self.threshold as usize).min(group.len())
                }
            }
            TopNMode::Percent => {
                if !self.threshold.is_finite() || self.threshold <= 0.0 {
                    0
                } else {
                    let total: f64 = group.iter().filter_map(|(_, v)| *v).sum();
                    let target = total * (self.threshold / 100.0);
                    let mut cumulative = 0.0;
                    group
                        .iter()
                        .position(|(_, v)| {
                            v.is_some_and(|v| {
                                cumulative += v;
                                if total < 0.0 {
                                    cumulative <= target
                                } else {
                                    cumulative >= target
                                }
                            })
                        })
                        .map_or(group.len(), |i| i + 1)
                }
            }
            TopNMode::Sum => {
                if !self.threshold.is_finite() || self.threshold == 0.0 {
                    0
                } else {
                    let target = self.threshold;
                    let mut cumulative = 0.0;
                    group
                        .iter()
                        .position(|(_, v)| {
                            v.is_some_and(|v| {
                                cumulative += v;
                                if target < 0.0 {
                                    cumulative <= target
                                } else {
                                    cumulative >= target
                                }
                            })
                        })
                        .map_or(group.len(), |i| i + 1)
                }
            }
        };
        // Mixed signs reach the total before the last item. All of it is still every item.
        if self.mode == TopNMode::Percent
            && self.threshold >= 100.0
            && group.iter().any(|(_, v)| v.is_some_and(|v| v < 0.0))
        {
            end = end.max(group.iter().filter(|(_, v)| v.is_some()).count());
        }
        if end > 0 {
            while end < group.len() && group[end].1 == group[end - 1].1 {
                end += 1;
            }
        }
        group.truncate(end);
    }
}

/// 行/列轴字段扩展配置（独立于 AxisField，保证既有 137 处 struct 字面量零破坏）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AxisFieldExt {
    pub hidden_items: Vec<String>,
    pub sort: FieldSortMode,
    pub manual_order: Vec<String>,
    pub custom_caption: Option<String>,
    pub item_captions: BTreeMap<String, String>,
    pub top_n: Option<TopNFilter>,
    pub label_filter: Option<crate::pivot_field_filter::PivotPredicate>,
    pub date_filter: Option<crate::pivot_field_filter::date::DateFilter>,
    pub value_filter: Option<(usize, crate::pivot_field_filter::PivotPredicate)>,
    pub show_subtotal: bool,
    pub subtotal_mode: SubtotalMode,
    pub show_all_items: bool,
    pub repeat_labels: bool,
    pub blank_line: bool,
    /// Native PivotItem.ShowDetail applies to the field member across its parents.
    pub collapsed_items: Vec<String>,
}

impl AxisFieldExt {
    pub fn is_filtered(&self) -> bool {
        !self.hidden_items.is_empty() || self.top_n.is_some()
            || self.label_filter.is_some() || self.date_filter.is_some() || self.value_filter.is_some()
    }

    pub fn effective_subtotal_mode(&self) -> SubtotalMode {
        if !self.show_subtotal {
            SubtotalMode::None
        } else {
            match &self.subtotal_mode {
                SubtotalMode::Custom(v) if v.is_empty() => SubtotalMode::None,
                other => other.clone(),
            }
        }
    }

    pub fn set_subtotal_mode(&mut self, mode: SubtotalMode) {
        self.show_subtotal = mode.is_enabled();
        self.subtotal_mode = mode;
    }
}

impl Default for AxisFieldExt {
    fn default() -> Self {
        Self {
            hidden_items: Vec::new(),
            sort: FieldSortMode::PinyinAsc,
            manual_order: Vec::new(),
            custom_caption: None,
            item_captions: BTreeMap::new(),
            top_n: None,
            label_filter: None,
            date_filter: None,
            value_filter: None,
            show_subtotal: true,
            subtotal_mode: SubtotalMode::Auto,
            show_all_items: false,
            repeat_labels: false,
            blank_line: false,
            collapsed_items: Vec::new(),
        }
    }
}

/// 值字段扩展配置
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ValueFieldExt {
    /// 自定义数字格式（None 时按 ShowAs / Agg 自动推断）
    pub num_format: Option<String>,
    /// 是否为该值列开启格内微型数据条
    pub data_bar: bool,
    pub bar_color: Option<[u8; 3]>,
}

/// 绑定到透视表的现代化切片器 / 日程表定义
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PivotSlicerSpec {
    pub id: u64,
    pub col: u32,
    pub title: String,
    pub pos: [f32; 2],
    pub width: f32,
    pub height: f32,
    pub columns: u8,
    /// 切片器/日程表视觉预设（0=商务蓝, 1=翡翠绿, 2=暖阳橙, 3=石墨灰, 4=深邃蓝, 5=玫红）
    pub style_preset: u8,
    /// WPS 切片器标题栏「多选」模式开关
    pub multi_select: bool,
    /// Excel object and cache names are independent of their display caption.
    pub native_name: String,
    pub cache_name: String,
    pub timeline: bool,
    /// 日程表周期粒度：0=年，1=季度，2=月（默认），3=日
    pub timeline_level: u8,
    /// 日程表显式日期区间（ISO YYYY-MM-DD 起止）
    pub timeline_range: Option<(String, String)>,
    pub display_sheet: Option<u64>,
}

impl Default for PivotSlicerSpec {
    fn default() -> Self {
        Self {
            id: 0,
            col: 0,
            title: String::new(),
            pos: [520.0, 210.0],
            width: 224.0,
            height: 196.0,
            columns: 1,
            style_preset: 0,
            multi_select: false,
            native_name: String::new(),
            cache_name: String::new(),
            timeline: false,
            timeline_level: 2,
            timeline_range: None,
            display_sheet: None,
        }
    }
}

/// 完整透视表选项集
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PivotTableOptions {
    pub report_layout: ReportLayout,
    pub data_caption: String,
    pub grand_total_caption: Option<String>,
    pub values_axis: ValuesAxis,
    pub values_pos: Option<usize>,
    pub hide_values_row: bool,
    pub merge_labels: bool,
    pub repeat_labels: bool,
    pub compact_indent: u8,
    pub page_over_then_down: bool,
    pub page_wrap: u32,
    pub row_grand_totals: bool,
    pub col_grand_totals: bool,
    pub subtotal_pos: SubtotalPos,
    pub multiple_field_filters: bool,
    pub subtotal_hidden_items: bool,
    pub use_custom_lists: bool,
    pub empty_cell_text: String,
    pub error_cell_text: Option<String>,
    pub style_theme: PivotStyleTheme,
    /// 原始 OOXML 透视表样式名（如 `"PivotStyleLight16"`；`Some("")` / `Some("None")` 表示无样式；`None` 时按 `style_theme` 映射）
    pub style_name: Option<String>,
    pub show_row_headers: bool,
    pub show_col_headers: bool,
    pub show_last_column: bool,
    pub banded_rows: bool,
    pub banded_cols: bool,
    pub autofit_cols: bool,
    pub preserve_formatting: bool,
    pub show_tooltips: bool,
    pub show_drill: bool,
    pub show_headers: bool,
    pub show_drop_downs: bool,
    pub classic_layout: bool,
    pub show_empty_rows: bool,
    pub show_empty_cols: bool,
    pub field_list_sort_az: bool,
    pub print_drill: bool,
    pub item_print_titles: bool,
    pub field_print_titles: bool,
    pub save_data: bool,
    pub enable_drill: bool,
    pub missing_items_limit: Option<u32>,
    pub alt_title: String,
    pub alt_desc: String,
    pub show_data_bars: bool,
    pub highlight_outliers: bool,
    /// The native cache option to refresh when an Office application opens the file.
    pub refresh_on_load: bool,
    pub auto_expand_source: bool,
    /// The source was given as whole columns (`A:E`). `spec.source` ends at their last used row.
    pub source_whole_columns: bool,
    pub auto_refresh: bool,
    pub defer_layout_update: bool,
    /// Page fields with WPS “选择多项” enabled, including a single remaining checked item.
    #[serde(default, with = "sorted_u32_set_serde")]
    pub page_multiple: HashSet<u32>,
    pub row_ext: Vec<AxisFieldExt>,
    pub col_ext: Vec<AxisFieldExt>,
    pub val_ext: Vec<ValueFieldExt>,
    pub collapsed_rows: Vec<Vec<String>>,
    pub collapsed_cols: Vec<Vec<String>>,
    pub calc_fields: Vec<(String, String)>,
    pub calc_items: Vec<(String, String)>,
    /// 计算项求解次序 `(calc_item_name, solve_order)`
    pub solve_order: Vec<(String, i32)>,
    pub slicers: Vec<PivotSlicerSpec>,
    /// Source headers at the last refresh. Fields follow them when columns are reordered.
    pub source_fields: Vec<String>,
    /// Page filters imported on a date group such as the year: the grouping and its kept labels.
    pub page_groups: BTreeMap<u32, (GroupBy, Vec<String>)>,
    /// Additional levels on the same physical date column are conjunctive.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub additional_page_groups: BTreeMap<u32, Vec<(GroupBy, Vec<String>)>>,
    /// 非侵入式切片器/日程表筛选（按源列索引存储允许键；不强行插入可见页筛选行）
    pub slicer_filters: BTreeMap<u32, Vec<String>>,
    #[serde(default, with = "style_overrides_serde")]
    pub cell_style_overrides: BTreeMap<PivotStyleKey, CellStyle>,
}

impl Default for PivotTableOptions {
    fn default() -> Self {
        Self {
            report_layout: ReportLayout::Tabular,
            data_caption: "值".into(),
            grand_total_caption: None,
            values_axis: ValuesAxis::Col,
            values_pos: None,
            hide_values_row: true,
            merge_labels: false,
            repeat_labels: false,
            compact_indent: 1,
            page_over_then_down: false,
            page_wrap: 0,
            row_grand_totals: true,
            col_grand_totals: true,
            subtotal_pos: SubtotalPos::Bottom,
            multiple_field_filters: true,
            subtotal_hidden_items: false,
            use_custom_lists: true,
            empty_cell_text: String::new(),
            error_cell_text: None,
            style_theme: PivotStyleTheme::Blue,
            style_name: None,
            show_row_headers: true,
            show_col_headers: true,
            show_last_column: true,
            banded_rows: true,
            banded_cols: false,
            autofit_cols: true,
            preserve_formatting: true,
            show_tooltips: true,
            show_drill: true,
            show_headers: true,
            show_drop_downs: true,
            classic_layout: false,
            show_empty_rows: false,
            show_empty_cols: false,
            field_list_sort_az: false,
            print_drill: false,
            item_print_titles: true,
            field_print_titles: false,
            save_data: true,
            enable_drill: true,
            missing_items_limit: None,
            alt_title: String::new(),
            alt_desc: String::new(),
            show_data_bars: false,
            highlight_outliers: false,
            refresh_on_load: false,
            auto_expand_source: true,
            source_whole_columns: false,
            auto_refresh: true,
            defer_layout_update: false,
            page_multiple: HashSet::new(),
            row_ext: Vec::new(),
            col_ext: Vec::new(),
            val_ext: Vec::new(),
            collapsed_rows: Vec::new(),
            collapsed_cols: Vec::new(),
            calc_fields: Vec::new(),
            calc_items: Vec::new(),
            solve_order: Vec::new(),
            slicers: Vec::new(),
            source_fields: Vec::new(),
            page_groups: BTreeMap::new(),
            additional_page_groups: BTreeMap::new(),
            slicer_filters: BTreeMap::new(),
            cell_style_overrides: BTreeMap::new(),
        }
    }
}

/// 透视表行语义类型（用于精准着色、数据条与下钻）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotRowKind {
    PageFilter,
    Blank,
    Header,
    /// 压缩/大纲形式下不带数值的父级分组标题行（避免被当作明细行填 0、参与差值/占比计算或触发下钻）
    GroupHeader(usize),
    Detail,
    Subtotal(usize),
    CalcItem,
    GrandTotal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotFilterTarget {
    PageFilter(usize),
    RowField(usize),
    ColField(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PivotFilterButton {
    pub row: u32,
    pub col: u32,
    pub target: PivotFilterTarget,
    pub active: bool,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PivotCollapseButton {
    pub row: u32,
    pub col: u32,
    pub is_row: bool,
    pub path: Vec<String>,
    pub collapsed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrillFilter {
    pub row_path: Vec<String>,
    pub col_path: Vec<String>,
    pub is_grand_row: bool,
    pub is_grand_col: bool,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ValueColStats {
    pub col: u32,
    pub value_idx: usize,
    pub min: f64,
    pub max: f64,
    pub max_abs: f64,
    pub p90: f64,
    pub data_bar: bool,
    pub bar_color: [u8; 3],
    pub highlight_outliers: bool,
}

/// 透视表渲染期动态单元格视觉覆盖（用于外部 Excel/WPS 导入、未把 `PivotStyle*` 烘焙进单元格 `s=` 的透视表）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PivotCellVisual {
    pub fill: Option<[u8; 3]>,
    pub fg: Option<[u8; 3]>,
    pub bold: bool,
    /// 四边回退边框 `[Left, Right, Top, Bottom]`
    pub borders: [Option<Border>; 4],
}

/// 透视表渲染与交互元数据内容（由 [`PivotGridMeta`] 通过 `Arc` 写时复制共享，避免 `Workbook::clone()` 深拷贝万行字符串数组）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotGridMetaInner {
    pub anchor: (u32, u32),
    pub rect: (u32, u32, u32, u32),
    /// 透视表主体宽度（列数，不含页筛选可能更宽的延伸；0 时回退到 `rect` 宽度）
    pub body_cols: u32,
    pub page_filter_rows: u32,
    /// 每个页筛选条目的相对坐标 `(rel_row, rel_label_col, rel_val_col)`（相对 `anchor`）
    pub page_filter_offsets: Vec<(u32, u32, u32)>,
    pub header_rows: u32,
    pub row_label_cols: u32,
    /// Only worksheet merges owned by the report, relative to its anchor.
    pub label_merges: Vec<crate::merges::MergeRect>,
    pub row_kinds: Vec<PivotRowKind>,
    pub row_indents: Vec<u8>,
    pub row_paths_by_grid_row: Vec<Option<Vec<String>>>,
    /// Values-on-rows (`ValuesAxis::Row`) 时记录每一网格行对应的值字段索引
    pub row_value_idx: Vec<Option<usize>>,
    /// 自定义分类汇总行对应的聚合函数（None 表示自动/非自定义汇总行）
    pub row_subtotal_agg: Vec<Option<Agg>>,
    pub col_paths_by_grid_col: Vec<Option<Vec<String>>>,
    pub col_is_grand_total: Vec<bool>,
    pub col_is_subtotal: Vec<bool>,
    pub col_subtotal_agg: Vec<Option<Agg>>,
    pub col_value_idx: Vec<Option<usize>>,
    pub filter_buttons: Vec<PivotFilterButton>,
    pub collapse_buttons: Vec<PivotCollapseButton>,
    pub value_col_stats: Vec<ValueColStats>,
    /// 工作簿 `xl/theme/theme1.xml` 的 12 色调色板（用于精确还原 Excel `PivotStyle*` 主题配色）
    pub theme_accent_palette: Option<[[u8; 3]; 12]>,
    pub source_row_count: usize,
    pub matched_row_count: usize,
    /// 最近一次由 `write_table_styled` 写入各格的样式 ID 快照，用于识别用户的手动格式化覆盖
    pub written_style_ids: Vec<u16>,
    pub written_stride: u32,
    /// Full leaf paths retained by a value filter, including children of collapsed groups.
    ranked_rows: Option<HashSet<Vec<String>>>,
    ranked_cols: Option<HashSet<Vec<String>>>,
    /// Frozen relative-date bounds used by this displayed report, also used when opening details.
    date_predicates: Vec<(u32, crate::pivot_field_filter::date::PreparedDate)>,
    pub(crate) date_styles: Option<crate::pivot_field_filter::date::DateStyles>,
    pub(crate) date_reference_day: Option<f64>,
    /// Lazy O(1) lookup index for `GETPIVOTDATA` (invalidated on `PivotGridMeta::deref_mut`).
    lookup_index: PivotLookupIndexCell,
}

/// Lazy `OnceLock` wrapper for `PivotLookupIndex` so `PivotGridMetaInner` retains `Clone`/`PartialEq`/`Default`.
#[derive(Default)]
struct PivotLookupIndexCell(std::sync::OnceLock<PivotLookupIndex>);

impl Clone for PivotLookupIndexCell {
    fn clone(&self) -> Self {
        Self(std::sync::OnceLock::new())
    }
}

impl std::fmt::Debug for PivotLookupIndexCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PivotLookupIndexCell")
            .field("initialized", &self.0.get().is_some())
            .finish()
    }
}

impl PartialEq for PivotLookupIndexCell {
    #[inline]
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Pre-indexed grid row/column lookup tables for O(1) `GETPIVOTDATA` resolution.
pub(crate) struct PivotLookupIndex {
    values_on_rows: bool,
    exact_rows: HashMap<(Option<usize>, Vec<String>), usize>,
    exact_cols: HashMap<(Option<usize>, Vec<String>), usize>,
    row_level_has_date: Vec<bool>,
    col_level_has_date: Vec<bool>,
    row_level_members: Vec<HashSet<String>>,
    col_level_members: Vec<HashSet<String>>,
}

impl PivotLookupIndex {
    fn build(meta: &PivotGridMetaInner) -> Self {
        let values_on_rows = meta.row_value_idx.iter().any(Option::is_some);
        let mut exact_rows: HashMap<(Option<usize>, Vec<String>), usize> = HashMap::new();
        let mut exact_cols: HashMap<(Option<usize>, Vec<String>), usize> = HashMap::new();
        let mut row_level_has_date: Vec<bool> = Vec::new();
        let mut col_level_has_date: Vec<bool> = Vec::new();
        let mut row_level_members: Vec<HashSet<String>> = Vec::new();
        let mut col_level_members: Vec<HashSet<String>> = Vec::new();

        for (i, k) in meta.row_kinds.iter().enumerate() {
            if !matches!(
                k,
                PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
            ) {
                continue;
            }
            let val_key = if values_on_rows {
                meta.row_value_idx.get(i).copied().flatten()
            } else {
                None
            };
            let path = meta
                .row_paths_by_grid_row
                .get(i)
                .and_then(Option::as_ref)
                .map_or(&[][..], Vec::as_slice);
            if path.len() > row_level_has_date.len() {
                row_level_has_date.resize(path.len(), false);
                row_level_members.resize_with(path.len(), HashSet::new);
            }
            let mut norm = Vec::with_capacity(path.len());
            for (lvl, seg) in path.iter().enumerate() {
                if seg.starts_with("\u{e000}pt:d") {
                    row_level_has_date[lvl] = true;
                }
                let low = seg.to_ascii_lowercase();
                row_level_members[lvl].insert(low.clone());
                norm.push(low);
            }
            exact_rows.entry((val_key, norm)).or_insert(i);
        }

        let start_col = meta.row_label_cols as usize;
        for (i, cp) in meta.col_paths_by_grid_col.iter().enumerate().skip(start_col) {
            let val_key = if values_on_rows {
                None
            } else {
                meta.col_value_idx.get(i).copied().flatten()
            };
            let path = cp.as_ref().map_or(&[][..], Vec::as_slice);
            if path.len() > col_level_has_date.len() {
                col_level_has_date.resize(path.len(), false);
                col_level_members.resize_with(path.len(), HashSet::new);
            }
            let mut norm = Vec::with_capacity(path.len());
            for (lvl, seg) in path.iter().enumerate() {
                if seg.starts_with("\u{e000}pt:d") {
                    col_level_has_date[lvl] = true;
                }
                let low = seg.to_ascii_lowercase();
                col_level_members[lvl].insert(low.clone());
                norm.push(low);
            }
            exact_cols.entry((val_key, norm)).or_insert(i);
        }

        Self {
            values_on_rows,
            exact_rows,
            exact_cols,
            row_level_has_date,
            col_level_has_date,
            row_level_members,
            col_level_members,
        }
    }

    #[inline]
    pub(crate) fn axis_has_date(&self, is_row: bool, level: usize) -> bool {
        let flags = if is_row {
            &self.row_level_has_date
        } else {
            &self.col_level_has_date
        };
        flags.get(level).copied().unwrap_or(false)
    }

    #[inline]
    pub(crate) fn axis_has_member(&self, is_row: bool, level: usize, key: &str) -> bool {
        let members = if is_row {
            &self.row_level_members
        } else {
            &self.col_level_members
        };
        let Some(set) = members.get(level) else {
            return false;
        };
        set.contains(&key.to_ascii_lowercase())
    }

    /// Returns `Some(result)` when the O(1) exact index is mathematically authoritative,
    /// or `None` when a legacy/ambiguous key requires falling back to linear `member_matches` scan.
    pub(crate) fn find_row(&self, value: usize, keys: &[Option<String>]) -> Option<Option<usize>> {
        let mut norm = Vec::with_capacity(keys.len());
        let mut saw_none = false;
        for k in keys {
            match k {
                Some(s) => {
                    if saw_none {
                        // A non-contiguous `None` before `Some` can never match `path.iter().zip(keys)`.
                        return Some(None);
                    }
                    if crate::pivot::legacy_ambiguous(s) {
                        return None;
                    }
                    norm.push(s.to_ascii_lowercase());
                }
                None => saw_none = true,
            }
        }
        let val_key = self.values_on_rows.then_some(value);
        Some(self.exact_rows.get(&(val_key, norm)).copied())
    }

    /// Returns `Some(result)` when the O(1) exact index is mathematically authoritative,
    /// or `None` when a legacy/ambiguous key requires falling back to linear `member_matches` scan.
    pub(crate) fn find_col(&self, value: usize, keys: &[Option<String>]) -> Option<Option<usize>> {
        let mut norm = Vec::with_capacity(keys.len());
        let mut saw_none = false;
        for k in keys {
            match k {
                Some(s) => {
                    if saw_none {
                        return Some(None);
                    }
                    if crate::pivot::legacy_ambiguous(s) {
                        return None;
                    }
                    norm.push(s.to_ascii_lowercase());
                }
                None => saw_none = true,
            }
        }
        let val_key = (!self.values_on_rows).then_some(value);
        Some(self.exact_cols.get(&(val_key, norm)).copied())
    }
}

impl PivotGridMetaInner {
    /// GETPIVOTDATA receives a serial for both DATE(...) and its numeric twin.
    /// Check the indexed members without scanning the source on each click.
    pub fn ambiguous_serial(&self, is_row: bool, level: usize, key: &str) -> bool {
        let Some(serial) = member_number(key) else { return false };
        let index = self.lookup_index();
        index.axis_has_date(is_row, level)
            && index.axis_has_member(is_row, level, &member_key(&Value::Number(serial), &GroupBy::None))
            && index.axis_has_member(is_row, level, &crate::pivot::typed_member_key(&Value::Number(serial), &GroupBy::None, true))
    }

    #[inline]
    pub(crate) fn lookup_index(&self) -> &PivotLookupIndex {
        self.lookup_index
            .0
            .get_or_init(|| PivotLookupIndex::build(self))
    }
}

/// 透视表渲染与交互元数据（`Arc` CoW 共享：`Workbook::clone()` / `PivotTableModel::clone()` O(1) 零深拷贝）。
#[derive(Clone, Debug)]
pub struct PivotGridMeta {
    inner: std::sync::Arc<PivotGridMetaInner>,
    // Process-local freshness, excluded from report equality and sync. Updating
    // a sibling after a write outside its source must not clone the whole grid.
    pub source_formats: Option<crate::pivot_source::SourceFormats>,
    /// Current-source paths cannot be used for a different saved grid.
    pub stale_grid: bool,
}

impl Default for PivotGridMeta {
    fn default() -> Self {
        static EMPTY: std::sync::OnceLock<std::sync::Arc<PivotGridMetaInner>> =
            std::sync::OnceLock::new();
        Self {
            inner: EMPTY.get_or_init(|| std::sync::Arc::new(PivotGridMetaInner::default())).clone(),
            source_formats: None,
            stale_grid: false,
        }
    }
}

impl PartialEq for PivotGridMeta {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.inner, &other.inner) || *self.inner == *other.inner
    }
}

impl std::ops::Deref for PivotGridMeta {
    type Target = PivotGridMetaInner;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::ops::DerefMut for PivotGridMeta {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        let inner = std::sync::Arc::make_mut(&mut self.inner);
        inner.lookup_index.0.take();
        inner
    }
}

impl PivotGridMeta {
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.inner, &other.inner)
    }

    #[inline]
    pub fn from_inner(inner: PivotGridMetaInner) -> Self {
        Self { inner: std::sync::Arc::new(inner), source_formats: None, stale_grid: false }
    }

    pub fn label_merge_ranges(&self) -> impl Iterator<Item = crate::merges::MergeRect> + '_ {
        let (row, col) = self.anchor;
        self.label_merges.iter().map(move |&(a,b,c,d)| (row+a, col+b, row+c, col+d))
    }

    pub fn remove_label_merges(&self, sheet: &mut Sheet) {
        if self.label_merges.is_empty() || sheet.merges.is_empty() { return }
        let owned: HashSet<_> = self.label_merge_ranges().collect();
        if sheet.merges.iter().any(|r| owned.contains(r)) {
            sheet.merges.retain(|r| !owned.contains(r));
            sheet.merges_dirty = true;
        }
    }

    pub fn contains(&self, r: u32, c: u32) -> bool {
        r >= self.rect.0 && r <= self.rect.2 && c >= self.rect.1 && c <= self.rect.3
    }

    pub fn row_kind(&self, r: u32) -> Option<PivotRowKind> {
        let rel = r.checked_sub(self.anchor.0)? as usize;
        self.row_kinds.get(rel).copied()
    }

    pub fn value_idx_at(&self, rel_r: usize, rel_c: usize) -> Option<usize> {
        self.row_value_idx
            .get(rel_r)
            .copied()
            .flatten()
            .or_else(|| self.col_value_idx.get(rel_c).copied().flatten())
    }

    fn style_override_at<'a>(&self, opts: &'a PivotTableOptions, r: u32, c: u32) -> Option<&'a CellStyle> {
        let key = self.style_key_at(r, c)?;
        opts.cell_style_overrides.get(&key).or_else(|| {
            let tagged = match &key {
                PivotStyleKey::LabelCell { row_kind, .. } | PivotStyleKey::DataCell { row_kind, .. } => {
                    row_kind & 0x80 != 0
                }
                _ => false,
            };
            if !tagged {
                return None;
            }
            let legacy = self.style_key(r, c, false)?;
            opts.cell_style_overrides.get(&legacy)
        })
    }

    pub fn style_key_at(&self, r: u32, c: u32) -> Option<PivotStyleKey> {
        self.style_key(r, c, true)
    }

    fn style_key(&self, r: u32, c: u32, tag_aggregate: bool) -> Option<PivotStyleKey> {
        if !self.contains(r, c) {
            return None;
        }
        let rel_r = (r - self.anchor.0) as usize;
        let rel_c = (c - self.anchor.1) as usize;
        let rk = *self.row_kinds.get(rel_r)?;
        let kind_code = match rk {
            PivotRowKind::PageFilter => 0u8,
            PivotRowKind::Blank => return None,
            PivotRowKind::Header => 2,
            PivotRowKind::GroupHeader(d) => 10u8.saturating_add(d.min(20) as u8),
            PivotRowKind::Detail => 3,
            PivotRowKind::Subtotal(d) => 40u8.saturating_add(d.min(20) as u8),
            PivotRowKind::CalcItem => 4,
            PivotRowKind::GrandTotal => 5,
        };
        match rk {
            PivotRowKind::PageFilter => {
                if let Some((fi, &(_, pc1, _pc2))) = self
                    .page_filter_offsets
                    .iter()
                    .enumerate()
                    .find(|&(_, &(pr, c1, c2))| pr == rel_r as u32 && (rel_c as u32 == c1 || rel_c as u32 == c2))
                {
                    return Some(if rel_c as u32 == pc1 {
                        PivotStyleKey::PageLabel(fi)
                    } else {
                        PivotStyleKey::PageValue(fi)
                    });
                }
                if rel_c == 0 {
                    Some(PivotStyleKey::PageLabel(rel_r))
                } else if rel_c == 1 {
                    Some(PivotStyleKey::PageValue(rel_r))
                } else {
                    None
                }
            }
            PivotRowKind::Header => {
                let hr = rel_r.saturating_sub(self.page_filter_rows as usize);
                Some(PivotStyleKey::Header(hr, rel_c))
            }
            PivotRowKind::Detail
            | PivotRowKind::Subtotal(_)
            | PivotRowKind::GrandTotal
            | PivotRowKind::GroupHeader(_)
            | PivotRowKind::CalcItem => {
                let mut rp = self
                    .row_paths_by_grid_row
                    .get(rel_r)
                    .and_then(|o| o.clone())
                    .unwrap_or_default();
                // The high bit is outside existing kind codes (0..=60).
                // Only the style key is tagged. Member paths used for calculations never change.
                let mut kind_code = kind_code;
                if tag_aggregate {
                    let row = self.row_subtotal_agg.get(rel_r).copied().flatten();
                    let col = self.col_subtotal_agg.get(rel_c).copied().flatten();
                    if row.is_some() || col.is_some() {
                        kind_code |= 0x80;
                        let tag = |agg: Option<Agg>| match agg {
                            None => "",
                            Some(Agg::DistinctCount) => "distinctCount",
                            Some(Agg::Median) => "median",
                            Some(a) => a.ooxml_subtotal().unwrap_or("unknown"),
                        };
                        rp.push(format!("subtotal:{}:{}", tag(row), tag(col)));
                    }
                }
                if rel_c < self.row_label_cols as usize {
                    Some(PivotStyleKey::LabelCell {
                        row_path: rp,
                        row_kind: kind_code,
                        label_col: rel_c,
                        val_idx: self.row_value_idx.get(rel_r).copied().flatten(),
                    })
                } else {
                    let cp = self
                        .col_paths_by_grid_col
                        .get(rel_c)
                        .and_then(|o| o.clone())
                        .unwrap_or_default();
                    Some(PivotStyleKey::DataCell {
                        row_path: rp,
                        col_path: cp,
                        row_kind: kind_code,
                        val_idx: self.value_idx_at(rel_r, rel_c),
                        is_grand_col: self.col_is_grand_total.get(rel_c).copied().unwrap_or(false),
                        is_sub_col: self.col_is_subtotal.get(rel_c).copied().unwrap_or(false),
                    })
                }
            }
            PivotRowKind::Blank => None,
        }
    }

    pub fn record_written_styles(&mut self, sheet: &Sheet) {
        let (r0, c0, r1, c1) = self.rect;
        if r1 < r0 || c1 < c0 {
            self.written_style_ids.clear();
            self.written_stride = 0;
            return;
        }
        let h = r1 - r0 + 1;
        let w = c1 - c0 + 1;
        let total = (h as usize).saturating_mul(w as usize);
        if total == 0 || total > 2_000_000 {
            self.written_style_ids.clear();
            self.written_stride = 0;
            return;
        }
        let stride = w as usize;
        let mut ids = vec![0u16; total];
        let has_row_styles = !sheet.row_styles.is_empty();
        let p_lo = r0 / PAGE_ROWS;
        let p_hi = r1 / PAGE_ROWS;
        for rel_c in 0..stride {
            let col = c0 + rel_c as u32;
            let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
            for pi in p_lo..=p_hi {
                let base = pi * PAGE_ROWS;
                let lo = r0.saturating_sub(base) as usize;
                let hi = (r1 - base).min(PAGE_ROWS - 1) as usize;
                match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
                    Some(StyleColumn::Uniform(sid)) => {
                        let sid = *sid;
                        if sid != 0 {
                            for r_off in lo..=hi {
                                let rel_r = (base + r_off as u32 - r0) as usize;
                                ids[rel_r * stride + rel_c] = sid;
                            }
                        }
                    }
                    Some(StyleColumn::Sparse { rows, ids: sparse_ids }) => {
                        let lo_w = lo / 64;
                        let lo_b = lo % 64;
                        let mut rank = rows[..lo_w].iter().map(|w| w.count_ones()).sum::<u32>()
                            + (rows[lo_w] & ((1u64 << lo_b) - 1)).count_ones();
                        for r_off in lo..=hi {
                            let w_idx = r_off / 64;
                            let bit = 1u64 << (r_off % 64);
                            let sid = if (rows[w_idx] & bit) != 0 {
                                let v = sparse_ids[rank as usize];
                                rank += 1;
                                v
                            } else if has_row_styles {
                                let abs_r = base + r_off as u32;
                                sheet.row_styles.get(&abs_r).copied().unwrap_or(col_fb)
                            } else {
                                col_fb
                            };
                            if sid != 0 {
                                let rel_r = (base + r_off as u32 - r0) as usize;
                                ids[rel_r * stride + rel_c] = sid;
                            }
                        }
                    }
                    None => {
                        if has_row_styles {
                            for r_off in lo..=hi {
                                let abs_r = base + r_off as u32;
                                let sid = sheet.row_styles.get(&abs_r).copied().unwrap_or(col_fb);
                                if sid != 0 {
                                    let rel_r = (abs_r - r0) as usize;
                                    ids[rel_r * stride + rel_c] = sid;
                                }
                            }
                        } else if col_fb != 0 {
                            for r_off in lo..=hi {
                                let rel_r = (base + r_off as u32 - r0) as usize;
                                ids[rel_r * stride + rel_c] = col_fb;
                            }
                        }
                    }
                }
            }
        }
        self.written_style_ids = ids;
        self.written_stride = w;
    }

    /// 针对任意透视表数据格构建下钻明细条件；点击表头或页筛选返回 None。
    pub fn drill_filter_at(&self, r: u32, c: u32) -> Option<DrillFilter> {
        if self.stale_grid || !self.contains(r, c) {
            return None;
        }
        let rel_r = (r - self.anchor.0) as usize;
        let rel_c = (c - self.anchor.1) as usize;
        let rk = *self.row_kinds.get(rel_r)?;
        if !matches!(
            rk,
            PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
        ) {
            return None;
        }
        // 只对值列生效（行标签列不触发下钻）
        if rel_c < self.row_label_cols as usize || self.value_idx_at(rel_r, rel_c).is_none() {
            return None;
        }
        let is_grand_row = matches!(rk, PivotRowKind::GrandTotal);
        let is_grand_col = self.col_is_grand_total.get(rel_c).copied().unwrap_or(false);
        let row_path = self
            .row_paths_by_grid_row
            .get(rel_r)
            .and_then(|o| o.clone())
            .unwrap_or_default();
        let col_path = self
            .col_paths_by_grid_col
            .get(rel_c)
            .and_then(|o| o.clone())
            .unwrap_or_default();
        let mut parts: Vec<String> = Vec::new();
        if !row_path.is_empty() {
            parts.push(row_path.iter().map(|k| member_caption(k)).collect::<Vec<_>>().join("-"));
        } else if is_grand_row {
            parts.push("总计".into());
        }
        if !col_path.is_empty() {
            parts.push(col_path.iter().map(|k| member_caption(k)).collect::<Vec<_>>().join("-"));
        }
        let label = if parts.is_empty() {
            "明细".into()
        } else {
            parts.join("_")
        };
        Some(DrillFilter {
            row_path,
            col_path,
            is_grand_row,
            is_grand_col,
            label,
        })
    }

    pub fn value_stats_for_col(&self, c: u32) -> Option<&ValueColStats> {
        self.value_col_stats.iter().find(|s| s.col == c)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let path_vec_bytes = |paths: &[Option<Vec<String>>]| -> usize {
            paths.len() * std::mem::size_of::<Option<Vec<String>>>()
                + paths
                    .iter()
                    .flatten()
                    .map(|p| {
                        p.capacity() * std::mem::size_of::<String>()
                            + p.iter().map(String::capacity).sum::<usize>()
                    })
                    .sum::<usize>()
        };
        let ranked_bytes = |set: &Option<HashSet<Vec<String>>>| -> usize {
            set.as_ref().map_or(0, |s| {
                s.capacity() * std::mem::size_of::<Vec<String>>()
                    + s.iter()
                        .map(|p| {
                            p.capacity() * std::mem::size_of::<String>()
                                + p.iter().map(String::capacity).sum::<usize>()
                        })
                        .sum::<usize>()
            })
        };
        self.page_filter_offsets.capacity() * std::mem::size_of::<(u32, u32, u32)>()
            + self.label_merges.capacity() * std::mem::size_of::<crate::merges::MergeRect>()
            + self.row_kinds.capacity() * std::mem::size_of::<PivotRowKind>()
            + self.row_indents.capacity()
            + path_vec_bytes(&self.row_paths_by_grid_row)
            + self.row_value_idx.capacity() * std::mem::size_of::<Option<usize>>()
            + self.row_subtotal_agg.capacity() * std::mem::size_of::<Option<Agg>>()
            + path_vec_bytes(&self.col_paths_by_grid_col)
            + self.col_is_grand_total.capacity()
            + self.col_is_subtotal.capacity()
            + self.col_subtotal_agg.capacity() * std::mem::size_of::<Option<Agg>>()
            + self.col_value_idx.capacity() * std::mem::size_of::<Option<usize>>()
            + self.filter_buttons.capacity() * std::mem::size_of::<PivotFilterButton>()
            + self.filter_buttons.iter().map(|b| b.label.capacity()).sum::<usize>()
            + self.collapse_buttons.capacity() * std::mem::size_of::<PivotCollapseButton>()
            + self
                .collapse_buttons
                .iter()
                .map(|b| {
                    b.path.capacity() * std::mem::size_of::<String>()
                        + b.path.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.value_col_stats.capacity() * std::mem::size_of::<ValueColStats>()
            + self.written_style_ids.capacity() * std::mem::size_of::<u16>()
            + ranked_bytes(&self.ranked_rows)
            + ranked_bytes(&self.ranked_cols)
    }
}

/// 一等公民工作簿级透视表对象（同表/跨表多透视共存、持久化、撤销、实时刷新）
#[derive(Clone, Debug, PartialEq)]
pub struct PivotTableModel {
    pub id: u64,
    pub name: String,
    pub source_sheet: String,
    pub source_sheet_id: Option<u64>,
    pub target_sheet: usize,
    pub anchor: (u32, u32),
    pub rect: (u32, u32, u32, u32),
    pub spec: PivotSpec2,
    pub options: PivotTableOptions,
    /// 最近一次计算时源表的版本号（用于 O(1) 检测源数据是否变动）
    pub last_source_rev: u64,
    /// 若来自打开的 `.xlsx` 部件（如 `xl/pivotTables/pivotTable1.xml`），记录路径
    pub imported_part: Option<String>,
    /// Original worksheet pivot-cache relationship, used to retain shared report connections.
    pub imported_cache: Option<String>,
    pub source_name: Option<String>,
    /// 导入的透视表若从未被用户改动，保存时保留原 XML；改动后重写
    pub modified: bool,
    /// 导入透视表自带的原生 `<formats>`、`<conditionalFormats>`、`<chartFormats>` 片段，
    /// 供刷新重建 `pivotTable*.xml` 时按 ECMA-376 顺序原样回写。
    pub preserved_formats_xml: Option<String>,
    pub preserved_cf_xml: Option<String>,
    pub preserved_chart_formats_xml: Option<String>,
    pub last_meta: PivotGridMeta,
}

impl PivotTableModel {
    pub(crate) fn shares_cache(&self, other: &Self) -> bool {
        self.imported_cache.is_some()
            && self.imported_cache == other.imported_cache
            && self.source_sheet == other.source_sheet
            && self.spec.source == other.spec.source
    }
    pub fn needs_rebuild(&self, wb: &crate::model::Workbook) -> bool {
        self.modified
            || self.imported_part.is_none()
            || wb.pivots.iter().any(|p| p.modified && p.shares_cache(self))
    }

    /// 除落盘记录外是否为同一份定义。
    ///
    /// 保存回执会给实时模型补登 `imported_part` / `imported_cache` 并清除 `modified`。
    /// 这三项记录部件写到了哪里，不是用户编辑，不能据此判定撤销前提已失效。
    /// 完整解构保证新增字段时必须在此明确归类。
    pub(crate) fn same_definition(&self, other: &Self) -> bool {
        let Self {
            id,
            name,
            source_sheet,
            source_sheet_id,
            target_sheet,
            anchor,
            rect,
            spec,
            options,
            last_source_rev,
            imported_part: _,
            imported_cache: _,
            source_name,
            modified: _,
            preserved_formats_xml,
            preserved_cf_xml,
            preserved_chart_formats_xml,
            last_meta,
        } = self;
        *id == other.id
            && *name == other.name
            && *source_sheet == other.source_sheet
            && *source_sheet_id == other.source_sheet_id
            && *target_sheet == other.target_sheet
            && *anchor == other.anchor
            && *rect == other.rect
            && *spec == other.spec
            && *options == other.options
            && *last_source_rev == other.last_source_rev
            && *source_name == other.source_name
            && *preserved_formats_xml == other.preserved_formats_xml
            && *preserved_cf_xml == other.preserved_cf_xml
            && *preserved_chart_formats_xml == other.preserved_chart_formats_xml
            && *last_meta == other.last_meta
    }

    /// Lightweight clone for `compute_table*`: avoids pinning or CoW-forking the previous
    /// `Arc`-backed `last_meta` while preserving the only `last_meta` inputs consumed by
    /// computation (`theme_accent_palette`, `date_styles`).
    pub fn clone_for_compute(&self) -> Self {
        let mut last_meta = PivotGridMeta::default();
        last_meta.theme_accent_palette = self.last_meta.theme_accent_palette;
        last_meta.date_styles = self.last_meta.date_styles.clone();
        Self {
            id: self.id,
            name: self.name.clone(),
            source_sheet: self.source_sheet.clone(),
            source_sheet_id: self.source_sheet_id,
            target_sheet: self.target_sheet,
            anchor: self.anchor,
            rect: self.rect,
            spec: self.spec.clone(),
            options: self.options.clone(),
            last_source_rev: self.last_source_rev,
            imported_part: self.imported_part.clone(),
            imported_cache: self.imported_cache.clone(),
            source_name: self.source_name.clone(),
            modified: self.modified,
            preserved_formats_xml: self.preserved_formats_xml.clone(),
            preserved_cf_xml: self.preserved_cf_xml.clone(),
            preserved_chart_formats_xml: self.preserved_chart_formats_xml.clone(),
            last_meta,
        }
    }

    /// Lightweight clone for `write_table_styled`: preserves `anchor` and `label_merges`
    /// needed to clear previous label merges without pinning or CoW-forking the previous
    /// `Arc`-backed `last_meta`.
    pub fn clone_for_write(&self) -> Self {
        let mut last_meta = PivotGridMeta::default();
        last_meta.anchor = self.last_meta.anchor;
        last_meta.label_merges = self.last_meta.label_merges.clone();
        Self {
            id: self.id,
            name: self.name.clone(),
            source_sheet: self.source_sheet.clone(),
            source_sheet_id: self.source_sheet_id,
            target_sheet: self.target_sheet,
            anchor: self.anchor,
            rect: self.rect,
            spec: self.spec.clone(),
            options: self.options.clone(),
            last_source_rev: self.last_source_rev,
            imported_part: self.imported_part.clone(),
            imported_cache: self.imported_cache.clone(),
            source_name: self.source_name.clone(),
            modified: self.modified,
            preserved_formats_xml: self.preserved_formats_xml.clone(),
            preserved_cf_xml: self.preserved_cf_xml.clone(),
            preserved_chart_formats_xml: self.preserved_chart_formats_xml.clone(),
            last_meta,
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let opt_str = |s: &Option<String>| s.as_ref().map_or(0, String::capacity);
        let paths = |v: &[Vec<String>]| -> usize {
            v.len() * std::mem::size_of::<Vec<String>>()
                + v.iter()
                    .map(|p| {
                        p.capacity() * std::mem::size_of::<String>()
                            + p.iter().map(String::capacity).sum::<usize>()
                    })
                    .sum::<usize>()
        };
        std::mem::size_of::<Self>()
            + self.name.capacity()
            + self.source_sheet.capacity()
            + opt_str(&self.imported_part)
            + opt_str(&self.imported_cache)
            + opt_str(&self.source_name)
            + opt_str(&self.preserved_formats_xml)
            + opt_str(&self.preserved_cf_xml)
            + opt_str(&self.preserved_chart_formats_xml)
            + self.options.data_caption.capacity()
            + opt_str(&self.options.grand_total_caption)
            + self.options.empty_cell_text.capacity()
            + opt_str(&self.options.error_cell_text)
            + opt_str(&self.options.style_name)
            + self.options.alt_title.capacity()
            + self.options.alt_desc.capacity()
            + paths(&self.options.collapsed_rows)
            + paths(&self.options.collapsed_cols)
            + self
                .options
                .slicer_filters
                .values()
                .map(|v| {
                    v.capacity() * std::mem::size_of::<String>()
                        + v.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.options.cell_style_overrides.len()
                * (std::mem::size_of::<PivotStyleKey>() + std::mem::size_of::<CellStyle>() + 64)
            + self.last_meta.heap_bytes()
    }
    pub fn new(
        name: String,
        source_sheet: String,
        source_sheet_id: Option<u64>,
        target_sheet: usize,
        anchor: (u32, u32),
        spec: PivotSpec2,
    ) -> Self {
        let mut m = Self {
            id: next_pivot_id(),
            name,
            source_sheet,
            source_sheet_id,
            target_sheet,
            anchor,
            rect: (anchor.0, anchor.1, anchor.0, anchor.1),
            spec,
            options: PivotTableOptions::default(),
            last_source_rev: 0,
            imported_part: None,
            imported_cache: None,
            source_name: None,
            modified: true,
            preserved_formats_xml: None,
            preserved_cf_xml: None,
            preserved_chart_formats_xml: None,
            last_meta: PivotGridMeta::default(),
        };
        m.ensure_ext_synced();
        m
    }

    /// 报表是否有任何筛选在生效（页筛选、非侵入式切片器或行/列字段筛选）。
    pub fn has_active_filter(&self) -> bool {
        self.spec.filters.iter().any(|f| !f.keep.is_empty())
            || self.options.slicer_filters.iter().any(|(col, keep)| {
                !keep.is_empty() && !self.spec.filters.iter().any(|f| f.col == *col)
            })
            || self.options.row_ext.iter().chain(&self.options.col_ext).any(AxisFieldExt::is_filtered)
    }

    /// 该行是否承载分类汇总。Excel 默认「在组顶部显示分类汇总」时，汇总值就写在分组标题行上。
    pub fn is_subtotal_row(&self, kind: PivotRowKind) -> bool {
        match kind {
            PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem => true,
            PivotRowKind::GroupHeader(depth) => {
                self.options.subtotal_pos == SubtotalPos::Top
                    && self.options.report_layout != ReportLayout::Tabular
                    && depth + 1 < self.spec.rows.len()
                    && self.options.row_ext.get(depth).is_none_or(|ext| {
                        matches!(ext.effective_subtotal_mode(), SubtotalMode::Auto)
                    })
                    && (self.options.values_axis != ValuesAxis::Row
                        || self.spec.values.len() + self.options.calc_fields.len() < 2)
            }
            _ => false,
        }
    }

    pub fn ensure_ext_synced(&mut self) {
        self.options.page_multiple.retain(|col| self.spec.filters.iter().any(|field| field.col == *col));
        self.options.page_groups.retain(|col, _| self.spec.filters.iter().any(|field| field.col == *col));
        self.options.additional_page_groups.retain(|col, _| self.options.page_groups.contains_key(col));
        self.options
            .row_ext
            .resize_with(self.spec.rows.len(), AxisFieldExt::default);
        self.options
            .col_ext
            .resize_with(self.spec.cols.len(), AxisFieldExt::default);
        self.options
            .val_ext
            .resize_with(self.spec.values.len(), ValueFieldExt::default);
        // 同步 legacy PivotLayout 字段供 OOXML 写入器使用
        self.spec.layout.tabular = self.options.report_layout == ReportLayout::Tabular;
        self.spec.layout.subtotals = self.options.subtotal_pos != SubtotalPos::Off;
        self.spec.layout.grand_totals =
            self.options.row_grand_totals || self.options.col_grand_totals;
        self.spec.layout.sort = match self.options.row_ext.first().map(|e| e.sort) {
            Some(FieldSortMode::Source | FieldSortMode::Manual) => AxisSort::Source,
            _ => AxisSort::Pinyin,
        };
    }

    /// 收集当前透视表有效的用户手动样式覆盖（已快照覆盖 + 工作表上尚未刷新的新增样式改动）。
    pub fn effective_style_overrides(&self, sheet: Option<&Sheet>, styles: &StyleTable) -> BTreeMap<PivotStyleKey, CellStyle> {
        let mut overrides = self.options.cell_style_overrides.clone();
        if !self.options.preserve_formatting
            || self.last_meta.written_style_ids.is_empty()
            || self.last_meta.written_stride == 0
        {
            return overrides;
        }
        let Some(sheet) = sheet else {
            return overrides;
        };
        let stride = self.last_meta.written_stride as usize;
        let (r0, c0, r1, c1) = self.last_meta.rect;
        if r1 < r0 || c1 < c0 {
            return overrides;
        }
        let written = &self.last_meta.written_style_ids;
        let has_row_styles = !sheet.row_styles.is_empty();
        let p_lo = r0 / PAGE_ROWS;
        let p_hi = r1 / PAGE_ROWS;
        let mut check_cell = |r: u32, c: u32, actual: u16| {
            let rel_r = (r - r0) as usize;
            let rel_c = (c - c0) as usize;
            let Some(&expected) = written.get(rel_r * stride + rel_c) else {
                return;
            };
            if actual == expected {
                return;
            }
            let Some(key) = self.last_meta.style_key_at(r, c) else {
                return;
            };
            if actual == 0 {
                overrides.remove(&key);
            } else {
                overrides.insert(key, styles.get(actual).clone());
            }
        };
        for col in c0..=c1 {
            let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
            for pi in p_lo..=p_hi {
                let base = pi * PAGE_ROWS;
                let lo = r0.saturating_sub(base) as usize;
                let hi = (r1 - base).min(PAGE_ROWS - 1) as usize;
                match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
                    Some(StyleColumn::Uniform(sid)) => {
                        let sid = *sid;
                        for r_off in lo..=hi {
                            check_cell(base + r_off as u32, col, sid);
                        }
                    }
                    Some(StyleColumn::Sparse { rows, ids: sparse_ids }) => {
                        let lo_w = lo / 64;
                        let lo_b = lo % 64;
                        let mut rank = rows[..lo_w].iter().map(|w| w.count_ones()).sum::<u32>()
                            + (rows[lo_w] & ((1u64 << lo_b) - 1)).count_ones();
                        for r_off in lo..=hi {
                            let abs_r = base + r_off as u32;
                            let w_idx = r_off / 64;
                            let bit = 1u64 << (r_off % 64);
                            let actual = if (rows[w_idx] & bit) != 0 {
                                let v = sparse_ids[rank as usize];
                                rank += 1;
                                v
                            } else if has_row_styles {
                                sheet.row_styles.get(&abs_r).copied().unwrap_or(col_fb)
                            } else {
                                col_fb
                            };
                            check_cell(abs_r, col, actual);
                        }
                    }
                    None => {
                        if has_row_styles {
                            for r_off in lo..=hi {
                                let abs_r = base + r_off as u32;
                                let actual =
                                    sheet.row_styles.get(&abs_r).copied().unwrap_or(col_fb);
                                check_cell(abs_r, col, actual);
                            }
                        } else {
                            for r_off in lo..=hi {
                                check_cell(base + r_off as u32, col, col_fb);
                            }
                        }
                    }
                }
            }
        }
        overrides
    }

    /// 刷新前快照用户在透视表单元格上手动施加的样式覆盖，供「更新时保留单元格格式」跨刷新还原。
    pub fn snapshot_user_style_overrides(&mut self, sheet: &Sheet, styles: &StyleTable) {
        if !self.options.preserve_formatting
            || self.last_meta.written_style_ids.is_empty()
            || self.last_meta.written_stride == 0
        {
            return;
        }
        self.options.cell_style_overrides = self.effective_style_overrides(Some(sheet), styles);
    }

    /// Data fields share a caption namespace, including repeated uses of the same source column.
    pub fn value_captions(&self, source: &Sheet) -> Vec<String> {
        let names = source_field_names(source, self.spec.source);
        let mut used: HashSet<String> = self.options.calc_fields.iter()
            .map(|(name, _)| name.to_lowercase()).collect();
        self.spec.values.iter().map(|field| {
            let base = field.label.as_deref().filter(|s| !s.is_empty()).map(str::to_owned)
                .unwrap_or_else(|| {
                    let name = field.col.checked_sub(self.spec.source.1)
                        .and_then(|offset| names.get(offset as usize)).cloned()
                        .unwrap_or_else(|| col_label(field.col));
                    format!("{}:{name}", crate::pivot::agg_prefix(field.agg))
                });
            let caption = available_value_caption(&base, &used);
            used.insert(caption.to_lowercase());
            caption
        }).collect()
    }

    /// All displayed measure captions in engine slot order: regular `ValueField`s followed by
    /// all declared calculated fields in declaration order (matching `compile_calc_fields_plan`
    /// and `compute_table_inner` value indices 1:1, including forward-referencing and invalid
    /// placeholders).
    pub fn all_value_captions(&self, source: &Sheet) -> Vec<String> {
        let mut caps = self.value_captions(source);
        caps.extend(self.options.calc_fields.iter().map(|(cname, _)| cname.clone()));
        caps
    }

    pub fn contains_cell(&self, sheet_idx: usize, r: u32, c: u32) -> bool {
        self.target_sheet == sheet_idx
            && r >= self.rect.0
            && r <= self.rect.2
            && c >= self.rect.1
            && c <= self.rect.3
    }

    /// 根据 OOXML `<pivotTableStyleInfo>` 与工作簿主题色，实时解析指定单元格的透视表回退样式。
    /// 供网格渲染层在单元格未显式设置底色/边框/加粗时动态应用（对齐 Excel/WPS 行为）。
    pub fn render_cell_style(&self, r: u32, c: u32) -> Option<PivotCellVisual> {
        let meta = &self.last_meta;
        if !meta.contains(r, c) {
            return None;
        }
        let style_name = self
            .options
            .style_name
            .as_deref()
            .unwrap_or_else(|| self.options.style_theme.ooxml_name());
        if style_name.is_empty() || style_name.eq_ignore_ascii_case("none") {
            return None;
        }
        let rel_r = r.checked_sub(meta.anchor.0)?;
        let rel_c = c.checked_sub(meta.anchor.1)?;
        let rk = meta.row_kinds.get(rel_r as usize).copied()?;
        if rk == PivotRowKind::Blank {
            return None;
        }
        let theme_pal = meta
            .theme_accent_palette
            .unwrap_or(crate::style_theme::DEFAULT_THEME_PALETTE);
        let vis = resolve_pivot_style_visual(style_name, self.options.style_theme, &theme_pal)?;

        if rk == PivotRowKind::PageFilter {
            let in_page_cell = if meta.page_filter_offsets.is_empty() {
                rel_c <= 1
            } else {
                meta.page_filter_offsets
                    .iter()
                    .any(|&(pr, pc1, pc2)| pr == rel_r && rel_c >= pc1 && rel_c <= pc2)
            };
            if !in_page_cell {
                return None;
            }
            let is_bottom_page_row = if meta.page_filter_offsets.is_empty() {
                meta.row_kinds.get(rel_r as usize + 1) != Some(&PivotRowKind::PageFilter)
            } else {
                !meta
                    .page_filter_offsets
                    .iter()
                    .any(|&(pr, pc1, pc2)| pr > rel_r && rel_c >= pc1 && rel_c <= pc2)
            };
            let mut borders = [None; 4];
            if is_bottom_page_row
                && let Some(bc) = vis.page_border
            {
                borders[BorderSide::Bottom.idx()] = Some(Border { style: 1, color: bc });
            }
            if vis.page_bg.is_none() && borders.iter().all(Option::is_none) {
                return None;
            }
            return Some(PivotCellVisual {
                fill: vis.page_bg,
                fg: None,
                bold: false,
                borders,
            });
        }

        let body_w = if meta.body_cols > 0 {
            meta.body_cols
        } else {
            meta.rect.3.saturating_sub(meta.anchor.1) + 1
        };
        if rel_c >= body_w {
            return None;
        }

        let rk = if self.is_subtotal_row(rk) { PivotRowKind::Subtotal(0) } else { rk };
        match rk {
            PivotRowKind::Header => {
                let mut borders = [None; 4];
                let is_last_header =
                    meta.row_kinds.get(rel_r as usize + 1) != Some(&PivotRowKind::Header);
                if is_last_header
                    && let Some(bc) = vis.header_bottom
                {
                    borders[BorderSide::Bottom.idx()] = Some(Border { style: 1, color: bc });
                }
                if !self.options.show_col_headers {
                    if borders.iter().all(Option::is_none) {
                        return None;
                    }
                    return Some(PivotCellVisual {
                        fill: None,
                        fg: None,
                        bold: false,
                        borders,
                    });
                }
                Some(PivotCellVisual {
                    fill: vis.header_bg,
                    fg: vis.header_fg,
                    bold: vis.header_bold,
                    borders,
                })
            }
            PivotRowKind::GrandTotal => {
                let mut borders = [None; 4];
                if let Some(bc) = vis.grand_top {
                    borders[BorderSide::Top.idx()] = Some(Border { style: 1, color: bc });
                }
                Some(PivotCellVisual {
                    fill: vis.grand_bg,
                    fg: vis.grand_fg,
                    bold: vis.grand_bold,
                    borders,
                })
            }
            PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem => {
                let mut borders = [None; 4];
                if let Some(bc) = vis.subtotal_top {
                    borders[BorderSide::Top.idx()] = Some(Border { style: 1, color: bc });
                }
                Some(PivotCellVisual {
                    fill: vis.subtotal_bg,
                    fg: None,
                    bold: vis.subtotal_bold,
                    borders,
                })
            }
            PivotRowKind::Detail => {
                let data_base = meta.page_filter_rows + meta.header_rows;
                let row_stripe = self.options.banded_rows
                    && (rel_r.saturating_sub(data_base) % 2 == 1);
                let col_stripe = self.options.banded_cols
                    && rel_c >= meta.row_label_cols
                    && ((rel_c - meta.row_label_cols) % 2 == 1);
                let fill = (row_stripe || col_stripe).then_some(vis.banded_bg);
                let is_grand_col = meta
                    .col_is_grand_total
                    .get(rel_c as usize)
                    .copied()
                    .unwrap_or(false);
                let bold = vis.last_col_bold && self.options.show_last_column && is_grand_col;
                let borders = if let Some(bc) = vis.grid_border {
                    let b = Some(Border { style: 1, color: bc });
                    [b, b, b, b]
                } else {
                    [None; 4]
                };
                if fill.is_none() && !bold && borders.iter().all(Option::is_none) {
                    return None;
                }
                Some(PivotCellVisual {
                    fill,
                    fg: None,
                    bold,
                    borders,
                })
            }
            PivotRowKind::GroupHeader(_) => {
                let bold = rel_c < meta.row_label_cols;
                let borders = if let Some(bc) = vis.grid_border {
                    let b = Some(Border { style: 1, color: bc });
                    [b, b, b, b]
                } else {
                    [None; 4]
                };
                if !bold && borders.iter().all(Option::is_none) {
                    return None;
                }
                Some(PivotCellVisual {
                    fill: None,
                    fg: None,
                    bold,
                    borders,
                })
            }
            PivotRowKind::PageFilter | PivotRowKind::Blank => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ResolvedPivotVisual {
    page_bg: Option<[u8; 3]>,
    page_border: Option<[u8; 3]>,
    header_bg: Option<[u8; 3]>,
    header_fg: Option<[u8; 3]>,
    header_bold: bool,
    header_bottom: Option<[u8; 3]>,
    subtotal_bg: Option<[u8; 3]>,
    subtotal_bold: bool,
    subtotal_top: Option<[u8; 3]>,
    grand_bg: Option<[u8; 3]>,
    grand_fg: Option<[u8; 3]>,
    grand_bold: bool,
    grand_top: Option<[u8; 3]>,
    banded_bg: [u8; 3],
    grid_border: Option<[u8; 3]>,
    last_col_bold: bool,
}

fn parse_builtin_pivot_style(name: &str) -> Option<(u8, u8)> {
    let bytes = name.as_bytes();
    let (tier, rest) = if bytes.len() > 15 && bytes[..15].eq_ignore_ascii_case(b"pivotstylelight") {
        (0u8, &name[15..])
    } else if bytes.len() > 16 && bytes[..16].eq_ignore_ascii_case(b"pivotstylemedium") {
        (1u8, &name[16..])
    } else if bytes.len() > 14 && bytes[..14].eq_ignore_ascii_case(b"pivotstyledark") {
        (2u8, &name[14..])
    } else {
        return None;
    };
    let num: u8 = rest.parse().ok()?;
    (1..=28).contains(&num).then_some((tier, num))
}

fn resolve_pivot_style_visual(
    name: &str,
    fallback_theme: PivotStyleTheme,
    theme_palette: &[[u8; 3]; 12],
) -> Option<ResolvedPivotVisual> {
    if name.is_empty() || name.eq_ignore_ascii_case("none") {
        return None;
    }
    thread_local! {
        static CACHE: std::cell::RefCell<
            Vec<(String, PivotStyleTheme, [[u8; 3]; 12], Option<ResolvedPivotVisual>)>,
        > = const { std::cell::RefCell::new(Vec::new()) };
    }
    if let Some(hit) = CACHE.with(|cell| {
        let cache = cell.borrow();
        cache
            .iter()
            .find(|(k, ft, pal, _)| k == name && *ft == fallback_theme && pal == theme_palette)
            .map(|(_, _, _, vis)| *vis)
    }) {
        return hit;
    }
    let computed = resolve_pivot_style_visual_uncached(name, fallback_theme, theme_palette);
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.len() >= 32 {
            cache.remove(0);
        }
        cache.push((name.to_owned(), fallback_theme, *theme_palette, computed));
    });
    computed
}

fn resolve_pivot_style_visual_uncached(
    name: &str,
    fallback_theme: PivotStyleTheme,
    theme_palette: &[[u8; 3]; 12],
) -> Option<ResolvedPivotVisual> {
    let Some((tier, num)) = parse_builtin_pivot_style(name) else {
        let pal = fallback_theme.palette();
        return Some(ResolvedPivotVisual {
            page_bg: Some(pal.filter_bg),
            page_border: Some(pal.border),
            header_bg: Some(pal.header_bg),
            header_fg: Some(pal.header_fg),
            header_bold: true,
            header_bottom: Some(pal.border),
            subtotal_bg: Some(pal.subtotal_row_bg()),
            subtotal_bold: true,
            subtotal_top: Some(pal.border),
            grand_bg: Some(pal.grand_bg),
            grand_fg: Some(pal.grand_fg),
            grand_bold: true,
            grand_top: Some(pal.border),
            banded_bg: pal.banded_bg,
            grid_border: None,
            last_col_bold: false,
        });
    };

    let slot = ((num - 1) % 7) as usize;
    let subgroup = (num - 1) / 7; // 0: 1..7, 1: 8..14, 2: 15..21, 3: 22..28
    // 隔行底纹必须明显浅于分类汇总，否则两者混在一起分不清；表头与总计沿用 Excel 原色。
    let stripe_tint = if tier == 0 { 0.95 } else { 0.92 };
    let (accent, tint_80, subtotal, stripe, tint_60, border_col, shade_25) = if slot == 0 {
        (
            [89, 89, 89],
            [217, 217, 217],
            [229, 229, 229],
            [245, 245, 245],
            [191, 191, 191],
            [166, 166, 166],
            [38, 38, 38],
        )
    } else {
        let base = theme_palette[3 + slot];
        (
            base,
            crate::style_theme::tint_rgb(base, 0.8),
            crate::style_theme::tint_rgb(base, 0.82),
            crate::style_theme::tint_rgb(base, stripe_tint),
            crate::style_theme::tint_rgb(base, 0.6),
            crate::style_theme::tint_rgb(base, 0.4),
            crate::style_theme::tint_rgb(base, -0.25),
        )
    };

    Some(match tier {
        // Light 1..28（含 Excel 默认样式 PivotStyleLight16 = tier 0, slot 1, subgroup 2）
        0 => match subgroup {
            0 => ResolvedPivotVisual {
                page_bg: None,
                page_border: Some(border_col),
                header_bg: None,
                header_fg: None,
                header_bold: true,
                header_bottom: Some(border_col),
                subtotal_bg: Some(subtotal),
                subtotal_bold: true,
                subtotal_top: Some(border_col),
                grand_bg: None,
                grand_fg: None,
                grand_bold: true,
                grand_top: Some(border_col),
                banded_bg: stripe,
                grid_border: None,
                last_col_bold: false,
            },
            1 => ResolvedPivotVisual {
                page_bg: Some(tint_80),
                page_border: Some(border_col),
                header_bg: Some(tint_80),
                header_fg: None,
                header_bold: true,
                header_bottom: Some(border_col),
                subtotal_bg: Some(subtotal),
                subtotal_bold: true,
                subtotal_top: Some(border_col),
                grand_bg: Some(tint_80),
                grand_fg: None,
                grand_bold: true,
                grand_top: Some(border_col),
                banded_bg: stripe,
                grid_border: Some(border_col),
                last_col_bold: false,
            },
            2 => ResolvedPivotVisual {
                page_bg: Some(tint_80),
                page_border: Some(border_col),
                header_bg: Some(tint_80),
                header_fg: None,
                header_bold: true,
                header_bottom: Some(border_col),
                subtotal_bg: Some(subtotal),
                subtotal_bold: true,
                subtotal_top: Some(border_col),
                grand_bg: Some(tint_80),
                grand_fg: None,
                grand_bold: true,
                grand_top: Some(border_col),
                banded_bg: stripe,
                grid_border: None,
                last_col_bold: false,
            },
            _ => ResolvedPivotVisual {
                page_bg: Some(tint_80),
                page_border: Some(border_col),
                header_bg: Some(tint_80),
                header_fg: None,
                header_bold: true,
                header_bottom: Some(border_col),
                subtotal_bg: Some(subtotal),
                subtotal_bold: true,
                subtotal_top: Some(border_col),
                grand_bg: Some(tint_80),
                grand_fg: None,
                grand_bold: true,
                grand_top: Some(border_col),
                banded_bg: stripe,
                grid_border: Some(border_col),
                last_col_bold: false,
            },
        },
        // Medium 1..28
        1 => {
            let hdr_fill = if subgroup >= 2 && slot != 0 {
                crate::style_theme::tint_rgb(accent, -0.15)
            } else {
                accent
            };
            ResolvedPivotVisual {
                page_bg: Some(tint_80),
                page_border: Some(border_col),
                header_bg: Some(hdr_fill),
                header_fg: Some([255, 255, 255]),
                header_bold: true,
                header_bottom: Some(hdr_fill),
                subtotal_bg: Some(tint_80),
                subtotal_bold: true,
                subtotal_top: Some(border_col),
                grand_bg: Some(hdr_fill),
                grand_fg: Some([255, 255, 255]),
                grand_bold: true,
                grand_top: Some(hdr_fill),
                banded_bg: stripe,
                grid_border: (subgroup % 2 == 1).then_some(border_col),
                last_col_bold: true,
            }
        }
        // Dark 1..28
        _ => ResolvedPivotVisual {
            page_bg: Some(tint_60),
            page_border: Some(shade_25),
            header_bg: Some(shade_25),
            header_fg: Some([255, 255, 255]),
            header_bold: true,
            header_bottom: Some(shade_25),
            subtotal_bg: Some(tint_60),
            subtotal_bold: true,
            subtotal_top: Some(shade_25),
            grand_bg: Some(shade_25),
            grand_fg: Some([255, 255, 255]),
            grand_bold: true,
            grand_top: Some(shade_25),
            banded_bg: tint_80,
            grid_border: (subgroup % 2 == 1).then_some(border_col),
            last_col_bold: true,
        },
    })
}

/// 单张报表的稠密布局预算。按同时存活的行容器、标题和格值计量，
/// 补空项时亦限制新增路径及其空聚合槽。不代表源记录、文本内容或进程内存上限。
pub(crate) const PIVOT_LAYOUT_BYTES: usize = crate::capacity::REPORT_LAYOUT_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotCapacityError {
    SheetBoundary,
    MemoryBudget,
}

impl std::fmt::Display for PivotCapacityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SheetBoundary => "透视表结果将超出工作表边界，请移动起点或减少行列项目",
            Self::MemoryBudget => "透视表结果超过单张报表的 128 MiB 布局预算，请筛选数据或减少行列项目",
        })
    }
}

impl std::error::Error for PivotCapacityError {}

/// 透视计算结果。调用方必须先通过 [Self::check_capacity]，才可消费网格和元数据。
#[derive(Clone, Debug)]
pub struct ComputedPivot {
    capacity_error: Option<PivotCapacityError>,
    pub grid: PivotGrid,
    pub meta: PivotGridMeta,
    /// 供 OOXML 写入的兼容网格（含展开后的平铺视图）
    pub row_kinds_data: Vec<PivotRowKind>,
    pub row_indents_data: Vec<u8>,
    pub value_formats: Vec<Option<String>>,
    // Column headers have a text view for layout and a typed worksheet cell for formulas and XLSX.
    header_values: HashMap<(usize, usize), Value>,
}

impl ComputedPivot {
    /// Rehydration already computed this grid. Compare it once with the persisted
    /// output before using its identities for drilldown or marking a peer current.
    pub(crate) fn restored_meta(mut self, model: &mut PivotTableModel, sheet: Option<&Sheet>) -> PivotGridMeta {
        let (r0, c0, r1, c1) = model.rect;
        let first = r0 + self.meta.page_filter_rows + self.grid.headers.len() as u32;
        let matches = |r, c, expected: &Value| {
            let Some(sheet) = sheet else { return false };
            match (sheet.value(r, c), expected) {
                (Value::Number(a), Value::Number(b)) =>
                    a == *b || (a - *b).abs() <= 1.0e-14 * a.abs().max(b.abs()),
                (actual, expected) => &actual == expected,
            }
        };
        let aligned = self.check_capacity().is_ok()
            && first as u64 + self.grid.rows.len() as u64 == r1 as u64 + 1
            && self.header_values.iter().all(|(&(r, c), value)|
                matches(r0 + self.meta.page_filter_rows + r as u32, c0 + c as u32, value))
            && self.grid.rows.iter().enumerate().all(|(r, row)|
                row.iter().enumerate().all(|(c, value)| {
                    let col = c0 + c as u32;
                    col <= c1 && matches(first + r as u32, col, value)
                }));
        if !aligned {
            model.last_source_rev = model.last_source_rev.wrapping_sub(1);
            self.meta.stale_grid = true;
        }
        self.meta
    }

    /// 拒绝时保留目标身份，空网格不表示“清空旧报表”。批量报表需在写入前检查全部页。
    pub fn check_capacity(&self) -> Result<(), PivotCapacityError> {
        self.capacity_error.map_or(Ok(()), Err)
    }

    fn rejected(model: &PivotTableModel, error: PivotCapacityError) -> Self {
        Self {
            capacity_error: Some(error),
            meta: PivotGridMeta::from_inner(PivotGridMetaInner {
                anchor: model.anchor,
                rect: model.rect,
                ..Default::default()
            }),
            grid: PivotGrid::default(),
            row_kinds_data: Vec::new(),
            row_indents_data: Vec::new(),
            value_formats: Vec::new(),
            header_values: HashMap::new(),
        }
    }
}

/// 补齐的空路径、聚合槽在生成网格时仍存活，先扣其占用。非普通显示另持有原始格值。
fn check_layout_bytes(
    columns: usize,
    headers: usize,
    filters: usize,
    rows: usize,
    copy_values: bool,
    row_totals: usize,
    reserved_bytes: usize,
) -> Result<(), PivotCapacityError> {
    use std::mem::size_of;
    let charge = |used, count, each| {
        checked_total(used, count, each, PIVOT_LAYOUT_BYTES).ok_or(PivotCapacityError::MemoryBudget)
    };
    let title = charge(size_of::<Vec<String>>(), columns, size_of::<String>())?;
    let used = charge(reserved_bytes, filters, size_of::<(String, String)>())?;
    let used = charge(used, headers, title)?;
    let row = charge(size_of::<Vec<Value>>(), columns, size_of::<Value>())?;
    let mut per_row = charge(0, 1 + usize::from(copy_values), row)?;
    if row_totals > 0 {
        per_row = charge(per_row, 1, size_of::<Vec<Value>>())?;
        per_row = charge(per_row, row_totals, size_of::<Value>())?;
    }
    charge(used, rows, per_row).map(|_| ())
}

/// 预估未折叠轴补空项后的可见长度。每层只计算不同前缀的数量，不枚举笛卡尔积。
/// 有折叠时不能按叶子总数拒绝，交由排序后共用的 axis_layout 精确核对。
pub(super) fn expanded_axis_size(
    model: &PivotTableModel,
    counts: &[usize],
    columns: bool,
    values_per_row: usize,
) -> Result<usize, PivotCapacityError> {
    use PivotCapacityError::SheetBoundary;
    let opts = &model.options;
    let depth = counts.len();
    let labels = !columns && opts.report_layout != ReportLayout::Tabular;
    let pos = opts.values_pos.unwrap_or(depth);
    let interleaved = !columns && values_per_row > 1 && pos < depth;
    let fields = if columns { &opts.col_ext } else { &opts.row_ext };
    let leaves = counts.last().copied().unwrap_or(0);
    let headings = usize::from(labels && values_per_row > 1 && !interleaved);
    let mut size = checked_total(0, leaves, values_per_row + headings, usize::MAX).ok_or(SheetBoundary)?;
    if interleaved && pos == 0 && leaves != 0 && labels {
        size = size.checked_add(values_per_row).ok_or(SheetBoundary)?;
    }
    for (d, &count) in counts.iter().enumerate().take(depth.saturating_sub(1)) {
        let field = fields.get(d);
        let mode = field.map(AxisFieldExt::effective_subtotal_mode).unwrap_or(SubtotalMode::Auto);
        let sub = if opts.subtotal_pos != SubtotalPos::Off && mode.is_enabled() {
            mode.custom_aggs().map_or(1, <[Agg]>::len)
        } else {
            0
        };
        let (headings, number) = if interleaved {
            if d >= pos {
                if opts.report_layout == ReportLayout::Compact {
                    size = checked_total(size, count, values_per_row, usize::MAX).ok_or(SheetBoundary)?;
                }
                continue;
            }
            let at_value = d + 1 == pos;
            (usize::from(labels), if at_value { sub + usize::from(labels) } else { 0 })
        } else {
            let top = sub > 0 && opts.subtotal_pos == SubtotalPos::Top && mode.custom_aggs().is_none();
            let blank = !columns && field.is_some_and(|f| f.blank_line);
            (usize::from(labels && !top) + usize::from(blank), sub)
        };
        let per_group = checked_total(headings, number, values_per_row, usize::MAX).ok_or(SheetBoundary)?;
        size = checked_total(size, count, per_group, usize::MAX).ok_or(SheetBoundary)?;
    }
    Ok(size)
}

// =========================================================================
// 1. 增强累加器（支持 13 种汇总，Welford 数值稳定方差 + 精准非重复计数与中位数）
// =========================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DistinctKey {
    Num(u64),
    Bool(bool),
    Error(crate::formula::ErrKind),
    Text(String),
}

/// A product kept as a number of ordinary size and a separate power of two. The parts of a long
/// list can leave the range of `f64` one by one while the product of the whole list is ordinary.
#[derive(Clone, Copy, Debug)]
struct ScaledProduct {
    value: f64,
    exponent: i64,
    // Keep the prefix before the first zero, even across chunk boundaries.
    // Multiplying an already overflowing prefix by zero must report #NUM!.
    ends_in_zero: bool,
}

impl ScaledProduct {
    const STEP: i64 = 400;
    const ONE: Self = Self { value: 1.0, exponent: 0, ends_in_zero: false };

    /// Scaling by a power of two is exact, so an ordinary product keeps every digit.
    #[inline]
    fn new(value: f64) -> Self {
        if value == 0.0 {
            return Self { ends_in_zero: true, ..Self::ONE };
        }
        let mut p = Self { value, ..Self::ONE };
        while p.value.abs() > Self::power(Self::STEP) && p.value.is_finite() {
            p.value *= Self::power(-Self::STEP);
            p.exponent += Self::STEP;
        }
        while p.value.abs() < Self::power(-Self::STEP) && p.value != 0.0 {
            p.value *= Self::power(Self::STEP);
            p.exponent -= Self::STEP;
        }
        p
    }

    #[inline]
    fn power(exponent: i64) -> f64 {
        f64::from_bits(((1023 + exponent) as u64) << 52)
    }

    #[inline]
    fn times(self, other: Self) -> Self {
        if self.ends_in_zero {
            return self;
        }
        let mut p = Self::new(self.value * other.value);
        p.exponent += self.exponent + other.exponent;
        p.ends_in_zero = other.ends_in_zero;
        p
    }

    fn get(self) -> f64 {
        let (mut value, mut exponent) = (self.value, self.exponent);
        while exponent != 0 && value != 0.0 && value.is_finite() {
            value *= Self::power(exponent.signum() * Self::STEP);
            exponent -= exponent.signum() * Self::STEP;
        }
        if self.ends_in_zero && value.is_finite() { 0.0 } else { value }
    }
}

#[derive(Clone, Debug)]
struct RichAcc {
    error: Option<crate::formula::ErrKind>,
    count_nonempty: u64,
    numeric: u64,
    sum: f64,
    mean: f64,
    m2: f64,
    min: Option<f64>,
    max: Option<f64>,
    product: Option<ScaledProduct>,
    need_variance: bool,
    need_minmax: bool,
    need_product: bool,
    distinct: Option<FxHashSet<DistinctKey>>,
    samples: Option<Vec<f64>>,
}

impl RichAcc {
    fn for_agg(agg: Agg) -> Self {
        Self::for_aggs(agg, &[])
    }

    fn for_aggs(agg: Agg, extra: &[Agg]) -> Self {
        let mut need_variance = matches!(agg, Agg::StdDev | Agg::StdDevP | Agg::Var | Agg::VarP);
        let mut need_minmax = matches!(agg, Agg::Min | Agg::Max);
        let mut need_product = agg == Agg::Product;
        let mut need_distinct = agg == Agg::DistinctCount;
        let mut need_median = agg == Agg::Median;
        for &a in extra {
            need_variance |= matches!(a, Agg::StdDev | Agg::StdDevP | Agg::Var | Agg::VarP);
            need_minmax |= matches!(a, Agg::Min | Agg::Max);
            need_product |= a == Agg::Product;
            need_distinct |= a == Agg::DistinctCount;
            need_median |= a == Agg::Median;
        }
        Self {
            error: None,
            count_nonempty: 0,
            numeric: 0,
            sum: 0.0,
            mean: 0.0,
            m2: 0.0,
            min: None,
            max: None,
            product: None,
            need_variance,
            need_minmax,
            need_product,
            distinct: need_distinct.then(Default::default),
            samples: need_median.then(Vec::new),
        }
    }

    #[inline]
    fn multiply(&mut self, factor: ScaledProduct) {
        self.product = Some(self.product.unwrap_or(ScaledProduct::ONE).times(factor));
    }

    #[inline]
    fn push_number(&mut self, n: f64) {
        if !n.is_finite() {
            return;
        }
        self.count_nonempty += 1;
        self.numeric += 1;
        self.sum += n;
        if self.need_variance {
            let nf = self.numeric as f64;
            let delta = n - self.mean;
            if delta.is_finite() {
                self.mean += delta / nf;
            } else {
                self.mean = self.mean * ((nf - 1.0) / nf) + n / nf;
            }
            let delta2 = n - self.mean;
            self.m2 += delta * delta2;
        }
        if self.need_minmax {
            self.min = Some(self.min.map_or(n, |m| m.min(n)));
            self.max = Some(self.max.map_or(n, |m| m.max(n)));
        }
        if self.need_product {
            self.multiply(ScaledProduct::new(n));
        }
        if let Some(d) = self.distinct.as_mut() {
            let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
            d.insert(DistinctKey::Num(bits));
        }
        if let Some(s) = self.samples.as_mut() {
            s.push(n);
        }
    }

    #[inline]
    fn push(&mut self, v: Option<&Value>) {
        let Some(v) = v else { return };
        match v {
            Value::Empty => {}
            Value::Number(n) => self.push_number(*n),
            Value::Bool(b) => {
                self.count_nonempty += 1;
                if let Some(d) = self.distinct.as_mut() {
                    d.insert(DistinctKey::Bool(*b));
                }
            }
            Value::Error(kind) => {
                self.error.get_or_insert(*kind);
                self.count_nonempty += 1;
                if let Some(d) = self.distinct.as_mut() {
                    d.insert(DistinctKey::Error(*kind));
                }
            }
            Value::Text(t) => {
                // Formula-returned empty string "" is non-blank in Excel (COUNTA("") == 1).
                self.count_nonempty += 1;
                if let Some(d) = self.distinct.as_mut() {
                    d.insert(DistinctKey::Text(crate::pivot::fold_case(t).into_owned()));
                }
            }
        }
    }

    fn merge(&mut self, o: &RichAcc) {
        if o.count_nonempty == 0 && o.numeric == 0 {
            return;
        }
        self.count_nonempty += o.count_nonempty;
        self.error = self.error.or(o.error);
        if o.numeric > 0 {
            if self.need_variance {
                if self.numeric == 0 {
                    self.mean = o.mean;
                    self.m2 = o.m2;
                } else {
                    let n_a = self.numeric as f64;
                    let n_b = o.numeric as f64;
                    let n = n_a + n_b;
                    let delta = o.mean - self.mean;
                    // Overflow-safe Chan parallel mean/M2 merge (never forms `mean * n_a`).
                    self.mean = if delta.is_finite() {
                        self.mean + delta * (n_b / n)
                    } else {
                        self.mean * (n_a / n) + o.mean * (n_b / n)
                    };
                    self.m2 = self.m2 + o.m2 + delta * delta * (n_a * (n_b / n));
                }
            }
            self.numeric += o.numeric;
            self.sum += o.sum;
            if self.need_minmax {
                self.min = match (self.min, o.min) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                self.max = match (self.max, o.max) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            if self.need_product
                && let Some(p) = o.product
            {
                self.multiply(p);
            }
        }
        if let (Some(dst), Some(src)) = (self.distinct.as_mut(), o.distinct.as_ref()) {
            for k in src {
                dst.insert(k.clone());
            }
        }
        if let (Some(dst), Some(src)) = (self.samples.as_mut(), o.samples.as_ref()) {
            dst.extend_from_slice(src);
        }
    }

    fn finish(&self, agg: Agg) -> Value {
        if self.count_nonempty == 0 { return Value::Empty; }
        // Excel Count / CountNums / DistinctCount do not propagate source error cells.
        if !matches!(agg, Agg::Count | Agg::CountNums | Agg::DistinctCount)
            && let Some(err) = self.error
        {
            return Value::Error(err);
        }
        let finite_or_num = |v: f64| -> Value {
            if v.is_finite() {
                Value::Number(if v == 0.0 { 0.0 } else { v })
            } else {
                Value::Error(crate::formula::ErrKind::Num)
            }
        };
        match agg {
            Agg::Count => Value::Number(self.count_nonempty as f64),
            Agg::CountNums => Value::Number(self.numeric as f64),
            Agg::DistinctCount => {
                let n = self.distinct.as_ref().map(|s| s.len()).unwrap_or(0);
                if n == 0 {
                    Value::Empty
                } else {
                    Value::Number(n as f64)
                }
            }
            Agg::Sum => finite_or_num(self.sum),
            Agg::Avg => {
                if self.numeric == 0 {
                    Value::Error(crate::formula::ErrKind::Div0)
                } else {
                    finite_or_num(self.sum / self.numeric as f64)
                }
            }
            Agg::Max => finite_or_num(self.max.unwrap_or(0.0)),
            Agg::Min => finite_or_num(self.min.unwrap_or(0.0)),
            Agg::Product => finite_or_num(self.product.map_or(0.0, ScaledProduct::get)),
            Agg::Var => {
                if self.numeric < 2 {
                    Value::Error(crate::formula::ErrKind::Div0)
                } else {
                    finite_or_num((self.m2 / (self.numeric - 1) as f64).max(0.0))
                }
            }
            Agg::VarP => {
                if self.numeric == 0 {
                    Value::Error(crate::formula::ErrKind::Div0)
                } else {
                    finite_or_num((self.m2 / self.numeric as f64).max(0.0))
                }
            }
            Agg::StdDev => {
                if self.numeric < 2 {
                    Value::Error(crate::formula::ErrKind::Div0)
                } else {
                    finite_or_num((self.m2 / (self.numeric - 1) as f64).max(0.0).sqrt())
                }
            }
            Agg::StdDevP => {
                if self.numeric == 0 {
                    Value::Error(crate::formula::ErrKind::Div0)
                } else {
                    finite_or_num((self.m2 / self.numeric as f64).max(0.0).sqrt())
                }
            }
            Agg::Median => {
                let Some(s) = self.samples.as_ref() else {
                    return Value::Empty;
                };
                if s.is_empty() {
                    return Value::Empty;
                }
                let mut sorted = s.clone();
                sorted.sort_by(|a, b| a.total_cmp(b));
                let n = sorted.len();
                let med = if n % 2 == 1 {
                    sorted[n / 2]
                } else {
                    let a = sorted[n / 2 - 1];
                    let b = sorted[n / 2];
                    let diff = b - a;
                    if diff.is_finite() {
                        a + diff * 0.5
                    } else {
                        a * 0.5 + b * 0.5
                    }
                };
                finite_or_num(med)
            }
        }
    }
}

// =========================================================================
// 2. 计算字段轻量 AST 编译器与求值器（按 Excel 语义基于分组求和后的各源列拓扑求值）
// =========================================================================

#[derive(Clone, Copy, Debug)]
pub(crate) enum CalcBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CalcFunc {
    If,
    IfError,
    Abs,
    Round,
    RoundUp,
    RoundDown,
    Int,
    Trunc,
    Sign,
    Sqrt,
    Power,
    Max,
    Min,
    Sum,
    Average,
    And,
    Or,
    Not,
    Mod,
}

impl CalcFunc {
    fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("IF") {
            Some(Self::If)
        } else if name.eq_ignore_ascii_case("IFERROR") {
            Some(Self::IfError)
        } else if name.eq_ignore_ascii_case("ABS") {
            Some(Self::Abs)
        } else if name.eq_ignore_ascii_case("ROUND") {
            Some(Self::Round)
        } else if name.eq_ignore_ascii_case("ROUNDUP") {
            Some(Self::RoundUp)
        } else if name.eq_ignore_ascii_case("ROUNDDOWN") {
            Some(Self::RoundDown)
        } else if name.eq_ignore_ascii_case("INT") {
            Some(Self::Int)
        } else if name.eq_ignore_ascii_case("TRUNC") {
            Some(Self::Trunc)
        } else if name.eq_ignore_ascii_case("SIGN") {
            Some(Self::Sign)
        } else if name.eq_ignore_ascii_case("SQRT") {
            Some(Self::Sqrt)
        } else if name.eq_ignore_ascii_case("POWER") {
            Some(Self::Power)
        } else if name.eq_ignore_ascii_case("MAX") {
            Some(Self::Max)
        } else if name.eq_ignore_ascii_case("MIN") {
            Some(Self::Min)
        } else if name.eq_ignore_ascii_case("SUM") {
            Some(Self::Sum)
        } else if name.eq_ignore_ascii_case("AVERAGE") {
            Some(Self::Average)
        } else if name.eq_ignore_ascii_case("AND") {
            Some(Self::And)
        } else if name.eq_ignore_ascii_case("OR") {
            Some(Self::Or)
        } else if name.eq_ignore_ascii_case("NOT") {
            Some(Self::Not)
        } else if name.eq_ignore_ascii_case("MOD") {
            Some(Self::Mod)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum CalcExpr {
    Num(f64),
    Bool(bool),
    Text(Arc<str>),
    Field(usize),    // index into source header columns (remapped to compact slot during refresh)
    PrevCalc(usize), // index into previously defined calculated fields
    Neg(Box<CalcExpr>),
    Percent(Box<CalcExpr>),
    Bin(CalcBinOp, Box<CalcExpr>, Box<CalcExpr>),
    Call(CalcFunc, Vec<CalcExpr>),
}

impl CalcExpr {
    fn collect_refs(&self, src_refs: &mut Vec<usize>, prev_refs: &mut Vec<usize>) {
        match self {
            CalcExpr::Num(_) | CalcExpr::Bool(_) | CalcExpr::Text(_) => {}
            CalcExpr::Field(i) => {
                if !src_refs.contains(i) {
                    src_refs.push(*i);
                }
            }
            CalcExpr::PrevCalc(i) => {
                if !prev_refs.contains(i) {
                    prev_refs.push(*i);
                }
            }
            CalcExpr::Neg(e) | CalcExpr::Percent(e) => e.collect_refs(src_refs, prev_refs),
            CalcExpr::Bin(_, a, b) => {
                a.collect_refs(src_refs, prev_refs);
                b.collect_refs(src_refs, prev_refs);
            }
            CalcExpr::Call(_, args) => {
                for a in args {
                    a.collect_refs(src_refs, prev_refs);
                }
            }
        }
    }

    fn remap_src_slots(&mut self, src_to_slot: &[Option<usize>]) {
        match self {
            CalcExpr::Field(i) => {
                if let Some(slot) = src_to_slot.get(*i).copied().flatten() {
                    *i = slot;
                }
            }
            CalcExpr::Neg(e) | CalcExpr::Percent(e) => e.remap_src_slots(src_to_slot),
            CalcExpr::Bin(_, a, b) => {
                a.remap_src_slots(src_to_slot);
                b.remap_src_slots(src_to_slot);
            }
            CalcExpr::Call(_, args) => {
                for a in args {
                    a.remap_src_slots(src_to_slot);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
enum CompiledCalcField {
    Fast(CalcExpr),
    /// Fallback for exotic Excel functions (e.g. PMT/TEXT/LOOKUP), still tracking exact referenced fields.
    Formula {
        raw: String,
        ref_src: Vec<usize>,
        ref_prev: Vec<usize>,
    },
    /// Invalid formula or cyclic dependency — retains slot index stability for `val_ext`/`sort`/`top_n`.
    Invalid(crate::formula::ErrKind),
}

impl CompiledCalcField {
    fn collect_refs(&self, src_refs: &mut Vec<usize>, prev_refs: &mut Vec<usize>) {
        match self {
            CompiledCalcField::Fast(ast) => ast.collect_refs(src_refs, prev_refs),
            CompiledCalcField::Formula {
                ref_src, ref_prev, ..
            } => {
                for &i in ref_src {
                    if !src_refs.contains(&i) {
                        src_refs.push(i);
                    }
                }
                for &i in ref_prev {
                    if !prev_refs.contains(&i) {
                        prev_refs.push(i);
                    }
                }
            }
            CompiledCalcField::Invalid(_) => {}
        }
    }

    fn remap_src_slots(&mut self, src_to_slot: &[Option<usize>]) {
        match self {
            CompiledCalcField::Fast(ast) => ast.remap_src_slots(src_to_slot),
            CompiledCalcField::Formula { .. } | CompiledCalcField::Invalid(_) => {}
        }
    }
}

/// Parse a single-quoted (`'...'`, unescaping `''` -> `'`) or bracketed (`[...]`) field name.
/// Returns `(unescaped_trimmed_name, bytes_consumed)`.
fn parse_quoted_calc_field_name(s: &str) -> Option<(String, usize)> {
    let open = s.chars().next()?;
    match open {
        '\'' => {
            let bytes = s.as_bytes();
            let mut buf = String::new();
            let mut i = 1usize;
            while i < bytes.len() {
                let ch = s[i..].chars().next()?;
                i += ch.len_utf8();
                if ch == '\'' {
                    if i < bytes.len() && bytes[i] == b'\'' {
                        buf.push('\'');
                        i += 1;
                    } else {
                        return Some((buf.trim().to_owned(), i));
                    }
                } else {
                    buf.push(ch);
                }
            }
            None
        }
        '[' => {
            let end_off = s[1..].find(']')?;
            Some((s[1..1 + end_off].trim().to_owned(), 1 + end_off + 1))
        }
        _ => None,
    }
}

/// Detect which source fields and other calc fields are referenced by a raw formula string.
fn scan_formula_field_refs(
    raw: &str,
    col_names: &[String],
    prev_calc_names: &[String],
) -> (Vec<usize>, Vec<usize>) {
    let s = raw.trim().trim_start_matches('=').trim();
    let mut ordered: Vec<(&str, bool, usize)> = Vec::with_capacity(col_names.len() + prev_calc_names.len());
    for (i, n) in col_names.iter().enumerate() {
        if !n.is_empty() {
            ordered.push((n.as_str(), false, i));
        }
    }
    for (i, n) in prev_calc_names.iter().enumerate() {
        if !n.is_empty() {
            ordered.push((n.as_str(), true, i));
        }
    }
    ordered.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let mut src_refs = Vec::new();
    let mut prev_refs = Vec::new();
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let rest = &s[i..];
        let ch = rest.chars().next().unwrap();
        if ch == '"' {
            i += 1;
            while i < bytes.len() {
                let c = s[i..].chars().next().unwrap();
                i += c.len_utf8();
                if c == '"' {
                    if i < bytes.len() && s.as_bytes()[i] == b'"' {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if (ch == '\'' || ch == '[')
            && let Some((inner, consumed)) = parse_quoted_calc_field_name(rest)
        {
            if let Some(&(_, is_prev, idx)) = ordered.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(&inner)) {
                let target = if is_prev { &mut prev_refs } else { &mut src_refs };
                if !target.contains(&idx) {
                    target.push(idx);
                }
            }
            i += consumed;
            continue;
        }
        let at_start_boundary = i == 0
            || s[..i]
                .chars()
                .next_back()
                .is_none_or(is_ident_boundary);
        if at_start_boundary {
            let mut matched = false;
            for &(fname, is_prev, idx) in &ordered {
                if !fname.trim_end_matches('%').parse::<f64>().is_ok_and(f64::is_finite)
                    && rest.len() >= fname.len()
                    && rest.is_char_boundary(fname.len())
                    && rest[..fname.len()].eq_ignore_ascii_case(fname)
                {
                    let after = &rest[fname.len()..];
                    let next_non_ws = after.trim_start().chars().next();
                    let next_ch = after.chars().next();
                    if next_ch.is_none_or(is_ident_boundary) && next_non_ws != Some('(') {
                        let target = if is_prev { &mut prev_refs } else { &mut src_refs };
                        if !target.contains(&idx) {
                            target.push(idx);
                        }
                        i += fname.len();
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        i += ch.len_utf8();
    }
    (src_refs, prev_refs)
}

fn calc_formula_workbook() -> &'static crate::model::Workbook {
    use crate::model::{DateSystem, Workbook};
    use std::sync::OnceLock;
    // The pivot worker has entered the source epoch already. eval_formula
    // enters the evaluator workbook's epoch again, including for DATE/TODAY.
    static EXCEL_1900: OnceLock<Workbook> = OnceLock::new();
    static EXCEL_1904: OnceLock<Workbook> = OnceLock::new();
    let epoch = crate::formula::current_date_system();
    let slot = match epoch {
        DateSystem::D1900 => &EXCEL_1900,
        DateSystem::D1904 => &EXCEL_1904,
    };
    slot.get_or_init(|| {
        let mut wb = Workbook::new_blank();
        wb.date_system = epoch;
        wb
    })
}

fn is_ident_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '+' | '-' | '*' | '/' | '^' | '(' | ')' | ',' | ';' | '=' | '<' | '>' | '&' | '%' | '!'
        )
}

/// 将计算字段公式中的源字段名与前序计算字段名替换为分组汇总值（含错误字面量），得到可交给 `sheetcore::formula` 求值的纯标量公式。
fn substitute_calc_field_tokens(
    raw: &str,
    field_vals: &[(String, CalcVal)],
) -> String {
    replace_calc_field_tokens(raw, field_vals.iter().map(|(name, value)| {
        let lit = match value {
            CalcVal::Num(v) if v.is_finite() => format!("({})", if *v == 0.0 { 0.0 } else { *v }),
            CalcVal::Num(_) => "#NUM!".to_owned(),
            CalcVal::Bool(b) => if *b { "TRUE".to_owned() } else { "FALSE".to_owned() },
            CalcVal::Text(t) => format!("\"{}\"", t.replace('"', "\"\"")),
            CalcVal::Err(e) => e.text().to_owned(),
        };
        (name.as_str(), lit)
    }))
}

/// The formula as Excel stores it: field names that are not plain identifiers are quoted.
pub(crate) fn native_calc_formula(raw: &str, fields: &[String], calc_fields: &[String]) -> String {
    replace_calc_field_tokens(raw, fields.iter().chain(calc_fields).map(|name| (name.as_str(), native_name(name))))
}

/// Quotes a pivot field or item name unless Excel reads it as one bare word.
pub fn native_name(name: &str) -> String {
    let word = name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !name.is_empty()
        && !name.starts_with(|c: char| c.is_numeric())
        && !(name.is_ascii() && name.ends_with(|c: char| c.is_ascii_digit()))
        && !matches!(name.to_ascii_uppercase().as_str(), "R" | "C" | "TRUE" | "FALSE");
    if word { name.to_owned() } else { format!("'{}'", name.replace('\'', "''")) }
}

fn replace_calc_field_tokens<'a>(
    raw: &str,
    replacements: impl Iterator<Item = (&'a str, String)>,
) -> String {
    let s = raw.trim().trim_start_matches('=').trim();
    // 按字段名长度降序匹配，避免短字段名抢占长字段名前缀
    let mut ordered: Vec<(&str, String)> = replacements.filter(|(n, _)| !n.is_empty()).collect();
    ordered.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let mut out = String::with_capacity(s.len() + 16);
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let rest = &s[i..];
        let ch = rest.chars().next().unwrap();
        // 字符串字面量原样保留
        if ch == '"' {
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let c = s[i..].chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
                if c == '"' {
                    if i < bytes.len() && s.as_bytes()[i] == b'"' {
                        out.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        // 单引号 `'字段名'`（支持 `''` 转义）或方括号 `[字段名]`
        if (ch == '\'' || ch == '[')
            && let Some((inner, consumed)) = parse_quoted_calc_field_name(rest)
        {
            if let Some((_, text)) = ordered.iter().find(|(n, _)| n.eq_ignore_ascii_case(&inner)) {
                out.push_str(text);
            } else {
                out.push_str(&rest[..consumed]);
            }
            i += consumed;
            continue;
        }
        // 裸字段名（要求位于分隔边界，且后面不紧跟 `(` 以免误替换 Excel 函数名）
        let at_start_boundary = i == 0
            || s[..i]
                .chars()
                .next_back()
                .is_none_or(is_ident_boundary);
        if at_start_boundary {
            let mut matched = false;
            for (fname, text) in &ordered {
                if !fname.trim_end_matches('%').parse::<f64>().is_ok_and(f64::is_finite)
                    && rest.len() >= fname.len()
                    && rest.is_char_boundary(fname.len())
                    && rest[..fname.len()].eq_ignore_ascii_case(fname)
                {
                    let after = &rest[fname.len()..];
                    let next_non_ws = after.trim_start().chars().next();
                    let next_ch = after.chars().next();
                    let end_ok = next_ch.is_none_or(is_ident_boundary) && next_non_ws != Some('(');
                    if end_ok {
                        out.push_str(text);
                        i += fname.len();
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn compile_calc_field(
    expr: &str,
    col_names: &[String],
    prev_calc_names: &[String],
) -> Option<CompiledCalcField> {
    let trimmed = expr.trim().trim_start_matches('=').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(fast) = parse_calc_formula(trimmed, col_names, prev_calc_names) {
        return Some(CompiledCalcField::Fast(fast));
    }
    // 尝试按完整 Excel 公式校验（用哑值 1.0 替换所有源字段 + 关联计算字段后看能否被公式编译器编译）
    let mut probe: Vec<(String, CalcVal)> = col_names.iter().map(|n| (n.clone(), CalcVal::Num(1.0))).collect();
    for cn in prev_calc_names {
        probe.push((cn.clone(), CalcVal::Num(1.0)));
    }
    let substituted = substitute_calc_field_tokens(trimmed, &probe);
    let res = crate::formula::eval_formula(calc_formula_workbook(), 0, &substituted);
    if matches!(
        res,
        crate::formula::FValue::Error(crate::formula::ErrKind::Name)
            | crate::formula::FValue::Error(crate::formula::ErrKind::Value)
    ) && !trimmed.contains('(')
    {
        return None;
    }
    // 只要能正常编译求值（含 Div0 等运行时错误均允许），视为合法公式
    if crate::formula::compile_at(&substituted, 0, 0).is_ok() {
        let (ref_src, ref_prev) = scan_formula_field_refs(trimmed, col_names, prev_calc_names);
        Some(CompiledCalcField::Formula {
            raw: trimmed.to_string(),
            ref_src,
            ref_prev,
        })
    } else {
        None
    }
}

pub fn is_valid_calc_formula(expr: &str, col_names: &[String]) -> bool {
    compile_calc_field(expr, col_names, &[]).is_some()
}

pub fn is_valid_calc_formula_with_calcs(
    expr: &str,
    col_names: &[String],
    prev_calc_names: &[String],
) -> bool {
    compile_calc_field(expr, col_names, prev_calc_names).is_some()
}

struct CompiledCalcPlan {
    fields: Vec<(String, CompiledCalcField)>,
    names: Vec<String>,
    src_to_slot: Vec<Option<usize>>,
    ref_cols: Vec<u32>,
    topo_deps: Vec<Vec<usize>>,
}

/// Compile all calculated fields together so forward references resolve in topological order
/// without shifting `vi` indices; cyclic or invalid formulas remain in-place as `Invalid`.
fn compile_calc_fields_plan(
    calc_fields: &[(String, String)],
    src_headers: &[String],
    c1: u32,
) -> CompiledCalcPlan {
    let n_calc = calc_fields.len();
    let n_src_cols = src_headers.len();
    let all_names: Vec<String> = calc_fields.iter().map(|(n, _)| n.clone()).collect();
    let mut fields: Vec<(String, CompiledCalcField)> = Vec::with_capacity(n_calc);
    let mut direct_deps: Vec<Vec<usize>> = Vec::with_capacity(n_calc);
    let mut ref_src_indices: Vec<usize> = Vec::new();
    for (name, formula) in calc_fields {
        let compiled = compile_calc_field(formula, src_headers, &all_names)
            .unwrap_or(CompiledCalcField::Invalid(crate::formula::ErrKind::Name));
        let mut deps = Vec::new();
        compiled.collect_refs(&mut ref_src_indices, &mut deps);
        direct_deps.push(deps);
        fields.push((name.clone(), compiled));
    }
    // Topological dependency order per target with 3-color cycle detection.
    fn visit_topo(
        node: usize,
        direct_deps: &[Vec<usize>],
        color: &mut [u8],
        order: &mut Vec<usize>,
    ) -> bool {
        if color[node] == 1 {
            return false;
        }
        if color[node] == 2 {
            return true;
        }
        color[node] = 1;
        for &dep in &direct_deps[node] {
            if dep >= direct_deps.len() || !visit_topo(dep, direct_deps, color, order) {
                return false;
            }
        }
        color[node] = 2;
        order.push(node);
        true
    }
    let mut topo_deps: Vec<Vec<usize>> = Vec::with_capacity(n_calc);
    for target in 0..n_calc {
        let mut color = vec![0u8; n_calc];
        let mut order = Vec::new();
        if visit_topo(target, &direct_deps, &mut color, &mut order) {
            if order.last() == Some(&target) {
                order.pop();
            }
            topo_deps.push(order);
        } else {
            fields[target].1 = CompiledCalcField::Invalid(crate::formula::ErrKind::Ref);
            topo_deps.push(Vec::new());
        }
    }
    // Re-collect source references from non-invalid fields only.
    ref_src_indices.clear();
    let mut dummy_prev = Vec::new();
    for (_, compiled) in &fields {
        compiled.collect_refs(&mut ref_src_indices, &mut dummy_prev);
    }
    ref_src_indices.sort_unstable();
    ref_src_indices.dedup();
    let mut src_to_slot: Vec<Option<usize>> = vec![None; n_src_cols];
    for (slot, &orig_ci) in ref_src_indices.iter().enumerate() {
        if orig_ci < n_src_cols {
            src_to_slot[orig_ci] = Some(slot);
        }
    }
    for (_, compiled) in &mut fields {
        compiled.remap_src_slots(&src_to_slot);
    }
    let ref_cols: Vec<u32> = ref_src_indices
        .iter()
        .map(|&orig_ci| c1 + orig_ci as u32)
        .collect();
    CompiledCalcPlan {
        fields,
        names: all_names,
        src_to_slot,
        ref_cols,
        topo_deps,
    }
}

impl CompiledCalcPlan {
    fn computable(&self, i: usize) -> bool {
        let bad = |j: usize| matches!(self.fields[j].1, CompiledCalcField::Invalid(_));
        i < self.fields.len() && !bad(i) && !self.topo_deps[i].iter().any(|&dep| bad(dep))
    }
}

/// Check a proposed edit against the same dependency order used for evaluation.
pub fn valid_calc_field_edit(fields: &[(String, String)], src_headers: &[String], target: usize) -> bool {
    compile_calc_fields_plan(fields, src_headers, 0).computable(target)
}

/// Drop the calculated fields that evaluate to nothing but an error: a formula that cannot be
/// read, a cycle, and everything that uses such a field. The order of definition does not matter.
pub(crate) fn keep_computable_calc_fields(fields: &mut Vec<(String, String)>, src_headers: &[String]) {
    let plan = compile_calc_fields_plan(fields, src_headers, 0);
    let mut index = 0..fields.len();
    fields.retain(|_| index.next().is_some_and(|i| plan.computable(i)));
}

fn eval_compiled_calc_field_val(
    compiled: &CompiledCalcField,
    col_names: &[String],
    src_to_slot: &[Option<usize>],
    sums: &[CalcSumAcc],
    calc_names: &[String],
    prev_vals: &[CalcVal],
) -> CalcVal {
    match compiled {
        CompiledCalcField::Fast(expr) => eval_calc_expr(expr, sums, prev_vals),
        CompiledCalcField::Invalid(err) => CalcVal::Err(*err),
        CompiledCalcField::Formula {
            raw,
            ref_src,
            ref_prev,
        } => {
            let mut env: Vec<(String, CalcVal)> =
                Vec::with_capacity(ref_src.len() + ref_prev.len());
            for &ci in ref_src {
                if let Some(name) = col_names.get(ci) {
                    let v = src_to_slot
                        .get(ci)
                        .copied()
                        .flatten()
                        .and_then(|s| sums.get(s).copied())
                        .map(CalcSumAcc::to_calc_val)
                        .unwrap_or(CalcVal::Num(0.0));
                    env.push((name.clone(), v));
                }
            }
            for &pi in ref_prev {
                if let Some(name) = calc_names.get(pi) {
                    env.push((
                        name.clone(),
                        prev_vals.get(pi).cloned().unwrap_or(CalcVal::Num(0.0)),
                    ));
                }
            }
            let substituted = substitute_calc_field_tokens(raw, &env);
            match crate::formula::eval_formula(calc_formula_workbook(), 0, &substituted) {
                crate::formula::FValue::Number(n) => CalcVal::num(n),
                crate::formula::FValue::Bool(b) => CalcVal::Bool(b),
                crate::formula::FValue::Error(e) => CalcVal::Err(e),
                crate::formula::FValue::Text(t) => CalcVal::Text(Arc::clone(&t)),
                crate::formula::FValue::Empty => CalcVal::Num(0.0),
                _ => CalcVal::Err(crate::formula::ErrKind::Value),
            }
        }
    }
}

/// WPS / Excel 自定义序列排序识别（月份、星期、季度，以及常见中文/ISO 年月、年季、周次序）
pub fn custom_list_rank(caption: &str) -> Option<(usize, i64)> {
    const LISTS: &[&[&str]] = &[
        &["一月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "十一月", "十二月"],
        &["1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月"],
        &["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"],
        &["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"],
        &["星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六"],
        &["周日", "周一", "周二", "周三", "周四", "周五", "周六"],
        &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
        &["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"],
        &["第一季度", "第二季度", "第三季度", "第四季度"],
        &["q1", "q2", "q3", "q4"],
    ];
    let t = caption.trim();
    // Month groups are labelled `01月`.
    let t = t.strip_prefix('0').filter(|rest| rest.ends_with('月')).unwrap_or(t);
    if t.is_empty() {
        return None;
    }
    for (li, list) in LISTS.iter().enumerate() {
        if let Some(pos) = list
            .iter()
            .position(|&item| item == t || item.eq_ignore_ascii_case(t))
        {
            return Some((li, pos as i64));
        }
    }
    // 10: 年-月 / 年/月 / 年月（如 `2025-1月`..`2025-12月`, `2025年1月`, `2025-01`, `2025/1`）
    if let Some((y, m)) = parse_year_month_label(t) {
        return Some((10, i64::from(y) * 12 + i64::from(m - 1)));
    }
    // 11: 年-季度（如 `2025-Q1`, `2025年Q2`, `2025年第3季度`）
    if let Some((y, q)) = parse_year_quarter_label(t) {
        return Some((11, i64::from(y) * 4 + i64::from(q - 1)));
    }
    // 12: 周次（如 `1周`..`53周`, `第1周`, `W1`, `Week 1`）
    if let Some(w) = parse_week_only_label(t) {
        return Some((12, i64::from(w)));
    }
    // 13: 年-周次（如 `2025-1周`, `2025年第12周`, `2025-W09`）
    if let Some((y, w)) = parse_year_week_label(t) {
        return Some((13, i64::from(y) * 64 + i64::from(w)));
    }
    None
}

/// A single key keeps custom-list and ordinary labels transitive even in mixed fields.
/// Recognized lists sort by list and position, then ordinary captions by collation.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct PivotCaptionSortKey {
    rank: (usize, i64),
    collation: Vec<u8>,
}

pub fn pivot_caption_sort_key(caption: &str, custom_lists: bool) -> PivotCaptionSortKey {
    PivotCaptionSortKey {
        rank: if custom_lists { custom_list_rank(caption) } else { None }
            .unwrap_or((usize::MAX, 0)),
        collation: crate::collate::sort_key(caption),
    }
}

fn parse_year_month_label(s: &str) -> Option<(i32, u32)> {
    let body = s.strip_suffix('月').unwrap_or(s);
    let (y_part, m_part) = if let Some((y, m)) = body.split_once('年') {
        (y, m)
    } else if let Some((y, m)) = body.split_once('-') {
        (y, m)
    } else if let Some((y, m)) = body.split_once('/') {
        (y, m)
    } else {
        return None;
    };
    if y_part.len() != 4 || !y_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if m_part.is_empty() || m_part.len() > 2 || !m_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y = y_part.parse::<i32>().ok()?;
    let m = m_part.parse::<u32>().ok()?;
    ((1900..=2999).contains(&y) && (1..=12).contains(&m)).then_some((y, m))
}

fn parse_year_quarter_label(s: &str) -> Option<(i32, u32)> {
    let (y_part, rest) = if let Some((y, r)) = s.split_once('年') {
        (y, r)
    } else if let Some((y, r)) = s.split_once('-') {
        (y, r)
    } else if let Some((y, r)) = s.split_once('/') {
        (y, r)
    } else {
        return None;
    };
    if y_part.len() != 4 || !y_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y = y_part.parse::<i32>().ok()?;
    if !(1900..=2999).contains(&y) {
        return None;
    }
    let r = rest.trim();
    let q = match r.to_ascii_lowercase().as_str() {
        "q1" | "第一季度" | "第1季度" | "1季度" => 1,
        "q2" | "第二季度" | "第2季度" | "2季度" => 2,
        "q3" | "第三季度" | "第3季度" | "3季度" => 3,
        "q4" | "第四季度" | "第4季度" | "4季度" => 4,
        _ => return None,
    };
    Some((y, q))
}

fn parse_week_only_label(s: &str) -> Option<u32> {
    let num_str = if let Some(inner) = s.strip_suffix('周') {
        inner.strip_prefix('第').unwrap_or(inner).trim()
    } else if let Some(rest) = s.strip_prefix("Week").or_else(|| s.strip_prefix("week")) {
        rest.trim()
    } else if let Some(rest) = s.strip_prefix('W').or_else(|| s.strip_prefix('w')) {
        rest.trim()
    } else {
        return None;
    };
    if num_str.is_empty() || num_str.len() > 2 || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let w = num_str.parse::<u32>().ok()?;
    (1..=53).contains(&w).then_some(w)
}

fn parse_year_week_label(s: &str) -> Option<(i32, u32)> {
    let (y_part, rest) = if let Some((y, r)) = s.split_once('年') {
        (y, r)
    } else if let Some((y, r)) = s.split_once('-') {
        (y, r)
    } else if let Some((y, r)) = s.split_once('/') {
        (y, r)
    } else {
        return None;
    };
    if y_part.len() != 4 || !y_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y = y_part.parse::<i32>().ok()?;
    if !(1900..=2999).contains(&y) {
        return None;
    }
    let w = parse_week_only_label(rest.trim())?;
    Some((y, w))
}

pub(crate) fn parse_calc_formula(
    expr: &str,
    col_names: &[String],
    prev_calc_names: &[String],
) -> Option<CalcExpr> {
    let s = expr.trim().trim_start_matches('=');
    let mut fields: Vec<(&str, bool, usize)> =
        Vec::with_capacity(col_names.len() + prev_calc_names.len());
    for (i, n) in col_names.iter().enumerate() {
        if !n.is_empty() {
            fields.push((n.as_str(), false, i));
        }
    }
    for (i, n) in prev_calc_names.iter().enumerate() {
        if !n.is_empty() {
            fields.push((n.as_str(), true, i));
        }
    }
    fields.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut p = CalcParser {
        src: s,
        pos: 0,
        fields,
    };
    let node = p.parse_cmp()?;
    p.skip_ws();
    if p.pos == p.src.len() {
        Some(node)
    } else {
        None
    }
}

struct CalcParser<'a> {
    src: &'a str,
    pos: usize,
    /// `(field_name, is_prev_calc, idx)` sorted descending by name length.
    fields: Vec<(&'a str, bool, usize)>,
}

impl<'a> CalcParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_cmp(&mut self) -> Option<CalcExpr> {
        let mut left = self.parse_add()?;
        loop {
            self.skip_ws();
            let rest = self.rest();
            let (op, len) = if rest.starts_with("<=") {
                (CalcBinOp::Le, 2)
            } else if rest.starts_with(">=") {
                (CalcBinOp::Ge, 2)
            } else if rest.starts_with("<>") {
                (CalcBinOp::Ne, 2)
            } else if rest.starts_with('=') {
                (CalcBinOp::Eq, 1)
            } else if rest.starts_with('<') {
                (CalcBinOp::Lt, 1)
            } else if rest.starts_with('>') {
                (CalcBinOp::Gt, 1)
            } else {
                break;
            };
            self.pos += len;
            let right = self.parse_add()?;
            left = CalcExpr::Bin(op, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_add(&mut self) -> Option<CalcExpr> {
        let mut left = self.parse_mul()?;
        loop {
            self.skip_ws();
            let op = match self.rest().chars().next() {
                Some('+') => CalcBinOp::Add,
                Some('-') => CalcBinOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let right = self.parse_mul()?;
            left = CalcExpr::Bin(op, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_mul(&mut self) -> Option<CalcExpr> {
        let mut left = self.parse_pow()?;
        loop {
            self.skip_ws();
            let op = match self.rest().chars().next() {
                Some('*') => CalcBinOp::Mul,
                Some('/') => CalcBinOp::Div,
                _ => break,
            };
            self.pos += 1;
            let right = self.parse_pow()?;
            left = CalcExpr::Bin(op, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_pow(&mut self) -> Option<CalcExpr> {
        // In Excel, unary `-` binds tighter than `^` (`-2^2 = 4`, `2^-3 = 0.125`) and `^` is left-associative.
        let mut left = self.parse_unary()?;
        loop {
            self.skip_ws();
            if !self.rest().starts_with('^') {
                break;
            }
            self.pos += 1;
            let right = self.parse_unary()?;
            left = CalcExpr::Bin(CalcBinOp::Pow, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_unary(&mut self) -> Option<CalcExpr> {
        self.skip_ws();
        if self.rest().starts_with('-') {
            self.pos += 1;
            return Some(CalcExpr::Neg(Box::new(self.parse_unary()?)));
        }
        if self.rest().starts_with('+') {
            self.pos += 1;
            return self.parse_unary();
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Option<CalcExpr> {
        let mut expr = self.parse_atom()?;
        loop {
            self.skip_ws();
            if self.rest().starts_with('%') {
                self.pos += 1;
                expr = CalcExpr::Percent(Box::new(expr));
            } else {
                break;
            }
        }
        Some(expr)
    }

    fn parse_atom(&mut self) -> Option<CalcExpr> {
        self.skip_ws();
        let rest = self.rest();
        if rest.starts_with('(') {
            self.pos += 1;
            let inner = self.parse_cmp()?;
            self.skip_ws();
            if !self.rest().starts_with(')') {
                return None;
            }
            self.pos += 1;
            return Some(inner);
        }
        // String literal `"..."` (with `""` escape)
        if rest.starts_with('"') {
            self.pos += 1;
            let mut buf = String::new();
            while let Some(ch) = self.rest().chars().next() {
                self.pos += ch.len_utf8();
                if ch == '"' {
                    if self.rest().starts_with('"') {
                        self.pos += 1;
                        buf.push('"');
                    } else {
                        return Some(CalcExpr::Text(buf.into()));
                    }
                } else {
                    buf.push(ch);
                }
            }
            return None;
        }
        // Quoted field name `'销售额'` (supports `''` escape) or `[销售额]`
        if matches!(rest.chars().next(), Some('\'' | '[')) {
            let (name, consumed) = parse_quoted_calc_field_name(rest)?;
            self.pos += consumed;
            return self.find_field_node(&name);
        }
        // Numeric literal (including decimals and scientific notation like `1.5e-3`)
        if rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || (c == '.' && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit)))
        {
            let start = self.pos;
            let mut dot = false;
            while let Some(ch) = self.rest().chars().next() {
                if ch.is_ascii_digit() {
                    self.pos += 1;
                } else if ch == '.' && !dot {
                    dot = true;
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if matches!(self.rest().as_bytes().first(), Some(b'e' | b'E')) {
                let saved = self.pos;
                self.pos += 1;
                if matches!(self.rest().as_bytes().first(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                let exp_start = self.pos;
                while self.rest().as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
                if self.pos == exp_start {
                    self.pos = saved;
                }
            }
            let num = self.src[start..self.pos].parse::<f64>().ok()?;
            return Some(CalcExpr::Num(num));
        }
        // Longest known field name match (not immediately followed by `(`)
        for &(fname, is_prev, idx) in &self.fields {
            if rest.len() >= fname.len()
                && rest.is_char_boundary(fname.len())
                && rest[..fname.len()].eq_ignore_ascii_case(fname)
            {
                let after = &rest[fname.len()..];
                let next_ch = after.chars().next();
                let next_non_ws = after.trim_start().chars().next();
                if next_ch.is_none_or(is_ident_boundary) && next_non_ws != Some('(') {
                    self.pos += fname.len();
                    return Some(if is_prev {
                        CalcExpr::PrevCalc(idx)
                    } else {
                        CalcExpr::Field(idx)
                    });
                }
            }
        }
        // Builtin function call `NAME(arg1, arg2, ...)` or boolean literal `TRUE`/`FALSE`
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let ident = &self.src[start..self.pos];
        if ident.is_empty() {
            return None;
        }
        self.skip_ws();
        if self.rest().starts_with('(') {
            let func = CalcFunc::from_name(ident)?;
            self.pos += 1;
            let mut args = Vec::new();
            self.skip_ws();
            if !self.rest().starts_with(')') {
                loop {
                    args.push(self.parse_cmp()?);
                    self.skip_ws();
                    if self.rest().starts_with(',') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
            if !self.rest().starts_with(')') {
                return None;
            }
            self.pos += 1;
            return Some(CalcExpr::Call(func, args));
        }
        if ident.eq_ignore_ascii_case("TRUE") {
            return Some(CalcExpr::Bool(true));
        }
        if ident.eq_ignore_ascii_case("FALSE") {
            return Some(CalcExpr::Bool(false));
        }
        None
    }

    fn find_field_node(&self, name: &str) -> Option<CalcExpr> {
        for &(fname, is_prev, idx) in &self.fields {
            if fname.eq_ignore_ascii_case(name) {
                return Some(if is_prev {
                    CalcExpr::PrevCalc(idx)
                } else {
                    CalcExpr::Field(idx)
                });
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
enum CalcVal {
    Num(f64),
    Bool(bool),
    Text(Arc<str>),
    Err(crate::formula::ErrKind),
}

impl CalcVal {
    #[inline]
    fn num(n: f64) -> Self {
        if n.is_finite() {
            Self::Num(if n == 0.0 { 0.0 } else { n })
        } else {
            Self::Err(crate::formula::ErrKind::Num)
        }
    }

    #[inline]
    fn to_num(&self) -> Result<f64, crate::formula::ErrKind> {
        match self {
            Self::Num(x) => Ok(*x),
            Self::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            Self::Text(s) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or(crate::formula::ErrKind::Value),
            Self::Err(e) => Err(*e),
        }
    }

    #[inline]
    fn to_bool(&self) -> Result<bool, crate::formula::ErrKind> {
        match self {
            Self::Bool(b) => Ok(*b),
            Self::Num(x) => Ok(*x != 0.0),
            Self::Err(e) => Err(*e),
            Self::Text(_) => Err(crate::formula::ErrKind::Value),
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Num(n) if n.is_finite() => Value::Number(if n == 0.0 { 0.0 } else { n }),
            Self::Num(_) => Value::Error(crate::formula::ErrKind::Num),
            Self::Bool(b) => Value::Number(if b { 1.0 } else { 0.0 }),
            Self::Text(t) => Value::Text(t.into()),
            Self::Err(e) => Value::Error(e),
        }
    }
}

fn eval_calc_expr(expr: &CalcExpr, sums: &[CalcSumAcc], prev_vals: &[CalcVal]) -> CalcVal {
    use crate::formula::ErrKind;
    match expr {
        CalcExpr::Num(n) => CalcVal::num(*n),
        CalcExpr::Bool(b) => CalcVal::Bool(*b),
        CalcExpr::Text(t) => CalcVal::Text(t.clone()),
        CalcExpr::Field(idx) => sums
            .get(*idx)
            .copied()
            .map(CalcSumAcc::to_calc_val)
            .unwrap_or(CalcVal::Num(0.0)),
        CalcExpr::PrevCalc(idx) => prev_vals.get(*idx).cloned().unwrap_or(CalcVal::Num(0.0)),
        CalcExpr::Neg(e) => match eval_calc_expr(e, sums, prev_vals).to_num() {
            Ok(v) => CalcVal::num(-v),
            Err(err) => CalcVal::Err(err),
        },
        CalcExpr::Percent(e) => match eval_calc_expr(e, sums, prev_vals).to_num() {
            Ok(v) => CalcVal::num(v / 100.0),
            Err(err) => CalcVal::Err(err),
        },
        CalcExpr::Bin(op, a, b) => {
            let lv = eval_calc_expr(a, sums, prev_vals);
            if let CalcVal::Err(e) = lv {
                return CalcVal::Err(e);
            }
            let rv = eval_calc_expr(b, sums, prev_vals);
            if let CalcVal::Err(e) = rv {
                return CalcVal::Err(e);
            }
            match op {
                CalcBinOp::Eq
                | CalcBinOp::Ne
                | CalcBinOp::Lt
                | CalcBinOp::Le
                | CalcBinOp::Gt
                | CalcBinOp::Ge => {
                    let ord = match (&lv, &rv) {
                        (CalcVal::Num(x), CalcVal::Num(y)) => {
                            let scale = x.abs().max(y.abs());
                            let both_int = x.fract() == 0.0 && y.fract() == 0.0;
                            if !both_int && scale > 0.0 && (x - y).abs() <= scale * (2.0 * f64::EPSILON) {
                                std::cmp::Ordering::Equal
                            } else {
                                x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal)
                            }
                        }
                        (CalcVal::Bool(x), CalcVal::Bool(y)) => x.cmp(y),
                        (CalcVal::Text(x), CalcVal::Text(y)) => {
                            if x.eq_ignore_ascii_case(y) {
                                std::cmp::Ordering::Equal
                            } else {
                                crate::collate::sort_key(x).cmp(&crate::collate::sort_key(y))
                            }
                        }
                        _ => {
                            let rank = |v: &CalcVal| match v {
                                CalcVal::Num(_) => 1u8,
                                CalcVal::Text(_) => 2,
                                CalcVal::Bool(_) => 3,
                                CalcVal::Err(_) => 4,
                            };
                            rank(&lv).cmp(&rank(&rv))
                        }
                    };
                    let ok = match op {
                        CalcBinOp::Eq => ord.is_eq(),
                        CalcBinOp::Ne => ord.is_ne(),
                        CalcBinOp::Lt => ord.is_lt(),
                        CalcBinOp::Le => !ord.is_gt(),
                        CalcBinOp::Gt => ord.is_gt(),
                        CalcBinOp::Ge => !ord.is_lt(),
                        _ => unreachable!(),
                    };
                    CalcVal::Bool(ok)
                }
                _ => {
                    let x = match lv.to_num() {
                        Ok(n) => n,
                        Err(e) => return CalcVal::Err(e),
                    };
                    let y = match rv.to_num() {
                        Ok(n) => n,
                        Err(e) => return CalcVal::Err(e),
                    };
                    match op {
                        CalcBinOp::Add => CalcVal::num(x + y),
                        CalcBinOp::Sub => CalcVal::num(x - y),
                        CalcBinOp::Mul => CalcVal::num(x * y),
                        CalcBinOp::Div => {
                            if y == 0.0 {
                                CalcVal::Err(ErrKind::Div0)
                            } else {
                                CalcVal::num(x / y)
                            }
                        }
                        CalcBinOp::Pow => {
                            if x == 0.0 {
                                if y == 0.0 {
                                    CalcVal::Err(ErrKind::Num)
                                } else if y < 0.0 {
                                    CalcVal::Err(ErrKind::Div0)
                                } else {
                                    CalcVal::Num(0.0)
                                }
                            } else {
                                CalcVal::num(x.powf(y))
                            }
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        CalcExpr::Call(func, args) => match func {
            CalcFunc::If => {
                if !(2..=3).contains(&args.len()) {
                    return CalcVal::Err(ErrKind::Value);
                }
                let cond = match eval_calc_expr(&args[0], sums, prev_vals).to_bool() {
                    Ok(b) => b,
                    Err(e) => return CalcVal::Err(e),
                };
                if cond {
                    eval_calc_expr(&args[1], sums, prev_vals)
                } else if let Some(else_e) = args.get(2) {
                    eval_calc_expr(else_e, sums, prev_vals)
                } else {
                    CalcVal::Bool(false)
                }
            }
            CalcFunc::IfError => {
                if args.len() != 2 {
                    return CalcVal::Err(ErrKind::Value);
                }
                let first = eval_calc_expr(&args[0], sums, prev_vals);
                if matches!(first, CalcVal::Err(_)) {
                    eval_calc_expr(&args[1], sums, prev_vals)
                } else {
                    first
                }
            }
            CalcFunc::Abs => {
                if args.len() != 1 {
                    return CalcVal::Err(ErrKind::Value);
                }
                match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(x) => CalcVal::num(x.abs()),
                    Err(e) => CalcVal::Err(e),
                }
            }
            CalcFunc::Sign => {
                if args.len() != 1 {
                    return CalcVal::Err(ErrKind::Value);
                }
                match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(x) => CalcVal::num(if x == 0.0 { 0.0 } else { x.signum() }),
                    Err(e) => CalcVal::Err(e),
                }
            }
            CalcFunc::Int => {
                if args.len() != 1 {
                    return CalcVal::Err(ErrKind::Value);
                }
                match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(x) => CalcVal::num(x.floor()),
                    Err(e) => CalcVal::Err(e),
                }
            }
            CalcFunc::Sqrt => {
                if args.len() != 1 {
                    return CalcVal::Err(ErrKind::Value);
                }
                match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(x) if x >= 0.0 => CalcVal::num(x.sqrt()),
                    Ok(_) => CalcVal::Err(ErrKind::Num),
                    Err(e) => CalcVal::Err(e),
                }
            }
            CalcFunc::Round | CalcFunc::RoundUp | CalcFunc::RoundDown | CalcFunc::Trunc => {
                let allow_one = matches!(func, CalcFunc::Trunc);
                if args.len() != 2 && !(allow_one && args.len() == 1) {
                    return CalcVal::Err(ErrKind::Value);
                }
                let x = match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(v) => v,
                    Err(e) => return CalcVal::Err(e),
                };
                let d = match args.get(1) {
                    Some(a) => match eval_calc_expr(a, sums, prev_vals).to_num() {
                        Ok(v) => v,
                        Err(e) => return CalcVal::Err(e),
                    },
                    None => 0.0,
                };
                // Calculated fields and ordinary formulas must agree at decimal
                // boundaries, including amounts such as 1.005 and 0.29.
                use crate::formula::functions::{round_decimal, truncate_decimal};
                let result = match func {
                    CalcFunc::Round => round_decimal(x, d, false),
                    CalcFunc::RoundUp => round_decimal(x, d, true),
                    _ if x.is_finite() && d.is_finite() => Ok(truncate_decimal(x, d)),
                    _ => Err(ErrKind::Num),
                };
                match result {
                    Ok(v) => CalcVal::num(v),
                    Err(e) => CalcVal::Err(e),
                }
            }
            CalcFunc::Power => {
                if args.len() != 2 {
                    return CalcVal::Err(ErrKind::Value);
                }
                let x = match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(v) => v,
                    Err(e) => return CalcVal::Err(e),
                };
                let y = match eval_calc_expr(&args[1], sums, prev_vals).to_num() {
                    Ok(v) => v,
                    Err(e) => return CalcVal::Err(e),
                };
                if x == 0.0 && y == 0.0 {
                    CalcVal::Err(ErrKind::Num)
                } else if x == 0.0 && y < 0.0 {
                    CalcVal::Err(ErrKind::Div0)
                } else {
                    CalcVal::num(x.powf(y))
                }
            }
            CalcFunc::Mod => {
                if args.len() != 2 {
                    return CalcVal::Err(ErrKind::Value);
                }
                let x = match eval_calc_expr(&args[0], sums, prev_vals).to_num() {
                    Ok(v) => v,
                    Err(e) => return CalcVal::Err(e),
                };
                let y = match eval_calc_expr(&args[1], sums, prev_vals).to_num() {
                    Ok(v) => v,
                    Err(e) => return CalcVal::Err(e),
                };
                if y == 0.0 {
                    CalcVal::Err(ErrKind::Div0)
                } else {
                    CalcVal::num(x - y * (x / y).floor())
                }
            }
            CalcFunc::Max | CalcFunc::Min | CalcFunc::Sum | CalcFunc::Average => {
                if args.is_empty() {
                    return CalcVal::Err(ErrKind::Value);
                }
                let mut acc = match func {
                    CalcFunc::Max => f64::NEG_INFINITY,
                    CalcFunc::Min => f64::INFINITY,
                    _ => 0.0,
                };
                let mut cnt = 0usize;
                for a in args {
                    let x = match eval_calc_expr(a, sums, prev_vals).to_num() {
                        Ok(v) => v,
                        Err(e) => return CalcVal::Err(e),
                    };
                    cnt += 1;
                    match func {
                        CalcFunc::Max => acc = acc.max(x),
                        CalcFunc::Min => acc = acc.min(x),
                        _ => acc += x,
                    }
                }
                if matches!(func, CalcFunc::Average) {
                    if cnt == 0 {
                        CalcVal::Err(ErrKind::Div0)
                    } else {
                        CalcVal::num(acc / cnt as f64)
                    }
                } else {
                    CalcVal::num(if cnt == 0 { 0.0 } else { acc })
                }
            }
            CalcFunc::And | CalcFunc::Or => {
                if args.is_empty() {
                    return CalcVal::Err(ErrKind::Value);
                }
                let is_and = matches!(func, CalcFunc::And);
                let mut res = is_and;
                for a in args {
                    let b = match eval_calc_expr(a, sums, prev_vals).to_bool() {
                        Ok(v) => v,
                        Err(e) => return CalcVal::Err(e),
                    };
                    if is_and {
                        res &= b;
                    } else {
                        res |= b;
                    }
                }
                CalcVal::Bool(res)
            }
            CalcFunc::Not => {
                if args.len() != 1 {
                    return CalcVal::Err(ErrKind::Value);
                }
                match eval_calc_expr(&args[0], sums, prev_vals).to_bool() {
                    Ok(b) => CalcVal::Bool(!b),
                    Err(e) => CalcVal::Err(e),
                }
            }
        },
    }
}

/// 解析「名称=项1+项2-项3」计算项表达式
pub fn parse_calc_item_text(raw: &str) -> Option<(String, Vec<(ItemOp, String)>)> {
    let (name, rhs) = raw.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut terms: Vec<(ItemOp, String)> = Vec::new();
    let mut cur_op = ItemOp::Add;
    let mut buf = String::new();
    for ch in rhs.chars() {
        let next_op = match ch {
            '+' => Some(ItemOp::Add),
            '-' => Some(ItemOp::Sub),
            '*' => Some(ItemOp::Mul),
            '/' => Some(ItemOp::Div),
            _ => None,
        };
        if let Some(op) = next_op {
            let t = buf.trim();
            if !t.is_empty() {
                terms.push((cur_op, t.to_string()));
                buf.clear();
            }
            cur_op = op;
        } else {
            buf.push(ch);
        }
    }
    let t = buf.trim();
    if !t.is_empty() {
        terms.push((cur_op, t.to_string()));
    }
    (!terms.is_empty()).then(|| (name.to_string(), terms))
}

// =========================================================================
// 3. 源数据字段画像、去重值、智能推荐与源区自动扩展（P2）
// =========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Numeric,
    Date,
}

impl FieldKind {
    pub fn badge(self) -> &'static str {
        match self {
            FieldKind::Text => "Abc",
            FieldKind::Numeric => "123",
            FieldKind::Date => "日期",
        }
    }
}

#[derive(Clone, Debug)]
pub struct FieldProfile {
    pub col: u32,
    pub name: String,
    pub kind: FieldKind,
    pub non_empty: usize,
    pub total_rows: usize,
    pub unique_count: usize,
    pub min_num: Option<f64>,
    pub max_num: Option<f64>,
    pub samples: Vec<String>,
}

/// WPS defaults mixed or date fields to Count. Missing cells in an otherwise
/// numeric field do not change Sum. Inspect the selected column, including
/// records beyond the field-list preview sample.
pub fn default_value_aggregation(
    sheet: &Sheet,
    styles: &StyleTable,
    source: (u32, u32, u32, u32),
    col: u32,
) -> Agg {
    let mut has_number = false;
    if source.0 < source.2 && (source.1..=source.3).contains(&col) {
        for (pos, cell) in sheet.iter_rect_views((source.0 + 1, col, source.2, col)) {
            match cell.value().as_ref() {
                Value::Empty => continue,
                Value::Number(_) if !crate::style::is_date_format(&styles.get(sheet.style_of(pos.row, col)).format) => {
                    has_number = true;
                }
                _ => return Agg::Count,
            }
        }
    }
    if has_number { Agg::Sum } else { Agg::Count }
}

/// Cache field names are unique without changing the source worksheet's headers.
pub fn source_field_names(sheet: &Sheet, source: (u32, u32, u32, u32)) -> Vec<String> {
    let mut occurrences = HashMap::<String, usize>::new();
    (source.1..=source.3).map(|col| {
        let mut name = sheet.value_ref(source.0, col).as_ref().display();
        if name.is_empty() {
            name = col_label(col);
        }
        loop {
            let count = occurrences.entry(name.to_lowercase()).or_default();
            *count += 1;
            if *count == 1 { return name; }
            name.push_str(&count.to_string());
        }
    }).collect()
}

pub const FIELD_PROFILE_ROWS: u32 = 4_000;

/// 扫描源表表头与有限数据行，供侧栏悬停提示与智能推荐使用。
pub fn profile_source_fields(
    sheet: &Sheet,
    styles: &StyleTable,
    source: (u32, u32, u32, u32),
) -> Vec<FieldProfile> {
    let (r1, c1, r2, c2) = source;
    let first = r1.saturating_add(1);
    let total_rows = if r2 >= first {
        (r2 - first + 1) as usize
    } else {
        0
    };
    let sample_end = r2.min(first.saturating_add(FIELD_PROFILE_ROWS - 1));
    let n_cols = (c2.saturating_sub(c1) + 1) as usize;
    let field_names = source_field_names(sheet, source);

    // Precompute date-style lookup table ONCE across all columns & sample rows.
    let style_is_date: Vec<bool> = (0..styles.len().max(1))
        .map(|id| {
            let fmt = &styles.get(id as u16).format;
            !fmt.is_empty() && crate::style::is_date_format(fmt)
        })
        .collect();
    let any_date_style = style_is_date.contains(&true);
    let any_row_date = any_date_style
        && sheet
            .row_styles
            .values()
            .any(|&sid| style_is_date.get(usize::from(sid)).copied().unwrap_or(false));

    #[inline]
    fn sid_is_date(table: &[bool], sid: u16) -> bool {
        table.get(usize::from(sid)).copied().unwrap_or(false)
    }

    #[inline]
    fn text_could_be_date(ts: &str) -> bool {
        match ts.as_bytes().first() {
            Some(&b) => b.is_ascii_digit() || matches!(b, b'-' | b'/' | b'.') || b >= 128,
            None => false,
        }
    }

    #[derive(Clone, Copy)]
    enum PageDate {
        AllFalse,
        AllTrue,
        PerRow,
    }

    struct ProfileAcc {
        non_empty: usize,
        num_cnt: usize,
        date_cnt: usize,
        text_cnt: usize,
        uniq: FxHashSet<String>,
        seen_num_bits: FxHashSet<u64>,
        seen_date_bits: FxHashSet<u64>,
        seen_ptrs: FxHashMap<usize, bool>,
        samples: Vec<String>,
        min_num: Option<f64>,
        max_num: Option<f64>,
    }
    impl ProfileAcc {
        fn new() -> Self {
            Self {
                non_empty: 0,
                num_cnt: 0,
                date_cnt: 0,
                text_cnt: 0,
                uniq: Default::default(),
                seen_num_bits: Default::default(),
                seen_date_bits: Default::default(),
                seen_ptrs: Default::default(),
                samples: Vec::new(),
                min_num: None,
                max_num: None,
            }
        }
        fn record_num(&mut self, n: f64, fmt_is_date: bool) {
            self.non_empty += 1;
            let sys = crate::formula::current_date_system();
            if fmt_is_date && is_valid_pivot_date_serial(n, sys) {
                self.date_cnt += 1;
                if self.uniq.len() < 1000 || self.samples.len() < 4 {
                    let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
                    if self.seen_date_bits.insert(bits) {
                        let d = group_key(&Value::Number(n), &GroupBy::Day);
                        if self.samples.len() < 4 && !self.samples.contains(&d) {
                            self.samples.push(d.clone());
                        }
                        if self.uniq.len() < 1000 {
                            self.uniq.insert(d);
                        }
                    }
                }
            } else {
                self.num_cnt += 1;
                self.min_num = Some(self.min_num.map_or(n, |m| m.min(n)));
                self.max_num = Some(self.max_num.map_or(n, |m| m.max(n)));
                if self.uniq.len() < 1000 || self.samples.len() < 4 {
                    let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
                    if self.seen_num_bits.insert(bits) {
                        let s = crate::model::format_number(n);
                        if self.samples.len() < 4 && !self.samples.contains(&s) {
                            self.samples.push(s.clone());
                        }
                        if self.uniq.len() < 1000 {
                            self.uniq.insert(s);
                        }
                    }
                }
            }
        }
        fn record_val(&mut self, v: &Value, fmt_is_date: bool) {
            match v {
                Value::Empty => {}
                Value::Number(n) => self.record_num(*n, fmt_is_date),
                Value::Text(t) => {
                    let ts = t.trim();
                    if ts.is_empty() {
                        return;
                    }
                    self.non_empty += 1;
                    let shared = Arc::strong_count(t) > 1;
                    let ptr = Arc::as_ptr(t) as *const () as usize;
                    if shared
                        && let Some(&is_dt) = self.seen_ptrs.get(&ptr)
                    {
                        if is_dt {
                            self.date_cnt += 1;
                        } else {
                            self.text_cnt += 1;
                        }
                        return;
                    }
                    let is_dt = text_could_be_date(ts) && parse_date_ymd(v).is_some();
                    if is_dt {
                        self.date_cnt += 1;
                    } else {
                        self.text_cnt += 1;
                    }
                    if shared {
                        self.seen_ptrs.insert(ptr, is_dt);
                    }
                    if self.uniq.len() < 1000 && !self.uniq.contains(ts) {
                        self.uniq.insert(ts.to_string());
                    }
                    if self.samples.len() < 4 && !self.samples.iter().any(|x| x == ts) {
                        self.samples.push(ts.to_string());
                    }
                }
                other => {
                    let s = other.display();
                    if s.is_empty() {
                        return;
                    }
                    self.non_empty += 1;
                    self.text_cnt += 1;
                    if self.samples.len() < 4 && !self.samples.contains(&s) {
                        self.samples.push(s.clone());
                    }
                    if self.uniq.len() < 1000 {
                        self.uniq.insert(s);
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(n_cols);
    for (c, name) in (c1..=c2).zip(field_names) {
        let mut acc = ProfileAcc::new();

        if first <= sample_end {
            let p_lo = first / PAGE_ROWS;
            let p_hi = sample_end / PAGE_ROWS;
            let slabs = sheet.cells().col_page_slices(c, p_lo, p_hi);
            let col_fb_date = any_date_style
                && sid_is_date(&style_is_date, sheet.col_styles.get(&c).copied().unwrap_or(0));

            for (page_idx, slab_opt) in slabs.into_iter().enumerate() {
                let Some(slab) = slab_opt else {
                    continue;
                };
                let pi = p_lo + page_idx as u32;
                let base = pi * PAGE_ROWS;
                let lo = first.saturating_sub(base) as usize;
                let end = ((sample_end - base) as usize + 1).min(slab.len());
                if lo >= end {
                    continue;
                }
                let hi_idx = end - 1;
                let page_date = if !any_date_style {
                    PageDate::AllFalse
                } else {
                    match sheet.styles.page_col(pi, c).map(Arc::as_ref) {
                        Some(StyleColumn::Uniform(sid)) => {
                            if sid_is_date(&style_is_date, *sid) {
                                PageDate::AllTrue
                            } else {
                                PageDate::AllFalse
                            }
                        }
                        None if !any_row_date => {
                            if col_fb_date {
                                PageDate::AllTrue
                            } else {
                                PageDate::AllFalse
                            }
                        }
                        _ => PageDate::PerRow,
                    }
                };
                match slab {
                    ColSlab::Numbers(ns) => {
                        for w in (lo / 64)..=(hi_idx / 64) {
                            let mut bits = ns.present[w];
                            if w == lo / 64 {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                let is_d = match page_date {
                                    PageDate::AllFalse => false,
                                    PageDate::AllTrue => true,
                                    PageDate::PerRow => sid_is_date(
                                        &style_is_date,
                                        sheet.style_of(base + r_off as u32, c),
                                    ),
                                };
                                acc.record_num(ns.get_present(r_off), is_d);
                            }
                        }
                    }
                    ColSlab::Values(vs) => {
                        if let Some((codes, dict)) = vs.dict_text() {
                            let mut counts = [0usize; crate::store::DICT_TEXT_TABLE_LEN];
                            for &code in &codes[lo..end] {
                                counts[code as usize] += 1;
                            }
                            for code in 1..dict.len() {
                                let cnt = counts[code];
                                if cnt == 0 {
                                    continue;
                                }
                                if let Value::Text(t) = &dict[code] {
                                    let ts = t.trim();
                                    if ts.is_empty() {
                                        continue;
                                    }
                                    acc.non_empty += cnt;
                                    let is_dt =
                                        text_could_be_date(ts) && parse_date_ymd(&dict[code]).is_some();
                                    if is_dt {
                                        acc.date_cnt += cnt;
                                    } else {
                                        acc.text_cnt += cnt;
                                    }
                                    if acc.uniq.len() < 1000 && !acc.uniq.contains(ts) {
                                        acc.uniq.insert(ts.to_string());
                                    }
                                    if acc.samples.len() < 4 && !acc.samples.iter().any(|x| x == ts) {
                                        acc.samples.push(ts.to_string());
                                    }
                                } else {
                                    for _ in 0..cnt {
                                        acc.record_val(&dict[code], false);
                                    }
                                }
                            }
                        } else {
                            for w in (lo / 64)..=(hi_idx / 64) {
                                let mut bits = vs.present[w];
                                if w == lo / 64 {
                                    bits &= !0u64 << (lo % 64);
                                }
                                if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                                    bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                                }
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r_off = w * 64 + tz;
                                    if let Some(v) = vs.get_val_cow(r_off) {
                                        let is_d = matches!(v.as_ref(), Value::Number(_))
                                            && match page_date {
                                                PageDate::AllFalse => false,
                                                PageDate::AllTrue => true,
                                                PageDate::PerRow => sid_is_date(
                                                    &style_is_date,
                                                    sheet.style_of(base + r_off as u32, c),
                                                ),
                                            };
                                        acc.record_val(v.as_ref(), is_d);
                                    }
                                }
                            }
                        }
                    }
                    ColSlab::Mixed(cs) => {
                        let pm = cs.row_mask();
                        for w in (lo / 64)..=(hi_idx / 64) {
                            let mut bits = pm[w];
                            if w == lo / 64 {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                if let Some(val) = cs.value_ref(r_off) {
                                    let is_d = matches!(val.as_ref(), Value::Number(_))
                                        && match page_date {
                                            PageDate::AllFalse => false,
                                            PageDate::AllTrue => true,
                                            PageDate::PerRow => sid_is_date(
                                                &style_is_date,
                                                sheet.style_of(base + r_off as u32, c),
                                            ),
                                        };
                                    acc.record_val(val.as_ref(), is_d);
                                }
                            }
                        }
                    }
                }
            }
        }
        let kind = if acc.non_empty == 0 {
            FieldKind::Text
        } else if acc.date_cnt * 2 >= acc.non_empty {
            FieldKind::Date
        } else if acc.num_cnt * 2 >= acc.non_empty && acc.text_cnt * 4 < acc.non_empty {
            // 像「年份/编号/工号」这类纯数字列若名称明显像 ID 则保留文本感知，否则数值
            let low = name.to_lowercase();
            let looks_id = low.contains("id")
                || name.contains("编号")
                || name.contains("工号")
                || name.contains("单号")
                || name.contains("代码")
                || name.contains("邮编");
            if looks_id {
                FieldKind::Text
            } else {
                FieldKind::Numeric
            }
        } else {
            FieldKind::Text
        };
        out.push(FieldProfile {
            col: c,
            name,
            kind,
            non_empty: acc.non_empty,
            total_rows,
            unique_count: acc.uniq.len(),
            min_num: acc.min_num,
            max_num: acc.max_num,
            samples: acc.samples,
        });
    }
    out
}

/// 智能推荐的透视预设（P2）
#[derive(Clone, Debug)]
pub struct PivotPreset {
    pub title: String,
    pub subtitle: String,
    pub spec: PivotSpec2,
    pub options: PivotTableOptions,
}

/// 根据源表列画像自动生成 2~3 个立即可用的财务/分析透视表预设。
pub fn suggest_presets(
    source: (u32, u32, u32, u32),
    profiles: &[FieldProfile],
) -> Vec<PivotPreset> {
    let mut presets = Vec::new();
    let dims: Vec<&FieldProfile> = profiles
        .iter()
        .filter(|p| p.kind == FieldKind::Text && p.non_empty > 0)
        .collect();
    let dates: Vec<&FieldProfile> = profiles
        .iter()
        .filter(|p| p.kind == FieldKind::Date && p.non_empty > 0)
        .collect();
    let nums: Vec<&FieldProfile> = profiles
        .iter()
        .filter(|p| p.kind == FieldKind::Numeric && p.non_empty > 0)
        .collect();

    // 挑选最具业务价值的主数值列（优先名称含 金额/销售/收入/利润/数量/总计，否则最后一个数值列）
    let main_val = nums
        .iter()
        .find(|p| {
            let n = &p.name;
            n.contains("金额")
                || n.contains("销售")
                || n.contains("收入")
                || n.contains("利润")
                || n.contains("成本")
                || n.contains("费用")
                || n.to_lowercase().contains("amount")
                || n.to_lowercase().contains("sales")
                || n.to_lowercase().contains("revenue")
        })
        .copied()
        .or_else(|| nums.last().copied());

    // 挑选最佳维度（唯一值在 2..=30 之间的最适合分组）
    let mut ranked_dims = dims.clone();
    ranked_dims.sort_by_key(|p| {
        let u = p.unique_count;
        if (2..=20).contains(&u) {
            (0, u)
        } else if (21..=60).contains(&u) {
            (1, u)
        } else {
            (2, u)
        }
    });

    // 预设 1：主维度降序排行 + 数据条 + 占总计%
    if let (Some(d1), Some(v1)) = (ranked_dims.first().copied(), main_val) {
        let spec = PivotSpec2 {
            source,
            rows: vec![AxisField::plain(d1.col)],
            cols: vec![],
            values: vec![
                ValueField {
                    col: v1.col,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
                ValueField {
                    col: v1.col,
                    agg: Agg::Sum,
                    label: Some("占比".into()),
                    show_as: ShowAs::PercentOfTotal,
                    base: None,
                },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut opts = PivotTableOptions {
            show_data_bars: true,
            ..Default::default()
        };
        opts.row_ext = vec![AxisFieldExt {
            sort: FieldSortMode::ValueDesc(0),
            ..Default::default()
        }];
        opts.val_ext = vec![
            ValueFieldExt {
                data_bar: true,
                ..Default::default()
            },
            ValueFieldExt::default(),
        ];
        presets.push(PivotPreset {
            title: format!("按「{}」降序排行", d1.name),
            subtitle: format!("{} 求和 + 占比 + 格内数据条", v1.name),
            spec,
            options: opts,
        });
    }

    // 预设 2：日期按月趋势 × 主维度交叉表
    if let (Some(dt), Some(v1)) = (dates.first().copied(), main_val) {
        let col_field = ranked_dims
            .first()
            .filter(|d| d.unique_count <= 8)
            .map(|d| vec![AxisField::plain(d.col)])
            .unwrap_or_default();
        let subtitle = if let Some(cf) = ranked_dims.first().filter(|d| d.unique_count <= 8) {
            format!("{} 按月 × {} 交叉分析 {}", dt.name, cf.name, v1.name)
        } else {
            format!("{} 按月汇总 {} 与环比趋势", dt.name, v1.name)
        };
        let spec = PivotSpec2 {
            source,
            rows: vec![AxisField {
                col: dt.col,
                group: GroupBy::Month,
            }],
            cols: col_field,
            values: vec![ValueField {
                col: v1.col,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut opts = PivotTableOptions::default();
        opts.style_theme = PivotStyleTheme::Green;
        presets.push(PivotPreset {
            title: format!("按「{}」月度趋势", dt.name),
            subtitle,
            spec,
            options: opts,
        });
    }

    // 预设 3：双维度交叉透视表
    if ranked_dims.len() >= 2
        && let Some(v1) = main_val
    {
        let d1 = ranked_dims[0];
        let d2 = ranked_dims[1];
        let spec = PivotSpec2 {
            source,
            rows: vec![AxisField::plain(d1.col)],
            cols: vec![AxisField::plain(d2.col)],
            values: vec![ValueField {
                col: v1.col,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut opts = PivotTableOptions::default();
        opts.row_ext = vec![AxisFieldExt {
            sort: FieldSortMode::ValueDesc(0),
            ..Default::default()
        }];
        presets.push(PivotPreset {
            title: format!("「{}」×「{}」交叉透视", d1.name, d2.name),
            subtitle: format!("按 {} 汇总，行列总计一览", v1.name),
            spec,
            options: opts,
        });
    }

    // 兜底：全是文本列且存在实际数据时按首个非空列计数
    if presets.is_empty()
        && let Some(first) = profiles.iter().find(|p| p.non_empty > 0)
    {
        let spec = PivotSpec2 {
            source,
            rows: vec![AxisField::plain(first.col)],
            cols: vec![],
            values: vec![ValueField {
                col: first.col,
                agg: Agg::Count,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut opts = PivotTableOptions::default();
        opts.row_ext = vec![AxisFieldExt {
            sort: FieldSortMode::ValueDesc(0),
            ..Default::default()
        }];
        presets.push(PivotPreset {
            title: format!("按「{}」频次统计", first.name),
            subtitle: "统计各类别出现次数并降序排列".into(),
            spec,
            options: opts,
        });
    }

    presets
}

/// 探测源区域下方新追加的连续非空数据行（P2 自动扩展数据源）
pub fn detect_expanded_source(
    sheet: &Sheet,
    source: (u32, u32, u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    detect_expanded_source_excluding(sheet, source, &[])
}

/// 探测源区域下方新追加的连续非空数据行，自动避开位于同表的既有透视表矩形，
/// 防止下方同表透视表紧邻源区域时被误吞进数据源导致刷新冲突或重复汇总。
pub fn detect_expanded_source_excluding(
    sheet: &Sheet,
    source: (u32, u32, u32, u32),
    excluded_rects: &[(u32, u32, u32, u32)],
) -> Option<(u32, u32, u32, u32)> {
    let (r1, c1, r2, c2) = source;
    let mut nr2 = r2;
    let max_row = sheet
        .cells()
        .iter_pages()
        .map(|(pi, _)| (pi + 1) * crate::store::PAGE_ROWS)
        .max()
        .unwrap_or(r2);
    while nr2 < max_row {
        let next = nr2 + 1;
        if excluded_rects
            .iter()
            .any(|&(pr1, pc1, pr2, pc2)| next >= pr1 && next <= pr2 && c1 <= pc2 && c2 >= pc1)
        {
            break;
        }
        let mut any = false;
        for c in c1..=c2 {
            if !matches!(sheet.value_ref(next, c).as_ref(), Value::Empty) {
                any = true;
                break;
            }
        }
        if !any {
            break;
        }
        nr2 = next;
    }
    (nr2 > r2).then_some((r1, c1, nr2, c2))
}

/// 透视字段去重项：
/// - `key` 为引擎内部匹配键（与 `spec.filters.keep` / `hidden_items` / OOXML 缓存完全对齐）；
/// - `label` 为面向用户的展示文本（如将日期格式列的序列号 `44409` 格式化为 `2021/8/1`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistinctFieldItem {
    pub key: String,
    pub label: String,
}

/// Typed identity for a worksheet member; the cell's number format distinguishes dates.
pub fn source_member_key(sheet: &Sheet, styles: &StyleTable, row: u32, col: u32, group: &GroupBy) -> String {
    let raw = sheet.value_ref(row, col);
    let date = matches!(raw.as_ref(), Value::Number(n) if
        crate::style::is_calendar_format(&styles.get(sheet.style_of(row, col)).format)
        && crate::formula::serial_to_date_pub(*n).is_some());
    crate::pivot::typed_member_key(raw.as_ref(), group, date)
}

/// Numbers the distinct [`source_member_key`] values of one source field in order
/// of first appearance. A repeated source value is recognized without building
/// its key string again, which matters on sources with one row per transaction.
pub(crate) struct SourceMembers<'a> {
    sheet: &'a Sheet,
    styles: &'a StyleTable,
    col: u32,
    group: &'a GroupBy,
    ids: FxHashMap<String, u32>,
    texts: FxHashMap<Box<str>, u32>,
    numbers: FxHashMap<(u64, bool), u32>,
    empty: Option<u32>,
    calendar: FxHashMap<u16, bool>,
}

impl<'a> SourceMembers<'a> {
    pub(crate) fn new(sheet: &'a Sheet, styles: &'a StyleTable, col: u32, group: &'a GroupBy) -> Self {
        Self {
            sheet, styles, col, group,
            ids: Default::default(), texts: Default::default(), numbers: Default::default(),
            empty: None, calendar: Default::default(),
        }
    }

    pub(crate) fn id(&mut self, row: u32) -> u32 {
        let raw = self.sheet.value_ref(row, self.col);
        match raw.as_ref() {
            Value::Number(n) => {
                let styles = self.styles;
                let calendar = *self.calendar.entry(self.sheet.style_of(row, self.col))
                    .or_insert_with_key(|&id| crate::style::is_calendar_format(&styles.get(id).format));
                let slot = (n.to_bits(), calendar);
                if let Some(&id) = self.numbers.get(&slot) {
                    return id;
                }
                let date = calendar && crate::formula::serial_to_date_pub(*n).is_some();
                let id = self.intern(raw.as_ref(), date);
                self.numbers.insert(slot, id);
                id
            }
            Value::Text(text) => {
                if let Some(&id) = self.texts.get(text.as_ref()) {
                    return id;
                }
                let id = self.intern(raw.as_ref(), false);
                self.texts.insert(text.as_ref().into(), id);
                id
            }
            Value::Empty => match self.empty {
                Some(id) => id,
                None => {
                    let id = self.intern(&Value::Empty, false);
                    self.empty = Some(id);
                    id
                }
            },
            Value::Bool(_) | Value::Error(_) => self.intern(raw.as_ref(), false),
        }
    }

    fn intern(&mut self, value: &Value, date: bool) -> u32 {
        let next = self.ids.len() as u32;
        *self.ids.entry(crate::pivot::typed_member_key(value, self.group, date)).or_insert(next)
    }
}

/// Visit the source rows once and report the running number of distinct member
/// combinations whenever it grows, so that a caller can stop at its limit.
pub(crate) fn count_source_members<'a, E>(
    sheet: &'a Sheet,
    styles: &'a StyleTable,
    rows: std::ops::RangeInclusive<u32>,
    fields: impl Iterator<Item = (u32, &'a GroupBy)>,
    mut grown: impl FnMut(usize) -> Result<(), E>,
) -> Result<(), E> {
    let mut fields: Vec<_> = fields.map(|(col, group)| SourceMembers::new(sheet, styles, col, group)).collect();
    let mut seen: FxHashSet<Box<[u32]>> = Default::default();
    let mut key = Vec::with_capacity(fields.len());
    for row in rows {
        key.clear();
        key.extend(fields.iter_mut().map(|field| field.id(row)));
        if !seen.contains(key.as_slice()) {
            seen.insert(key.as_slice().into());
            grown(seen.len())?;
        }
    }
    Ok(())
}

fn cached_source_key(sheet: &Sheet, styles: Option<&crate::pivot_field_filter::date::DateStyles>,
    row: u32, col: u32, group: &GroupBy) -> String {
    let raw = sheet.value_ref(row, col);
    let date = matches!(raw.as_ref(), Value::Number(n) if
        styles.is_some_and(|s| s.contains(sheet.style_of(row, col)))
        && crate::formula::serial_to_date_pub(*n).is_some());
    crate::pivot::typed_member_key(raw.as_ref(), group, date)
}

#[inline]
fn is_valid_pivot_date_serial(serial: f64, sys: crate::model::DateSystem) -> bool {
    let min_serial = if sys.is_1904() { 0.0 } else { 1.0 };
    serial.is_finite()
        && serial >= min_serial
        && crate::formula::serial_to_date_in(sys, serial).is_some()
}

/// 将有效 Excel 日期序列号按指定日期体系（1900/1904）格式化为清晰、无损日的展示标签。
/// 若包含非零时间分量则附加 `H:MM:SS`，确保不同日期/时刻不会发生标签折叠。
pub fn format_date_serial_label_in(
    serial: f64,
    sys: crate::model::DateSystem,
) -> Option<String> {
    if !is_valid_pivot_date_serial(serial, sys) {
        return None;
    }
    let frac = serial.fract();
    let total_secs = if frac.abs() < 1e-6 {
        0u32
    } else {
        (frac * 86_400.0).round().max(0.0) as u32
    };
    let (day_serial, secs) = if total_secs >= 86_400 {
        (serial.floor() + 1.0, 0u32)
    } else {
        (serial.floor(), total_secs)
    };
    let (y, m, d) = crate::formula::serial_to_date_in(sys, day_serial)?;
    if secs == 0 {
        Some(format!("{y}/{m}/{d}"))
    } else {
        let hh = secs / 3600;
        let mm = (secs % 3600) / 60;
        let ss = secs % 60;
        Some(format!("{y}/{m}/{d} {hh}:{mm:02}:{ss:02}"))
    }
}

/// 将有效 Excel 日期序列号格式化为清晰、无损日的展示标签（与 Excel 透视筛选器一致，如 `2021/8/1`）。
/// 若包含非零时间分量则附加 `H:MM:SS`，确保不同日期/时刻不会发生标签折叠。
pub fn format_date_serial_label(serial: f64) -> Option<String> {
    format_date_serial_label_in(serial, crate::formula::current_date_system())
}

/// 判断源表某列是否主要由带日期数字格式的 Excel 序列号构成（列式页块扫描，兼容整列 `A1:H1048576`）。
fn is_date_formatted_col_with_ds(
    sheet: &Sheet,
    date_styles: &crate::pivot_field_filter::date::DateStyles,
    source: (u32, u32, u32, u32),
    col: u32,
) -> bool {
    if !date_styles.has_dates() {
        return false;
    }
    let (r1, _, r2, _) = source;
    let first = r1.saturating_add(1);
    if first > r2 {
        return false;
    }
    let scan_r2 = sheet
        .used_bounds()
        .map_or(r1, |(_, _, ur2, _)| ur2.min(r2));
    if first > scan_r2 {
        return false;
    }
    let any_row_date = sheet
        .row_styles
        .values()
        .any(|&sid| date_styles.contains(sid));
    let col_fb_date = date_styles.contains(sheet.col_styles.get(&col).copied().unwrap_or(0));

    let mut date_nums = 0usize;
    let mut other_nums = 0usize;

    let p_lo = first / PAGE_ROWS;
    let p_hi = scan_r2 / PAGE_ROWS;
    'pages: for (pi, page) in sheet.cells().iter_pages_in(p_lo, p_hi) {
        let Some(slab) = page.cols.get(col) else {
            continue;
        };
        if let ColSlab::Values(vs) = slab.as_ref()
            && vs.dict_text().is_some()
        {
            continue;
        }
        let base = pi * PAGE_ROWS;
        let lo = first.saturating_sub(base) as usize;
        let end = ((scan_r2 - base) as usize + 1).min(slab.len());
        if lo >= end {
            continue;
        }
        let hi_idx = end - 1;
        // 0 = all false, 1 = all true, 2 = per row
        let page_date: u8 = match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
            Some(StyleColumn::Uniform(sid)) => u8::from(date_styles.contains(*sid)),
            None if !any_row_date => u8::from(col_fb_date),
            _ => 2,
        };
        let cur_sys = crate::formula::current_date_system();
        let mut inspect_num = |r_off: usize, n: f64| -> bool {
            let is_d = match page_date {
                0 => false,
                1 => true,
                _ => date_styles.contains(sheet.style_of(base + r_off as u32, col)),
            };
            if is_d && is_valid_pivot_date_serial(n, cur_sys) {
                date_nums += 1;
            } else {
                other_nums += 1;
            }
            date_nums + other_nums >= 128
        };
        match slab.as_ref() {
            ColSlab::Numbers(ns) => {
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = ns.present[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let r_off = w * 64 + tz;
                        if inspect_num(r_off, ns.get_present(r_off)) {
                            break 'pages;
                        }
                    }
                }
            }
            ColSlab::Values(vs) => {
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = vs.present[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let r_off = w * 64 + tz;
                        if let Some(n) = vs.get_f64(r_off)
                            && inspect_num(r_off, n)
                        {
                            break 'pages;
                        }
                    }
                }
            }
            ColSlab::Mixed(cs) => {
                let pm = cs.row_mask();
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = pm[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let r_off = w * 64 + tz;
                        if let Some(n) = cs.get_f64(r_off)
                            && inspect_num(r_off, n)
                        {
                            break 'pages;
                        }
                    }
                }
            }
        }
    }
    date_nums > 0 && date_nums * 2 >= (date_nums + other_nums)
}

/// 判断源表某列是否主要由带日期数字格式的 Excel 序列号构成（稀疏扫描，兼容整列 `A1:H1048576`）。
pub fn is_date_formatted_col(
    sheet: &Sheet,
    styles: &StyleTable,
    source: (u32, u32, u32, u32),
    col: u32,
) -> bool {
    let ds = crate::pivot_field_filter::date::DateStyles::new(styles);
    is_date_formatted_col_with_ds(sheet, &ds, source, col)
}

#[inline]
fn ascii_contains_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[inline]
fn str_contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.contains(needle) {
        return true;
    }
    if needle.is_ascii() {
        // ASCII bytes (0x00..=0x7F) never appear as UTF-8 continuation bytes, so an ASCII
        // byte-window match inside any UTF-8 string is guaranteed to align to char boundaries.
        if ascii_contains_ci(haystack.as_bytes(), needle.as_bytes()) {
            return true;
        }
        if haystack.is_ascii()
            || haystack.chars().all(|c| {
                c.is_ascii()
                    || ('\u{4E00}'..='\u{9FFF}').contains(&c)
                    || ('\u{3000}'..='\u{303F}').contains(&c)
                    || ('\u{FF00}'..='\u{FFEF}').contains(&c)
            })
        {
            return false;
        }
    } else if !needle.chars().any(|c| c.is_uppercase() || c.is_lowercase()) {
        return false;
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// 透视筛选搜索匹配：兼容展示标签、原始键、通配符 `*`/`?` 以及 `2025/5/1` 与 `2025-05-01` / `2025/05` 等常见日期写法。
pub fn pivot_item_matches_query(item: &DistinctFieldItem, query: &str) -> bool {
    let raw_q = query.trim();
    if raw_q.is_empty() {
        return true;
    }
    let cap = member_caption(&item.key);
    let cap_differs = cap.as_ref() != item.label.as_str();
    if raw_q.contains('*') || raw_q.contains('?') {
        if crate::sort_filter::wildcard_match_ci(&item.label, raw_q)
            || (cap_differs && crate::sort_filter::wildcard_match_ci(&cap, raw_q))
        {
            return true;
        }
    }
    if str_contains_ci(&item.label, raw_q)
        || (cap_differs && str_contains_ci(&cap, raw_q))
    {
        return true;
    }
    if item.label.contains('/') {
        let q_slash_cow: std::borrow::Cow<'_, str> = if raw_q.contains('-') {
            std::borrow::Cow::Owned(raw_q.replace('-', "/"))
        } else {
            std::borrow::Cow::Borrowed(raw_q)
        };
        if str_contains_ci(&item.label, &q_slash_cow) {
            return true;
        }
        // 生成补零版日期（如 `2021/8/1` -> `2021/08/01`），方便按 `2021/08` 或 `2021-08` 搜索
        let date_part = item.label.split_whitespace().next().unwrap_or(&item.label);
        let mut parts = date_part.split('/');
        if let (Some(ys), Some(ms), Some(ds), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let (Ok(y), Ok(m), Ok(d)) = (
                ys.parse::<i32>(),
                ms.parse::<u32>(),
                ds.parse::<u32>(),
            )
            && (0..=9999).contains(&y)
            && m <= 99
            && d <= 99
        {
            let mut buf = [0u8; 10];
            buf[0] = b'0' + ((y / 1000) % 10) as u8;
            buf[1] = b'0' + ((y / 100) % 10) as u8;
            buf[2] = b'0' + ((y / 10) % 10) as u8;
            buf[3] = b'0' + (y % 10) as u8;
            buf[4] = b'/';
            buf[5] = b'0' + (m / 10) as u8;
            buf[6] = b'0' + (m % 10) as u8;
            buf[7] = b'/';
            buf[8] = b'0' + (d / 10) as u8;
            buf[9] = b'0' + (d % 10) as u8;
            if let Ok(padded_slash) = std::str::from_utf8(&buf)
                && str_contains_ci(padded_slash, &q_slash_cow)
            {
                return true;
            }
        }
    }
    false
}

/// 单趟列式扫描源表某列得到的去重项、可选计数与日期列判定摘要（避免筛选弹窗打开时重复 3 趟全表扫描）。
#[derive(Clone, Debug)]
pub struct DistinctFieldItemsSummary {
    pub items: std::sync::Arc<[DistinctFieldItem]>,
    pub item_counts: HashMap<String, u32>,
    pub is_date_col: bool,
}

impl Default for DistinctFieldItemsSummary {
    fn default() -> Self {
        Self {
            items: std::sync::Arc::from(Vec::new()),
            item_counts: HashMap::new(),
            is_date_col: false,
        }
    }
}

fn collect_distinct_field_summary_raw(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
    want_items: bool,
    count_max_rows: usize,
    want_date_check: bool,
) -> (Vec<DistinctFieldItem>, HashMap<String, u32>, bool) {
    let canonical = crate::pivot_source::canonical_source(sheet, source, col);
    let sheet = canonical.as_ref();
    let (r1, _, r2, _) = source;
    let first = r1.saturating_add(1);
    if first > r2 {
        return (Vec::new(), HashMap::new(), false);
    }
    let scan_r2 = sheet
        .used_bounds()
        .map_or(r1, |(_, _, ur2, _)| ur2.min(r2));
    let populated_rows = if first <= scan_r2 {
        (scan_r2 - first + 1) as usize
    } else {
        0
    };
    let want_counts =
        count_max_rows > 0 && populated_rows > 0 && populated_rows <= count_max_rows;
    if !want_items && !want_counts && !want_date_check {
        return (Vec::new(), HashMap::new(), false);
    }
    let total_rows = (r2 - first + 1) as usize;
    if first > scan_r2 {
        let items = if want_items {
            let blank_key = member_key(&Value::Empty, group);
            let blank_label = member_caption(&blank_key).into_owned();
            vec![DistinctFieldItem {
                key: blank_key,
                label: blank_label,
            }]
        } else {
            Vec::new()
        };
        return (items, HashMap::new(), false);
    }

    let date_styles = styles.map(crate::pivot_field_filter::date::DateStyles::new);
    let any_date_style = date_styles.as_ref().is_some_and(|ds| ds.has_dates());
    let any_row_date = any_date_style
        && date_styles.as_ref().is_some_and(|ds| {
            sheet.row_styles.span_style_ids().any(|sid| ds.contains(sid))
        });
    let is_plain_group = *group == GroupBy::None;

    struct DistinctCollector<'a> {
        group: &'a GroupBy,
        is_plain: bool,
        want_items: bool,
        want_counts: bool,
        want_date_check: bool,
        direct: Vec<(Option<f64>, DistinctFieldItem)>,
        direct_counts: Vec<u32>,
        key_to_slot: FxHashMap<String, u32>,
        seen_ptrs: FxHashMap<usize, u32>,
        seen_text: FxHashMap<&'a str, u32>,
        seen_num_bits: FxHashMap<u64, u32>,
        seen_date_bits: FxHashMap<u64, u32>,
        seen_bool: [Option<u32>; 2],
        seen_errs: Vec<(crate::formula::ErrKind, u32)>,
        has_blank: bool,
        date_nums: usize,
        other_nums: usize,
    }
    impl<'a> DistinctCollector<'a> {
        #[inline]
        fn bump_count(&mut self, slot: u32, weight: u32) {
            if self.want_counts {
                let c = &mut self.direct_counts[slot as usize];
                *c = c.saturating_add(weight);
            }
        }
        #[inline]
        fn record_date_sample(&mut self, n: f64, is_date_style: bool) {
            if self.want_date_check && self.date_nums + self.other_nums < 128 {
                if is_date_style && is_valid_pivot_date_serial(n, crate::formula::current_date_system()) {
                    self.date_nums += 1;
                } else {
                    self.other_nums += 1;
                }
            }
        }
        fn insert_key(&mut self, k: String, weight: u32) -> u32 {
            let date_info = if self.want_items {
                crate::pivot::member_date(&k)
                    .and_then(|n| Some((format_date_serial_label(n)?, n)))
            } else {
                None
            };
            if self.is_plain {
                let (label, serial) = if self.want_items {
                    match date_info {
                        Some((formatted, s)) => (formatted, Some(s)),
                        None => (member_caption(&k).into_owned(), None),
                    }
                } else {
                    (String::new(), None)
                };
                let slot = self.direct.len() as u32;
                self.direct.push((serial, DistinctFieldItem { key: k, label }));
                if self.want_counts {
                    self.direct_counts.push(weight);
                }
                return slot;
            }
            if let Some(&slot) = self.key_to_slot.get(&k) {
                if self.want_items
                    && self.direct[slot as usize].0.is_none()
                    && let Some((formatted, serial)) = date_info
                {
                    self.direct[slot as usize].0 = Some(serial);
                    self.direct[slot as usize].1.label = formatted;
                }
                self.bump_count(slot, weight);
                return slot;
            }
            let (label, serial) = if self.want_items {
                match date_info {
                    Some((formatted, s)) => (formatted, Some(s)),
                    None => (member_caption(&k).into_owned(), None),
                }
            } else {
                (String::new(), None)
            };
            let slot = self.direct.len() as u32;
            self.key_to_slot.insert(k.clone(), slot);
            self.direct.push((serial, DistinctFieldItem { key: k, label }));
            if self.want_counts {
                self.direct_counts.push(weight);
            }
            slot
        }
        #[inline]
        fn visit_num(&mut self, n: f64, is_date_style: bool, weight: u32) {
            self.record_date_sample(n, is_date_style);
            let bits = if n == 0.0 {
                0u64
            } else if n.is_nan() {
                f64::NAN.to_bits()
            } else {
                n.to_bits()
            };
            let is_date = is_date_style && crate::formula::serial_to_date_pub(n).is_some();
            if is_date {
                if let Some(&slot) = self.seen_date_bits.get(&bits) {
                    self.bump_count(slot, weight);
                    return;
                }
                let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, true);
                let slot = self.insert_key(k, weight);
                self.seen_date_bits.insert(bits, slot);
            } else {
                if let Some(&slot) = self.seen_num_bits.get(&bits) {
                    self.bump_count(slot, weight);
                    return;
                }
                let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, false);
                let slot = self.insert_key(k, weight);
                self.seen_num_bits.insert(bits, slot);
            }
        }
        #[inline]
        fn visit_val(&mut self, v: &'a Value, is_date_style: bool, weight: u32) {
            match v {
                Value::Empty => {
                    self.has_blank = true;
                }
                Value::Number(n) => self.visit_num(*n, is_date_style, weight),
                Value::Text(s) => {
                    let shared_ptr = (Arc::strong_count(s) > 1)
                        .then(|| Arc::as_ptr(s) as *const () as usize);
                    if let Some(ptr) = shared_ptr
                        && let Some(&slot) = self.seen_ptrs.get(&ptr)
                    {
                        self.bump_count(slot, weight);
                        return;
                    }
                    if let Some(&slot) = self.seen_text.get(s.as_ref()) {
                        if let Some(ptr) = shared_ptr {
                            self.seen_ptrs.insert(ptr, slot);
                        }
                        self.bump_count(slot, weight);
                        return;
                    }
                    let slot = if self.is_plain {
                        let key = crate::pivot::typed_member_key(v, self.group, false);
                        let label = if !self.want_items {
                            String::new()
                        } else if s.is_empty() {
                            "(空白)".to_owned()
                        } else {
                            s.to_string()
                        };
                        let slot = self.direct.len() as u32;
                        self.direct.push((None, DistinctFieldItem { key, label }));
                        if self.want_counts {
                            self.direct_counts.push(weight);
                        }
                        slot
                    } else {
                        let k = crate::pivot::typed_member_key(v, self.group, false);
                        self.insert_key(k, weight)
                    };
                    self.seen_text.insert(s.as_ref(), slot);
                    if let Some(ptr) = shared_ptr {
                        self.seen_ptrs.insert(ptr, slot);
                    }
                }
                Value::Bool(b) => {
                    let idx = usize::from(*b);
                    if let Some(slot) = self.seen_bool[idx] {
                        self.bump_count(slot, weight);
                        return;
                    }
                    let k = crate::pivot::typed_member_key(v, self.group, false);
                    let slot = self.insert_key(k, weight);
                    self.seen_bool[idx] = Some(slot);
                }
                Value::Error(e) => {
                    if let Some(&(_, slot)) = self.seen_errs.iter().find(|(ek, _)| ek == e) {
                        self.bump_count(slot, weight);
                        return;
                    }
                    let k = crate::pivot::typed_member_key(v, self.group, false);
                    let slot = self.insert_key(k, weight);
                    self.seen_errs.push((*e, slot));
                }
            }
        }
    }

    let p_lo = first / PAGE_ROWS;
    let p_hi = scan_r2 / PAGE_ROWS;
    let mut est_high_card = 0usize;
    if is_plain_group
        && let Some((_, first_page)) = sheet.cells().iter_pages_in(p_lo, p_hi).next()
        && let Some(slab) = first_page.cols.get(col)
        && let ColSlab::Values(vs) = slab.as_ref()
        && !vs.is_dict_text()
        && vs.occupied_count() > 128
    {
        est_high_card = populated_rows.min(131_072);
    }

    let mut col_acc = DistinctCollector {
        group,
        is_plain: is_plain_group,
        want_items,
        want_counts,
        want_date_check: want_date_check && any_date_style,
        direct: Vec::with_capacity(est_high_card),
        direct_counts: Vec::with_capacity(if want_counts { est_high_card } else { 0 }),
        key_to_slot: Default::default(),
        seen_ptrs: Default::default(),
        seen_text: FxHashMap::with_capacity_and_hasher(est_high_card, Default::default()),
        seen_num_bits: Default::default(),
        seen_date_bits: Default::default(),
        seen_bool: [None; 2],
        seen_errs: Vec::new(),
        has_blank: false,
        date_nums: 0,
        other_nums: 0,
    };
    let mut non_empty_rows = 0usize;

    #[derive(Clone, Copy)]
    enum PageDate {
        AllFalse,
        AllTrue,
        PerRow,
    }

    let col_fb_date = any_date_style
        && date_styles.as_ref().is_some_and(|ds| {
            ds.contains(sheet.col_styles.get(&col).copied().unwrap_or(0))
        });

    for (pi, page) in sheet.cells().iter_pages_in(p_lo, p_hi) {
        if !page.has_col(col) {
            continue;
        }
        let Some(slab) = page.cols.get(col) else {
            continue;
        };
        let base = pi * PAGE_ROWS;
        let lo = first.saturating_sub(base) as usize;
        let end = ((scan_r2 - base) as usize + 1).min(slab.len());
        if lo >= end {
            continue;
        }
        let hi_idx = end - 1;
        let page_date = if !any_date_style {
            PageDate::AllFalse
        } else {
            let ds = date_styles.as_ref().unwrap();
            match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
                Some(StyleColumn::Uniform(sid)) => {
                    if ds.contains(*sid) {
                        PageDate::AllTrue
                    } else {
                        PageDate::AllFalse
                    }
                }
                None if !any_row_date => {
                    if col_fb_date {
                        PageDate::AllTrue
                    } else {
                        PageDate::AllFalse
                    }
                }
                _ => PageDate::PerRow,
            }
        };
        match slab.as_ref() {
            ColSlab::Numbers(ns) => {
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = ns.present[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    non_empty_rows += bits.count_ones() as usize;
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let r_off = w * 64 + tz;
                        let is_d = match page_date {
                            PageDate::AllFalse => false,
                            PageDate::AllTrue => true,
                            PageDate::PerRow => date_styles
                                .as_ref()
                                .is_some_and(|ds| ds.contains(sheet.style_of(base + r_off as u32, col))),
                        };
                        col_acc.visit_num(ns.get_present(r_off), is_d, 1);
                    }
                }
            }
            ColSlab::Values(vs) => {
                if let Some((codes, dict)) = vs.dict_text() {
                    let mut code_counts = [0u32; crate::store::DICT_TEXT_TABLE_LEN];
                    for &code in &codes[lo..end] {
                        code_counts[code as usize] += 1;
                    }
                    for (code, &cnt) in code_counts.iter().enumerate().take(dict.len()).skip(1) {
                        if cnt > 0 {
                            if !matches!(dict[code], Value::Empty) {
                                non_empty_rows += cnt as usize;
                            }
                            col_acc.visit_val(&dict[code], false, cnt);
                        }
                    }
                } else {
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = vs.present[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            match vs.get_view(r_off) {
                                Some(crate::store::CellView::Number(n)) => {
                                    non_empty_rows += 1;
                                    let is_d = match page_date {
                                        PageDate::AllFalse => false,
                                        PageDate::AllTrue => true,
                                        PageDate::PerRow => date_styles.as_ref().is_some_and(|ds| {
                                            ds.contains(sheet.style_of(base + r_off as u32, col))
                                        }),
                                    };
                                    col_acc.visit_num(n, is_d, 1);
                                }
                                Some(crate::store::CellView::Value(v)) => {
                                    if !matches!(v, Value::Empty) {
                                        non_empty_rows += 1;
                                    }
                                    let is_d = matches!(v, Value::Number(_))
                                        && match page_date {
                                            PageDate::AllFalse => false,
                                            PageDate::AllTrue => true,
                                            PageDate::PerRow => date_styles.as_ref().is_some_and(|ds| {
                                                ds.contains(sheet.style_of(base + r_off as u32, col))
                                            }),
                                        };
                                    col_acc.visit_val(v, is_d, 1);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            ColSlab::Mixed(cs) => {
                let pm = cs.row_mask();
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = pm[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let r_off = w * 64 + tz;
                        match cs.get_view(r_off) {
                            Some(crate::store::CellView::Number(n))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Number(n),
                                ..
                            }) => {
                                non_empty_rows += 1;
                                let is_d = match page_date {
                                    PageDate::AllFalse => false,
                                    PageDate::AllTrue => true,
                                    PageDate::PerRow => date_styles.as_ref().is_some_and(|ds| {
                                        ds.contains(sheet.style_of(base + r_off as u32, col))
                                    }),
                                };
                                col_acc.visit_num(n, is_d, 1);
                            }
                            Some(crate::store::CellView::Value(val))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Value(val),
                                ..
                            }) => {
                                if !matches!(val, Value::Empty) {
                                    non_empty_rows += 1;
                                }
                                let is_d = matches!(val, Value::Number(_))
                                    && match page_date {
                                        PageDate::AllFalse => false,
                                        PageDate::AllTrue => true,
                                        PageDate::PerRow => date_styles.as_ref().is_some_and(|ds| {
                                            ds.contains(sheet.style_of(base + r_off as u32, col))
                                        }),
                                    };
                                col_acc.visit_val(val, is_d, 1);
                            }
                            Some(crate::store::CellView::Cell(cell)) => {
                                if !matches!(cell.value, Value::Empty) {
                                    non_empty_rows += 1;
                                }
                                let is_d = matches!(cell.value, Value::Number(_))
                                    && match page_date {
                                        PageDate::AllFalse => false,
                                        PageDate::AllTrue => true,
                                        PageDate::PerRow => date_styles.as_ref().is_some_and(|ds| {
                                            ds.contains(sheet.style_of(base + r_off as u32, col))
                                        }),
                                    };
                                col_acc.visit_val(&cell.value, is_d, 1);
                            }
                            Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Empty,
                                ..
                            })
                            | None => {}
                        }
                    }
                }
            }
        }
    }

    let is_date_col = want_date_check
        && any_date_style
        && col_acc.date_nums > 0
        && col_acc.date_nums * 2 >= (col_acc.date_nums + col_acc.other_nums);

    let mut item_counts = if want_counts {
        let mut counts: HashMap<String, u32> = HashMap::with_capacity(col_acc.direct.len() + 1);
        for ((_, it), cnt) in col_acc.direct.iter().zip(&col_acc.direct_counts) {
            if *cnt > 0 {
                let entry = counts.entry(it.key.clone()).or_insert(0);
                *entry = entry.saturating_add(*cnt);
            }
        }
        let blank_rows = populated_rows.saturating_sub(non_empty_rows);
        if blank_rows > 0 {
            let blank_key = member_key(&Value::Empty, group);
            let entry = counts.entry(blank_key).or_insert(0);
            *entry = entry.saturating_add(blank_rows.min(u32::MAX as usize) as u32);
        }
        counts
    } else {
        HashMap::new()
    };

    if !want_items {
        return (Vec::new(), item_counts, is_date_col);
    }

    let mut has_blank = col_acc.has_blank || non_empty_rows < total_rows;
    let blank_key = has_blank.then(|| member_key(&Value::Empty, group));
    if let Some(ref bk) = blank_key
        && *group != GroupBy::None
        && bk != "(空白)"
    {
        // Manual/grouped mapping of blank into a named group (e.g. "Other"):
        // deduplicate and sort alongside regular grouped items instead of emitting a ghost "(空白)" label.
        col_acc.insert_key(bk.clone(), 0);
        has_blank = false;
    }
    let items = col_acc.direct;
    let n_items = items.len();

    // Only compute zh-CN sort keys for non-numeric/non-date/non-bucket items, batched into one flat
    // arena using the pure-ASCII fast path + parallel data pool.
    let mut text_labels: Vec<&str> = Vec::with_capacity(n_items);
    let mut item_meta: Vec<(u8, Option<f64>, u8, Option<(u8, f64)>, u32)> =
        Vec::with_capacity(n_items);
    for (serial, it) in &items {
        let cls = member_class(&it.key);
        let num = member_number(&it.key);
        let date_lim = if serial.is_none() && num.is_none() {
            crate::pivot::date_limit_rank(&it.key)
        } else {
            1
        };
        let bucket = if serial.is_none() && num.is_none() {
            crate::pivot::bucket_sort_key(&it.key)
        } else {
            None
        };
        let sk_slot = if serial.is_none() && num.is_none() && bucket.is_none() {
            let slot = text_labels.len() as u32;
            text_labels.push(it.label.as_str());
            slot
        } else {
            u32::MAX
        };
        item_meta.push((cls, num, date_lim, bucket, sk_slot));
    }

    let (key_arena, key_spans) = crate::collate::build_sort_key_arena_from_strs(&text_labels);
    let ka = key_arena.as_slice();
    let ks = key_spans.as_slice();

    // Compact Copy entry: `(prefix_or_bits, item_idx)` for fast parallel sorting.
    let mut order: Vec<(u64, u32)> = (0..n_items)
        .map(|i| {
            let sk_slot = item_meta[i].4;
            let pref = if sk_slot != u32::MAX {
                let (off, len) = ks[sk_slot as usize];
                prefix_u64(&ka[off as usize..(off + len) as usize])
            } else {
                0
            };
            (pref, i as u32)
        })
        .collect();

    let items_ref = items.as_slice();
    let meta_ref = item_meta.as_slice();
    parallel_stable_sort(&mut order, &|a, b| {
        let ia = a.1 as usize;
        let ib = b.1 as usize;
        match (items_ref[ia].0, items_ref[ib].0) {
            (Some(sa), Some(sb)) => sa
                .total_cmp(&sb)
                .then_with(|| items_ref[ia].1.key.cmp(&items_ref[ib].1.key)),
            _ => {
                let (ca, na, dla, ba, ska) = meta_ref[ia];
                let (cb, nb, dlb, bb, skb) = meta_ref[ib];
                ca.cmp(&cb).then_with(|| match (na, nb) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => dla.cmp(&dlb).then_with(|| match (ba, bb) {
                        (Some((ga, xa)), Some((gb, xb))) => ga
                            .cmp(&gb)
                            .then_with(|| xa.total_cmp(&xb))
                            .then_with(|| items_ref[ia].1.key.cmp(&items_ref[ib].1.key)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => {
                            let cmp_sk = if ska != u32::MAX && skb != u32::MAX {
                                a.0.cmp(&b.0).then_with(|| {
                                    let (oa, la) = ks[ska as usize];
                                    let (ob, lb) = ks[skb as usize];
                                    ka[oa as usize..(oa + la) as usize]
                                        .cmp(&ka[ob as usize..(ob + lb) as usize])
                                })
                            } else {
                                let sa_bytes: &[u8] = if ska != u32::MAX {
                                    let (oa, la) = ks[ska as usize];
                                    &ka[oa as usize..(oa + la) as usize]
                                } else {
                                    &[]
                                };
                                let sb_bytes: &[u8] = if skb != u32::MAX {
                                    let (ob, lb) = ks[skb as usize];
                                    &ka[ob as usize..(ob + lb) as usize]
                                } else {
                                    &[]
                                };
                                sa_bytes.cmp(sb_bytes)
                            };
                            cmp_sk.then_with(|| items_ref[ia].1.key.cmp(&items_ref[ib].1.key))
                        }
                    }),
                })
            }
        }
    });

    let mut slots: Vec<Option<DistinctFieldItem>> =
        items.into_iter().map(|(_, it)| Some(it)).collect();
    let mut out: Vec<DistinctFieldItem> = Vec::with_capacity(n_items + usize::from(has_blank));
    for (_, i) in order {
        out.push(slots[i as usize].take().unwrap());
    }
    if has_blank {
        let bk = blank_key.unwrap_or_else(|| member_key(&Value::Empty, group));
        if !out.iter().any(|it| it.key == bk) {
            let bl = member_caption(&bk).into_owned();
            out.push(DistinctFieldItem {
                key: bk,
                label: bl,
            });
        }
    }
    let _ = &mut item_counts;
    (out, item_counts, is_date_col)
}

/// 单趟列式提取源表某列的去重透视项、记录行数统计以及日期列判定（供透视表筛选弹窗一次完成）。
pub fn distinct_field_items_with_counts_and_date(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
    count_max_rows: usize,
) -> DistinctFieldItemsSummary {
    let (items, item_counts, is_date_col) = collect_distinct_field_summary_raw(
        sheet,
        styles,
        source,
        col,
        group,
        true,
        count_max_rows,
        true,
    );
    DistinctFieldItemsSummary {
        items: std::sync::Arc::from(items),
        item_counts,
        is_date_col,
    }
}

/// 统计源表某列各去重透视项的记录行数（超出 `max_rows` 行时跳过以保证超大数据表瞬时弹出）。
pub fn distinct_field_item_counts(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
    max_rows: usize,
) -> HashMap<String, u32> {
    collect_distinct_field_summary_raw(sheet, styles, source, col, group, false, max_rows, false).1
}

/// 返回源表某列按分组方式归一后的所有去重项（以 `Arc<[DistinctFieldItem]>` 共享存储，避免二次拷贝）。
pub fn distinct_field_items_with_styles_arc(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
) -> std::sync::Arc<[DistinctFieldItem]> {
    std::sync::Arc::from(
        collect_distinct_field_summary_raw(sheet, styles, source, col, group, true, 0, false).0,
    )
}

/// 返回源表某列按分组方式归一后的所有去重项（带日期格式化展示标签与按时间/拼音排序，供筛选器与切片器使用）。
pub fn distinct_field_items_with_styles(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
) -> Vec<DistinctFieldItem> {
    collect_distinct_field_summary_raw(sheet, styles, source, col, group, true, 0, false).0
}

/// 返回源表某列按分组方式归一后的所有去重标签（已按拼音排序，供筛选器与切片器使用）
pub fn distinct_field_values(
    sheet: &Sheet,
    source: (u32, u32, u32, u32),
    col: u32,
    group: &GroupBy,
) -> Vec<String> {
    distinct_field_items_with_styles(sheet, None, source, col, group)
        .into_iter()
        .map(|it| it.key)
        .collect()
}

#[cfg(test)]
fn compare_members(
    a: &str, b: &str, sort_a: &PivotCaptionSortKey, sort_b: &PivotCaptionSortKey,
) -> std::cmp::Ordering {
    member_class(a).cmp(&member_class(b)).then_with(|| {
        match (member_number(a), member_number(b)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => crate::pivot::date_limit_rank(a)
                .cmp(&crate::pivot::date_limit_rank(b))
                .then_with(|| {
                    match (crate::pivot::bucket_sort_key(a), crate::pivot::bucket_sort_key(b)) {
                        (Some((ga, xa)), Some((gb, xb))) => ga
                            .cmp(&gb)
                            .then_with(|| xa.total_cmp(&xb))
                            .then_with(|| a.cmp(b)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => sort_a.cmp(sort_b).then_with(|| a.cmp(b)),
                    }
                }),
        }
    })
}

// =========================================================================
// 4. 全功能透视计算引擎 `compute_table`
// =========================================================================

/// 计算后使用 [ComputedPivot::check_capacity] 检查是否可交付。
pub fn compute_table(source_sheet: &Sheet, model: &PivotTableModel) -> ComputedPivot {
    compute_table_inner(source_sheet, None, model, None)
}

/// 带工作簿样式表的透视表计算：可将带日期格式的序列号在页筛选单项、行/列标签及小计中渲染为易读日期（如 `2021/8/1`），
/// 同时保持内部匹配键与 OOXML 缓存完全一致。使用前须检查 [ComputedPivot::check_capacity]。
pub fn compute_table_with_styles(
    source_sheet: &Sheet,
    styles: &StyleTable,
    model: &PivotTableModel,
) -> ComputedPivot {
    compute_table_inner(source_sheet, Some(styles), model, None)
}

#[derive(Clone, Copy)]
enum PageDateMode {
    AllFalse,
    AllTrue,
    PerRow,
}

#[inline]
fn resolve_page_date_mode(
    sheet: &Sheet,
    ds: Option<&crate::pivot_field_filter::date::DateStyles>,
    any_row_date: bool,
    pi: u32,
    col: u32,
    col_fb_date: bool,
) -> PageDateMode {
    let Some(ds) = ds else {
        return PageDateMode::AllFalse;
    };
    if !ds.has_dates() {
        return PageDateMode::AllFalse;
    }
    match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
        Some(StyleColumn::Uniform(sid)) => {
            if ds.contains(*sid) {
                PageDateMode::AllTrue
            } else {
                PageDateMode::AllFalse
            }
        }
        None if !any_row_date => {
            if col_fb_date {
                PageDateMode::AllTrue
            } else {
                PageDateMode::AllFalse
            }
        }
        _ => PageDateMode::PerRow,
    }
}

#[inline]
fn fmt_pivot_key(is_date_col: bool, group: &GroupBy, raw: &str) -> String {
    if *group == GroupBy::None
        && let Some(serial) = crate::pivot::member_date(raw).or_else(|| {
            (is_date_col && crate::pivot::legacy_ambiguous(raw))
                .then(|| member_number(raw).or_else(|| raw.parse().ok()))
                .flatten()
        })
        && let Some(date_str) = format_date_serial_label(serial)
    {
        return date_str;
    }
    member_caption(raw).into_owned()
}

struct PageFilterEval<'a> {
    col: u32,
    allowed: &'a FxHashSet<&'a str>,
    empty_res: Option<bool>,
    bool_res: [Option<bool>; 2],
    err_res: Vec<(crate::formula::ErrKind, bool)>,
    ptr_map: FxHashMap<usize, bool>,
    str_map: FxHashMap<&'a str, bool>,
    num_map: FxHashMap<u64, bool>,
    date_map: FxHashMap<u64, bool>,
}

impl<'a> PageFilterEval<'a> {
    fn new(col: u32, allowed: &'a FxHashSet<&'a str>) -> Self {
        Self {
            col,
            allowed,
            empty_res: None,
            bool_res: [None; 2],
            err_res: Vec::new(),
            ptr_map: Default::default(),
            str_map: Default::default(),
            num_map: Default::default(),
            date_map: Default::default(),
        }
    }

    #[inline]
    fn eval_empty(&mut self) -> bool {
        if let Some(res) = self.empty_res {
            return res;
        }
        let k = crate::pivot::typed_member_key(&Value::Empty, &GroupBy::None, false);
        let res = member_is_selected(&k, self.allowed);
        self.empty_res = Some(res);
        res
    }

    #[inline]
    fn eval_num(&mut self, n: f64, is_date_style: bool) -> bool {
        let bits = n.to_bits();
        if is_date_style {
            if let Some(&res) = self.date_map.get(&bits) {
                return res;
            }
            let is_date = crate::formula::serial_to_date_pub(n).is_some();
            let k = crate::pivot::typed_member_key(&Value::Number(n), &GroupBy::None, is_date);
            let res = member_is_selected(&k, self.allowed);
            self.date_map.insert(bits, res);
            res
        } else {
            if let Some(&res) = self.num_map.get(&bits) {
                return res;
            }
            let k = crate::pivot::typed_member_key(&Value::Number(n), &GroupBy::None, false);
            let res = member_is_selected(&k, self.allowed);
            self.num_map.insert(bits, res);
            res
        }
    }

    #[inline]
    fn eval_val(&mut self, v: &'a Value, is_date_style: bool) -> bool {
        match v {
            Value::Empty => self.eval_empty(),
            Value::Number(n) => self.eval_num(*n, is_date_style),
            Value::Text(s) => {
                if Arc::strong_count(s) > 1 {
                    let ptr = Arc::as_ptr(s) as *const () as usize;
                    if let Some(&res) = self.ptr_map.get(&ptr) {
                        return res;
                    }
                    let res = match self.str_map.get(s.as_ref()) {
                        Some(&r) => r,
                        None => {
                            let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                            let r = member_is_selected(&k, self.allowed);
                            self.str_map.insert(s.as_ref(), r);
                            r
                        }
                    };
                    self.ptr_map.insert(ptr, res);
                    return res;
                }
                if let Some(&res) = self.str_map.get(s.as_ref()) {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = member_is_selected(&k, self.allowed);
                self.str_map.insert(s.as_ref(), res);
                res
            }
            Value::Bool(b) => {
                let idx = usize::from(*b);
                if let Some(res) = self.bool_res[idx] {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = member_is_selected(&k, self.allowed);
                self.bool_res[idx] = Some(res);
                res
            }
            Value::Error(e) => {
                if let Some(&(_, res)) = self.err_res.iter().find(|(ek, _)| ek == e) {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = member_is_selected(&k, self.allowed);
                self.err_res.push((*e, res));
                res
            }
        }
    }
}

/// Match the same caption as the checklist and the rendered axis, keeping the typed
/// member key for grouping, manual filters and drill-through.
fn matches_axis_label(ext: Option<&AxisFieldExt>, key: &str, date_col: bool, group: &GroupBy) -> bool {
    let Some(ext) = ext else { return true };
    let Some(filter) = &ext.label_filter else { return true };
    if let Some(alias) = ext.item_captions.get(key).filter(|s| !s.is_empty()) {
        filter.matches_caption(alias)
    } else {
        filter.matches_caption(&fmt_pivot_key(date_col, group, key))
    }
}

/// Returns whether a member key (plain or grouped) can contain at least one date satisfying
/// `pred`, so `show_all_items = true` does not reinsert dates excluded by an active `date_filter`.
fn grouped_key_matches_date_filter(
    key: &str,
    group: &GroupBy,
    pred: crate::pivot_field_filter::date::PreparedDate,
    date_styled: bool,
    sys: crate::model::DateSystem,
) -> bool {
    use crate::formula::{date_to_serial_in, serial_to_date_in};
    use crate::pivot_field_filter::date::{DateFilterKind as K, PreparedDate as P};

    fn range_matches(lo: f64, hi: f64, pred: P, sys: crate::model::DateSystem) -> bool {
        if !lo.is_finite() || !hi.is_finite() || lo > hi {
            return false;
        }
        match pred {
            P::Window(start, end) => lo < end && hi >= start,
            P::Fixed(op, a, b) => match op {
                K::Equal => lo <= a && a <= hi,
                K::NotEqual => lo != a || hi != a,
                K::Before => lo < a,
                K::OnOrBefore => lo <= a,
                K::After => hi > a,
                K::OnOrAfter => hi >= a,
                K::Between => lo <= b && hi >= a,
                K::NotBetween => lo < a || hi > b,
                _ => false,
            },
            P::Month(target_m) => {
                if hi - lo >= 366.0 {
                    return true;
                }
                let (Some((y1, m1, _)), Some((y2, m2, _))) =
                    (serial_to_date_in(sys, lo), serial_to_date_in(sys, hi))
                else {
                    return false;
                };
                let start_ym = y1 * 12 + (m1 as i32 - 1);
                let end_ym = y2 * 12 + (m2 as i32 - 1);
                (start_ym..=end_ym).any(|ym| (ym.rem_euclid(12) + 1) as u8 == target_m)
            }
            P::Quarter(target_q) => {
                if hi - lo >= 366.0 {
                    return true;
                }
                let (Some((y1, m1, _)), Some((y2, m2, _))) =
                    (serial_to_date_in(sys, lo), serial_to_date_in(sys, hi))
                else {
                    return false;
                };
                let start_ym = y1 * 12 + (m1 as i32 - 1);
                let end_ym = y2 * 12 + (m2 as i32 - 1);
                (start_ym..=end_ym).any(|ym| (ym.rem_euclid(12) / 3 + 1) as u8 == target_q)
            }
        }
    }

    fn iso_serial(s: &str, sys: crate::model::DateSystem) -> Option<f64> {
        let (y, m, d) = crate::formula::with_date_system(sys, || {
            crate::pivot::parse_date_ymd(&Value::text(s.trim()))
        })?;
        date_to_serial_in(sys, y, m, d)
    }

    fn month_bounds(y: i32, m: u32, sys: crate::model::DateSystem) -> Option<(f64, f64)> {
        let lo = date_to_serial_in(sys, y, m, 1)?;
        let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
        let hi = date_to_serial_in(sys, ny, nm, 1)
            .map(|s| s - 1.0)
            .unwrap_or(lo + 30.0);
        Some((lo, hi))
    }

    let min_s = if sys.is_1904() { 0.0 } else { 1.0 };
    let max_s = if sys.is_1904() { 2_957_003.0 } else { 2_958_465.0 };

    match group {
        GroupBy::None => {
            let serial = if date_styled {
                crate::pivot::member_date(key)
            } else {
                crate::pivot::member_number(key)
            };
            serial.is_some_and(|n| pred.matches(&Value::Number(n), sys))
        }
        GroupBy::DateBounds { part, .. } => {
            let cap = member_caption(key);
            if let Some(rest) = cap.strip_prefix('<') {
                return iso_serial(rest, sys)
                    .is_some_and(|s| range_matches(min_s, s - 1.0, pred, sys));
            }
            if let Some(rest) = cap.strip_prefix('>') {
                return iso_serial(rest, sys)
                    .is_some_and(|s| range_matches(s + 1.0, max_s, pred, sys));
            }
            grouped_key_matches_date_filter(key, part, pred, date_styled, sys)
        }
        GroupBy::Day => {
            let cap = member_caption(key);
            iso_serial(&cap, sys).is_some_and(|s| pred.matches(&Value::Number(s), sys))
        }
        GroupBy::Month => {
            let cap = member_caption(key);
            let Some((ys, ms)) = cap.trim().split_once('-') else {
                return false;
            };
            let (Ok(y), Ok(m)) = (ys.parse::<i32>(), ms.parse::<u32>()) else {
                return false;
            };
            month_bounds(y, m, sys).is_some_and(|(lo, hi)| range_matches(lo, hi, pred, sys))
        }
        GroupBy::Quarter => {
            let cap = member_caption(key);
            let Some((ys, qs)) = cap.trim().split_once("-Q") else {
                return false;
            };
            let (Ok(y), Ok(q)) = (ys.parse::<i32>(), qs.parse::<u32>()) else {
                return false;
            };
            if !(1..=4).contains(&q) {
                return false;
            }
            let m_start = (q - 1) * 3 + 1;
            let m_end = q * 3;
            match (month_bounds(y, m_start, sys), month_bounds(y, m_end, sys)) {
                (Some((lo, _)), Some((_, hi))) => range_matches(lo, hi, pred, sys),
                _ => false,
            }
        }
        GroupBy::Year => {
            let cap = member_caption(key);
            let Ok(y) = cap.trim().parse::<i32>() else {
                return false;
            };
            match (date_to_serial_in(sys, y, 1, 1), date_to_serial_in(sys, y, 12, 31)) {
                (Some(lo), Some(hi)) => range_matches(lo, hi, pred, sys),
                _ => false,
            }
        }
        GroupBy::Week => {
            let cap = member_caption(key);
            let Some((ys, ws)) = cap.trim().split_once("-W") else {
                return false;
            };
            let (Ok(y), Ok(w)) = (ys.parse::<i32>(), ws.parse::<u32>()) else {
                return false;
            };
            if !(1..=53).contains(&w) {
                return false;
            }
            let Some(jan4) = date_to_serial_in(sys, y, 1, 4) else {
                return false;
            };
            // 1970-01-05 is Monday
            let Some(mon_ref) = date_to_serial_in(sys, 1970, 1, 5) else {
                return false;
            };
            let wd0 = (jan4 - mon_ref).rem_euclid(7.0);
            let lo = (jan4 - wd0 + f64::from(w - 1) * 7.0).max(min_s);
            let hi = (lo + 6.0).min(max_s);
            range_matches(lo, hi, pred, sys)
        }
        GroupBy::DayInterval { .. } => {
            let cap = member_caption(key);
            let s = cap.trim();
            if let Some(rest) = s.strip_prefix('<') {
                return iso_serial(rest, sys)
                    .is_some_and(|d| range_matches(min_s, d - 1.0, pred, sys));
            }
            if let Some(rest) = s.strip_prefix('>') {
                return iso_serial(rest, sys)
                    .is_some_and(|d| range_matches(d + 1.0, max_s, pred, sys));
            }
            let Some((lhs, rhs)) = s.split_once('~') else {
                return false;
            };
            match (iso_serial(lhs, sys), iso_serial(rhs, sys)) {
                (Some(lo), Some(hi)) => range_matches(lo, hi, pred, sys),
                _ => false,
            }
        }
        GroupBy::MonthOfYear => {
            let cap = member_caption(key);
            let Some(m) = cap
                .trim()
                .strip_suffix('月')
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|m| (1..=12).contains(m))
            else {
                return false;
            };
            match pred {
                P::Month(tm) => m == tm,
                P::Quarter(tq) => (m - 1) / 3 + 1 == tq,
                P::Window(start, end) => end > start && range_matches(start, end - 1.0, P::Month(m), sys),
                P::Fixed(K::Equal, a, _) => serial_to_date_in(sys, a).is_some_and(|(_, mm, _)| mm as u8 == m),
                P::Fixed(K::Between, a, b) => range_matches(a, b, P::Month(m), sys),
                P::Fixed(K::Before, a, _) => range_matches(min_s, a - 1.0, P::Month(m), sys),
                P::Fixed(K::OnOrBefore, a, _) => range_matches(min_s, a, P::Month(m), sys),
                P::Fixed(K::After, a, _) => range_matches(a + 1.0, max_s, P::Month(m), sys),
                P::Fixed(K::OnOrAfter, a, _) => range_matches(a, max_s, P::Month(m), sys),
                P::Fixed(K::NotEqual | K::NotBetween, _, _) => true,
                P::Fixed(_, _, _) => false,
            }
        }
        GroupBy::QuarterOfYear => {
            let cap = member_caption(key);
            let Some(q) = cap
                .trim()
                .strip_prefix('第')
                .and_then(|s| s.strip_suffix("季度"))
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|q| (1..=4).contains(q))
            else {
                return false;
            };
            match pred {
                P::Quarter(tq) => q == tq,
                P::Month(tm) => (tm - 1) / 3 + 1 == q,
                P::Window(start, end) => end > start && range_matches(start, end - 1.0, P::Quarter(q), sys),
                P::Fixed(K::Equal, a, _) => serial_to_date_in(sys, a).is_some_and(|(_, mm, _)| ((mm - 1) / 3 + 1) as u8 == q),
                P::Fixed(K::Between, a, b) => range_matches(a, b, P::Quarter(q), sys),
                P::Fixed(K::Before, a, _) => range_matches(min_s, a - 1.0, P::Quarter(q), sys),
                P::Fixed(K::OnOrBefore, a, _) => range_matches(min_s, a, P::Quarter(q), sys),
                P::Fixed(K::After, a, _) => range_matches(a + 1.0, max_s, P::Quarter(q), sys),
                P::Fixed(K::OnOrAfter, a, _) => range_matches(a, max_s, P::Quarter(q), sys),
                P::Fixed(K::NotEqual | K::NotBetween, _, _) => true,
                P::Fixed(_, _, _) => false,
            }
        }
        GroupBy::Hours | GroupBy::Minutes | GroupBy::Seconds => {
            let cap = member_caption(key);
            cap.ends_with('时') || cap.ends_with('分') || cap.ends_with('秒')
        }
        GroupBy::Manual(_) | GroupBy::Bucket(_) | GroupBy::BoundedBucket { .. } => true,
    }
}

struct AxisFieldEncoder<'a> {
    col: u32,
    group: &'a GroupBy,
    hidden: &'a MemberSelection<'a>,
    track_hidden: bool,
    ext: Option<&'a AxisFieldExt>,
    fmt_is_date_col: bool,
    keys: Vec<String>,
    hidden_flags: Vec<bool>,
    key_to_id: FxHashMap<String, u32>,
    empty_id: u32,
    bool_ids: [u32; 2],
    err_ids: Vec<(crate::formula::ErrKind, u32)>,
    ptr_map: FxHashMap<usize, u32>,
    str_map: FxHashMap<&'a str, u32>,
    num_map: FxHashMap<u64, u32>,
    date_map: FxHashMap<u64, u32>,
}

impl<'a> AxisFieldEncoder<'a> {
    const REJECTED: u32 = u32::MAX;
    const UNSEEN: u32 = u32::MAX - 1;

    fn new(
        col: u32,
        group: &'a GroupBy,
        hidden: &'a MemberSelection<'a>,
        track_hidden: bool,
        ext: Option<&'a AxisFieldExt>,
        fmt_is_date_col: bool,
    ) -> Self {
        Self {
            col,
            group,
            hidden,
            track_hidden,
            ext,
            fmt_is_date_col,
            keys: Vec::new(),
            hidden_flags: Vec::new(),
            key_to_id: Default::default(),
            empty_id: Self::UNSEEN,
            bool_ids: [Self::UNSEEN; 2],
            err_ids: Vec::new(),
            ptr_map: Default::default(),
            str_map: Default::default(),
            num_map: Default::default(),
            date_map: Default::default(),
        }
    }

    fn intern_key(&mut self, k: String) -> u32 {
        if let Some(&id) = self.key_to_id.get(&k) {
            return id;
        }
        if !matches_axis_label(self.ext, &k, self.fmt_is_date_col, self.group) {
            return Self::REJECTED;
        }
        let is_hid = !self.hidden.is_empty() && self.hidden.contains(&k);
        if is_hid && !self.track_hidden {
            return Self::REJECTED;
        }
        let id = self.keys.len() as u32;
        self.keys.push(k.clone());
        if self.track_hidden {
            self.hidden_flags.push(is_hid);
        }
        self.key_to_id.insert(k, id);
        id
    }

    #[inline]
    fn encode_empty(&mut self) -> u32 {
        if self.empty_id != Self::UNSEEN {
            return self.empty_id;
        }
        let k = crate::pivot::typed_member_key(&Value::Empty, self.group, false);
        let id = self.intern_key(k);
        self.empty_id = id;
        id
    }

    #[inline]
    fn encode_num(&mut self, n: f64, is_date_style: bool) -> u32 {
        let bits = n.to_bits();
        if is_date_style {
            if let Some(&id) = self.date_map.get(&bits) {
                return id;
            }
            let is_date = crate::formula::serial_to_date_pub(n).is_some();
            let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, is_date);
            let id = self.intern_key(k);
            self.date_map.insert(bits, id);
            id
        } else {
            if let Some(&id) = self.num_map.get(&bits) {
                return id;
            }
            let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, false);
            let id = self.intern_key(k);
            self.num_map.insert(bits, id);
            id
        }
    }

    #[inline]
    fn encode_val(&mut self, v: &'a Value, is_date_style: bool) -> u32 {
        match v {
            Value::Empty => self.encode_empty(),
            Value::Number(n) => self.encode_num(*n, is_date_style),
            Value::Text(s) => {
                if Arc::strong_count(s) > 1 {
                    let ptr = Arc::as_ptr(s) as *const () as usize;
                    if let Some(&id) = self.ptr_map.get(&ptr) {
                        return id;
                    }
                    let id = match self.str_map.get(s.as_ref()) {
                        Some(&id) => id,
                        None => {
                            let k = crate::pivot::typed_member_key(v, self.group, false);
                            let id = self.intern_key(k);
                            self.str_map.insert(s.as_ref(), id);
                            id
                        }
                    };
                    self.ptr_map.insert(ptr, id);
                    return id;
                }
                if let Some(&id) = self.str_map.get(s.as_ref()) {
                    return id;
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let id = self.intern_key(k);
                self.str_map.insert(s.as_ref(), id);
                id
            }
            Value::Bool(b) => {
                let idx = usize::from(*b);
                if self.bool_ids[idx] != Self::UNSEEN {
                    return self.bool_ids[idx];
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let id = self.intern_key(k);
                self.bool_ids[idx] = id;
                id
            }
            Value::Error(e) => {
                if let Some(&(_, id)) = self.err_ids.iter().find(|(ek, _)| ek == e) {
                    return id;
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let id = self.intern_key(k);
                self.err_ids.push((*e, id));
                id
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum AxisPathId {
    Inline([u32; 4], u8),
    Heap(Box<[u32]>),
}

impl AxisPathId {
    #[inline]
    fn from_slice(ids: &[u32]) -> Self {
        if ids.len() <= 4 {
            let mut arr = [0u32; 4];
            arr[..ids.len()].copy_from_slice(ids);
            Self::Inline(arr, ids.len() as u8)
        } else {
            Self::Heap(ids.into())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Inline(arr, len) => &arr[..*len as usize],
            Self::Heap(b) => b.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CalcSumAcc {
    sum: f64,
    error: Option<crate::formula::ErrKind>,
}

impl CalcSumAcc {
    #[inline]
    fn push_num(&mut self, n: f64) {
        if n.is_finite() {
            self.sum += n;
        }
    }

    #[inline]
    fn push_val(&mut self, v: &Value) {
        match v {
            Value::Number(n) => self.push_num(*n),
            Value::Error(e) => {
                self.error.get_or_insert(*e);
            }
            _ => {}
        }
    }

    #[inline]
    fn merge(&mut self, o: &Self) {
        self.error = self.error.or(o.error);
        self.sum += o.sum;
    }

    #[inline]
    fn to_calc_val(self) -> CalcVal {
        if let Some(e) = self.error {
            CalcVal::Err(e)
        } else {
            CalcVal::num(self.sum)
        }
    }
}

type PivotCellBucket = (Vec<RichAcc>, Vec<CalcSumAcc>, usize);

#[inline]
fn merge_pivot_bucket(dst: &mut PivotCellBucket, src: &PivotCellBucket) {
    dst.2 += src.2;
    for (d, s) in dst.0.iter_mut().zip(src.0.iter()) {
        d.merge(s);
    }
    for (d, s) in dst.1.iter_mut().zip(src.1.iter()) {
        d.merge(s);
    }
}

/// Compact per-row column-bucket storage.
/// Avoids allocating an inner `BTreeMap`/`HashMap` for every row when `cols` is empty
/// (the common 1-column-slot case) or when a row only populates a single column member.
#[derive(Default)]
enum RowCols {
    #[default]
    Empty,
    Single(Vec<String>, PivotCellBucket),
    Multi(FxHashMap<Vec<String>, PivotCellBucket>),
}

impl RowCols {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Single(_, _) => false,
            Self::Multi(m) => m.is_empty(),
        }
    }

    #[inline]
    fn get(&self, key: &[String]) -> Option<&PivotCellBucket> {
        match self {
            Self::Empty => None,
            Self::Single(k, b) => (k.as_slice() == key).then_some(b),
            Self::Multi(m) => m.get(key),
        }
    }

    #[inline]
    fn single_bucket(&self) -> Option<&PivotCellBucket> {
        match self {
            Self::Single(_, b) => Some(b),
            _ => None,
        }
    }

    fn get_or_insert_with(
        &mut self,
        key: Vec<String>,
        make: impl FnOnce() -> PivotCellBucket,
    ) -> &mut PivotCellBucket {
        match self {
            Self::Empty => {
                *self = Self::Single(key, make());
                match self {
                    Self::Single(_, b) => b,
                    _ => unreachable!(),
                }
            }
            Self::Single(existing_k, _) if *existing_k == key => match self {
                Self::Single(_, b) => b,
                _ => unreachable!(),
            },
            Self::Single(_, _) => {
                let prev = std::mem::take(self);
                let mut map: FxHashMap<Vec<String>, PivotCellBucket> =
                    FxHashMap::with_capacity_and_hasher(2, Default::default());
                if let Self::Single(k0, b0) = prev {
                    map.insert(k0, b0);
                }
                *self = Self::Multi(map);
                match self {
                    Self::Multi(m) => m.entry(key).or_insert_with(make),
                    _ => unreachable!(),
                }
            }
            Self::Multi(m) => m.entry(key).or_insert_with(make),
        }
    }

    fn insert_or_merge(&mut self, key: Vec<String>, bucket: PivotCellBucket) {
        match self {
            Self::Empty => {
                *self = Self::Single(key, bucket);
            }
            Self::Single(existing_k, existing_b) if *existing_k == key => {
                merge_pivot_bucket(existing_b, &bucket);
            }
            Self::Single(_, _) => {
                let prev = std::mem::take(self);
                let mut map: FxHashMap<Vec<String>, PivotCellBucket> =
                    FxHashMap::with_capacity_and_hasher(2, Default::default());
                if let Self::Single(k0, b0) = prev {
                    map.insert(k0, b0);
                }
                map.insert(key, bucket);
                *self = Self::Multi(map);
            }
            Self::Multi(m) => {
                if let Some(existing) = m.get_mut(&key) {
                    merge_pivot_bucket(existing, &bucket);
                } else {
                    m.insert(key, bucket);
                }
            }
        }
    }

    fn merge_from(&mut self, other: &RowCols, make: &impl Fn() -> PivotCellBucket) {
        match other {
            Self::Empty => {}
            Self::Single(k, b) => match self {
                Self::Empty => {
                    let mut nb = make();
                    merge_pivot_bucket(&mut nb, b);
                    *self = Self::Single(k.clone(), nb);
                }
                Self::Single(ek, eb) if ek == k => {
                    merge_pivot_bucket(eb, b);
                }
                _ => {
                    let entry = self.get_or_insert_with(k.clone(), make);
                    merge_pivot_bucket(entry, b);
                }
            },
            Self::Multi(om) => {
                for (k, b) in om {
                    let entry = self.get_or_insert_with(k.clone(), make);
                    merge_pivot_bucket(entry, b);
                }
            }
        }
    }

    fn retain_keys(&mut self, pred: impl Fn(&Vec<String>) -> bool) {
        match self {
            Self::Empty => {}
            Self::Single(k, _) => {
                if !pred(k) {
                    *self = Self::Empty;
                }
            }
            Self::Multi(m) => {
                m.retain(|k, _| pred(k));
                if m.is_empty() {
                    *self = Self::Empty;
                }
            }
        }
    }

    #[inline]
    fn for_each(&self, mut f: impl FnMut(&Vec<String>, &PivotCellBucket)) {
        match self {
            Self::Empty => {}
            Self::Single(k, b) => f(k, b),
            Self::Multi(m) => {
                for (k, b) in m {
                    f(k, b);
                }
            }
        }
    }

    #[inline]
    fn total_records(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_, b) => b.2,
            Self::Multi(m) => m.values().map(|b| b.2).sum(),
        }
    }

    fn from_map(map: FxHashMap<Vec<String>, PivotCellBucket>) -> Self {
        match map.len() {
            0 => Self::Empty,
            1 => {
                let (k, b) = map.into_iter().next().unwrap();
                Self::Single(k, b)
            }
            _ => Self::Multi(map),
        }
    }
}

enum RowColsRef<'a> {
    Borrowed(&'a RowCols),
    Owned(RowCols),
}

impl<'a> std::ops::Deref for RowColsRef<'a> {
    type Target = RowCols;
    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(r) => r,
            Self::Owned(o) => o,
        }
    }
}

#[derive(Default)]
struct RowStore {
    rows: Vec<(Vec<String>, RowCols)>,
    first_ord: Vec<usize>,
    index: FxHashMap<Vec<String>, usize>,
}

impl RowStore {
    fn reserve(&mut self, additional: usize) {
        self.rows.reserve(additional);
        self.first_ord.reserve(additional);
        self.index.reserve(additional);
    }

    fn ensure_index(&mut self) {
        if self.index.len() == self.rows.len() {
            return;
        }
        self.index.clear();
        self.index.reserve(self.rows.len());
        for (id, (p, _)) in self.rows.iter().enumerate() {
            self.index.insert(p.clone(), id);
        }
    }

    #[inline]
    fn push_unique(&mut self, path: Vec<String>, cols: RowCols, ord: usize, build_index: bool) {
        let id = self.rows.len();
        if build_index {
            self.index.insert(path.clone(), id);
        }
        self.rows.push((path, cols));
        self.first_ord.push(ord);
    }
}

struct PivotChunkAgg {
    row_keys: Vec<Vec<String>>,
    row_hidden: Vec<Vec<bool>>,
    col_keys: Vec<Vec<String>>,
    col_hidden: Vec<Vec<bool>>,
    row_paths: Vec<(AxisPathId, usize)>,
    row_first_single: Vec<usize>,
    row_first_empty: usize,
    col_paths: Vec<(AxisPathId, usize)>,
    col_first_single: Vec<usize>,
    col_first_empty: usize,
    single_col_buckets: Vec<PivotCellBucket>,
    buckets: FxHashMap<u64, PivotCellBucket>,
    matched_row_count: usize,
}

struct PreaggregatedShared {
    src_headers: Vec<String>,
    date_cols: FxHashSet<u32>,
    date_styles: Option<crate::pivot_field_filter::date::DateStyles>,
    page_col: u32,
    page_col_items: Option<Vec<DistinctFieldItem>>,
    row_members: Option<Vec<Vec<DistinctFieldItem>>>,
    col_members: Option<Vec<Vec<DistinctFieldItem>>>,
}

struct PreaggregatedPivot {
    data: RowStore,
    unfiltered_data: RowStore,
    col_first: FxHashMap<Vec<String>, usize>,
    matched_row_count: usize,
}

#[derive(Clone)]
enum PageTargets {
    None,
    One(u32),
    Many(Vec<u32>),
}

impl PageTargets {
    #[inline]
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[inline]
    fn push(&mut self, idx: u32) {
        match self {
            Self::None => *self = Self::One(idx),
            Self::One(prev) => {
                if *prev != idx {
                    *self = Self::Many(vec![*prev, idx]);
                }
            }
            Self::Many(v) => {
                if !v.contains(&idx) {
                    v.push(idx);
                }
            }
        }
    }
}

struct PagePartitionEval<'a> {
    col: u32,
    page_keys: &'a [&'a str],
    exact_map: FxHashMap<&'a str, PageTargets>,
    caption_map: FxHashMap<&'a str, Vec<u32>>,
    num_tagged_by_bits: FxHashMap<u64, Vec<u32>>,
    empty_res: Option<PageTargets>,
    bool_res: [Option<PageTargets>; 2],
    err_res: Vec<(crate::formula::ErrKind, PageTargets)>,
    ptr_map: FxHashMap<usize, PageTargets>,
    str_map: FxHashMap<&'a str, PageTargets>,
    num_map: FxHashMap<u64, PageTargets>,
    date_map: FxHashMap<u64, PageTargets>,
}

impl<'a> PagePartitionEval<'a> {
    fn new(col: u32, page_keys: &'a [&'a str]) -> Self {
        let mut exact_map: FxHashMap<&'a str, PageTargets> =
            FxHashMap::with_capacity_and_hasher(page_keys.len(), Default::default());
        let mut caption_map: FxHashMap<&'a str, Vec<u32>> = Default::default();
        let mut num_tagged_by_bits: FxHashMap<u64, Vec<u32>> = Default::default();
        for (i, &pk) in page_keys.iter().enumerate() {
            let pidx = i as u32;
            exact_map
                .entry(pk)
                .or_insert(PageTargets::None)
                .push(pidx);
            // Untagged saved keys can match any tagged actual key sharing the same caption.
            if member_caption(pk).as_ref() == pk {
                caption_map.entry(pk).or_default().push(pidx);
            }
            if let Some(n) = member_number(pk) {
                let bits = if n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() };
                num_tagged_by_bits.entry(bits).or_default().push(pidx);
            }
        }
        Self {
            col,
            page_keys,
            exact_map,
            caption_map,
            num_tagged_by_bits,
            empty_res: None,
            bool_res: [None, None],
            err_res: Vec::new(),
            ptr_map: Default::default(),
            str_map: Default::default(),
            num_map: Default::default(),
            date_map: Default::default(),
        }
    }

    fn resolve_key(&self, k: &str) -> PageTargets {
        let mut out = self
            .exact_map
            .get(k)
            .cloned()
            .unwrap_or(PageTargets::None);
        if !self.caption_map.is_empty() {
            let cap = member_caption(k);
            if let Some(cands) = self.caption_map.get(cap.as_ref()) {
                for &pidx in cands {
                    if member_matches(k, self.page_keys[pidx as usize]) {
                        out.push(pidx);
                    }
                }
            }
        }
        if !self.num_tagged_by_bits.is_empty()
            && let Some(serial) = crate::pivot::member_number(k)
        {
            let bits = if serial == 0.0 {
                0.0f64.to_bits()
            } else {
                serial.to_bits()
            };
            if let Some(cands) = self.num_tagged_by_bits.get(&bits) {
                for &pidx in cands {
                    if member_matches(k, self.page_keys[pidx as usize]) {
                        out.push(pidx);
                    }
                }
            }
        }
        out
    }

    #[inline]
    fn eval_empty(&mut self) -> PageTargets {
        if let Some(res) = &self.empty_res {
            return res.clone();
        }
        let k = crate::pivot::typed_member_key(&Value::Empty, &GroupBy::None, false);
        let res = self.resolve_key(&k);
        self.empty_res = Some(res.clone());
        res
    }

    #[inline]
    fn eval_num(&mut self, n: f64, is_date_style: bool) -> PageTargets {
        let bits = n.to_bits();
        if is_date_style {
            if let Some(res) = self.date_map.get(&bits) {
                return res.clone();
            }
            let is_date = crate::formula::serial_to_date_pub(n).is_some();
            let k = crate::pivot::typed_member_key(&Value::Number(n), &GroupBy::None, is_date);
            let res = self.resolve_key(&k);
            self.date_map.insert(bits, res.clone());
            res
        } else {
            if let Some(res) = self.num_map.get(&bits) {
                return res.clone();
            }
            let k = crate::pivot::typed_member_key(&Value::Number(n), &GroupBy::None, false);
            let res = self.resolve_key(&k);
            self.num_map.insert(bits, res.clone());
            res
        }
    }

    #[inline]
    fn eval_val(&mut self, v: &'a Value, is_date_style: bool) -> PageTargets {
        match v {
            Value::Empty => self.eval_empty(),
            Value::Number(n) => self.eval_num(*n, is_date_style),
            Value::Text(s) => {
                if Arc::strong_count(s) > 1 {
                    let ptr = Arc::as_ptr(s) as *const () as usize;
                    if let Some(res) = self.ptr_map.get(&ptr) {
                        return res.clone();
                    }
                    let res = match self.str_map.get(s.as_ref()) {
                        Some(r) => r.clone(),
                        None => {
                            let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                            let r = self.resolve_key(&k);
                            self.str_map.insert(s.as_ref(), r.clone());
                            r
                        }
                    };
                    self.ptr_map.insert(ptr, res.clone());
                    return res;
                }
                if let Some(res) = self.str_map.get(s.as_ref()) {
                    return res.clone();
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = self.resolve_key(&k);
                self.str_map.insert(s.as_ref(), res.clone());
                res
            }
            Value::Bool(b) => {
                let idx = usize::from(*b);
                if let Some(res) = &self.bool_res[idx] {
                    return res.clone();
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = self.resolve_key(&k);
                self.bool_res[idx] = Some(res.clone());
                res
            }
            Value::Error(e) => {
                if let Some((_, res)) = self.err_res.iter().find(|(ek, _)| ek == e) {
                    return res.clone();
                }
                let k = crate::pivot::typed_member_key(v, &GroupBy::None, false);
                let res = self.resolve_key(&k);
                self.err_res.push((*e, res.clone()));
                res
            }
        }
    }
}

#[derive(Default)]
struct PageLocalAgg {
    row_first: FxHashMap<u32, usize>,
    col_first: FxHashMap<u32, usize>,
    col_first_empty: usize,
    buckets: FxHashMap<u64, PivotCellBucket>,
    matched_row_count: usize,
}

struct MultiPageChunkAgg {
    row_keys: Vec<Vec<String>>,
    row_hidden: Vec<Vec<bool>>,
    col_keys: Vec<Vec<String>>,
    col_hidden: Vec<Vec<bool>>,
    row_paths: Vec<AxisPathId>,
    col_paths: Vec<AxisPathId>,
    pages: FxHashMap<u32, PageLocalAgg>,
}

/// 单遍 O(N) 按报表筛选字段分区并行计算全部筛选页，避免 `K × N` 反复扫源表。
/// `page_models` 中的每个模型应与 `base_model` 共享同一源区域、行/列/值/计算字段配置，
/// 且仅在 `page_col` 的筛选 `keep`（通常为单值 `[key]`）和目标工作表元信息上不同。
/// 逐页保留顺序和数量，任何写入前须对所有结果调用 [ComputedPivot::check_capacity]。
pub fn compute_filter_pages_with_styles(
    source_sheet: &Sheet,
    styles: Option<&StyleTable>,
    base_model: &PivotTableModel,
    page_col: u32,
    page_models: &[PivotTableModel],
) -> Vec<ComputedPivot> {
    let k_pages = page_models.len();
    if k_pages == 0 {
        return Vec::new();
    }
    if k_pages == 1 {
        return vec![compute_table_inner(source_sheet, styles, &page_models[0], None)];
    }
    let mut pages = std::borrow::Cow::Borrowed(page_models);
    let Some((source, base)) = crate::pivot_source::partition_source(source_sheet, styles, base_model, &mut pages) else {
        return page_models.iter().map(|model| compute_table_inner(source_sheet, styles, model, None)).collect();
    };
    let source_sheet = source.as_ref();
    let page_models = pages.as_ref();
    let base_model = &base;

    let spec = &base_model.spec;
    let opts = &base_model.options;
    let (r1, c1, r2, c2) = spec.source;
    let src_headers = source_field_names(source_sheet, spec.source);
    let live_date_styles = styles.map(crate::pivot_field_filter::date::DateStyles::new);

    let mut date_cols: FxHashSet<u32> = FxHashSet::default();
    if let Some(ds) = &live_date_styles
        && ds.has_dates()
    {
        let mut check_col = |col: u32| {
            if !date_cols.contains(&col)
                && is_date_formatted_col_with_ds(source_sheet, ds, spec.source, col)
            {
                date_cols.insert(col);
            }
        };
        for f in &spec.filters {
            check_col(f.col);
        }
        for rf in &spec.rows {
            if rf.group == GroupBy::None {
                check_col(rf.col);
            }
        }
        for cf in &spec.cols {
            if cf.group == GroupBy::None {
                check_col(cf.col);
            }
        }
    }

    let calc_plan = compile_calc_fields_plan(&opts.calc_fields, &src_headers, c1);
    let calc_ref_cols = calc_plan.ref_cols;
    let base_val_count = spec.values.len();
    let has_calc_sums = !calc_ref_cols.is_empty();

    // All page models share every filter EXCEPT `page_col`.
    let mut compiled_common_filters: Vec<(u32, FxHashSet<&str>)> = spec
        .filters
        .iter()
        .filter(|f| f.col != page_col && !f.keep.is_empty())
        .map(|f| (f.col, f.keep.iter().map(String::as_str).collect()))
        .collect();
    for (&col, keep) in &opts.slicer_filters {
        if col != page_col
            && !keep.is_empty()
            && !spec.filters.iter().any(|f| f.col == col)
        {
            compiled_common_filters.push((col, keep.iter().map(String::as_str).collect()));
        }
    }

    // Collect each page model's target key on `page_col`.
    let page_keys: Vec<&str> = page_models
        .iter()
        .map(|m| {
            m.spec
                .filters
                .iter()
                .find(|f| f.col == page_col)
                .and_then(|f| f.keep.first())
                .map(String::as_str)
                .unwrap_or("")
        })
        .collect();

    let date_system = crate::formula::current_date_system();
    let date_reference_day = opts
        .row_ext
        .iter()
        .chain(&opts.col_ext)
        .any(|f| f.date_filter.is_some())
        .then(|| crate::pivot_field_filter::date::today(date_system));
    let date_predicates: Vec<_> = spec
        .rows
        .iter()
        .zip(&opts.row_ext)
        .chain(spec.cols.iter().zip(&opts.col_ext))
        .filter_map(|(axis, ext)| {
            let predicate = ext.date_filter?.prepare(date_system, date_reference_day?)?;
            Some((axis.col, predicate))
        })
        .collect();
    let date_styles = live_date_styles.or_else(|| base_model.last_meta.date_styles.clone());

    let row_hidden: Vec<MemberSelection<'_>> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.row_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();
    let col_hidden: Vec<MemberSelection<'_>> = spec
        .cols
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.col_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();

    let mut extra_subtotal_aggs: Vec<Agg> = Vec::new();
    for ext in opts.row_ext.iter().chain(&opts.col_ext) {
        if let SubtotalMode::Custom(aggs) = ext.effective_subtotal_mode() {
            for a in aggs {
                if !extra_subtotal_aggs.contains(&a) {
                    extra_subtotal_aggs.push(a);
                }
            }
        }
    }
    type CellBucket = PivotCellBucket;
    let make_bucket = || -> CellBucket {
        let accs = spec
            .values
            .iter()
            .map(|vf| RichAcc::for_aggs(vf.agg, &extra_subtotal_aggs))
            .collect();
        let sums = if has_calc_sums {
            vec![CalcSumAcc::default(); calc_ref_cols.len()]
        } else {
            Vec::new()
        };
        (accs, sums, 0)
    };

    let track_hidden_for_subtotals = opts.subtotal_hidden_items
        && (row_hidden.iter().any(|h| !h.is_empty()) || col_hidden.iter().any(|h| !h.is_empty()));

    let mut per_page: Vec<PreaggregatedPivot> = (0..k_pages)
        .map(|_| PreaggregatedPivot {
            data: RowStore::default(),
            unfiltered_data: RowStore::default(),
            col_first: Default::default(),
            matched_row_count: 0,
        })
        .collect();

    let first_row = r1.saturating_add(1);
    let scan_r2 = source_sheet
        .used_bounds()
        .map_or(r1, |(_, _, ur2, _)| ur2.min(r2));

    if first_row <= scan_r2 {
        #[cfg(test)]
        AGGREGATION_SCANS.set(AGGREGATION_SCANS.get() + 1);
        let p_lo = first_row / PAGE_ROWS;
        let p_hi = scan_r2 / PAGE_ROWS;
        let occupied_pages: Vec<(u32, &crate::store::Page)> = source_sheet
            .cells()
            .iter_pages_in(p_lo, p_hi)
            .map(|(pi, p)| (pi, p.as_ref()))
            .collect();

        if !occupied_pages.is_empty() {
            let ds_ref = date_styles.as_ref();
            let any_row_date = ds_ref.is_some_and(|ds| {
                ds.has_dates()
                    && source_sheet
                        .row_styles
                        .span_style_ids()
                        .any(|sid| ds.contains(sid))
            });
            let col_is_fb_date = |col: u32| -> bool {
                ds_ref.is_some_and(|ds| {
                    ds.has_dates()
                        && ds.contains(source_sheet.col_styles.get(&col).copied().unwrap_or(0))
                })
            };

            let pf_fb_date: Vec<bool> = compiled_common_filters
                .iter()
                .map(|(c, _)| col_is_fb_date(*c))
                .collect();
            let page_col_fb_date = col_is_fb_date(page_col);
            let dp_fb_date: Vec<bool> = date_predicates
                .iter()
                .map(|(c, _)| col_is_fb_date(*c))
                .collect();
            let row_fb_date: Vec<bool> = spec.rows.iter().map(|rf| col_is_fb_date(rf.col)).collect();
            let col_fb_date: Vec<bool> = spec.cols.iter().map(|cf| col_is_fb_date(cf.col)).collect();
            let row_fmt_date_col: Vec<bool> = spec
                .rows
                .iter()
                .map(|rf| date_cols.contains(&rf.col))
                .collect();
            let col_fmt_date_col: Vec<bool> = spec
                .cols
                .iter()
                .map(|cf| date_cols.contains(&cf.col))
                .collect();

            let run_pages = |pages: &[(u32, &crate::store::Page)]| -> MultiPageChunkAgg {
                crate::formula::with_date_system(date_system, || {
                    let mut pf_evals: Vec<PageFilterEval<'_>> = compiled_common_filters
                        .iter()
                        .map(|(fc, allowed)| PageFilterEval::new(*fc, allowed))
                        .collect();
                    let mut part_eval = PagePartitionEval::new(page_col, &page_keys);
                    let mut row_encs: Vec<AxisFieldEncoder<'_>> = spec
                        .rows
                        .iter()
                        .enumerate()
                        .map(|(i, rf)| {
                            AxisFieldEncoder::new(
                                rf.col,
                                &rf.group,
                                &row_hidden[i],
                                track_hidden_for_subtotals,
                                opts.row_ext.get(i),
                                row_fmt_date_col[i],
                            )
                        })
                        .collect();
                    let mut col_encs: Vec<AxisFieldEncoder<'_>> = spec
                        .cols
                        .iter()
                        .enumerate()
                        .map(|(i, cf)| {
                            AxisFieldEncoder::new(
                                cf.col,
                                &cf.group,
                                &col_hidden[i],
                                track_hidden_for_subtotals,
                                opts.col_ext.get(i),
                                col_fmt_date_col[i],
                            )
                        })
                        .collect();

                    let mut pf_dict_caches: Vec<[u8; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[0u8; crate::store::DICT_TEXT_TABLE_LEN]; pf_evals.len()];
                    let mut part_dict_cache: Vec<Option<PageTargets>> =
                        vec![None; crate::store::DICT_TEXT_TABLE_LEN];
                    let mut row_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; row_encs.len()];
                    let mut col_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; col_encs.len()];

                    let mut pf_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(pf_evals.len());
                    let mut pf_modes: Vec<PageDateMode> = Vec::with_capacity(pf_evals.len());
                    let mut dp_slabs: Vec<Option<&ColSlab>> =
                        Vec::with_capacity(date_predicates.len());
                    let mut dp_modes: Vec<PageDateMode> =
                        Vec::with_capacity(date_predicates.len());
                    let mut row_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(row_encs.len());
                    let mut row_modes: Vec<PageDateMode> = Vec::with_capacity(row_encs.len());
                    let mut row_empty_ids: Vec<u32> = Vec::with_capacity(row_encs.len());
                    let mut col_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(col_encs.len());
                    let mut col_modes: Vec<PageDateMode> = Vec::with_capacity(col_encs.len());
                    let mut col_empty_ids: Vec<u32> = Vec::with_capacity(col_encs.len());
                    let mut val_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(base_val_count);
                    let mut calc_slabs: Vec<Option<&ColSlab>> =
                        Vec::with_capacity(calc_ref_cols.len());

                    let mut rids_buf: Vec<u32> = vec![0u32; row_encs.len()];
                    let mut cids_buf: Vec<u32> = vec![0u32; col_encs.len()];

                    let mut row_path_to_idx: FxHashMap<AxisPathId, u32> = Default::default();
                    let mut row_paths: Vec<AxisPathId> = Vec::new();
                    let mut col_path_to_idx: FxHashMap<AxisPathId, u32> = Default::default();
                    let mut col_paths: Vec<AxisPathId> = Vec::new();
                    let single_col_mode = col_encs.is_empty();
                    let mut page_aggs: FxHashMap<u32, PageLocalAgg> = Default::default();

                    'page_loop: for &(pi, page) in pages {
                        let base = pi * PAGE_ROWS;
                        let lo = first_row.saturating_sub(base) as usize;
                        let hi = (scan_r2 - base).min(PAGE_ROWS - 1) as usize;
                        if lo > hi {
                            continue;
                        }

                        let mut range_mask = [0u64; 4];
                        for w in (lo / 64)..=(hi / 64) {
                            let mut m = !0u64;
                            if w == lo / 64 {
                                m &= !0u64 << (lo % 64);
                            }
                            if w == hi / 64 && (hi % 64) < 63 {
                                m &= (1u64 << ((hi % 64) + 1)) - 1;
                            }
                            range_mask[w] = m;
                        }
                        let mut any_mask = [0u64; 4];
                        let accumulate_slab = |slab: &ColSlab, any_mask: &mut [u64; 4]| match slab {
                            ColSlab::Numbers(ns) => {
                                for w in 0..4 {
                                    any_mask[w] |= ns.present[w] & range_mask[w];
                                }
                            }
                            ColSlab::Values(vs) => {
                                for w in 0..4 {
                                    any_mask[w] |= vs.present[w] & range_mask[w];
                                }
                            }
                            ColSlab::Mixed(cs) => {
                                let pm = cs.row_mask();
                                for w in 0..4 {
                                    let mut rem = (pm[w] & range_mask[w]) & !any_mask[w];
                                    while rem != 0 {
                                        let tz = rem.trailing_zeros() as usize;
                                        rem &= rem - 1;
                                        let r_off = w * 64 + tz;
                                        if cs
                                            .value_ref(r_off)
                                            .is_some_and(|v| !matches!(v.as_ref(), Value::Empty))
                                        {
                                            any_mask[w] |= 1u64 << tz;
                                        }
                                    }
                                }
                            }
                        };
                        if c2.saturating_sub(c1) <= 64 {
                            for c in c1..=c2 {
                                if let Some(slab) = page.cols.get(c) {
                                    accumulate_slab(slab.as_ref(), &mut any_mask);
                                    if any_mask == range_mask {
                                        break;
                                    }
                                }
                            }
                        } else {
                            for (c, slab) in page.cols.iter_entries() {
                                if c >= c1 && c <= c2 {
                                    accumulate_slab(slab.as_ref(), &mut any_mask);
                                    if any_mask == range_mask {
                                        break;
                                    }
                                }
                            }
                        }
                        if any_mask == [0u64; 4] {
                            continue;
                        }

                        // Partition column slab & whole-page empty check
                        let part_slab = page.cols.get(part_eval.col).map(Arc::as_ref);
                        let part_empty_targets = if part_slab.is_none() {
                            let t = part_eval.eval_empty();
                            if t.is_none() {
                                continue 'page_loop;
                            }
                            t
                        } else {
                            if let Some(ColSlab::Values(vs)) = part_slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                for slot in &mut part_dict_cache[..dict.len()] {
                                    *slot = None;
                                }
                            }
                            PageTargets::None
                        };
                        let part_mode = resolve_page_date_mode(
                            source_sheet,
                            ds_ref,
                            any_row_date,
                            pi,
                            part_eval.col,
                            page_col_fb_date,
                        );

                        pf_slabs.clear();
                        pf_modes.clear();
                        for (i, pf) in pf_evals.iter_mut().enumerate() {
                            let slab = page.cols.get(pf.col).map(Arc::as_ref);
                            if slab.is_none() {
                                if !pf.eval_empty() {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                pf_dict_caches[i][..dict.len()].fill(0);
                            }
                            pf_slabs.push(slab);
                            pf_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                pf.col,
                                pf_fb_date[i],
                            ));
                        }

                        dp_slabs.clear();
                        dp_modes.clear();
                        for (i, &(dp_col, _)) in date_predicates.iter().enumerate() {
                            let mode = resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                dp_col,
                                dp_fb_date[i],
                            );
                            if ds_ref.is_some() && matches!(mode, PageDateMode::AllFalse) {
                                continue 'page_loop;
                            }
                            let slab = page.cols.get(dp_col).map(Arc::as_ref);
                            if slab.is_none()
                                || matches!(slab, Some(ColSlab::Values(vs)) if vs.dict_text().is_some())
                            {
                                continue 'page_loop;
                            }
                            dp_slabs.push(slab);
                            dp_modes.push(mode);
                        }

                        row_slabs.clear();
                        row_modes.clear();
                        row_empty_ids.clear();
                        for (i, enc) in row_encs.iter_mut().enumerate() {
                            let slab = page.cols.get(enc.col).map(Arc::as_ref);
                            let mut eid = AxisFieldEncoder::UNSEEN;
                            if slab.is_none() {
                                eid = enc.encode_empty();
                                if eid == AxisFieldEncoder::REJECTED {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                row_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                            }
                            row_slabs.push(slab);
                            row_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                enc.col,
                                row_fb_date[i],
                            ));
                            row_empty_ids.push(eid);
                        }

                        col_slabs.clear();
                        col_modes.clear();
                        col_empty_ids.clear();
                        for (i, enc) in col_encs.iter_mut().enumerate() {
                            let slab = page.cols.get(enc.col).map(Arc::as_ref);
                            let mut eid = AxisFieldEncoder::UNSEEN;
                            if slab.is_none() {
                                eid = enc.encode_empty();
                                if eid == AxisFieldEncoder::REJECTED {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                col_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                            }
                            col_slabs.push(slab);
                            col_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                enc.col,
                                col_fb_date[i],
                            ));
                            col_empty_ids.push(eid);
                        }

                        val_slabs.clear();
                        for vf in &spec.values {
                            val_slabs.push(page.cols.get(vf.col).map(Arc::as_ref));
                        }
                        if has_calc_sums {
                            calc_slabs.clear();
                            for &col in &calc_ref_cols {
                                calc_slabs.push(page.cols.get(col).map(Arc::as_ref));
                            }
                        }

                        for w in (lo / 64)..=(hi / 64) {
                            let mut bits = any_mask[w];
                            'row_loop: while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                let abs_row = base + r_off as u32;
                                let bit_w = r_off / 64;
                                let bit_m = 1u64 << (r_off % 64);

                                // 3a. Partition key lookup on `page_col`
                                let targets = match part_slab {
                                    None => part_empty_targets.clone(),
                                    Some(ColSlab::Values(vs)) => {
                                        if let Some((codes, dict)) = vs.dict_text() {
                                            let code = if r_off < codes.len() {
                                                codes[r_off] as usize
                                            } else {
                                                0
                                            };
                                            if let Some(cached) = &part_dict_cache[code] {
                                                cached.clone()
                                            } else {
                                                let t = part_eval.eval_val(&dict[code], false);
                                                part_dict_cache[code] = Some(t.clone());
                                                t
                                            }
                                        } else if (vs.present[bit_w] & bit_m) != 0 {
                                            match vs.get_view(r_off) {
                                                Some(crate::store::CellView::Number(n)) => {
                                                    let is_d = match part_mode {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                        }),
                                                    };
                                                    part_eval.eval_num(n, is_d)
                                                }
                                                Some(crate::store::CellView::Value(v)) => {
                                                    let is_d = matches!(v, Value::Number(_))
                                                        && match part_mode {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                            }),
                                                        };
                                                    part_eval.eval_val(v, is_d)
                                                }
                                                _ => part_eval.eval_empty(),
                                            }
                                        } else {
                                            part_eval.eval_empty()
                                        }
                                    }
                                    Some(ColSlab::Numbers(ns)) => {
                                        if (ns.present[bit_w] & bit_m) != 0 {
                                            let is_d = match part_mode {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                }),
                                            };
                                            part_eval.eval_num(ns.get_present(r_off), is_d)
                                        } else {
                                            part_eval.eval_empty()
                                        }
                                    }
                                    Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                        Some(crate::store::CellView::Number(n))
                                        | Some(crate::store::CellView::Shared {
                                            value: crate::store::SharedCellValue::Number(n),
                                            ..
                                        }) => {
                                            let is_d = match part_mode {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                }),
                                            };
                                            part_eval.eval_num(n, is_d)
                                        }
                                        Some(crate::store::CellView::Value(val))
                                        | Some(crate::store::CellView::Shared {
                                            value: crate::store::SharedCellValue::Value(val),
                                            ..
                                        }) => {
                                            let is_d = matches!(val, Value::Number(_))
                                                && match part_mode {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                    }),
                                                };
                                            part_eval.eval_val(val, is_d)
                                        }
                                        Some(crate::store::CellView::Cell(cell)) => {
                                            let is_d = matches!(cell.value, Value::Number(_))
                                                && match part_mode {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, part_eval.col))
                                                    }),
                                                };
                                            part_eval.eval_val(&cell.value, is_d)
                                        }
                                        Some(crate::store::CellView::Shared {
                                            value: crate::store::SharedCellValue::Empty,
                                            ..
                                        })
                                        | None => part_eval.eval_empty(),
                                    },
                                };
                                if targets.is_none() {
                                    continue 'row_loop;
                                }

                                // 3b. Common other page filters
                                for i in 0..pf_evals.len() {
                                    let Some(slab) = pf_slabs[i] else {
                                        continue;
                                    };
                                    let pass = match slab {
                                        ColSlab::Values(vs) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = pf_dict_caches[i][code];
                                                if cached != 0 {
                                                    cached == 1
                                                } else {
                                                    let ok = pf_evals[i].eval_val(&dict[code], false);
                                                    pf_dict_caches[i][code] = if ok { 1 } else { 2 };
                                                    ok
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match pf_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                            }),
                                                        };
                                                        pf_evals[i].eval_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match pf_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                    ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                                }),
                                                            };
                                                        pf_evals[i].eval_val(v, is_d)
                                                    }
                                                    _ => pf_evals[i].eval_empty(),
                                                }
                                            } else {
                                                pf_evals[i].eval_empty()
                                            }
                                        }
                                        ColSlab::Numbers(ns) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match pf_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                    }),
                                                };
                                                pf_evals[i].eval_num(ns.get_present(r_off), is_d)
                                            } else {
                                                pf_evals[i].eval_empty()
                                            }
                                        }
                                        ColSlab::Mixed(cs) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match pf_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                    }),
                                                };
                                                pf_evals[i].eval_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match pf_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                        }),
                                                    };
                                                pf_evals[i].eval_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match pf_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                        }),
                                                    };
                                                pf_evals[i].eval_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => pf_evals[i].eval_empty(),
                                        },
                                    };
                                    if !pass {
                                        continue 'row_loop;
                                    }
                                }

                                // 3c. Date predicates
                                for (i, &(dp_col, filter)) in date_predicates.iter().enumerate() {
                                    if let Some(ds) = ds_ref
                                        && matches!(dp_modes[i], PageDateMode::PerRow)
                                        && !ds.contains(source_sheet.style_of(abs_row, dp_col))
                                    {
                                        continue 'row_loop;
                                    }
                                    let num_opt = match dp_slabs[i].unwrap() {
                                        ColSlab::Numbers(ns) => {
                                            ((ns.present[bit_w] & bit_m) != 0)
                                                .then(|| ns.get_present(r_off))
                                        }
                                        ColSlab::Values(vs) => {
                                            if (vs.present[bit_w] & bit_m) != 0 {
                                                vs.get_f64(r_off)
                                            } else {
                                                None
                                            }
                                        }
                                        ColSlab::Mixed(cs) => cs.get_f64(r_off),
                                    };
                                    let Some(n) = num_opt else {
                                        continue 'row_loop;
                                    };
                                    if !filter.matches(&Value::Number(n), date_system) {
                                        continue 'row_loop;
                                    }
                                }

                                // 3d. Row axis fields -> dense IDs
                                let mut hidden_by_manual = false;
                                for i in 0..row_encs.len() {
                                    let id = match row_slabs[i] {
                                        None => row_empty_ids[i],
                                        Some(ColSlab::Values(vs)) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = row_dict_caches[i][code];
                                                if cached != AxisFieldEncoder::UNSEEN {
                                                    cached
                                                } else {
                                                    let id = row_encs[i].encode_val(&dict[code], false);
                                                    row_dict_caches[i][code] = id;
                                                    id
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match row_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                            }),
                                                        };
                                                        row_encs[i].encode_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match row_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                    ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                                }),
                                                            };
                                                        row_encs[i].encode_val(v, is_d)
                                                    }
                                                    _ => row_encs[i].encode_empty(),
                                                }
                                            } else {
                                                row_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Numbers(ns)) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match row_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                    }),
                                                };
                                                row_encs[i].encode_num(ns.get_present(r_off), is_d)
                                            } else {
                                                row_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match row_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                    }),
                                                };
                                                row_encs[i].encode_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match row_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                        }),
                                                    };
                                                row_encs[i].encode_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match row_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, row_encs[i].col))
                                                        }),
                                                    };
                                                row_encs[i].encode_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => row_encs[i].encode_empty(),
                                        },
                                    };
                                    if id == AxisFieldEncoder::REJECTED {
                                        continue 'row_loop;
                                    }
                                    if track_hidden_for_subtotals
                                        && row_encs[i].hidden_flags[id as usize]
                                    {
                                        hidden_by_manual = true;
                                    }
                                    rids_buf[i] = id;
                                }

                                // 3e. Col axis fields -> dense IDs
                                for i in 0..col_encs.len() {
                                    let id = match col_slabs[i] {
                                        None => col_empty_ids[i],
                                        Some(ColSlab::Values(vs)) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = col_dict_caches[i][code];
                                                if cached != AxisFieldEncoder::UNSEEN {
                                                    cached
                                                } else {
                                                    let id = col_encs[i].encode_val(&dict[code], false);
                                                    col_dict_caches[i][code] = id;
                                                    id
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match col_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                            }),
                                                        };
                                                        col_encs[i].encode_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match col_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                                    ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                                }),
                                                            };
                                                        col_encs[i].encode_val(v, is_d)
                                                    }
                                                    _ => col_encs[i].encode_empty(),
                                                }
                                            } else {
                                                col_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Numbers(ns)) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match col_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                    }),
                                                };
                                                col_encs[i].encode_num(ns.get_present(r_off), is_d)
                                            } else {
                                                col_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match col_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                    }),
                                                };
                                                col_encs[i].encode_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match col_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                        }),
                                                    };
                                                col_encs[i].encode_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match col_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                            ds.contains(source_sheet.style_of(abs_row, col_encs[i].col))
                                                        }),
                                                    };
                                                col_encs[i].encode_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => col_encs[i].encode_empty(),
                                        },
                                    };
                                    if id == AxisFieldEncoder::REJECTED {
                                        continue 'row_loop;
                                    }
                                    if track_hidden_for_subtotals
                                        && col_encs[i].hidden_flags[id as usize]
                                    {
                                        hidden_by_manual = true;
                                    }
                                    cids_buf[i] = id;
                                }

                                let row_ord = if hidden_by_manual {
                                    usize::MAX
                                } else {
                                    abs_row as usize
                                };
                                let r_idx: u32 = match row_encs.len() {
                                    0 => 0,
                                    1 => rids_buf[0],
                                    _ => {
                                        let pid = AxisPathId::from_slice(&rids_buf);
                                        if let Some(&idx) = row_path_to_idx.get(&pid) {
                                            idx
                                        } else {
                                            let idx = row_paths.len() as u32;
                                            row_paths.push(pid.clone());
                                            row_path_to_idx.insert(pid, idx);
                                            idx
                                        }
                                    }
                                };
                                let c_idx: u32 = match col_encs.len() {
                                    0 => 0,
                                    1 => cids_buf[0],
                                    _ => {
                                        let pid = AxisPathId::from_slice(&cids_buf);
                                        if let Some(&idx) = col_path_to_idx.get(&pid) {
                                            idx
                                        } else {
                                            let idx = col_paths.len() as u32;
                                            col_paths.push(pid.clone());
                                            col_path_to_idx.insert(pid, idx);
                                            idx
                                        }
                                    }
                                };
                                let bkey = ((r_idx as u64) << 32) | (c_idx as u64);

                                let mut push_into_page = |pidx: u32| {
                                    let pagg = page_aggs.entry(pidx).or_insert_with(|| PageLocalAgg {
                                        col_first_empty: usize::MAX,
                                        ..Default::default()
                                    });
                                    if !hidden_by_manual {
                                        pagg.matched_row_count += 1;
                                    }
                                    pagg.row_first
                                        .entry(r_idx)
                                        .and_modify(|cur| {
                                            if row_ord < *cur {
                                                *cur = row_ord;
                                            }
                                        })
                                        .or_insert(row_ord);
                                    if single_col_mode {
                                        if row_ord < pagg.col_first_empty {
                                            pagg.col_first_empty = row_ord;
                                        }
                                    } else {
                                        pagg.col_first
                                            .entry(c_idx)
                                            .and_modify(|cur| {
                                                if row_ord < *cur {
                                                    *cur = row_ord;
                                                }
                                            })
                                            .or_insert(row_ord);
                                    }
                                    let bucket =
                                        pagg.buckets.entry(bkey).or_insert_with(make_bucket);
                                    bucket.2 += 1;
                                    for vi in 0..base_val_count {
                                        let Some(slab) = val_slabs[vi] else {
                                            continue;
                                        };
                                        match slab {
                                            ColSlab::Numbers(ns) => {
                                                if (ns.present[bit_w] & bit_m) != 0 {
                                                    bucket.0[vi].push_number(ns.get_present(r_off));
                                                }
                                            }
                                            ColSlab::Values(vs) => {
                                                if let Some((codes, dict)) = vs.dict_text() {
                                                    if r_off < codes.len() {
                                                        let code = codes[r_off] as usize;
                                                        if code != 0 {
                                                            bucket.0[vi].push(Some(&dict[code]));
                                                        }
                                                    }
                                                } else if (vs.present[bit_w] & bit_m) != 0
                                                    && let Some(v) = vs.get_val_cow(r_off)
                                                {
                                                    bucket.0[vi].push(Some(v.as_ref()));
                                                }
                                            }
                                            ColSlab::Mixed(cs) => {
                                                if let Some(val) = cs.value_ref(r_off) {
                                                    bucket.0[vi].push(Some(val.as_ref()));
                                                }
                                            }
                                        }
                                    }
                                    if has_calc_sums {
                                        for ci in 0..calc_slabs.len() {
                                            let Some(slab) = calc_slabs[ci] else {
                                                continue;
                                            };
                                            match slab {
                                                ColSlab::Numbers(ns) => {
                                                    if (ns.present[bit_w] & bit_m) != 0 {
                                                        bucket.1[ci].push_num(ns.get_present(r_off));
                                                    }
                                                }
                                                ColSlab::Values(vs) => {
                                                    if vs.dict_text().is_none()
                                                        && (vs.present[bit_w] & bit_m) != 0
                                                    {
                                                        match vs.get_view(r_off) {
                                                            Some(crate::store::CellView::Number(n))
                                                            | Some(crate::store::CellView::Shared {
                                                                value: crate::store::SharedCellValue::Number(n),
                                                                ..
                                                            }) => {
                                                                bucket.1[ci].push_num(n);
                                                            }
                                                            Some(crate::store::CellView::Value(v))
                                                            | Some(crate::store::CellView::Shared {
                                                                value: crate::store::SharedCellValue::Value(v),
                                                                ..
                                                            }) => {
                                                                bucket.1[ci].push_val(v);
                                                            }
                                                            Some(crate::store::CellView::Cell(c)) => {
                                                                bucket.1[ci].push_val(&c.value);
                                                            }
                                                            _ => {}
                                                        }
                                                    }
                                                }
                                                ColSlab::Mixed(cs) => {
                                                    if let Some(val) = cs.value_ref(r_off) {
                                                        bucket.1[ci].push_val(val.as_ref());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                };

                                match targets {
                                    PageTargets::None => {}
                                    PageTargets::One(pidx) => push_into_page(pidx),
                                    PageTargets::Many(list) => {
                                        for pidx in list {
                                            push_into_page(pidx);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let mut row_keys_out = Vec::with_capacity(row_encs.len());
                    let mut row_hidden_out = Vec::with_capacity(row_encs.len());
                    for e in row_encs {
                        row_keys_out.push(e.keys);
                        row_hidden_out.push(e.hidden_flags);
                    }
                    let mut col_keys_out = Vec::with_capacity(col_encs.len());
                    let mut col_hidden_out = Vec::with_capacity(col_encs.len());
                    for e in col_encs {
                        col_keys_out.push(e.keys);
                        col_hidden_out.push(e.hidden_flags);
                    }
                    MultiPageChunkAgg {
                        row_keys: row_keys_out,
                        row_hidden: row_hidden_out,
                        col_keys: col_keys_out,
                        col_hidden: col_hidden_out,
                        row_paths,
                        col_paths,
                        pages: page_aggs,
                    }
                })
            };

            let n_pages = occupied_pages.len();
            let n_workers = if n_pages >= 32 {
                (n_pages / 16).min(data_pool::max_workers()).max(1)
            } else {
                1
            };
            let mut chunks: Vec<MultiPageChunkAgg> = if n_workers <= 1 {
                vec![run_pages(&occupied_pages)]
            } else {
                let mut results: Vec<Option<MultiPageChunkAgg>> =
                    (0..n_workers).map(|_| None).collect();
                let chunk_sz = n_pages.div_ceil(n_workers);
                let next_idx = AtomicUsize::new(0);
                let res_ptr = results.as_mut_ptr() as usize;
                let pages_slice = occupied_pages.as_slice();
                data_pool::run_parallel(n_workers, |_| loop {
                    let wi = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if wi >= n_workers {
                        break;
                    }
                    let start = wi * chunk_sz;
                    let end = (start + chunk_sz).min(n_pages);
                    let agg = if start < end {
                        run_pages(&pages_slice[start..end])
                    } else {
                        run_pages(&[])
                    };
                    unsafe {
                        *(res_ptr as *mut Option<MultiPageChunkAgg>).add(wi) = Some(agg);
                    }
                });
                results.into_iter().map(Option::unwrap).collect()
            };

            // Merge per-chunk dictionaries & per-page buckets into `per_page`.
            let n_r = spec.rows.len();
            let n_c = spec.cols.len();
            let single_col_mode = n_c == 0;

            let mut global_row_keys: Vec<Vec<String>> = (0..n_r).map(|_| Vec::new()).collect();
            let mut global_row_hidden: Vec<Vec<bool>> = (0..n_r).map(|_| Vec::new()).collect();
            let mut global_row_key_maps: Vec<FxHashMap<String, u32>> =
                (0..n_r).map(|_| Default::default()).collect();
            let mut global_col_keys: Vec<Vec<String>> = (0..n_c).map(|_| Vec::new()).collect();
            let mut global_col_hidden: Vec<Vec<bool>> = (0..n_c).map(|_| Vec::new()).collect();
            let mut global_col_key_maps: Vec<FxHashMap<String, u32>> =
                (0..n_c).map(|_| Default::default()).collect();

            let mut global_row_paths: Vec<AxisPathId> = Vec::new();
            let mut global_row_path_map: FxHashMap<AxisPathId, u32> = Default::default();
            let mut global_row_is_hidden: Vec<bool> = Vec::new();
            let mut global_col_paths: Vec<AxisPathId> = Vec::new();
            let mut global_col_path_map: FxHashMap<AxisPathId, u32> = Default::default();
            let mut global_col_is_hidden: Vec<bool> = Vec::new();

            let mut merged_pages: Vec<PageLocalAgg> = (0..k_pages)
                .map(|_| PageLocalAgg {
                    col_first_empty: usize::MAX,
                    ..Default::default()
                })
                .collect();

            let mut remap_buf: Vec<u32> = Vec::with_capacity(n_r.max(n_c));
            for chunk in &mut chunks {
                if chunk.pages.is_empty() {
                    continue;
                }
                let row_key_remap: Vec<Vec<u32>> = (0..n_r)
                    .map(|d| {
                        let local_keys = std::mem::take(&mut chunk.row_keys[d]);
                        let local_hid = std::mem::take(&mut chunk.row_hidden[d]);
                        local_keys
                            .into_iter()
                            .enumerate()
                            .map(|(li, k)| {
                                if let Some(&gid) = global_row_key_maps[d].get(&k) {
                                    gid
                                } else {
                                    let gid = global_row_keys[d].len() as u32;
                                    global_row_keys[d].push(k.clone());
                                    if track_hidden_for_subtotals {
                                        global_row_hidden[d].push(local_hid[li]);
                                    }
                                    global_row_key_maps[d].insert(k, gid);
                                    gid
                                }
                            })
                            .collect()
                    })
                    .collect();
                let col_key_remap: Vec<Vec<u32>> = (0..n_c)
                    .map(|d| {
                        let local_keys = std::mem::take(&mut chunk.col_keys[d]);
                        let local_hid = std::mem::take(&mut chunk.col_hidden[d]);
                        local_keys
                            .into_iter()
                            .enumerate()
                            .map(|(li, k)| {
                                if let Some(&gid) = global_col_key_maps[d].get(&k) {
                                    gid
                                } else {
                                    let gid = global_col_keys[d].len() as u32;
                                    global_col_keys[d].push(k.clone());
                                    if track_hidden_for_subtotals {
                                        global_col_hidden[d].push(local_hid[li]);
                                    }
                                    global_col_key_maps[d].insert(k, gid);
                                    gid
                                }
                            })
                            .collect()
                    })
                    .collect();

                let local_r_to_global: Vec<u32> = match n_r {
                    0 => {
                        if global_row_is_hidden.is_empty() {
                            global_row_is_hidden.push(false);
                        }
                        vec![0]
                    }
                    1 => {
                        let n_g = global_row_keys[0].len();
                        if global_row_is_hidden.len() < n_g {
                            if track_hidden_for_subtotals {
                                global_row_is_hidden
                                    .extend_from_slice(&global_row_hidden[0][global_row_is_hidden.len()..n_g]);
                            } else {
                                global_row_is_hidden.resize(n_g, false);
                            }
                        }
                        row_key_remap[0].clone()
                    }
                    _ => std::mem::take(&mut chunk.row_paths)
                        .into_iter()
                        .map(|local_pid| {
                            remap_buf.clear();
                            for (d, &lid) in local_pid.as_slice().iter().enumerate() {
                                remap_buf.push(row_key_remap[d][lid as usize]);
                            }
                            let gpid = AxisPathId::from_slice(&remap_buf);
                            if let Some(&gr) = global_row_path_map.get(&gpid) {
                                gr
                            } else {
                                let gr = global_row_paths.len() as u32;
                                let is_hid = track_hidden_for_subtotals
                                    && gpid
                                        .as_slice()
                                        .iter()
                                        .enumerate()
                                        .any(|(d, &id)| global_row_hidden[d][id as usize]);
                                global_row_path_map.insert(gpid.clone(), gr);
                                global_row_paths.push(gpid);
                                global_row_is_hidden.push(is_hid);
                                gr
                            }
                        })
                        .collect(),
                };

                let local_c_to_global: Vec<u32> = match n_c {
                    0 => {
                        if global_col_is_hidden.is_empty() {
                            global_col_is_hidden.push(false);
                        }
                        vec![0]
                    }
                    1 => {
                        let n_g = global_col_keys[0].len();
                        if global_col_is_hidden.len() < n_g {
                            if track_hidden_for_subtotals {
                                global_col_is_hidden
                                    .extend_from_slice(&global_col_hidden[0][global_col_is_hidden.len()..n_g]);
                            } else {
                                global_col_is_hidden.resize(n_g, false);
                            }
                        }
                        col_key_remap[0].clone()
                    }
                    _ => std::mem::take(&mut chunk.col_paths)
                        .into_iter()
                        .map(|local_pid| {
                            remap_buf.clear();
                            for (d, &lid) in local_pid.as_slice().iter().enumerate() {
                                remap_buf.push(col_key_remap[d][lid as usize]);
                            }
                            let gpid = AxisPathId::from_slice(&remap_buf);
                            if let Some(&gc) = global_col_path_map.get(&gpid) {
                                gc
                            } else {
                                let gc = global_col_paths.len() as u32;
                                let is_hid = track_hidden_for_subtotals
                                    && gpid
                                        .as_slice()
                                        .iter()
                                        .enumerate()
                                        .any(|(d, &id)| global_col_hidden[d][id as usize]);
                                global_col_path_map.insert(gpid.clone(), gc);
                                global_col_paths.push(gpid);
                                global_col_is_hidden.push(is_hid);
                                gc
                            }
                        })
                        .collect(),
                };

                for (pidx, pagg) in std::mem::take(&mut chunk.pages) {
                    let dst = &mut merged_pages[pidx as usize];
                    dst.matched_row_count += pagg.matched_row_count;
                    if single_col_mode {
                        if pagg.col_first_empty < dst.col_first_empty {
                            dst.col_first_empty = pagg.col_first_empty;
                        }
                    } else {
                        for (lc, ord) in pagg.col_first {
                            let gc = local_c_to_global[lc as usize];
                            dst.col_first
                                .entry(gc)
                                .and_modify(|cur| {
                                    if ord < *cur {
                                        *cur = ord;
                                    }
                                })
                                .or_insert(ord);
                        }
                    }
                    for (lr, ord) in pagg.row_first {
                        let gr = local_r_to_global[lr as usize];
                        dst.row_first
                            .entry(gr)
                            .and_modify(|cur| {
                                if ord < *cur {
                                    *cur = ord;
                                }
                            })
                            .or_insert(ord);
                    }
                    let mut entries: Vec<(u64, CellBucket)> = pagg.buckets.into_iter().collect();
                    entries.sort_unstable_by_key(|(bkey, _)| *bkey);
                    for (bkey, bucket) in entries {
                        let gr = local_r_to_global[(bkey >> 32) as usize];
                        let gc = local_c_to_global[(bkey as u32) as usize];
                        let gbkey = ((gr as u64) << 32) | (gc as u64);
                        if let Some(existing) = dst.buckets.get_mut(&gbkey) {
                            merge_pivot_bucket(existing, &bucket);
                        } else {
                            dst.buckets.insert(gbkey, bucket);
                        }
                    }
                }
            }

            let n_gr = global_row_is_hidden.len();
            let n_gc = global_col_is_hidden.len();
            let decoded_rows: Vec<Vec<String>> = (0..n_gr)
                .map(|gr| match n_r {
                    0 => Vec::new(),
                    1 => vec![global_row_keys[0][gr].clone()],
                    _ => global_row_paths[gr]
                        .as_slice()
                        .iter()
                        .enumerate()
                        .map(|(d, &id)| global_row_keys[d][id as usize].clone())
                        .collect(),
                })
                .collect();
            let decoded_cols: Vec<Vec<String>> = (0..n_gc)
                .map(|gc| match n_c {
                    0 => Vec::new(),
                    1 => vec![global_col_keys[0][gc].clone()],
                    _ => global_col_paths[gc]
                        .as_slice()
                        .iter()
                        .enumerate()
                        .map(|(d, &id)| global_col_keys[d][id as usize].clone())
                        .collect(),
                })
                .collect();

            for (pidx, pagg) in merged_pages.into_iter().enumerate() {
                if pagg.buckets.is_empty() {
                    continue;
                }
                let out = &mut per_page[pidx];
                out.matched_row_count = pagg.matched_row_count;
                if single_col_mode {
                    if !track_hidden_for_subtotals || pagg.col_first_empty < usize::MAX {
                        out.col_first.insert(Vec::new(), pagg.col_first_empty);
                    }
                    let mut entries: Vec<(u32, CellBucket)> = pagg
                        .buckets
                        .into_iter()
                        .map(|(bkey, b)| ((bkey >> 32) as u32, b))
                        .collect();
                    entries.sort_unstable_by_key(|(gr, _)| *gr);
                    out.data.reserve(entries.len());
                    if track_hidden_for_subtotals {
                        out.unfiltered_data.reserve(entries.len());
                    }
                    for (gr, bucket) in entries {
                        if bucket.2 == 0 {
                            continue;
                        }
                        let rpath = decoded_rows[gr as usize].clone();
                        let ord = pagg.row_first.get(&gr).copied().unwrap_or(usize::MAX);
                        let is_hid = global_row_is_hidden[gr as usize];
                        if track_hidden_for_subtotals {
                            if is_hid {
                                out.unfiltered_data.push_unique(
                                    rpath,
                                    RowCols::Single(Vec::new(), bucket),
                                    usize::MAX,
                                    false,
                                );
                            } else {
                                out.unfiltered_data.push_unique(
                                    rpath.clone(),
                                    RowCols::Single(Vec::new(), bucket.clone()),
                                    usize::MAX,
                                    false,
                                );
                                out.data.push_unique(
                                    rpath,
                                    RowCols::Single(Vec::new(), bucket),
                                    ord,
                                    false,
                                );
                            }
                        } else {
                            out.data.push_unique(
                                rpath,
                                RowCols::Single(Vec::new(), bucket),
                                ord,
                                false,
                            );
                        }
                    }
                } else {
                    for (&gc, &ord) in &pagg.col_first {
                        if !global_col_is_hidden[gc as usize] && ord < usize::MAX {
                            out.col_first.insert(decoded_cols[gc as usize].clone(), ord);
                        }
                    }
                    let mut entries: Vec<(u64, CellBucket)> = pagg.buckets.into_iter().collect();
                    entries.sort_unstable_by_key(|(bkey, _)| *bkey);
                    let mut data_rid_of: FxHashMap<u32, usize> = Default::default();
                    let mut unfilt_rid_of: FxHashMap<u32, usize> = Default::default();
                    for (bkey, bucket) in entries {
                        let gr = (bkey >> 32) as u32;
                        let gc = bkey as u32;
                        let is_hid =
                            global_row_is_hidden[gr as usize] || global_col_is_hidden[gc as usize];
                        if track_hidden_for_subtotals {
                            let uid = *unfilt_rid_of.entry(gr).or_insert_with(|| {
                                let id = out.unfiltered_data.rows.len();
                                out.unfiltered_data.push_unique(
                                    decoded_rows[gr as usize].clone(),
                                    RowCols::Empty,
                                    usize::MAX,
                                    false,
                                );
                                id
                            });
                            if is_hid {
                                out.unfiltered_data.rows[uid]
                                    .1
                                    .insert_or_merge(decoded_cols[gc as usize].clone(), bucket);
                                continue;
                            }
                            out.unfiltered_data.rows[uid]
                                .1
                                .insert_or_merge(decoded_cols[gc as usize].clone(), bucket.clone());
                        }
                        let rid = *data_rid_of.entry(gr).or_insert_with(|| {
                            let id = out.data.rows.len();
                            let ord = pagg.row_first.get(&gr).copied().unwrap_or(usize::MAX);
                            out.data.push_unique(
                                decoded_rows[gr as usize].clone(),
                                RowCols::Empty,
                                ord,
                                false,
                            );
                            id
                        });
                        out.data.rows[rid]
                            .1
                            .insert_or_merge(decoded_cols[gc as usize].clone(), bucket);
                    }
                }
            }
        }
    }

    let need_page_col_items = page_keys
        .iter()
        .any(|k| crate::pivot::legacy_ambiguous(k));
    let page_col_items = need_page_col_items.then(|| {
        distinct_field_items_with_styles(source_sheet, styles, spec.source, page_col, &GroupBy::None)
    });
    let collect_members = || -> Result<_, PivotCapacityError> {
        use crate::pivot_empty_items::axis_members;
        Ok((
            axis_members(source_sheet, styles, spec.source, &spec.rows, &opts.row_ext, false)?,
            axis_members(source_sheet, styles, spec.source, &spec.cols, &opts.col_ext, true)?,
        ))
    };
    let (row_members, col_members) = match collect_members() {
        Ok(members) => members,
        Err(error) => return page_models.iter().map(|m| ComputedPivot::rejected(m, error)).collect(),
    };
    let shared = PreaggregatedShared {
        src_headers,
        date_cols,
        date_styles,
        page_col,
        page_col_items,
        row_members,
        col_members,
    };

    let n_fin_workers = if k_pages >= 4 {
        (k_pages / 2).min(data_pool::max_workers()).max(1)
    } else {
        1
    };
    if n_fin_workers <= 1 {
        page_models
            .iter()
            .zip(per_page)
            .map(|(m, pa)| {
                compute_table_with_preagg(
                    source_sheet,
                    styles,
                    m,
                    date_reference_day,
                    Some((&shared, pa)),
                    &[],
                )
            })
            .collect()
    } else {
        let mut inputs: Vec<Option<PreaggregatedPivot>> =
            per_page.into_iter().map(Some).collect();
        let mut outputs: Vec<Option<ComputedPivot>> = (0..k_pages).map(|_| None).collect();
        let next_idx = AtomicUsize::new(0);
        let in_ptr = inputs.as_mut_ptr() as usize;
        let out_ptr = outputs.as_mut_ptr() as usize;
        data_pool::run_parallel(n_fin_workers, |_| {
            crate::formula::with_date_system(date_system, || loop {
                let pi = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if pi >= k_pages {
                    break;
                }
                let pa = unsafe { (*(in_ptr as *mut Option<PreaggregatedPivot>).add(pi)).take().unwrap() };
                let computed = compute_table_with_preagg(
                    source_sheet,
                    styles,
                    &page_models[pi],
                    date_reference_day,
                    Some((&shared, pa)),
                    &[],
                );
                unsafe {
                    *(out_ptr as *mut Option<ComputedPivot>).add(pi) = Some(computed);
                }
            });
        });
        outputs.into_iter().map(Option::unwrap).collect()
    }
}

pub(crate) fn compute_table_inner(
    source_sheet: &Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
    cached_date: Option<f64>,
) -> ComputedPivot {
    if let Some(real) = crate::pivot_source::effective(source_sheet, styles, model) {
        return compute_table_with_preagg(&real.sheet, styles, &real.model, cached_date, None, &real.calc_members);
    }
    compute_table_with_preagg(source_sheet, styles, model, cached_date, None, &[])
}

fn compute_table_with_preagg(
    source_sheet: &Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
    cached_date: Option<f64>,
    preagg: Option<(&PreaggregatedShared, PreaggregatedPivot)>,
    calc_members: &[String],
) -> ComputedPivot {
    let mut result = try_compute_table_with_preagg(source_sheet, styles, model, cached_date, preagg, calc_members)
        .unwrap_or_else(|error| ComputedPivot::rejected(model, error));
    result.meta.source_formats = styles.map(|styles| crate::pivot_source::SourceFormats::capture(
        source_sheet, styles, crate::formula::current_date_system(),
    ));
    result
}

fn try_compute_table_with_preagg(
    source_sheet: &Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
    cached_date: Option<f64>,
    preagg: Option<(&PreaggregatedShared, PreaggregatedPivot)>,
    calc_members: &[String],
) -> Result<ComputedPivot, PivotCapacityError> {
    use PivotCapacityError::SheetBoundary;
    let (pre_shared, pre_data) = match preagg {
        Some((s, d)) => (Some(s), Some(d)),
        None => (None, None),
    };
    let spec = &model.spec;
    let opts = &model.options;
    let (r1, c1, r2, c2) = spec.source;
    let src_headers = match pre_shared {
        Some(s) => s.src_headers.clone(),
        None => source_field_names(source_sheet, spec.source),
    };
    let hdr = |col: u32| col.checked_sub(c1)
        .and_then(|i| src_headers.get(i as usize)).cloned().unwrap_or_else(|| col_label(col));

    let live_date_styles = if pre_shared.is_some() {
        None
    } else {
        styles.map(crate::pivot_field_filter::date::DateStyles::new)
    };

    // 预检引用到的筛选/行/列字段哪些列为日期格式列，避免把序列号原样展示给用户
    let date_cols: FxHashSet<u32> = if let Some(s) = pre_shared {
        s.date_cols.clone()
    } else {
        let mut dc: FxHashSet<u32> = FxHashSet::default();
        if let Some(ds) = &live_date_styles
            && ds.has_dates()
        {
            let mut check_col = |col: u32| {
                if !dc.contains(&col)
                    && is_date_formatted_col_with_ds(source_sheet, ds, spec.source, col)
                {
                    dc.insert(col);
                }
            };
            for f in &spec.filters {
                check_col(f.col);
            }
            for rf in &spec.rows {
                if rf.group == GroupBy::None {
                    check_col(rf.col);
                }
            }
            for cf in &spec.cols {
                if cf.group == GroupBy::None {
                    check_col(cf.col);
                }
            }
        }
        dc
    };
    let fmt_key = |col: u32, group: &GroupBy, raw: &str| -> String {
        fmt_pivot_key(date_cols.contains(&col), group, raw)
    };
    let fmt_row_key = |depth: usize, raw: &str| -> String {
        if let Some(custom) = opts
            .row_ext
            .get(depth)
            .and_then(|e| e.item_captions.get(raw))
            .filter(|s| !s.is_empty())
        {
            return custom.clone();
        }
        spec.rows
            .get(depth)
            .map_or_else(|| raw.to_string(), |rf| fmt_key(rf.col, &rf.group, raw))
    };
    let fmt_col_key = |depth: usize, raw: &str| -> String {
        if let Some(custom) = opts
            .col_ext
            .get(depth)
            .and_then(|e| e.item_captions.get(raw))
            .filter(|s| !s.is_empty())
        {
            return custom.clone();
        }
        spec.cols
            .get(depth)
            .map_or_else(|| raw.to_string(), |cf| fmt_key(cf.col, &cf.group, raw))
    };
    let row_hdr = |depth: usize| -> String {
        opts.row_ext
            .get(depth)
            .and_then(|e| e.custom_caption.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| hdr(spec.rows[depth].col))
    };
    let col_hdr = |depth: usize| -> String {
        opts.col_ext
            .get(depth)
            .and_then(|e| e.custom_caption.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| hdr(spec.cols[depth].col))
    };
    let grand_caption = opts
        .grand_total_caption
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("总计");
    let cell_label = |col: u32, group: &GroupBy, raw: &str| -> Value {
        if *group == GroupBy::None
            && crate::pivot::member_date(raw).is_none()
            && let Some(value) = typed_member_value(raw)
        {
            return value;
        }
        Value::text(fmt_key(col, group, raw))
    };
    let row_label = |depth: usize, raw: &str| {
        if let Some(custom) = opts
            .row_ext
            .get(depth)
            .and_then(|e| e.item_captions.get(raw))
            .filter(|s| !s.is_empty())
        {
            return Value::text(custom.as_str());
        }
        let field = &spec.rows[depth];
        cell_label(field.col, &field.group, raw)
    };
    let col_label_val = |depth: usize, raw: &str| {
        if let Some(custom) = opts
            .col_ext
            .get(depth)
            .and_then(|e| e.item_captions.get(raw))
            .filter(|s| !s.is_empty())
        {
            return Value::text(custom.as_str());
        }
        let field = &spec.cols[depth];
        cell_label(field.col, &field.group, raw)
    };

    // 解析计算字段（统一编译并支持前向引用拓扑排序，保持声明下标稳定不移位）
    let calc_plan = compile_calc_fields_plan(&opts.calc_fields, &src_headers, c1);
    let parsed_calc_fields = calc_plan.fields;
    let prev_calc_names = calc_plan.names;
    let src_to_calc_slot = calc_plan.src_to_slot;
    let calc_ref_cols = calc_plan.ref_cols;
    let calc_topo_deps = calc_plan.topo_deps;

    // 所有实际要输出的「值槽」：常规 ValueField + 计算字段
    let base_val_count = spec.values.len();
    let total_val_count = base_val_count + parsed_calc_fields.len();
    let has_calc_sums = !calc_ref_cols.is_empty();

    // 页筛选标题区（所有配置了 FilterField 的都显示，即使 keep 为空也显示 "(全部)" 以便点击下拉筛选！）
    let page_filters: Vec<(String, String)> = spec
        .filters
        .iter()
        .map(|f| {
            let selected_count = if f.keep.iter().any(|key| crate::pivot::legacy_ambiguous(key)) {
                let selected = f.keep.iter().map(String::as_str).collect::<HashSet<_>>();
                if let Some(s) = pre_shared
                    && s.page_col == f.col
                    && let Some(items) = &s.page_col_items
                {
                    items
                        .iter()
                        .filter(|item| member_is_selected(&item.key, &selected))
                        .count()
                } else {
                    distinct_field_items_with_styles(source_sheet, styles, spec.source, f.col, &GroupBy::None)
                        .iter()
                        .filter(|item| member_is_selected(&item.key, &selected))
                        .count()
                }
            } else {
                f.keep.len()
            };
            let label = if f.keep.is_empty() {
                "(全部)".to_string()
            } else if f.keep.len() == 1 && selected_count <= 1 {
                fmt_key(f.col, &GroupBy::None, &f.keep[0])
            } else {
                format!("(多项：{} 项)", selected_count)
            };
            (hdr(f.col), label)
        })
        .collect();

    // 预编译页筛选与非侵入式切片器筛选
    let mut compiled_page_filters: Vec<(u32, FxHashSet<&str>)> = spec
        .filters
        .iter()
        .filter(|f| !f.keep.is_empty())
        .map(|f| (f.col, f.keep.iter().map(String::as_str).collect()))
        .collect();
    for (&col, keep) in &opts.slicer_filters {
        if !keep.is_empty() && !spec.filters.iter().any(|f| f.col == col) {
            compiled_page_filters.push((col, keep.iter().map(String::as_str).collect()));
        }
    }

    // 预编译行/列各层隐藏项
    let date_system = crate::formula::current_date_system();
    let date_reference_day = opts.row_ext.iter().chain(&opts.col_ext)
        .any(|f| f.date_filter.is_some())
        .then(|| cached_date.unwrap_or_else(|| crate::pivot_field_filter::date::today(date_system)));
    let date_predicates: Vec<_> = spec.rows.iter().zip(&opts.row_ext)
        .chain(spec.cols.iter().zip(&opts.col_ext))
        .filter_map(|(axis, ext)| {
            let predicate = ext.date_filter?.prepare(date_system, date_reference_day?)?;
            Some((axis.col, predicate))
        })
        .collect();
    let date_styles = match pre_shared {
        Some(s) => s.date_styles.clone(),
        None => live_date_styles.or_else(|| model.last_meta.date_styles.clone()),
    };
    let row_hidden: Vec<MemberSelection<'_>> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.row_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();
    let col_hidden: Vec<MemberSelection<'_>> = spec
        .cols
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.col_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();

    // 聚合容器：row_path -> col_path -> (Vec<RichAcc>, Option<Vec<f64>> source-col sums)
    let mut extra_subtotal_aggs: Vec<Agg> = Vec::new();
    for ext in opts.row_ext.iter().chain(&opts.col_ext) {
        if let SubtotalMode::Custom(aggs) = ext.effective_subtotal_mode() {
            for a in aggs {
                if !extra_subtotal_aggs.contains(&a) {
                    extra_subtotal_aggs.push(a);
                }
            }
        }
    }
    type CellBucket = PivotCellBucket;
    let make_bucket = || -> CellBucket {
        let accs = spec
            .values
            .iter()
            .map(|vf| RichAcc::for_aggs(vf.agg, &extra_subtotal_aggs))
            .collect();
        let sums = if has_calc_sums {
            vec![CalcSumAcc::default(); calc_ref_cols.len()]
        } else {
            Vec::new()
        };
        (accs, sums, 0)
    };

    let mut data = RowStore::default();
    let track_hidden_for_subtotals = opts.subtotal_hidden_items
        && (row_hidden.iter().any(|h| !h.is_empty()) || col_hidden.iter().any(|h| !h.is_empty()));
    let mut unfiltered_data = RowStore::default();
    let mut col_first: FxHashMap<Vec<String>, usize> = Default::default();

    let first_row = r1.saturating_add(1);
    let source_row_count = if r2 >= first_row {
        (r2 - first_row + 1) as usize
    } else {
        0
    };
    let mut matched_row_count = 0usize;

    let merge_bucket = merge_pivot_bucket;

    if let Some(pa) = pre_data {
        data = pa.data;
        unfiltered_data = pa.unfiltered_data;
        col_first = pa.col_first;
        matched_row_count = pa.matched_row_count;
    } else {
        let scan_r2 = source_sheet
            .used_bounds()
            .map_or(r1, |(_, _, ur2, _)| ur2.min(r2));

        if first_row <= scan_r2 {
            #[cfg(test)]
            AGGREGATION_SCANS.set(AGGREGATION_SCANS.get() + 1);
        let p_lo = first_row / PAGE_ROWS;
        let p_hi = scan_r2 / PAGE_ROWS;
        let occupied_pages: Vec<(u32, &crate::store::Page)> = source_sheet
            .cells()
            .iter_pages_in(p_lo, p_hi)
            .map(|(pi, p)| (pi, p.as_ref()))
            .collect();

        if !occupied_pages.is_empty() {
            let ds_ref = date_styles.as_ref();
            let any_row_date = ds_ref.is_some_and(|ds| {
                ds.has_dates() && source_sheet.row_styles.span_style_ids().any(|sid| ds.contains(sid))
            });
            let col_is_fb_date = |col: u32| -> bool {
                ds_ref.is_some_and(|ds| {
                    ds.has_dates()
                        && ds.contains(source_sheet.col_styles.get(&col).copied().unwrap_or(0))
                })
            };

            let pf_fb_date: Vec<bool> = compiled_page_filters
                .iter()
                .map(|(c, _)| col_is_fb_date(*c))
                .collect();
            let dp_fb_date: Vec<bool> = date_predicates
                .iter()
                .map(|(c, _)| col_is_fb_date(*c))
                .collect();
            let row_fb_date: Vec<bool> = spec.rows.iter().map(|rf| col_is_fb_date(rf.col)).collect();
            let col_fb_date: Vec<bool> = spec.cols.iter().map(|cf| col_is_fb_date(cf.col)).collect();

            let row_fmt_date_col: Vec<bool> = spec
                .rows
                .iter()
                .map(|rf| date_cols.contains(&rf.col))
                .collect();
            let col_fmt_date_col: Vec<bool> = spec
                .cols
                .iter()
                .map(|cf| date_cols.contains(&cf.col))
                .collect();

            let run_pages = |pages: &[(u32, &crate::store::Page)]| -> PivotChunkAgg {
                crate::formula::with_date_system(date_system, || {
                    let mut pf_evals: Vec<PageFilterEval<'_>> = compiled_page_filters
                        .iter()
                        .map(|(fc, allowed)| PageFilterEval::new(*fc, allowed))
                        .collect();
                    let mut row_encs: Vec<AxisFieldEncoder<'_>> = spec
                        .rows
                        .iter()
                        .enumerate()
                        .map(|(i, rf)| {
                            AxisFieldEncoder::new(
                                rf.col,
                                &rf.group,
                                &row_hidden[i],
                                track_hidden_for_subtotals,
                                opts.row_ext.get(i),
                                row_fmt_date_col[i],
                            )
                        })
                        .collect();
                    let mut col_encs: Vec<AxisFieldEncoder<'_>> = spec
                        .cols
                        .iter()
                        .enumerate()
                        .map(|(i, cf)| {
                            AxisFieldEncoder::new(
                                cf.col,
                                &cf.group,
                                &col_hidden[i],
                                track_hidden_for_subtotals,
                                opts.col_ext.get(i),
                                col_fmt_date_col[i],
                            )
                        })
                        .collect();

                    let mut pf_dict_caches: Vec<[u8; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[0u8; crate::store::DICT_TEXT_TABLE_LEN]; pf_evals.len()];
                    let mut row_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; row_encs.len()];
                    let mut col_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
                        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; col_encs.len()];

                    let mut pf_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(pf_evals.len());
                    let mut pf_modes: Vec<PageDateMode> = Vec::with_capacity(pf_evals.len());
                    let mut dp_slabs: Vec<Option<&ColSlab>> =
                        Vec::with_capacity(date_predicates.len());
                    let mut dp_modes: Vec<PageDateMode> =
                        Vec::with_capacity(date_predicates.len());
                    let mut row_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(row_encs.len());
                    let mut row_modes: Vec<PageDateMode> = Vec::with_capacity(row_encs.len());
                    let mut row_empty_ids: Vec<u32> = Vec::with_capacity(row_encs.len());
                    let mut col_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(col_encs.len());
                    let mut col_modes: Vec<PageDateMode> = Vec::with_capacity(col_encs.len());
                    let mut col_empty_ids: Vec<u32> = Vec::with_capacity(col_encs.len());
                    let mut val_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(base_val_count);
                    let mut calc_slabs: Vec<Option<&ColSlab>> =
                        Vec::with_capacity(calc_ref_cols.len());

                    let mut rids_buf: Vec<u32> = vec![0u32; row_encs.len()];
                    let mut cids_buf: Vec<u32> = vec![0u32; col_encs.len()];

                    let mut row_path_to_idx: FxHashMap<AxisPathId, u32> = Default::default();
                    let mut row_paths: Vec<(AxisPathId, usize)> = Vec::new();
                    let mut row_first_single: Vec<usize> = Vec::new();
                    let mut row_first_empty: usize = usize::MAX;
                    let mut col_path_to_idx: FxHashMap<AxisPathId, u32> = Default::default();
                    let mut col_paths: Vec<(AxisPathId, usize)> = Vec::new();
                    let mut col_first_single: Vec<usize> = Vec::new();
                    let mut col_first_empty: usize = usize::MAX;
                    let single_col_mode = col_encs.is_empty();
                    let mut single_col_buckets: Vec<CellBucket> = Vec::new();
                    let mut buckets: FxHashMap<u64, CellBucket> = Default::default();
                    let mut chunk_matched = 0usize;

                    'page_loop: for &(pi, page) in pages {
                        let base = pi * PAGE_ROWS;
                        let lo = first_row.saturating_sub(base) as usize;
                        let hi = (scan_r2 - base).min(PAGE_ROWS - 1) as usize;
                        if lo > hi {
                            continue;
                        }

                        // 1. Compute exact non-empty row mask across c1..=c2 within [lo, hi].
                        let mut range_mask = [0u64; 4];
                        for w in (lo / 64)..=(hi / 64) {
                            let mut m = !0u64;
                            if w == lo / 64 {
                                m &= !0u64 << (lo % 64);
                            }
                            if w == hi / 64 && (hi % 64) < 63 {
                                m &= (1u64 << ((hi % 64) + 1)) - 1;
                            }
                            range_mask[w] = m;
                        }
                        let mut any_mask = [0u64; 4];
                        let accumulate_slab = |slab: &ColSlab, any_mask: &mut [u64; 4]| match slab {
                            ColSlab::Numbers(ns) => {
                                for w in 0..4 {
                                    any_mask[w] |= ns.present[w] & range_mask[w];
                                }
                            }
                            ColSlab::Values(vs) => {
                                for w in 0..4 {
                                    any_mask[w] |= vs.present[w] & range_mask[w];
                                }
                            }
                            ColSlab::Mixed(cs) => {
                                let pm = cs.row_mask();
                                for w in 0..4 {
                                    let mut rem = (pm[w] & range_mask[w]) & !any_mask[w];
                                    while rem != 0 {
                                        let tz = rem.trailing_zeros() as usize;
                                        rem &= rem - 1;
                                        let r_off = w * 64 + tz;
                                        if cs
                                            .value_ref(r_off)
                                            .is_some_and(|v| !matches!(v.as_ref(), Value::Empty))
                                        {
                                            any_mask[w] |= 1u64 << tz;
                                        }
                                    }
                                }
                            }
                        };
                        if c2.saturating_sub(c1) <= 64 {
                            for c in c1..=c2 {
                                if let Some(slab) = page.cols.get(c) {
                                    accumulate_slab(slab.as_ref(), &mut any_mask);
                                    if any_mask == range_mask {
                                        break;
                                    }
                                }
                            }
                        } else {
                            for (c, slab) in page.cols.iter_entries() {
                                if c >= c1 && c <= c2 {
                                    accumulate_slab(slab.as_ref(), &mut any_mask);
                                    if any_mask == range_mask {
                                        break;
                                    }
                                }
                            }
                        }
                        if any_mask == [0u64; 4] {
                            continue;
                        }

                        // 2. Prepare per-page filter/axis/value slab pointers & quick whole-page rejects.
                        pf_slabs.clear();
                        pf_modes.clear();
                        for (i, pf) in pf_evals.iter_mut().enumerate() {
                            let slab = page.cols.get(pf.col).map(Arc::as_ref);
                            if slab.is_none() {
                                if !pf.eval_empty() {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                pf_dict_caches[i][..dict.len()].fill(0);
                            }
                            pf_slabs.push(slab);
                            pf_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                pf.col,
                                pf_fb_date[i],
                            ));
                        }

                        dp_slabs.clear();
                        dp_modes.clear();
                        for (i, &(dp_col, _)) in date_predicates.iter().enumerate() {
                            let mode = resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                dp_col,
                                dp_fb_date[i],
                            );
                            if ds_ref.is_some() && matches!(mode, PageDateMode::AllFalse) {
                                continue 'page_loop;
                            }
                            let slab = page.cols.get(dp_col).map(Arc::as_ref);
                            if slab.is_none()
                                || matches!(slab, Some(ColSlab::Values(vs)) if vs.dict_text().is_some())
                            {
                                continue 'page_loop;
                            }
                            dp_slabs.push(slab);
                            dp_modes.push(mode);
                        }

                        row_slabs.clear();
                        row_modes.clear();
                        row_empty_ids.clear();
                        for (i, enc) in row_encs.iter_mut().enumerate() {
                            let slab = page.cols.get(enc.col).map(Arc::as_ref);
                            let mut eid = AxisFieldEncoder::UNSEEN;
                            if slab.is_none() {
                                eid = enc.encode_empty();
                                if eid == AxisFieldEncoder::REJECTED {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                row_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                            }
                            row_slabs.push(slab);
                            row_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                enc.col,
                                row_fb_date[i],
                            ));
                            row_empty_ids.push(eid);
                        }

                        col_slabs.clear();
                        col_modes.clear();
                        col_empty_ids.clear();
                        for (i, enc) in col_encs.iter_mut().enumerate() {
                            let slab = page.cols.get(enc.col).map(Arc::as_ref);
                            let mut eid = AxisFieldEncoder::UNSEEN;
                            if slab.is_none() {
                                eid = enc.encode_empty();
                                if eid == AxisFieldEncoder::REJECTED {
                                    continue 'page_loop;
                                }
                            } else if let Some(ColSlab::Values(vs)) = slab
                                && let Some((_, dict)) = vs.dict_text()
                            {
                                col_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                            }
                            col_slabs.push(slab);
                            col_modes.push(resolve_page_date_mode(
                                source_sheet,
                                ds_ref,
                                any_row_date,
                                pi,
                                enc.col,
                                col_fb_date[i],
                            ));
                            col_empty_ids.push(eid);
                        }

                        val_slabs.clear();
                        for vf in &spec.values {
                            val_slabs.push(page.cols.get(vf.col).map(Arc::as_ref));
                        }
                        if has_calc_sums {
                            calc_slabs.clear();
                            for &col in &calc_ref_cols {
                                calc_slabs.push(page.cols.get(col).map(Arc::as_ref));
                            }
                        }

                        // 3. Hot row loop over non-empty bits in this page.
                        for w in (lo / 64)..=(hi / 64) {
                            let mut bits = any_mask[w];
                            'row_loop: while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                let abs_row = base + r_off as u32;
                                let bit_w = r_off / 64;
                                let bit_m = 1u64 << (r_off % 64);

                                // 3a. Page filters
                                for i in 0..pf_evals.len() {
                                    let Some(slab) = pf_slabs[i] else {
                                        continue;
                                    };
                                    let pass = match slab {
                                        ColSlab::Values(vs) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = pf_dict_caches[i][code];
                                                if cached != 0 {
                                                    cached == 1
                                                } else {
                                                    let ok = pf_evals[i].eval_val(&dict[code], false);
                                                    pf_dict_caches[i][code] = if ok { 1 } else { 2 };
                                                    ok
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match pf_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(
                                                                |ds| {
                                                                    ds.contains(source_sheet.style_of(
                                                                        abs_row,
                                                                        pf_evals[i].col,
                                                                    ))
                                                                },
                                                            ),
                                                        };
                                                        pf_evals[i].eval_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match pf_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref
                                                                    .is_some_and(|ds| {
                                                                        ds.contains(
                                                                            source_sheet.style_of(
                                                                                abs_row,
                                                                                pf_evals[i].col,
                                                                            ),
                                                                        )
                                                                    }),
                                                            };
                                                        pf_evals[i].eval_val(v, is_d)
                                                    }
                                                    _ => pf_evals[i].eval_empty(),
                                                }
                                            } else {
                                                pf_evals[i].eval_empty()
                                            }
                                        }
                                        ColSlab::Numbers(ns) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match pf_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                pf_evals[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                pf_evals[i].eval_num(ns.get_present(r_off), is_d)
                                            } else {
                                                pf_evals[i].eval_empty()
                                            }
                                        }
                                        ColSlab::Mixed(cs) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match pf_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                pf_evals[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                pf_evals[i].eval_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match pf_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    pf_evals[i].col,
                                                                ))
                                                            }),
                                                    };
                                                pf_evals[i].eval_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match pf_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    pf_evals[i].col,
                                                                ))
                                                            }),
                                                    };
                                                pf_evals[i].eval_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => pf_evals[i].eval_empty(),
                                        },
                                    };
                                    if !pass {
                                        continue 'row_loop;
                                    }
                                }

                                // 3b. Date predicates
                                for (i, &(dp_col, filter)) in date_predicates.iter().enumerate() {
                                    if let Some(ds) = ds_ref
                                        && matches!(dp_modes[i], PageDateMode::PerRow)
                                        && !ds.contains(source_sheet.style_of(abs_row, dp_col))
                                    {
                                        continue 'row_loop;
                                    }
                                    let num_opt = match dp_slabs[i].unwrap() {
                                        ColSlab::Numbers(ns) => {
                                            ((ns.present[bit_w] & bit_m) != 0)
                                                .then(|| ns.get_present(r_off))
                                        }
                                        ColSlab::Values(vs) => {
                                            if (vs.present[bit_w] & bit_m) != 0 {
                                                vs.get_f64(r_off)
                                            } else {
                                                None
                                            }
                                        }
                                        ColSlab::Mixed(cs) => cs.get_f64(r_off),
                                    };
                                    let Some(n) = num_opt else {
                                        continue 'row_loop;
                                    };
                                    if !filter.matches(&Value::Number(n), date_system) {
                                        continue 'row_loop;
                                    }
                                }

                                // 3c. Row axis fields -> dense IDs
                                let mut hidden_by_manual = false;
                                for i in 0..row_encs.len() {
                                    let id = match row_slabs[i] {
                                        None => row_empty_ids[i],
                                        Some(ColSlab::Values(vs)) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = row_dict_caches[i][code];
                                                if cached != AxisFieldEncoder::UNSEEN {
                                                    cached
                                                } else {
                                                    let id =
                                                        row_encs[i].encode_val(&dict[code], false);
                                                    row_dict_caches[i][code] = id;
                                                    id
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match row_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(
                                                                |ds| {
                                                                    ds.contains(source_sheet.style_of(
                                                                        abs_row,
                                                                        row_encs[i].col,
                                                                    ))
                                                                },
                                                            ),
                                                        };
                                                        row_encs[i].encode_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match row_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref
                                                                    .is_some_and(|ds| {
                                                                        ds.contains(
                                                                            source_sheet.style_of(
                                                                                abs_row,
                                                                                row_encs[i].col,
                                                                            ),
                                                                        )
                                                                    }),
                                                            };
                                                        row_encs[i].encode_val(v, is_d)
                                                    }
                                                    _ => row_encs[i].encode_empty(),
                                                }
                                            } else {
                                                row_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Numbers(ns)) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match row_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                row_encs[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                row_encs[i].encode_num(ns.get_present(r_off), is_d)
                                            } else {
                                                row_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match row_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                row_encs[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                row_encs[i].encode_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match row_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    row_encs[i].col,
                                                                ))
                                                            }),
                                                    };
                                                row_encs[i].encode_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match row_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    row_encs[i].col,
                                                                ))
                                                            }),
                                                    };
                                                row_encs[i].encode_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => row_encs[i].encode_empty(),
                                        },
                                    };
                                    if id == AxisFieldEncoder::REJECTED {
                                        continue 'row_loop;
                                    }
                                    if track_hidden_for_subtotals
                                        && row_encs[i].hidden_flags[id as usize]
                                    {
                                        hidden_by_manual = true;
                                    }
                                    rids_buf[i] = id;
                                }

                                // 3d. Col axis fields -> dense IDs
                                for i in 0..col_encs.len() {
                                    let id = match col_slabs[i] {
                                        None => col_empty_ids[i],
                                        Some(ColSlab::Values(vs)) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                let code = if r_off < codes.len() {
                                                    codes[r_off] as usize
                                                } else {
                                                    0
                                                };
                                                let cached = col_dict_caches[i][code];
                                                if cached != AxisFieldEncoder::UNSEEN {
                                                    cached
                                                } else {
                                                    let id =
                                                        col_encs[i].encode_val(&dict[code], false);
                                                    col_dict_caches[i][code] = id;
                                                    id
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                match vs.get_view(r_off) {
                                                    Some(crate::store::CellView::Number(n)) => {
                                                        let is_d = match col_modes[i] {
                                                            PageDateMode::AllFalse => false,
                                                            PageDateMode::AllTrue => true,
                                                            PageDateMode::PerRow => ds_ref.is_some_and(
                                                                |ds| {
                                                                    ds.contains(source_sheet.style_of(
                                                                        abs_row,
                                                                        col_encs[i].col,
                                                                    ))
                                                                },
                                                            ),
                                                        };
                                                        col_encs[i].encode_num(n, is_d)
                                                    }
                                                    Some(crate::store::CellView::Value(v)) => {
                                                        let is_d = matches!(v, Value::Number(_))
                                                            && match col_modes[i] {
                                                                PageDateMode::AllFalse => false,
                                                                PageDateMode::AllTrue => true,
                                                                PageDateMode::PerRow => ds_ref
                                                                    .is_some_and(|ds| {
                                                                        ds.contains(
                                                                            source_sheet.style_of(
                                                                                abs_row,
                                                                                col_encs[i].col,
                                                                            ),
                                                                        )
                                                                    }),
                                                            };
                                                        col_encs[i].encode_val(v, is_d)
                                                    }
                                                    _ => col_encs[i].encode_empty(),
                                                }
                                            } else {
                                                col_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Numbers(ns)) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                let is_d = match col_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                col_encs[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                col_encs[i].encode_num(ns.get_present(r_off), is_d)
                                            } else {
                                                col_encs[i].encode_empty()
                                            }
                                        }
                                        Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                            Some(crate::store::CellView::Number(n))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Number(n),
                                                ..
                                            }) => {
                                                let is_d = match col_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(
                                                        |ds| {
                                                            ds.contains(source_sheet.style_of(
                                                                abs_row,
                                                                col_encs[i].col,
                                                            ))
                                                        },
                                                    ),
                                                };
                                                col_encs[i].encode_num(n, is_d)
                                            }
                                            Some(crate::store::CellView::Value(val))
                                            | Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Value(val),
                                                ..
                                            }) => {
                                                let is_d = matches!(val, Value::Number(_))
                                                    && match col_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    col_encs[i].col,
                                                                ))
                                                            }),
                                                    };
                                                col_encs[i].encode_val(val, is_d)
                                            }
                                            Some(crate::store::CellView::Cell(cell)) => {
                                                let is_d = matches!(cell.value, Value::Number(_))
                                                    && match col_modes[i] {
                                                        PageDateMode::AllFalse => false,
                                                        PageDateMode::AllTrue => true,
                                                        PageDateMode::PerRow => ds_ref
                                                            .is_some_and(|ds| {
                                                                ds.contains(source_sheet.style_of(
                                                                    abs_row,
                                                                    col_encs[i].col,
                                                                ))
                                                            }),
                                                    };
                                                col_encs[i].encode_val(&cell.value, is_d)
                                            }
                                            Some(crate::store::CellView::Shared {
                                                value: crate::store::SharedCellValue::Empty,
                                                ..
                                            })
                                            | None => col_encs[i].encode_empty(),
                                        },
                                    };
                                    if id == AxisFieldEncoder::REJECTED {
                                        continue 'row_loop;
                                    }
                                    if track_hidden_for_subtotals
                                        && col_encs[i].hidden_flags[id as usize]
                                    {
                                        hidden_by_manual = true;
                                    }
                                    cids_buf[i] = id;
                                }

                                // 3e. Row matched! Resolve compact row_idx & col_idx and accumulate bucket.
                                if !hidden_by_manual {
                                    chunk_matched += 1;
                                }
                                let row_ord = if hidden_by_manual {
                                    usize::MAX
                                } else {
                                    abs_row as usize
                                };

                                let r_idx: u32 = match row_encs.len() {
                                    0 => {
                                        if row_ord < row_first_empty {
                                            row_first_empty = row_ord;
                                        }
                                        0
                                    }
                                    1 => {
                                        let id0 = rids_buf[0];
                                        let u = id0 as usize;
                                        if u >= row_first_single.len() {
                                            row_first_single.resize(u + 1, usize::MAX);
                                        }
                                        if row_ord < row_first_single[u] {
                                            row_first_single[u] = row_ord;
                                        }
                                        id0
                                    }
                                    _ => {
                                        let pid = AxisPathId::from_slice(&rids_buf);
                                        if let Some(&idx) = row_path_to_idx.get(&pid) {
                                            if row_ord < row_paths[idx as usize].1 {
                                                row_paths[idx as usize].1 = row_ord;
                                            }
                                            idx
                                        } else {
                                            let idx = row_paths.len() as u32;
                                            row_paths.push((pid.clone(), row_ord));
                                            row_path_to_idx.insert(pid, idx);
                                            idx
                                        }
                                    }
                                };

                                let c_idx: u32 = match col_encs.len() {
                                    0 => {
                                        if row_ord < col_first_empty {
                                            col_first_empty = row_ord;
                                        }
                                        0
                                    }
                                    1 => {
                                        let id0 = cids_buf[0];
                                        let u = id0 as usize;
                                        if u >= col_first_single.len() {
                                            col_first_single.resize(u + 1, usize::MAX);
                                        }
                                        if row_ord < col_first_single[u] {
                                            col_first_single[u] = row_ord;
                                        }
                                        id0
                                    }
                                    _ => {
                                        let pid = AxisPathId::from_slice(&cids_buf);
                                        if let Some(&idx) = col_path_to_idx.get(&pid) {
                                            if row_ord < col_paths[idx as usize].1 {
                                                col_paths[idx as usize].1 = row_ord;
                                            }
                                            idx
                                        } else {
                                            let idx = col_paths.len() as u32;
                                            col_paths.push((pid.clone(), row_ord));
                                            col_path_to_idx.insert(pid, idx);
                                            idx
                                        }
                                    }
                                };

                                let bucket: &mut CellBucket = if single_col_mode {
                                    let u = r_idx as usize;
                                    if u >= single_col_buckets.len() {
                                        single_col_buckets.resize_with(u + 1, make_bucket);
                                    }
                                    &mut single_col_buckets[u]
                                } else {
                                    let bkey = ((r_idx as u64) << 32) | (c_idx as u64);
                                    buckets.entry(bkey).or_insert_with(make_bucket)
                                };
                                bucket.2 += 1;

                                for vi in 0..base_val_count {
                                    let Some(slab) = val_slabs[vi] else {
                                        continue;
                                    };
                                    match slab {
                                        ColSlab::Numbers(ns) => {
                                            if (ns.present[bit_w] & bit_m) != 0 {
                                                bucket.0[vi].push_number(ns.get_present(r_off));
                                            }
                                        }
                                        ColSlab::Values(vs) => {
                                            if let Some((codes, dict)) = vs.dict_text() {
                                                if r_off < codes.len() {
                                                    let code = codes[r_off] as usize;
                                                    if code != 0 {
                                                        bucket.0[vi].push(Some(&dict[code]));
                                                    }
                                                }
                                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                                if let Some(v) = vs.get_val_cow(r_off) {
                                                    bucket.0[vi].push(Some(v.as_ref()));
                                                }
                                            }
                                        }
                                        ColSlab::Mixed(cs) => {
                                            if let Some(val) = cs.value_ref(r_off) {
                                                bucket.0[vi].push(Some(val.as_ref()));
                                            }
                                        }
                                    }
                                }

                                if has_calc_sums {
                                    for ci in 0..calc_slabs.len() {
                                        let Some(slab) = calc_slabs[ci] else {
                                            continue;
                                        };
                                        match slab {
                                            ColSlab::Numbers(ns) => {
                                                if (ns.present[bit_w] & bit_m) != 0 {
                                                    bucket.1[ci].push_num(ns.get_present(r_off));
                                                }
                                            }
                                            ColSlab::Values(vs) => {
                                                if vs.dict_text().is_none()
                                                    && (vs.present[bit_w] & bit_m) != 0
                                                {
                                                    match vs.get_view(r_off) {
                                                        Some(crate::store::CellView::Number(n))
                                                        | Some(crate::store::CellView::Shared {
                                                            value: crate::store::SharedCellValue::Number(n),
                                                            ..
                                                        }) => {
                                                            bucket.1[ci].push_num(n);
                                                        }
                                                        Some(crate::store::CellView::Value(v))
                                                        | Some(crate::store::CellView::Shared {
                                                            value: crate::store::SharedCellValue::Value(v),
                                                            ..
                                                        }) => {
                                                            bucket.1[ci].push_val(v);
                                                        }
                                                        Some(crate::store::CellView::Cell(c)) => {
                                                            bucket.1[ci].push_val(&c.value);
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            ColSlab::Mixed(cs) => {
                                                if let Some(val) = cs.value_ref(r_off) {
                                                    bucket.1[ci].push_val(val.as_ref());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let mut row_keys_out = Vec::with_capacity(row_encs.len());
                    let mut row_hidden_out = Vec::with_capacity(row_encs.len());
                    for e in row_encs {
                        row_keys_out.push(e.keys);
                        row_hidden_out.push(e.hidden_flags);
                    }
                    let mut col_keys_out = Vec::with_capacity(col_encs.len());
                    let mut col_hidden_out = Vec::with_capacity(col_encs.len());
                    for e in col_encs {
                        col_keys_out.push(e.keys);
                        col_hidden_out.push(e.hidden_flags);
                    }
                    PivotChunkAgg {
                        row_keys: row_keys_out,
                        row_hidden: row_hidden_out,
                        col_keys: col_keys_out,
                        col_hidden: col_hidden_out,
                        row_paths,
                        row_first_single,
                        row_first_empty,
                        col_paths,
                        col_first_single,
                        col_first_empty,
                        single_col_buckets,
                        buckets,
                        matched_row_count: chunk_matched,
                    }
                })
            };

            let n_pages = occupied_pages.len();
            let n_workers = if n_pages >= 32 {
                (n_pages / 16).min(data_pool::max_workers()).max(1)
            } else {
                1
            };

            let mut chunks: Vec<PivotChunkAgg> = if n_workers <= 1 {
                vec![run_pages(&occupied_pages)]
            } else {
                let mut results: Vec<Option<PivotChunkAgg>> =
                    (0..n_workers).map(|_| None).collect();
                let chunk_sz = n_pages.div_ceil(n_workers);
                let next_idx = AtomicUsize::new(0);
                let res_ptr = results.as_mut_ptr() as usize;
                let pages_slice = occupied_pages.as_slice();
                data_pool::run_parallel(n_workers, |_| {
                    loop {
                        let wi = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if wi >= n_workers {
                            break;
                        }
                        let start = wi * chunk_sz;
                        let end = (start + chunk_sz).min(n_pages);
                        let agg = if start < end {
                            run_pages(&pages_slice[start..end])
                        } else {
                            run_pages(&[])
                        };
                        unsafe {
                            *(res_ptr as *mut Option<PivotChunkAgg>).add(wi) = Some(agg);
                        }
                    }
                });
                results.into_iter().map(Option::unwrap).collect()
            };

            // Merge parallel chunks in strictly ascending page order using compact integer tuple IDs,
            // decoding each unique global row/col display path into `Vec<String>` ONCE at the end.
            let single_col_mode = spec.cols.is_empty();
            let n_r = spec.rows.len();
            let n_c = spec.cols.len();
            let non_empty_indices: Vec<usize> = chunks
                .iter()
                .enumerate()
                .filter_map(|(ci, c)| {
                    let empty = if single_col_mode {
                        c.single_col_buckets.is_empty()
                    } else {
                        c.buckets.is_empty()
                    };
                    (!empty).then_some(ci)
                })
                .collect();
            for c in &chunks {
                matched_row_count += c.matched_row_count;
            }

            if !non_empty_indices.is_empty() {
                // 1. Unify per-level key dictionaries across chunks (moving first non-empty chunk's keys).
                let first_ci = non_empty_indices[0];
                let mut global_row_keys: Vec<Vec<String>> =
                    std::mem::take(&mut chunks[first_ci].row_keys);
                let mut global_row_hidden: Vec<Vec<bool>> =
                    std::mem::take(&mut chunks[first_ci].row_hidden);
                let mut global_col_keys: Vec<Vec<String>> =
                    std::mem::take(&mut chunks[first_ci].col_keys);
                let mut global_col_hidden: Vec<Vec<bool>> =
                    std::mem::take(&mut chunks[first_ci].col_hidden);

                let mut global_row_key_maps: Vec<FxHashMap<String, u32>> = if non_empty_indices.len() > 1 {
                    global_row_keys
                        .iter()
                        .map(|keys| {
                            let mut m: FxHashMap<String, u32> =
                                FxHashMap::with_capacity_and_hasher(keys.len(), Default::default());
                            for (id, k) in keys.iter().enumerate() {
                                m.insert(k.clone(), id as u32);
                            }
                            m
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let mut global_col_key_maps: Vec<FxHashMap<String, u32>> = if non_empty_indices.len() > 1 {
                    global_col_keys
                        .iter()
                        .map(|keys| {
                            let mut m: FxHashMap<String, u32> =
                                FxHashMap::with_capacity_and_hasher(keys.len(), Default::default());
                            for (id, k) in keys.iter().enumerate() {
                                m.insert(k.clone(), id as u32);
                            }
                            m
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                // 2. Integer-ID global row/col tables and merged buckets.
                let mut global_row_paths: Vec<AxisPathId> = Vec::new();
                let mut global_row_path_map: FxHashMap<AxisPathId, u32> = Default::default();
                let mut global_row_first: Vec<usize> = Vec::new();
                let mut global_row_is_hidden: Vec<bool> = Vec::new();

                let mut global_col_paths: Vec<AxisPathId> = Vec::new();
                let mut global_col_path_map: FxHashMap<AxisPathId, u32> = Default::default();
                let mut global_col_first: Vec<usize> = Vec::new();
                let mut global_col_is_hidden: Vec<bool> = Vec::new();

                let mut global_single_col: Vec<CellBucket> = Vec::new();
                let mut global_buckets: FxHashMap<u64, CellBucket> = Default::default();

                // Seed directly from chunk `first_ci` (zero key remapping!).
                {
                    let c0 = &mut chunks[first_ci];
                    match n_r {
                        0 => {
                            global_row_first.push(c0.row_first_empty);
                            global_row_is_hidden.push(false);
                        }
                        1 => {
                            let n0 = global_row_keys[0].len();
                            global_row_first = std::mem::take(&mut c0.row_first_single);
                            global_row_first.resize(n0, usize::MAX);
                            global_row_is_hidden = if track_hidden_for_subtotals {
                                global_row_hidden[0].clone()
                            } else {
                                vec![false; n0]
                            };
                        }
                        _ => {
                            let n0 = c0.row_paths.len();
                            global_row_paths.reserve(n0);
                            global_row_first.reserve(n0);
                            global_row_is_hidden.reserve(n0);
                            if non_empty_indices.len() > 1 {
                                global_row_path_map.reserve(n0);
                            }
                            for (idx, (pid, ord)) in std::mem::take(&mut c0.row_paths).into_iter().enumerate() {
                                let is_hid = track_hidden_for_subtotals
                                    && pid
                                        .as_slice()
                                        .iter()
                                        .enumerate()
                                        .any(|(d, &id)| global_row_hidden[d][id as usize]);
                                if non_empty_indices.len() > 1 {
                                    global_row_path_map.insert(pid.clone(), idx as u32);
                                }
                                global_row_paths.push(pid);
                                global_row_first.push(ord);
                                global_row_is_hidden.push(is_hid);
                            }
                        }
                    }
                    match n_c {
                        0 => {
                            global_col_first.push(c0.col_first_empty);
                            global_col_is_hidden.push(false);
                        }
                        1 => {
                            let n0 = global_col_keys[0].len();
                            global_col_first = std::mem::take(&mut c0.col_first_single);
                            global_col_first.resize(n0, usize::MAX);
                            global_col_is_hidden = if track_hidden_for_subtotals {
                                global_col_hidden[0].clone()
                            } else {
                                vec![false; n0]
                            };
                        }
                        _ => {
                            let n0 = c0.col_paths.len();
                            global_col_paths.reserve(n0);
                            global_col_first.reserve(n0);
                            global_col_is_hidden.reserve(n0);
                            if non_empty_indices.len() > 1 {
                                global_col_path_map.reserve(n0);
                            }
                            for (idx, (pid, ord)) in std::mem::take(&mut c0.col_paths).into_iter().enumerate() {
                                let is_hid = track_hidden_for_subtotals
                                    && pid
                                        .as_slice()
                                        .iter()
                                        .enumerate()
                                        .any(|(d, &id)| global_col_hidden[d][id as usize]);
                                if non_empty_indices.len() > 1 {
                                    global_col_path_map.insert(pid.clone(), idx as u32);
                                }
                                global_col_paths.push(pid);
                                global_col_first.push(ord);
                                global_col_is_hidden.push(is_hid);
                            }
                        }
                    }
                    if single_col_mode {
                        global_single_col = std::mem::take(&mut c0.single_col_buckets);
                    } else {
                        global_buckets = std::mem::take(&mut c0.buckets);
                    }
                }

                // Merge remaining chunks purely by integer IDs!
                let mut remap_buf: Vec<u32> = Vec::with_capacity(n_r.max(n_c));
                for &ci in &non_empty_indices[1..] {
                    let chunk = &mut chunks[ci];
                    // Remap per-level row keys -> global u32 IDs
                    let row_key_remap: Vec<Vec<u32>> = (0..n_r)
                        .map(|d| {
                            let local_keys = std::mem::take(&mut chunk.row_keys[d]);
                            let local_hid = std::mem::take(&mut chunk.row_hidden[d]);
                            let g_keys = &mut global_row_keys[d];
                            let g_hid = &mut global_row_hidden[d];
                            let g_map = &mut global_row_key_maps[d];
                            local_keys
                                .into_iter()
                                .enumerate()
                                .map(|(li, k)| {
                                    if let Some(&gid) = g_map.get(&k) {
                                        gid
                                    } else {
                                        let gid = g_keys.len() as u32;
                                        g_keys.push(k.clone());
                                        if track_hidden_for_subtotals {
                                            g_hid.push(local_hid[li]);
                                        }
                                        g_map.insert(k, gid);
                                        gid
                                    }
                                })
                                .collect()
                        })
                        .collect();
                    // Remap per-level col keys -> global u32 IDs
                    let col_key_remap: Vec<Vec<u32>> = (0..n_c)
                        .map(|d| {
                            let local_keys = std::mem::take(&mut chunk.col_keys[d]);
                            let local_hid = std::mem::take(&mut chunk.col_hidden[d]);
                            let g_keys = &mut global_col_keys[d];
                            let g_hid = &mut global_col_hidden[d];
                            let g_map = &mut global_col_key_maps[d];
                            local_keys
                                .into_iter()
                                .enumerate()
                                .map(|(li, k)| {
                                    if let Some(&gid) = g_map.get(&k) {
                                        gid
                                    } else {
                                        let gid = g_keys.len() as u32;
                                        g_keys.push(k.clone());
                                        if track_hidden_for_subtotals {
                                            g_hid.push(local_hid[li]);
                                        }
                                        g_map.insert(k, gid);
                                        gid
                                    }
                                })
                                .collect()
                        })
                        .collect();

                    // Build local_r_idx -> global_r_idx
                    let local_r_to_global: Vec<u32> = match n_r {
                        0 => {
                            global_row_first[0] = global_row_first[0].min(chunk.row_first_empty);
                            vec![0]
                        }
                        1 => {
                            let new_len = global_row_keys[0].len();
                            if global_row_first.len() < new_len {
                                global_row_first.resize(new_len, usize::MAX);
                                if track_hidden_for_subtotals {
                                    global_row_is_hidden.resize(new_len, false);
                                    for i in 0..new_len {
                                        global_row_is_hidden[i] = global_row_hidden[0][i];
                                    }
                                } else {
                                    global_row_is_hidden.resize(new_len, false);
                                }
                            }
                            for (li, &gid) in row_key_remap[0].iter().enumerate() {
                                let ord = chunk.row_first_single.get(li).copied().unwrap_or(usize::MAX);
                                if ord < global_row_first[gid as usize] {
                                    global_row_first[gid as usize] = ord;
                                }
                            }
                            row_key_remap[0].clone()
                        }
                        _ => {
                            let lpaths = std::mem::take(&mut chunk.row_paths);
                            let mut map_out = Vec::with_capacity(lpaths.len());
                            for (pid, ord) in lpaths {
                                remap_buf.clear();
                                for (d, &lid) in pid.as_slice().iter().enumerate() {
                                    remap_buf.push(row_key_remap[d][lid as usize]);
                                }
                                let gpid = AxisPathId::from_slice(&remap_buf);
                                let gid = if let Some(&existing) = global_row_path_map.get(&gpid) {
                                    if ord < global_row_first[existing as usize] {
                                        global_row_first[existing as usize] = ord;
                                    }
                                    existing
                                } else {
                                    let idx = global_row_paths.len() as u32;
                                    let is_hid = track_hidden_for_subtotals
                                        && remap_buf
                                            .iter()
                                            .enumerate()
                                            .any(|(d, &id)| global_row_hidden[d][id as usize]);
                                    global_row_path_map.insert(gpid.clone(), idx);
                                    global_row_paths.push(gpid);
                                    global_row_first.push(ord);
                                    global_row_is_hidden.push(is_hid);
                                    idx
                                };
                                map_out.push(gid);
                            }
                            map_out
                        }
                    };

                    if single_col_mode {
                        global_col_first[0] = global_col_first[0].min(chunk.col_first_empty);
                        let new_r_len = global_row_first.len();
                        if global_single_col.len() < new_r_len {
                            global_single_col.resize_with(new_r_len, make_bucket);
                        }
                        for (r_idx, bucket) in
                            std::mem::take(&mut chunk.single_col_buckets).into_iter().enumerate()
                        {
                            if bucket.2 == 0 {
                                continue;
                            }
                            let gr = local_r_to_global[r_idx] as usize;
                            if global_single_col[gr].2 == 0 {
                                global_single_col[gr] = bucket;
                            } else {
                                merge_bucket(&mut global_single_col[gr], &bucket);
                            }
                        }
                        continue;
                    }

                    // Build local_c_idx -> global_c_idx
                    let local_c_to_global: Vec<u32> = match n_c {
                        0 => {
                            global_col_first[0] = global_col_first[0].min(chunk.col_first_empty);
                            vec![0]
                        }
                        1 => {
                            let new_len = global_col_keys[0].len();
                            if global_col_first.len() < new_len {
                                global_col_first.resize(new_len, usize::MAX);
                                if track_hidden_for_subtotals {
                                    global_col_is_hidden.resize(new_len, false);
                                    for i in 0..new_len {
                                        global_col_is_hidden[i] = global_col_hidden[0][i];
                                    }
                                } else {
                                    global_col_is_hidden.resize(new_len, false);
                                }
                            }
                            for (li, &gid) in col_key_remap[0].iter().enumerate() {
                                let ord = chunk.col_first_single.get(li).copied().unwrap_or(usize::MAX);
                                if ord < global_col_first[gid as usize] {
                                    global_col_first[gid as usize] = ord;
                                }
                            }
                            col_key_remap[0].clone()
                        }
                        _ => {
                            let lpaths = std::mem::take(&mut chunk.col_paths);
                            let mut map_out = Vec::with_capacity(lpaths.len());
                            for (pid, ord) in lpaths {
                                remap_buf.clear();
                                for (d, &lid) in pid.as_slice().iter().enumerate() {
                                    remap_buf.push(col_key_remap[d][lid as usize]);
                                }
                                let gpid = AxisPathId::from_slice(&remap_buf);
                                let gid = if let Some(&existing) = global_col_path_map.get(&gpid) {
                                    if ord < global_col_first[existing as usize] {
                                        global_col_first[existing as usize] = ord;
                                    }
                                    existing
                                } else {
                                    let idx = global_col_paths.len() as u32;
                                    let is_hid = track_hidden_for_subtotals
                                        && remap_buf
                                            .iter()
                                            .enumerate()
                                            .any(|(d, &id)| global_col_hidden[d][id as usize]);
                                    global_col_path_map.insert(gpid.clone(), idx);
                                    global_col_paths.push(gpid);
                                    global_col_first.push(ord);
                                    global_col_is_hidden.push(is_hid);
                                    idx
                                };
                                map_out.push(gid);
                            }
                            map_out
                        }
                    };

                    let mut chunk_entries: Vec<(u64, CellBucket)> =
                        std::mem::take(&mut chunk.buckets).into_iter().collect();
                    chunk_entries.sort_unstable_by_key(|(bkey, _)| *bkey);
                    for (bkey, bucket) in chunk_entries {
                        let gr = local_r_to_global[(bkey >> 32) as usize];
                        let gc = local_c_to_global[(bkey as u32) as usize];
                        let gbkey = ((gr as u64) << 32) | (gc as u64);
                        if let Some(existing) = global_buckets.get_mut(&gbkey) {
                            merge_bucket(existing, &bucket);
                        } else {
                            global_buckets.insert(gbkey, bucket);
                        }
                    }
                }

                // 3. Decode each unique global row path and col path into `Vec<String>` ONCE!
                let decode_global_row = |gr: usize| -> Vec<String> {
                    match n_r {
                        0 => Vec::new(),
                        1 => vec![global_row_keys[0][gr].clone()],
                        _ => global_row_paths[gr]
                            .as_slice()
                            .iter()
                            .enumerate()
                            .map(|(d, &id)| global_row_keys[d][id as usize].clone())
                            .collect(),
                    }
                };
                let decode_global_col = |gc: usize| -> Vec<String> {
                    match n_c {
                        0 => Vec::new(),
                        1 => vec![global_col_keys[0][gc].clone()],
                        _ => global_col_paths[gc]
                            .as_slice()
                            .iter()
                            .enumerate()
                            .map(|(d, &id)| global_col_keys[d][id as usize].clone())
                            .collect(),
                    }
                };

                if single_col_mode {
                    if !track_hidden_for_subtotals || global_col_first[0] < usize::MAX {
                        col_first.insert(Vec::new(), global_col_first[0]);
                    }
                    data.reserve(global_single_col.len());
                    if track_hidden_for_subtotals {
                        unfiltered_data.reserve(global_single_col.len());
                    }
                    for (gr, bucket) in global_single_col.into_iter().enumerate() {
                        if bucket.2 == 0 {
                            continue;
                        }
                        let rpath = decode_global_row(gr);
                        let is_hid = global_row_is_hidden[gr];
                        if track_hidden_for_subtotals {
                            if is_hid {
                                unfiltered_data.push_unique(
                                    rpath,
                                    RowCols::Single(Vec::new(), bucket),
                                    usize::MAX,
                                    false,
                                );
                            } else {
                                unfiltered_data.push_unique(
                                    rpath.clone(),
                                    RowCols::Single(Vec::new(), bucket.clone()),
                                    usize::MAX,
                                    false,
                                );
                                data.push_unique(
                                    rpath,
                                    RowCols::Single(Vec::new(), bucket),
                                    global_row_first[gr],
                                    false,
                                );
                            }
                        } else {
                            data.push_unique(
                                rpath,
                                RowCols::Single(Vec::new(), bucket),
                                global_row_first[gr],
                                false,
                            );
                        }
                    }
                } else {
                    let n_gr = global_row_first.len();
                    let n_gc = global_col_first.len();
                    let decoded_cols: Vec<Vec<String>> =
                        (0..n_gc).map(decode_global_col).collect();
                    for gc in 0..n_gc {
                        if !global_col_is_hidden[gc] && global_col_first[gc] < usize::MAX {
                            col_first.insert(decoded_cols[gc].clone(), global_col_first[gc]);
                        }
                    }
                    let mut entries: Vec<(u64, CellBucket)> =
                        global_buckets.into_iter().collect();
                    entries.sort_unstable_by_key(|(bkey, _)| *bkey);
                    let mut data_rid_of: Vec<Option<usize>> = vec![None; n_gr];
                    let mut unfilt_rid_of: Vec<Option<usize>> = if track_hidden_for_subtotals {
                        vec![None; n_gr]
                    } else {
                        Vec::new()
                    };
                    data.reserve(n_gr);
                    if track_hidden_for_subtotals {
                        unfiltered_data.reserve(n_gr);
                    }
                    for (bkey, bucket) in entries {
                        let gr = (bkey >> 32) as usize;
                        let gc = (bkey as u32) as usize;
                        let is_hid = global_row_is_hidden[gr] || global_col_is_hidden[gc];
                        if track_hidden_for_subtotals {
                            let uid = match unfilt_rid_of[gr] {
                                Some(id) => id,
                                None => {
                                    let id = unfiltered_data.rows.len();
                                    unfiltered_data.push_unique(
                                        decode_global_row(gr),
                                        RowCols::Empty,
                                        usize::MAX,
                                        false,
                                    );
                                    unfilt_rid_of[gr] = Some(id);
                                    id
                                }
                            };
                            if is_hid {
                                unfiltered_data.rows[uid]
                                    .1
                                    .insert_or_merge(decoded_cols[gc].clone(), bucket);
                                continue;
                            }
                            unfiltered_data.rows[uid]
                                .1
                                .insert_or_merge(decoded_cols[gc].clone(), bucket.clone());
                        }
                        let rid = match data_rid_of[gr] {
                            Some(id) => id,
                            None => {
                                let id = data.rows.len();
                                data.push_unique(
                                    decode_global_row(gr),
                                    RowCols::Empty,
                                    global_row_first[gr],
                                    false,
                                );
                                data_rid_of[gr] = Some(id);
                                id
                            }
                        };
                        data.rows[rid]
                            .1
                            .insert_or_merge(decoded_cols[gc].clone(), bucket);
                    }
                }
            }
        }
        }
    }

    let finish_slot_agg = |bucket: &CellBucket, vi: usize, agg_override: Option<Agg>| -> Value {
        if vi < base_val_count {
            bucket.0[vi].finish(agg_override.unwrap_or(spec.values[vi].agg))
        } else {
            let target_ci = vi - base_val_count;
            let deps = &calc_topo_deps[target_ci];
            if deps.is_empty() {
                return eval_compiled_calc_field_val(
                    &parsed_calc_fields[target_ci].1,
                    &src_headers,
                    &src_to_calc_slot,
                    &bucket.1,
                    &prev_calc_names,
                    &[],
                )
                .into_value();
            }
            let mut calc_vals = vec![CalcVal::Num(0.0); parsed_calc_fields.len()];
            for &dep_ci in deps {
                calc_vals[dep_ci] = eval_compiled_calc_field_val(
                    &parsed_calc_fields[dep_ci].1,
                    &src_headers,
                    &src_to_calc_slot,
                    &bucket.1,
                    &prev_calc_names,
                    &calc_vals,
                );
            }
            eval_compiled_calc_field_val(
                &parsed_calc_fields[target_ci].1,
                &src_headers,
                &src_to_calc_slot,
                &bucket.1,
                &prev_calc_names,
                &calc_vals,
            )
            .into_value()
        }
    };
    let finish_slot = |bucket: &CellBucket, vi: usize| -> Value {
        finish_slot_agg(bucket, vi, None)
    };

    // 4. 计算各行路径/列路径的排序键、TopN 与折叠视图
    let metric_of_bucket = |b: &CellBucket, vi: usize| -> f64 {
        if total_val_count == 0 {
            return 0.0;
        }
        let idx = vi.min(total_val_count - 1);
        match finish_slot(b, idx) {
            Value::Number(n) => n,
            _ => 0.0,
        }
    };

    // 汇总每个列路径的整列总计（供列排序、列 TopN 与 Step 8 总计复用）
    // 以及仅在存在列字段时构建每行总计向量（无列字段时直接 O(1) 读取单列桶）
    let empty_bucket = make_bucket();
    let mut col_totals_map: FxHashMap<Vec<String>, CellBucket> = FxHashMap::default();
    let mut row_totals_vec: Vec<CellBucket> = Vec::new();
    if spec.cols.is_empty() {
        let mut all_b: Option<CellBucket> = None;
        for (_, cols_map) in &data.rows {
            if let Some(b) = cols_map.single_bucket() {
                let acc = all_b.get_or_insert_with(make_bucket);
                merge_bucket(acc, b);
            } else {
                cols_map.for_each(|_, b| {
                    let acc = all_b.get_or_insert_with(make_bucket);
                    merge_bucket(acc, b);
                });
            }
        }
        if let Some(b) = all_b {
            col_totals_map.insert(Vec::new(), b);
        }
    } else {
        row_totals_vec.reserve(data.rows.len());
        for (_, cols_map) in &data.rows {
            let mut rtot = make_bucket();
            cols_map.for_each(|cp, b| {
                merge_bucket(&mut rtot, b);
                if let Some(entry) = col_totals_map.get_mut(cp) {
                    merge_bucket(entry, b);
                } else {
                    let mut nb = make_bucket();
                    merge_bucket(&mut nb, b);
                    col_totals_map.insert(cp.clone(), nb);
                }
            });
            row_totals_vec.push(rtot);
        }
    }
    // WPS ranks the children of each parent separately. Work from inner fields
    // outward so an outer field's subtotal aggregates its remaining members.
    let ranked_indices = |items: &[(&[String], &CellBucket)], fields: &[AxisFieldExt]| -> Option<Vec<usize>> {
        let has_label = fields.iter().any(|f| f.label_filter.is_some());
        let has_rank_or_val = fields.iter().any(|f| {
            f.top_n
                .is_some_and(|t| t.mode.valid_threshold(t.threshold) && t.value_idx < total_val_count)
                || f.value_filter.as_ref().is_some_and(|(vi, _)| *vi < total_val_count)
        });
        if !has_label && !has_rank_or_val {
            return None;
        }
        let mut allowed: Option<Vec<usize>> = has_label.then(|| (0..items.len()).collect());
        let path_len = items.first().map(|(p, _)| p.len()).unwrap_or(0);
        for (depth, field) in fields.iter().enumerate().rev() {
            let top = field
                .top_n
                .filter(|t| t.mode.valid_threshold(t.threshold) && t.value_idx < total_val_count);
            let value_filter = field
                .value_filter
                .as_ref()
                .filter(|(vi, _)| *vi < total_val_count);
            if top.is_none() && value_filter.is_none() {
                continue;
            }
            let ids = allowed.get_or_insert_with(|| (0..items.len()).collect());
            if depth + 1 == path_len && path_len > 0 {
                // Fast leaf path: every item has a unique full path, no bucket cloning or prefix merging needed.
                if let Some((vi, condition)) = value_filter {
                    let prep = condition.prepare_number();
                    ids.retain(|&id| {
                        items[id].0.len() > depth
                            && matches!(
                                finish_slot(items[id].1, *vi),
                                Value::Number(n) if prep.map_or_else(|| condition.matches_number(n), |p| p.matches(n))
                            )
                    });
                }
                if let Some(top) = top {
                    let mut siblings: FxHashMap<&[String], Vec<(usize, Option<f64>)>> =
                        FxHashMap::default();
                    for &id in ids.iter() {
                        let path = items[id].0;
                        if path.len() <= depth {
                            continue;
                        }
                        let value = match finish_slot(items[id].1, top.value_idx) {
                            Value::Number(n) if n.is_finite() => Some(n),
                            _ => None,
                        };
                        siblings.entry(&path[..depth]).or_default().push((id, value));
                    }
                    ids.clear();
                    for mut group in siblings.into_values() {
                        top.retain(&mut group);
                        ids.extend(group.into_iter().map(|(id, _)| id));
                    }
                } else if value_filter.is_none() {
                    ids.retain(|&id| items[id].0.len() > depth);
                }
                continue;
            }
            let mut prefixes: FxHashMap<&[String], CellBucket> = FxHashMap::default();
            for &id in ids.iter() {
                let path = items[id].0;
                if path.len() > depth {
                    let entry = prefixes.entry(&path[..=depth]).or_insert_with(make_bucket);
                    merge_bucket(entry, items[id].1);
                }
            }
            if let Some((vi, condition)) = value_filter {
                let prep = condition.prepare_number();
                prefixes.retain(|_, bucket| {
                    matches!(
                        finish_slot(bucket, *vi),
                        Value::Number(n) if prep.map_or_else(|| condition.matches_number(n), |p| p.matches(n))
                    )
                });
            }
            let Some(top) = top else {
                ids.retain(|&id| {
                    let path = items[id].0;
                    path.len() > depth && prefixes.contains_key(&path[..=depth])
                });
                continue;
            };
            let mut siblings: FxHashMap<&[String], Vec<(&[String], Option<f64>)>> =
                FxHashMap::default();
            for (prefix, bucket) in prefixes {
                let value = match finish_slot(&bucket, top.value_idx) {
                    Value::Number(n) if n.is_finite() => Some(n),
                    _ => None,
                };
                siblings
                    .entry(&prefix[..depth])
                    .or_default()
                    .push((prefix, value));
            }
            let mut winners: FxHashSet<&[String]> = FxHashSet::default();
            for mut group in siblings.into_values() {
                top.retain(&mut group);
                winners.extend(group.into_iter().map(|(path, _)| path));
            }
            ids.retain(|&id| {
                let path = items[id].0;
                path.len() > depth && winners.contains(&path[..=depth])
            });
        }
        allowed
    };

    let (ranked_row_ids, ranked_rows) = {
        let needs_check = opts.row_ext.iter().any(|f| {
            f.label_filter.is_some()
                || f.top_n
                    .is_some_and(|t| t.mode.valid_threshold(t.threshold) && t.value_idx < total_val_count)
                || f.value_filter.as_ref().is_some_and(|(vi, _)| *vi < total_val_count)
        });
        if needs_check {
            let row_items: Vec<(&[String], &CellBucket)> = (0..data.rows.len())
                .map(|rid| {
                    let b = if spec.cols.is_empty() {
                        data.rows[rid].1.single_bucket().unwrap_or(&empty_bucket)
                    } else {
                        &row_totals_vec[rid]
                    };
                    (data.rows[rid].0.as_slice(), b)
                })
                .collect();
            let ids = ranked_indices(&row_items, &opts.row_ext);
            let set = ids.as_ref().map(|v| {
                v.iter()
                    .map(|&rid| data.rows[rid].0.clone())
                    .collect::<HashSet<Vec<String>>>()
            });
            (ids, set)
        } else {
            (None, None)
        }
    };
    let ranked_cols = {
        let needs_check = opts.col_ext.iter().any(|f| {
            f.label_filter.is_some()
                || f.top_n
                    .is_some_and(|t| t.mode.valid_threshold(t.threshold) && t.value_idx < total_val_count)
                || f.value_filter.as_ref().is_some_and(|(vi, _)| *vi < total_val_count)
        });
        if needs_check {
            let col_items: Vec<(&[String], &CellBucket)> = col_totals_map
                .iter()
                .map(|(k, b)| (k.as_slice(), b))
                .collect();
            ranked_indices(&col_items, &opts.col_ext).map(|ids| {
                ids.into_iter()
                    .map(|i| col_items[i].0.to_vec())
                    .collect::<HashSet<Vec<String>>>()
            })
        } else {
            None
        }
    };
    if ranked_row_ids.is_some() || ranked_cols.is_some() {
        let keep_row: Option<Vec<bool>> = ranked_row_ids.as_ref().map(|ids| {
            let mut v = vec![false; data.rows.len()];
            for &id in ids {
                v[id] = true;
            }
            v
        });
        let mut new_rows = Vec::with_capacity(data.rows.len());
        let mut new_first = Vec::with_capacity(data.first_ord.len());
        for (rid, ((rp, mut cols), ord)) in data
            .rows
            .into_iter()
            .zip(data.first_ord.into_iter())
            .enumerate()
        {
            if keep_row.as_ref().is_some_and(|kr| !kr[rid]) {
                continue;
            }
            if let Some(rc) = &ranked_cols {
                cols.retain_keys(|col| rc.contains(col));
            }
            if !cols.is_empty() {
                new_rows.push((rp, cols));
                new_first.push(ord);
            }
        }
        data.rows = new_rows;
        data.first_ord = new_first;
        data.index.clear();

        matched_row_count = data.rows.iter().map(|(_, cols)| cols.total_records()).sum();
        col_totals_map.clear();
        row_totals_vec.clear();
        if spec.cols.is_empty() {
            let mut all_b: Option<CellBucket> = None;
            for (_, cols_map) in &data.rows {
                if let Some(b) = cols_map.single_bucket() {
                    let acc = all_b.get_or_insert_with(make_bucket);
                    merge_bucket(acc, b);
                } else {
                    cols_map.for_each(|_, b| {
                        let acc = all_b.get_or_insert_with(make_bucket);
                        merge_bucket(acc, b);
                    });
                }
            }
            if let Some(b) = all_b {
                col_totals_map.insert(Vec::new(), b);
            }
        } else {
            row_totals_vec.reserve(data.rows.len());
            for (_, cols_map) in &data.rows {
                let mut rtot = make_bucket();
                cols_map.for_each(|cp, b| {
                    merge_bucket(&mut rtot, b);
                    if let Some(entry) = col_totals_map.get_mut(cp) {
                        merge_bucket(entry, b);
                    } else {
                        let mut nb = make_bucket();
                        merge_bucket(&mut nb, b);
                        col_totals_map.insert(cp.clone(), nb);
                    }
                });
                row_totals_vec.push(rtot);
            }
        }
    }

    // 在展开无数据项之前，先扣目标起点、筛选区、标题、值轴、总计和行标签。
    let (r0, c0) = model.anchor;
    let available_rows = crate::sync::MAX_ROWS.checked_sub(r0).ok_or(SheetBoundary)? as usize;
    let available_cols = crate::sync::MAX_COLS.checked_sub(c0).ok_or(SheetBoundary)? as usize;
    if available_rows == 0 || available_cols == 0 {
        return Err(SheetBoundary);
    }
    let values_on_rows = total_val_count >= 2 && opts.values_axis == ValuesAxis::Row;
    let val_row_pos = opts.values_pos.unwrap_or(spec.rows.len()).min(spec.rows.len());
    let val_col_pos = opts.values_pos.unwrap_or(spec.cols.len()).min(spec.cols.len());
    let row_label_cols = if values_on_rows {
        if opts.report_layout == ReportLayout::Compact {
            1
        } else {
            spec.rows.len() + 1
        }
    } else if spec.rows.is_empty() {
        usize::from(!spec.cols.is_empty() && total_val_count == 1)
    } else if opts.report_layout == ReportLayout::Compact {
        1
    } else {
        spec.rows.len()
    };
    let show_col_grand = !spec.cols.is_empty() && opts.row_grand_totals;
    let need_grand_row = opts.col_grand_totals && !spec.rows.is_empty();
    let has_show_as = spec.values.iter().any(|v| v.show_as != ShowAs::Normal);
    let need_true_row_totals = spec.values.iter().any(|v| {
        matches!(
            v.show_as,
            ShowAs::PercentOfRow
                | ShowAs::PercentOfParentCol
                | ShowAs::PercentOfParent
                | ShowAs::Index
        )
    });
    let page_count = page_filters.len();
    // 计算页筛选多列排布（支持「先列后行 / 先行后列」与每行/每列字段数 page_wrap）
    let mut page_offsets: Vec<(u32, u32, u32)> = Vec::with_capacity(page_filters.len());
    let wrap = opts.page_wrap;
    for fi in 0..page_filters.len() {
        let idx = u32::try_from(fi).map_err(|_| SheetBoundary)?;
        let (rel_r, col_grp) = if wrap == 0 {
            if opts.page_over_then_down {
                (0, idx)
            } else {
                (idx, 0)
            }
        } else if opts.page_over_then_down {
            (idx / wrap, idx % wrap)
        } else {
            (idx % wrap, idx / wrap)
        };
        if rel_r as usize >= available_rows {
            return Err(SheetBoundary);
        }
        let end = checked_total(2, col_grp as usize, 3, available_cols).ok_or(SheetBoundary)?;
        let lbl_c = (end - 2) as u32;
        page_offsets.push((rel_r, lbl_c, lbl_c + 1));
    }
    let page_used_rows: u32 = page_offsets
        .iter()
        .map(|&(r, _, _)| r + 1)
        .max()
        .unwrap_or(0);
    let page_filter_rows = if page_filters.is_empty() {
        0
    } else {
        page_used_rows + 1
    };

    let header_rows = 1 + spec.cols.len()
        + usize::from(!values_on_rows && total_val_count > 1 && (!spec.cols.is_empty() || !opts.hide_values_row));
    let body_limit = available_rows.checked_sub(page_filter_rows as usize)
        .and_then(|n| n.checked_sub(header_rows)).ok_or(SheetBoundary)?;
    let slot_width = if values_on_rows { 1 } else if spec.cols.is_empty() {
        total_val_count
    } else {
        total_val_count.max(1)
    };
    let values_per_row = if values_on_rows { total_val_count } else { 1 };
    let grand_rows = if need_grand_row { values_per_row } else { 0 };
    let check_grid = |cols, rows, reserved_bytes| {
        if rows > body_limit {
            return Err(SheetBoundary);
        }
        check_layout_bytes(cols, header_rows, page_count, rows, has_show_as,
            if need_true_row_totals { total_val_count } else { 0 }, reserved_bytes)
    };
    let header_width = if opts.show_headers && !spec.cols.is_empty() && opts.report_layout != ReportLayout::Compact {
        let extra = usize::from(!values_on_rows && total_val_count >= 2 && val_col_pos < spec.cols.len());
        checked_total(row_label_cols, spec.cols.len() + extra, 1, available_cols).ok_or(SheetBoundary)?
    } else { 0 };
    let check_shape = |slots: usize, body_rows: usize, reserved_bytes| {
        let slots = slots.checked_add(usize::from(show_col_grand)).ok_or(SheetBoundary)?;
        let width = checked_total(row_label_cols, slots, slot_width, available_cols).ok_or(SheetBoundary)?.max(1).max(header_width);
        let rows = body_rows.checked_add(grand_rows).ok_or(SheetBoundary)?;
        check_grid(width, rows, reserved_bytes)?;
        Ok::<_, PivotCapacityError>((width, rows))
    };
    let folded = |closed: &[Vec<String>], fields: &[AxisFieldExt]| {
        !closed.is_empty() || fields.iter().any(|e| !e.collapsed_items.is_empty())
    };
    let interleaved_rows = values_on_rows && val_row_pos < spec.rows.len();
    let row_folds = !interleaved_rows && spec.rows.len() >= 2 && folded(&opts.collapsed_rows, &opts.row_ext);
    let col_folds = spec.cols.len() >= 2 && folded(&opts.collapsed_cols, &opts.col_ext);
    let mut min_cols = if spec.cols.is_empty() { 1 } else if col_folds { 0 } else { col_totals_map.len() };
    let min_rows = if spec.rows.is_empty() {
        if total_val_count > 0 { values_per_row } else { 0 }
    } else if row_folds {
        0
    } else {
        data.rows.len().checked_mul(values_per_row).ok_or(SheetBoundary)?
    };
    check_shape(min_cols, min_rows, 0)?;
    // 即使折叠后只显示一格，也不能为其预先分配无界的空路径列表。
    let mut empty_path_bytes = 0;
    let mut check_paths = |depth, added, slots, body_rows| {
        use std::mem::size_of;
        // 先判断表格能否放下。展开前把同一报表两条轴的新增占用与预计网格合算。
        let (width, rows) = check_shape(slots, body_rows, empty_path_bytes)?;
        if added == 0 {
            return Ok(());
        }
        let charge = |used, n, size| {
            checked_total(used, n, size, PIVOT_LAYOUT_BYTES).ok_or(PivotCapacityError::MemoryBudget)
        };
        let mut size = charge(size_of::<Vec<String>>(), depth, size_of::<String>())?;
        if !spec.cols.is_empty() {
            // 列空项占 col_totals_map 的一个桶，行空项也同步占 row_totals_vec 的一个桶。
            size = charge(size, 1, size_of::<CellBucket>())?;
            size = charge(size, base_val_count, size_of::<RichAcc>())?;
            size = charge(size, calc_ref_cols.len(), size_of::<CalcSumAcc>())?;
        }
        empty_path_bytes = charge(empty_path_bytes, added, size)?;
        check_grid(width, rows, empty_path_bytes)
    };

    // 「显示无数据的项目」：在排名与值筛选之后补齐，空项目没有数值，不参与也不受其影响；
    // 但必须遵守已激活的日期筛选（date_filter），不得把被筛掉的日期重新插回空行/空列。
    let has_styled_dates = date_styles.as_ref().is_some_and(|ds| ds.has_dates());
    let visible_members = |members: &[Vec<DistinctFieldItem>], fields: &[AxisField], exts: &[AxisFieldExt], hidden: &[MemberSelection<'_>]| -> Vec<Vec<String>> {
        fields.iter().enumerate().map(|(d, field)| {
            let ext = exts.get(d);
            if ext.is_some_and(|e| e.top_n.is_some() || e.value_filter.is_some()) {
                return Vec::new();
            }
            let prepared_date = ext
                .and_then(|e| e.date_filter)
                .and_then(|df| df.prepare(date_system, date_reference_day?));
            members[d].iter().filter(|item| {
                !hidden[d].contains(&item.key)
                    && matches_axis_label(ext, &item.key, date_cols.contains(&field.col), &field.group)
                    && prepared_date.is_none_or(|pred| {
                        grouped_key_matches_date_filter(
                            &item.key,
                            &field.group,
                            pred,
                            has_styled_dates,
                            date_system,
                        )
                    })
            }).map(|item| item.key.clone()).collect()
        }).collect()
    };
    let shows_empty = |exts: &[AxisFieldExt], n: usize| -> Vec<bool> { (0..n).map(|d| exts.get(d).is_some_and(|e| e.show_all_items)).collect() };
    let owned_col_members = if pre_shared.is_some() { None } else {
        crate::pivot_empty_items::axis_members(source_sheet, styles, spec.source, &spec.cols, &opts.col_ext, true)?
    };
    if let Some(members) = pre_shared.map_or(owned_col_members.as_ref(), |s| s.col_members.as_ref()) {
        let items = visible_members(members, &spec.cols, &opts.col_ext, &col_hidden);
        let items: Vec<Vec<&str>> = items.iter().map(|list| list.iter().map(String::as_str).collect()).collect();
        let added = crate::pivot_empty_items::missing_paths(
            col_totals_map.keys().map(Vec::as_slice), &shows_empty(&opts.col_ext, spec.cols.len()), &items,
            |counts, added| {
                if !col_folds {
                    min_cols = expanded_axis_size(model, counts, true, 1)?;
                }
                check_paths(counts.len(), added, min_cols, min_rows)
            },
        )?;
        for (idx, path) in added.into_iter().enumerate() {
            col_first.entry(path.clone()).or_insert(matched_row_count + idx + 1);
            col_totals_map.entry(path).or_insert_with(make_bucket);
        }
    }
    let owned_row_members = if pre_shared.is_some() { None } else {
        crate::pivot_empty_items::axis_members(source_sheet, styles, spec.source, &spec.rows, &opts.row_ext, false)?
    };
    if let Some(members) = pre_shared.map_or(owned_row_members.as_ref(), |s| s.row_members.as_ref()) {
        let items = visible_members(members, &spec.rows, &opts.row_ext, &row_hidden);
        let items: Vec<Vec<&str>> = items.iter().map(|list| list.iter().map(String::as_str).collect()).collect();
        let added = crate::pivot_empty_items::missing_paths(
            data.rows.iter().map(|(path, _)| path.as_slice()), &shows_empty(&opts.row_ext, spec.rows.len()), &items,
            |counts, added| {
                let rows = if row_folds { min_rows } else {
                    expanded_axis_size(model, counts, false, values_per_row)?
                };
                check_paths(counts.len(), added, min_cols, rows)
            },
        )?;
        for (idx, path) in added.into_iter().enumerate() {
            data.push_unique(path, RowCols::Empty, matched_row_count + idx + 1, false);
            if !spec.cols.is_empty() {
                row_totals_vec.push(make_bucket());
            }
        }
    }

    // 预计算每层密集排序键（Pinyin -> 唯一项一次排序转 u32 秩；Source/Manual/Value -> 按需仅构建实际需要的层级），
    // 消除 O(N log N) HashMap/String/成员解析开销，并完全保持与 compare_members 一致的排序结果。
    enum AxisSortKey {
        Pinyin(Vec<u32>),
        ValueDesc(Vec<f64>),
        ValueAsc(Vec<f64>),
        Source(Vec<usize>),
        Manual(Vec<(usize, usize)>),
    }
    struct PreMember<'a> {
        uid: u32,
        raw: &'a str,
        class: u8,
        num: Option<f64>,
        bucket: Option<(u8, f64)>,
        limit: u8,
        caption: Option<PivotCaptionSortKey>,
    }
    let sort_axis_indices = |paths_ref: &[&[String]],
                             exts: &[AxisFieldExt],
                             first_ord: &[usize],
                             totals: &[&CellBucket]|
     -> Vec<usize> {
        let n = paths_ref.len();
        if n <= 1 {
            return (0..n).collect();
        }
        let depth = paths_ref[0].len();
        if depth == 0 {
            return (0..n).collect();
        }
        let mut depth_keys: Vec<AxisSortKey> = Vec::with_capacity(depth);
        for d in 0..depth {
            let mode = exts.get(d).map(|e| e.sort).unwrap_or_default();
            match mode {
                FieldSortMode::PinyinAsc | FieldSortMode::PinyinDesc => {
                    let desc = mode == FieldSortMode::PinyinDesc;
                    let mut uniq_idx: FxHashMap<&str, u32> = FxHashMap::default();
                    let mut uniq_raw: Vec<&str> = Vec::new();
                    let mut item_uid: Vec<u32> = Vec::with_capacity(n);
                    for p in paths_ref {
                        let s = p[d].as_str();
                        let uid = if let Some(&id) = uniq_idx.get(s) {
                            id
                        } else {
                            let id = uniq_raw.len() as u32;
                            uniq_raw.push(s);
                            uniq_idx.insert(s, id);
                            id
                        };
                        item_uid.push(uid);
                    }
                    let mut pre: Vec<PreMember<'_>> = uniq_raw
                        .iter()
                        .enumerate()
                        .map(|(uid, &raw)| {
                            let class = member_class(raw);
                            let num = member_number(raw);
                            let bucket = if num.is_none() {
                                crate::pivot::bucket_sort_key(raw)
                            } else {
                                None
                            };
                            let caption = if num.is_none() && bucket.is_none() {
                                Some(pivot_caption_sort_key(
                                    &member_caption(raw),
                                    opts.use_custom_lists,
                                ))
                            } else {
                                None
                            };
                            PreMember {
                                uid: uid as u32,
                                raw,
                                class,
                                num,
                                bucket,
                                limit: if bucket.is_some() { crate::pivot::date_limit_rank(raw) } else { 1 },
                                caption,
                            }
                        })
                        .collect();
                    pre.sort_unstable_by(|a, b| {
                        let base = a.class.cmp(&b.class).then_with(|| {
                            match (a.num, b.num) {
                                (Some(x), Some(y)) => x.total_cmp(&y),
                                (Some(_), None) => std::cmp::Ordering::Less,
                                (None, Some(_)) => std::cmp::Ordering::Greater,
                                (None, None) => a.limit.cmp(&b.limit).then_with(|| match (a.bucket, b.bucket) {
                                    (Some((ga, xa)), Some((gb, xb))) => ga
                                        .cmp(&gb)
                                        .then_with(|| xa.total_cmp(&xb))
                                        .then_with(|| a.raw.cmp(b.raw)),
                                    (Some(_), None) => std::cmp::Ordering::Less,
                                    (None, Some(_)) => std::cmp::Ordering::Greater,
                                    (None, None) => a
                                        .caption
                                        .as_ref()
                                        .unwrap()
                                        .cmp(b.caption.as_ref().unwrap())
                                        .then_with(|| a.raw.cmp(b.raw)),
                                }),
                            }
                        });
                        let ord = if desc { base.reverse() } else { base };
                        ord.then_with(|| a.raw.cmp(b.raw))
                    });
                    if !calc_members.is_empty() {
                        pre.sort_by_key(|m| calc_members.iter().any(|name| name == m.raw));
                    }
                    let mut uid_to_rank = vec![0u32; uniq_raw.len()];
                    for (rank, m) in pre.iter().enumerate() {
                        uid_to_rank[m.uid as usize] = rank as u32;
                    }
                    let ranks: Vec<u32> = item_uid
                        .into_iter()
                        .map(|uid| uid_to_rank[uid as usize])
                        .collect();
                    depth_keys.push(AxisSortKey::Pinyin(ranks));
                }
                FieldSortMode::ValueDesc(vi) | FieldSortMode::ValueAsc(vi) => {
                    let vals: Vec<f64> = if d + 1 == depth {
                        (0..n).map(|i| metric_of_bucket(totals[i], vi)).collect()
                    } else {
                        let mut pmap: FxHashMap<&[String], CellBucket> = FxHashMap::default();
                        for i in 0..n {
                            let entry = pmap.entry(&paths_ref[i][..=d]).or_insert_with(make_bucket);
                            merge_bucket(entry, totals[i]);
                        }
                        let pvals: FxHashMap<&[String], f64> = pmap
                            .into_iter()
                            .map(|(k, b)| (k, metric_of_bucket(&b, vi)))
                            .collect();
                        (0..n).map(|i| pvals[&paths_ref[i][..=d]]).collect()
                    };
                    if matches!(mode, FieldSortMode::ValueDesc(_)) {
                        depth_keys.push(AxisSortKey::ValueDesc(vals));
                    } else {
                        depth_keys.push(AxisSortKey::ValueAsc(vals));
                    }
                }
                FieldSortMode::Source => {
                    let ords: Vec<usize> = if d + 1 == depth {
                        first_ord.to_vec()
                    } else {
                        let mut pord: FxHashMap<&[String], usize> = FxHashMap::default();
                        for i in 0..n {
                            pord.entry(&paths_ref[i][..=d])
                                .and_modify(|m| *m = (*m).min(first_ord[i]))
                                .or_insert(first_ord[i]);
                        }
                        (0..n).map(|i| pord[&paths_ref[i][..=d]]).collect()
                    };
                    depth_keys.push(AxisSortKey::Source(ords));
                }
                FieldSortMode::Manual => {
                    let mut manual_map: FxHashMap<&str, usize> = FxHashMap::default();
                    if let Some(ext) = exts.get(d) {
                        for (idx, key) in ext.manual_order.iter().enumerate() {
                            manual_map.entry(key.as_str()).or_insert(idx);
                        }
                    }
                    let keys: Vec<(usize, usize)> = if d + 1 == depth {
                        (0..n)
                            .map(|i| {
                                let mr = manual_map
                                    .get(paths_ref[i][d].as_str())
                                    .copied()
                                    .unwrap_or(usize::MAX);
                                (mr, first_ord[i])
                            })
                            .collect()
                    } else {
                        let mut pord: FxHashMap<&[String], usize> = FxHashMap::default();
                        for i in 0..n {
                            pord.entry(&paths_ref[i][..=d])
                                .and_modify(|m| *m = (*m).min(first_ord[i]))
                                .or_insert(first_ord[i]);
                        }
                        (0..n)
                            .map(|i| {
                                let mr = manual_map
                                    .get(paths_ref[i][d].as_str())
                                    .copied()
                                    .unwrap_or(usize::MAX);
                                (mr, pord[&paths_ref[i][..=d]])
                            })
                            .collect()
                    };
                    depth_keys.push(AxisSortKey::Manual(keys));
                }
            }
        }
        let mut order: Vec<usize> = (0..n).collect();
        // 1~2 级全拼音/日期/数值快速路径：单次整数键排序，零字符串比较与分支预测失误
        if depth == 1
            && let AxisSortKey::Pinyin(ranks) = &depth_keys[0]
        {
            order.sort_unstable_by_key(|&i| ranks[i]);
            return order;
        }
        if depth == 2
            && let (AxisSortKey::Pinyin(r0), AxisSortKey::Pinyin(r1)) =
                (&depth_keys[0], &depth_keys[1])
        {
            order.sort_unstable_by_key(|&i| ((r0[i] as u64) << 32) | (r1[i] as u64));
            return order;
        }
        order.sort_unstable_by(|&a, &b| {
            for (d, key) in depth_keys.iter().enumerate() {
                let ord = match key {
                    AxisSortKey::Pinyin(ranks) => {
                        let o = ranks[a].cmp(&ranks[b]);
                        if o != std::cmp::Ordering::Equal {
                            return o;
                        }
                        continue;
                    }
                    AxisSortKey::ValueDesc(vals) => {
                        if paths_ref[a][d] == paths_ref[b][d] {
                            continue;
                        }
                        vals[b].total_cmp(&vals[a])
                    }
                    AxisSortKey::ValueAsc(vals) => {
                        if paths_ref[a][d] == paths_ref[b][d] {
                            continue;
                        }
                        vals[a].total_cmp(&vals[b])
                    }
                    AxisSortKey::Source(ords) => {
                        if paths_ref[a][d] == paths_ref[b][d] {
                            continue;
                        }
                        ords[a].cmp(&ords[b])
                    }
                    AxisSortKey::Manual(keys) => {
                        if paths_ref[a][d] == paths_ref[b][d] {
                            continue;
                        }
                        keys[a].cmp(&keys[b])
                    }
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                return paths_ref[a][d].cmp(&paths_ref[b][d]);
            }
            std::cmp::Ordering::Equal
        });
        order
    };

    let mut col_paths: Vec<Vec<String>> = if col_totals_map.is_empty() {
        Vec::new()
    } else if spec.cols.is_empty() {
        vec![Vec::new()]
    } else {
        let col_entries_raw: Vec<(&Vec<String>, &CellBucket)> = col_totals_map.iter().collect();
        let col_refs: Vec<&[String]> = col_entries_raw.iter().map(|(p, _)| p.as_slice()).collect();
        let col_ords: Vec<usize> = col_entries_raw
            .iter()
            .map(|(p, _)| col_first.get(*p).copied().unwrap_or(usize::MAX))
            .collect();
        let col_tots: Vec<&CellBucket> = col_entries_raw.iter().map(|(_, b)| *b).collect();
        let col_order = sort_axis_indices(&col_refs, &opts.col_ext, &col_ords, &col_tots);
        col_order
            .into_iter()
            .map(|i| col_entries_raw[i].0.clone())
            .collect()
    };
    if col_paths.is_empty() && spec.cols.is_empty() {
        col_paths.push(Vec::new());
    }

    let row_ids: Vec<usize> = {
        let row_refs: Vec<&[String]> = data.rows.iter().map(|(p, _)| p.as_slice()).collect();
        let row_tots: Vec<&CellBucket> = if spec.cols.is_empty() {
            data.rows
                .iter()
                .map(|(_, cm)| cm.single_bucket().unwrap_or(&empty_bucket))
                .collect()
        } else {
            row_totals_vec.iter().collect()
        };
        sort_axis_indices(&row_refs, &opts.row_ext, &data.first_ord, &row_tots)
    };
    let row_paths: Vec<Vec<String>> = row_ids
        .iter()
        .map(|&rid| std::mem::take(&mut data.rows[rid].0))
        .collect();

    // 5. 构建列槽位（支持列字段多级小计、自定义多函数小计 + 折叠）
    #[derive(Clone, Debug)]
    enum ActiveColSlot {
        Leaf(Vec<String>),
        Collapsed { prefix: Vec<String>, agg: Option<Agg> },
        Subtotal { prefix: Vec<String>, agg: Option<Agg> },
    }
    impl ActiveColSlot {
        fn path(&self) -> &[String] {
            match self {
                Self::Leaf(path) => path,
                Self::Collapsed { prefix, .. } | Self::Subtotal { prefix, .. } => prefix,
            }
        }

        fn subtotal_agg(&self) -> Option<Agg> {
            match self {
                Self::Leaf(_) => None,
                Self::Collapsed { agg, .. } | Self::Subtotal { agg, .. } => *agg,
            }
        }

        fn header_prefix(&self, depth: usize) -> Option<&[String]> {
            let path = self.path();
            if matches!(self, Self::Subtotal { .. }) && depth + 1 == path.len() {
                return None;
            }
            path.get(..=depth)
        }
    }
    let mut col_slots = Vec::new();
    if spec.cols.len() >= 2 {
        let limit = (available_cols.saturating_sub(row_label_cols) / slot_width)
            .saturating_sub(usize::from(show_col_grand));
        let columns = crate::pivot_row_layout::axis_layout(
            &col_paths, model, true, 1, limit,
            |slots| check_shape(slots, min_rows, empty_path_bytes).map(|_| ()),
        )?;
        for col in columns.rows {
            let path = &col_paths[col.leaves.start];
            col_slots.push(if col.kind == PivotRowKind::Detail {
                ActiveColSlot::Leaf(path.clone())
            } else {
                let prefix = path[..=col.depth].to_vec();
                if col.trailing_total {
                    ActiveColSlot::Subtotal { prefix, agg: col.subtotal_agg }
                } else {
                    ActiveColSlot::Collapsed { prefix, agg: col.subtotal_agg }
                }
            });
        }
    } else {
        col_slots.extend(col_paths.iter().cloned().map(ActiveColSlot::Leaf));
    }

    // 复用真正的折叠/小计布局。Σ 值插在行字段中间时，原渲染按前缀分组，
    // 仅计各层的连续组数，不展开各个值对应的行。
    let row_plan = if spec.rows.len() >= 2 && !interleaved_rows {
        crate::pivot_row_layout::axis_layout(
            &row_paths, model, false, values_per_row, body_limit.saturating_sub(grand_rows),
            |rows| check_shape(col_slots.len(), rows, empty_path_bytes).map(|_| ()),
        )?
    } else {
        Default::default()
    };
    let body_rows = if spec.rows.is_empty() {
        min_rows
    } else if interleaved_rows {
        let mut counts = vec![0usize; spec.rows.len()];
        let mut previous: &[String] = &[];
        for row in &row_paths {
            let levels = if opts.report_layout == ReportLayout::Compact { spec.rows.len() - 1 } else { val_row_pos };
            let common = previous.iter().zip(row).take(levels).take_while(|(a, b)| a == b).count();
            for count in &mut counts[common..levels] {
                *count += 1;
            }
            previous = row;
        }
        counts[spec.rows.len() - 1] = row_paths.len();
        expanded_axis_size(model, &counts, false, values_per_row)?
    } else if spec.rows.len() == 1 {
        let detail = values_per_row + usize::from(values_on_rows && opts.report_layout != ReportLayout::Tabular);
        checked_total(0, row_paths.len(), detail, body_limit).ok_or(SheetBoundary)?
    } else {
        row_plan.visible
    };
    let row_layout = (row_plan.rows, row_plan.buttons);
    let (total_cols, estimated_rows) = check_shape(col_slots.len(), body_rows, empty_path_bytes)?;

    #[derive(Clone, Copy, Debug)]
    struct ColEntry {
        slot_idx: Option<usize>,
        val_idx: Option<usize>,
        is_grand: bool,
    }
    let mut col_entries: Vec<ColEntry> = Vec::with_capacity(total_cols - row_label_cols);
    let interleaved_col_vals = !values_on_rows && total_val_count >= 2 && val_col_pos < spec.cols.len();
    if values_on_rows {
        for si in 0..col_slots.len() {
            col_entries.push(ColEntry {
                slot_idx: Some(si),
                val_idx: None,
                is_grand: false,
            });
        }
        if show_col_grand {
            col_entries.push(ColEntry {
                slot_idx: None,
                val_idx: None,
                is_grand: true,
            });
        }
    } else if !interleaved_col_vals {
        for si in 0..col_slots.len() {
            for vi in 0..slot_width {
                col_entries.push(ColEntry {
                    slot_idx: Some(si),
                    val_idx: (vi < total_val_count).then_some(vi),
                    is_grand: false,
                });
            }
        }
        if show_col_grand {
            for vi in 0..slot_width {
                col_entries.push(ColEntry {
                    slot_idx: None,
                    val_idx: (vi < total_val_count).then_some(vi),
                    is_grand: true,
                });
            }
        }
    } else {
        let mut i = 0;
        while i < col_slots.len() {
            let p = col_slots[i].path();
            if p.len() <= val_col_pos {
                for vi in 0..total_val_count {
                    col_entries.push(ColEntry {
                        slot_idx: Some(i),
                        val_idx: Some(vi),
                        is_grand: false,
                    });
                }
                i += 1;
            } else {
                let pref = &p[..val_col_pos];
                let mut end = i + 1;
                while end < col_slots.len() {
                    let np = col_slots[end].path();
                    if np.len() > val_col_pos && &np[..val_col_pos] == pref {
                        end += 1;
                    } else {
                        break;
                    }
                }
                for vi in 0..total_val_count {
                    for si in i..end {
                        col_entries.push(ColEntry {
                            slot_idx: Some(si),
                            val_idx: Some(vi),
                            is_grand: false,
                        });
                    }
                }
                i = end;
            }
        }
        if show_col_grand {
            for vi in 0..total_val_count {
                col_entries.push(ColEntry {
                    slot_idx: None,
                    val_idx: Some(vi),
                    is_grand: true,
                });
            }
        }
    }
    debug_assert_eq!(total_cols, (row_label_cols + col_entries.len()).max(1).max(header_width));

    let value_captions = model.value_captions(source_sheet);
    let val_caption = |vi: usize| -> String {
        if vi < base_val_count {
            value_captions[vi].clone()
        } else {
            parsed_calc_fields[vi - base_val_count].0.clone()
        }
    };

    // 表头构建
    let mut headers: Vec<Vec<String>> = Vec::with_capacity(header_rows);
    let mut header_values = HashMap::new();
    let mut column_merges = Vec::new();
    let mut meta = PivotGridMetaInner {
        anchor: model.anchor,
        body_cols: total_cols.max(1) as u32,
        page_filter_rows,
        row_label_cols: row_label_cols as u32,
        theme_accent_palette: model.last_meta.theme_accent_palette,
        source_row_count,
        matched_row_count,
        ranked_rows,
        ranked_cols,
        date_predicates,
        date_styles,
        date_reference_day,
        ..Default::default()
    };

    // 记录页筛选行元信息与下拉按钮
    for _ in 0..page_used_rows {
        meta.row_kinds.push(PivotRowKind::PageFilter);
        meta.row_indents.push(0);
        meta.row_paths_by_grid_row.push(None);
        meta.row_value_idx.push(None);
        meta.row_subtotal_agg.push(None);
    }
    for (fi, (fname, _)) in page_filters.iter().enumerate() {
        let active = !spec.filters[fi].keep.is_empty();
        let (rel_r, rel_c1, rel_c2) = page_offsets[fi];
        meta.page_filter_offsets.push((rel_r, rel_c1, rel_c2));
        meta.filter_buttons.push(PivotFilterButton {
            row: r0 + rel_r,
            col: c0 + rel_c2,
            target: PivotFilterTarget::PageFilter(fi),
            active,
            label: fname.clone(),
        });
    }
    if !page_filters.is_empty() {
        meta.row_kinds.push(PivotRowKind::Blank);
        meta.row_indents.push(0);
        meta.row_paths_by_grid_row.push(None);
        meta.row_value_idx.push(None);
        meta.row_subtotal_agg.push(None);
    }

    let head_start_row = r0 + meta.page_filter_rows;
    let mut col_paths_by_grid_col: Vec<Option<Vec<String>>> = vec![None; total_cols];
    let mut col_is_grand_total = vec![false; total_cols];
    let mut col_is_subtotal = vec![false; total_cols];
    let mut col_subtotal_agg: Vec<Option<Agg>> = vec![None; total_cols];
    let mut col_value_idx: Vec<Option<usize>> = vec![None; total_cols];

    for (ci, entry) in col_entries.iter().enumerate() {
        let gc = row_label_cols + ci;
        if gc >= total_cols {
            continue;
        }
        col_value_idx[gc] = entry.val_idx;
        col_is_grand_total[gc] = entry.is_grand;
        if let Some(si) = entry.slot_idx {
            match &col_slots[si] {
                ActiveColSlot::Leaf(p) => col_paths_by_grid_col[gc] = Some(p.clone()),
                ActiveColSlot::Collapsed { prefix, agg } => {
                    col_paths_by_grid_col[gc] = Some(prefix.clone());
                    col_subtotal_agg[gc] = *agg;
                }
                ActiveColSlot::Subtotal { prefix, agg } => {
                    col_paths_by_grid_col[gc] = Some(prefix.clone());
                    col_is_subtotal[gc] = true;
                    col_subtotal_agg[gc] = *agg;
                }
            }
        }
    }

    let fill_row_headers = |row_vec: &mut [String],
                            target_row: u32,
                            buttons: &mut Vec<PivotFilterButton>| {
        if !opts.show_headers {
            return;
        }
        if values_on_rows && spec.rows.is_empty() {
            if !row_vec.is_empty() {
                row_vec[0] = opts.data_caption.clone();
            }
            return;
        }
        if !spec.rows.is_empty() && opts.report_layout == ReportLayout::Compact {
            row_vec[0] = "行标签".into();
            let active = opts.row_ext.iter().any(AxisFieldExt::is_filtered);
            buttons.push(PivotFilterButton {
                row: target_row,
                col: c0,
                target: PivotFilterTarget::RowField(0),
                active,
                label: row_hdr(0),
            });
        } else if values_on_rows {
            let mut col_cursor = 0usize;
            for i in 0..=spec.rows.len() {
                if i == val_row_pos {
                    if col_cursor < row_vec.len() {
                        row_vec[col_cursor] = opts.data_caption.clone();
                    }
                    col_cursor += 1;
                }
                if i < spec.rows.len() {
                    if col_cursor < row_vec.len() {
                        row_vec[col_cursor] = row_hdr(i);
                        let active = opts
                            .row_ext
                            .get(i)
                            .is_some_and(AxisFieldExt::is_filtered);
                        buttons.push(PivotFilterButton {
                            row: target_row,
                            col: c0 + col_cursor as u32,
                            target: PivotFilterTarget::RowField(i),
                            active,
                            label: row_vec[col_cursor].clone(),
                        });
                    }
                    col_cursor += 1;
                }
            }
        } else {
            for i in 0..spec.rows.len() {
                if i < row_vec.len() {
                    row_vec[i] = row_hdr(i);
                    let active = opts
                        .row_ext
                        .get(i)
                        .is_some_and(AxisFieldExt::is_filtered);
                    buttons.push(PivotFilterButton {
                        row: target_row,
                        col: c0 + i as u32,
                        target: PivotFilterTarget::RowField(i),
                        active,
                        label: row_vec[i].clone(),
                    });
                }
            }
        }
    };

    // 生成表头行（0 列字段 = 1 行；1 列字段 = 2 行或 3 行；多列字段 = depth + 1/+2 行）
    if spec.cols.is_empty() {
        if !values_on_rows && total_val_count > 1 && !opts.hide_values_row {
            let mut title = vec![String::new(); total_cols];
            if opts.show_headers && row_label_cols < total_cols {
                title[row_label_cols] = opts.data_caption.clone();
            }
            headers.push(title);
        }
        let field_header_row = head_start_row + headers.len() as u32;
        let mut h = vec![String::new(); total_cols];
        fill_row_headers(&mut h, field_header_row, &mut meta.filter_buttons);
        if values_on_rows {
            if row_label_cols < total_cols {
                h[row_label_cols] = "汇总".into();
            }
        } else {
            for vi in 0..total_val_count {
                let gc = row_label_cols + vi;
                if gc < total_cols {
                    h[gc] = val_caption(vi);
                }
            }
        }
        headers.push(h);
    } else if !interleaved_col_vals {
        let has_multi_vals = !values_on_rows && total_val_count > 1;
        let slot_width = if values_on_rows { 1 } else { total_val_count.max(1) };
        let grand_base = row_label_cols + col_slots.len() * slot_width;

        // 第 0 行：列字段标签行
        let mut top_h = vec![String::new(); total_cols];
        if !values_on_rows && !spec.rows.is_empty() && total_val_count == 1 {
            top_h[0] = val_caption(0);
        }
        let compact = opts.report_layout == ReportLayout::Compact;
        let visible_fields = if compact { 1 } else { spec.cols.len() };
        if opts.show_headers {
            for di in 0..visible_fields {
                let gc = (row_label_cols + di).min(total_cols - 1);
                top_h[gc] = if compact { "列标签".into() } else { col_hdr(di) };
                let active = if compact {
                    opts.col_ext.iter().any(AxisFieldExt::is_filtered)
                } else {
                    opts.col_ext.get(di).is_some_and(AxisFieldExt::is_filtered)
                };
                meta.filter_buttons.push(PivotFilterButton {
                    row: head_start_row,
                    col: c0 + gc as u32,
                    target: PivotFilterTarget::ColField(di),
                    active,
                    label: col_hdr(di),
                });
            }
            if has_multi_vals
                && !compact
                && let Some(cell) = top_h.get_mut(row_label_cols + spec.cols.len())
            {
                *cell = opts.data_caption.clone();
            }
        }
        headers.push(top_h);

        let col_depth = spec.cols.len();
        let first_label_row = meta.page_filter_rows + 1;
        let last_label_row = first_label_row + col_depth as u32 - 1 + u32::from(has_multi_vals);
        for lvl in 0..col_depth {
            let mut h = vec![String::new(); total_cols];
            let label_row = first_label_row + lvl as u32;
            let hr = r0 + label_row;
            let repeat = !opts.merge_labels
                && (opts.repeat_labels || opts.col_ext.get(lvl).is_some_and(|f| f.repeat_labels));
            let mut i = 0;
            while i < col_slots.len() {
                let slot = &col_slots[i];
                let gc = row_label_cols + i * slot_width;
                let Some(prefix) = slot.header_prefix(lvl) else {
                    if let ActiveColSlot::Subtotal { agg, .. } = slot
                        && slot.path().len() == lvl + 1
                    {
                        let label = fmt_col_key(lvl, &slot.path()[lvl]);
                        let suffix = agg.map(|a| a.label()).unwrap_or("汇总");
                        for vi in 0..slot_width {
                            let col = (gc + vi) as u32;
                            h[gc + vi] = if has_multi_vals {
                                if let Some(a) = agg {
                                    format!("{label} {} ({})", val_caption(vi), a.label())
                                } else {
                                    format!("{label} {}", val_caption(vi))
                                }
                            } else {
                                format!("{label} {suffix}")
                            };
                            if opts.merge_labels && label_row < last_label_row {
                                column_merges.push((label_row, col, last_label_row, col));
                            }
                        }
                    } else if opts.merge_labels
                        && slot_width > 1
                        && matches!(slot, ActiveColSlot::Collapsed { .. })
                    {
                        column_merges.push((
                            label_row,
                            gc as u32,
                            label_row,
                            (gc + slot_width - 1) as u32,
                        ));
                    }
                    i += 1;
                    continue;
                };
                let mut end = i + 1;
                while end < col_slots.len() && col_slots[end].header_prefix(lvl) == Some(prefix) {
                    end += 1;
                }
                let next_col = row_label_cols + end * slot_width;
                let label_end = if repeat { next_col } else { gc + 1 };
                let value = col_label_val(lvl, &prefix[lvl]);
                let label = value.display();
                for (c, cell) in h.iter_mut().enumerate().take(label_end).skip(gc) {
                    cell.clone_from(&label);
                    if !matches!(value, Value::Text(_)) {
                        header_values.insert((headers.len(), c), value.clone());
                    }
                }
                if opts.merge_labels && next_col > gc + 1 {
                    column_merges.push((label_row, gc as u32, label_row, (next_col - 1) as u32));
                }
                if lvl + 1 < col_depth {
                    meta.collapse_buttons.push(PivotCollapseButton {
                        row: hr,
                        col: c0 + gc as u32,
                        is_row: false,
                        path: prefix.to_vec(),
                        collapsed: matches!(slot, ActiveColSlot::Collapsed { .. })
                            && slot.path().len() == lvl + 1,
                    });
                }
                i = end;
            }
            if lvl == 0 && show_col_grand {
                for vi in 0..slot_width {
                    h[grand_base + vi] = if has_multi_vals {
                        format!("{}汇总", val_caption(vi))
                    } else {
                        grand_caption.to_string()
                    };
                    if opts.merge_labels && label_row < last_label_row {
                        let c = (grand_base + vi) as u32;
                        column_merges.push((label_row, c, last_label_row, c));
                    }
                }
            }
            if !has_multi_vals && lvl + 1 == col_depth {
                fill_row_headers(&mut h, hr, &mut meta.filter_buttons);
            }
            headers.push(h);
        }

        if has_multi_vals {
            let last_head_row = head_start_row + headers.len() as u32;
            let mut bottom_h = vec![String::new(); total_cols];
            fill_row_headers(&mut bottom_h, last_head_row, &mut meta.filter_buttons);
            for (si, slot) in col_slots.iter().enumerate() {
                if matches!(slot, ActiveColSlot::Subtotal { .. }) {
                    continue;
                }
                let base_c = row_label_cols + si * total_val_count;
                for vi in 0..total_val_count {
                    if base_c + vi < total_cols {
                        bottom_h[base_c + vi] = val_caption(vi);
                    }
                }
            }
            headers.push(bottom_h);
        }
    } else {
        // 交错列值字段（例如 `[Σ 值, 年份]` 或 `[年份, Σ 值, 季度]`）
        let compact = opts.report_layout == ReportLayout::Compact;
        let mut top_h = vec![String::new(); total_cols];
        if opts.show_headers {
            if compact {
                let gc = row_label_cols.min(total_cols - 1);
                top_h[gc] = "列标签".into();
                let active = opts.col_ext.iter().any(AxisFieldExt::is_filtered);
                meta.filter_buttons.push(PivotFilterButton {
                    row: head_start_row,
                    col: c0 + gc as u32,
                    target: PivotFilterTarget::ColField(0),
                    active,
                    label: col_hdr(0),
                });
            } else {
                let mut offset = 0usize;
                for di in 0..=spec.cols.len() {
                    if di == val_col_pos {
                        let gc = row_label_cols + offset;
                        if gc < total_cols {
                            top_h[gc] = opts.data_caption.clone();
                        }
                        offset += 1;
                    }
                    if di < spec.cols.len() {
                        let gc = row_label_cols + offset;
                        if gc < total_cols {
                            top_h[gc] = col_hdr(di);
                            let active = opts.col_ext.get(di).is_some_and(AxisFieldExt::is_filtered);
                            meta.filter_buttons.push(PivotFilterButton {
                                row: head_start_row,
                                col: c0 + gc as u32,
                                target: PivotFilterTarget::ColField(di),
                                active,
                                label: col_hdr(di),
                            });
                        }
                        offset += 1;
                    }
                }
            }
        }
        headers.push(top_h);

        let col_levels = spec.cols.len() + 1;
        let first_label_row = meta.page_filter_rows + 1;
        let last_label_row = first_label_row + col_levels as u32 - 1;
        for h_lvl in 0..col_levels {
            let mut h = vec![String::new(); total_cols];
            let label_row = first_label_row + h_lvl as u32;
            let hr = r0 + label_row;
            let mut ci = 0usize;
            while ci < col_entries.len() {
                let gc = row_label_cols + ci;
                let entry = col_entries[ci];
                if entry.is_grand {
                    if h_lvl == 0
                        && let Some(vi) = entry.val_idx
                    {
                        h[gc] = format!("{}汇总", val_caption(vi));
                        if opts.merge_labels && label_row < last_label_row {
                            column_merges.push((label_row, gc as u32, last_label_row, gc as u32));
                        }
                    }
                    ci += 1;
                    continue;
                }
                let Some(si) = entry.slot_idx else {
                    ci += 1;
                    continue;
                };
                let slot = &col_slots[si];
                if h_lvl == val_col_pos {
                    if matches!(slot, ActiveColSlot::Subtotal { .. }) && slot.path().len() <= val_col_pos {
                        ci += 1;
                        continue;
                    }
                    let vi = entry.val_idx.unwrap_or(0);
                    let outer_pref = slot.path().get(..val_col_pos);
                    let mut end = ci + 1;
                    while end < col_entries.len() {
                        let e2 = col_entries[end];
                        if e2.is_grand || e2.val_idx != Some(vi) {
                            break;
                        }
                        let Some(si2) = e2.slot_idx else { break };
                        let s2 = &col_slots[si2];
                        if (matches!(s2, ActiveColSlot::Subtotal { .. }) && s2.path().len() <= val_col_pos)
                            || s2.path().get(..val_col_pos) != outer_pref
                        {
                            break;
                        }
                        end += 1;
                    }
                    let caption = val_caption(vi);
                    let repeat = !opts.merge_labels && opts.repeat_labels;
                    let fill_end = if repeat { row_label_cols + end } else { gc + 1 };
                    for cell in h.iter_mut().take(fill_end).skip(gc) {
                        cell.clone_from(&caption);
                    }
                    if opts.merge_labels && end > ci + 1 {
                        column_merges.push((
                            label_row,
                            gc as u32,
                            label_row,
                            (row_label_cols + end - 1) as u32,
                        ));
                    }
                    ci = end;
                } else {
                    let field_lvl = if h_lvl < val_col_pos { h_lvl } else { h_lvl - 1 };
                    let Some(prefix) = slot.header_prefix(field_lvl) else {
                        if let ActiveColSlot::Subtotal { agg, .. } = slot
                            && slot.path().len() == field_lvl + 1
                        {
                            let label = fmt_col_key(field_lvl, &slot.path()[field_lvl]);
                            let suffix = agg.map(|a| a.label()).unwrap_or("汇总");
                            h[gc] = if let Some(vi) = entry.val_idx {
                                if let Some(a) = agg {
                                    format!("{label} {} ({})", val_caption(vi), a.label())
                                } else {
                                    format!("{label} {}", val_caption(vi))
                                }
                            } else {
                                format!("{label} {suffix}")
                            };
                            if opts.merge_labels && label_row < last_label_row {
                                column_merges.push((label_row, gc as u32, last_label_row, gc as u32));
                            }
                        }
                        ci += 1;
                        continue;
                    };
                    let mut end = ci + 1;
                    while end < col_entries.len() {
                        let e2 = col_entries[end];
                        if e2.is_grand {
                            break;
                        }
                        if h_lvl > val_col_pos && e2.val_idx != entry.val_idx {
                            break;
                        }
                        let Some(si2) = e2.slot_idx else { break };
                        if col_slots[si2].header_prefix(field_lvl) != Some(prefix) {
                            break;
                        }
                        end += 1;
                    }
                    let value = col_label_val(field_lvl, &prefix[field_lvl]);
                    let label = value.display();
                    let repeat = !opts.merge_labels
                        && (opts.repeat_labels
                            || opts.col_ext.get(field_lvl).is_some_and(|f| f.repeat_labels));
                    let fill_end = if repeat { row_label_cols + end } else { gc + 1 };
                    for (c, cell) in h.iter_mut().enumerate().take(fill_end).skip(gc) {
                        cell.clone_from(&label);
                        if !matches!(value, Value::Text(_)) {
                            header_values.insert((headers.len(), c), value.clone());
                        }
                    }
                    if opts.merge_labels && end > ci + 1 {
                        column_merges.push((
                            label_row,
                            gc as u32,
                            label_row,
                            (row_label_cols + end - 1) as u32,
                        ));
                    }
                    if field_lvl + 1 < spec.cols.len() {
                        meta.collapse_buttons.push(PivotCollapseButton {
                            row: hr,
                            col: c0 + gc as u32,
                            is_row: false,
                            path: prefix.to_vec(),
                            collapsed: matches!(slot, ActiveColSlot::Collapsed { .. })
                                && slot.path().len() == field_lvl + 1,
                        });
                    }
                    ci = end;
                }
            }
            if h_lvl + 1 == col_levels {
                fill_row_headers(&mut h, hr, &mut meta.filter_buttons);
            }
            headers.push(h);
        }
    }

    debug_assert_eq!(headers.len(), header_rows);
    meta.header_rows = headers.len() as u32;
    for _ in 0..headers.len() {
        meta.row_kinds.push(PivotRowKind::Header);
        meta.row_indents.push(0);
        meta.row_paths_by_grid_row.push(None);
        meta.row_value_idx.push(None);
        meta.row_subtotal_agg.push(None);
    }

    // 7. 组装数据行（支持多级小计 Top/Bottom/Off、自定义多函数小计、多级折叠/展开、Compact/Outline/Tabular 与 Σ 值在行轴）
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(estimated_rows);
    let mut row_kinds_data: Vec<PivotRowKind> = Vec::with_capacity(estimated_rows);
    let mut row_indents_data: Vec<u8> = Vec::with_capacity(estimated_rows);
    let mut row_paths_data: Vec<Option<Vec<String>>> = Vec::with_capacity(estimated_rows);
    let mut row_value_idx_data: Vec<Option<usize>> = Vec::with_capacity(estimated_rows);
    let mut row_subtotal_agg_data: Vec<Option<Agg>> = Vec::with_capacity(estimated_rows);
    let compact_indent = |lvl: usize| -> u8 {
        (lvl.saturating_mul(opts.compact_indent as usize)).min(15) as u8
    };
    // 为 ShowAs（占行/列/总计/父级百分比与索引）按需保留真实聚合分母；全部为 ShowAs::Normal 时零分配
    let mut true_row_totals: Vec<Vec<Value>> = if need_true_row_totals {
        Vec::with_capacity(estimated_rows)
    } else {
        Vec::new()
    };
    let mut true_parent_row_totals: HashMap<(Vec<String>, usize, usize), Value> = HashMap::new();
    let mut true_parent_col_totals: Vec<ParentColumnTotals> = Vec::new();
    let mut grand_total_row: Option<usize> = None;

    // One set of denominators per source group, shared by its value rows.
    let parent_col_values: Vec<_> = spec.values.iter().enumerate()
        .filter(|(_, v)| matches!(v.show_as, ShowAs::PercentOfParentCol | ShowAs::PercentOfParent))
        .map(|(vi, _)| vi).collect();
    let col_parent_prefixes: Vec<Vec<String>> = if !parent_col_values.is_empty() && spec.cols.len() >= 2 {
        let mut seen: FxHashSet<Vec<String>> = FxHashSet::default();
        let mut prefs = Vec::new();
        for cp in col_paths_by_grid_col.iter().flatten() {
            for len in 1..cp.len() {
                let p = cp[..len].to_vec();
                if seen.insert(p.clone()) {
                    prefs.push(p);
                }
            }
        }
        prefs
    } else {
        Vec::new()
    };
    let need_true_parent_col = !col_parent_prefixes.is_empty();
    if need_true_parent_col {
        true_parent_col_totals.reserve(estimated_rows);
    }

    // 按层缓存格式化后的行标签，避免 10k+ 行重复日期转换与 String/Arc 分配
    let mut row_label_caches: Vec<FxHashMap<String, Value>> =
        (0..spec.rows.len()).map(|_| FxHashMap::default()).collect();
    let mut cached_row_label = |depth: usize, raw: &str| -> Value {
        if let Some(v) = row_label_caches[depth].get(raw) {
            return v.clone();
        }
        let v = row_label(depth, raw);
        row_label_caches[depth].insert(raw.to_owned(), v.clone());
        v
    };

    let (col_parent_prefix_idx, col_parent_depths): (FxHashMap<Vec<String>, usize>, Vec<usize>) = {
        let mut idx_map: FxHashMap<Vec<String>, usize> =
            FxHashMap::with_capacity_and_hasher(col_parent_prefixes.len(), Default::default());
        let mut depths: Vec<usize> = Vec::new();
        for (i, pref) in col_parent_prefixes.iter().enumerate() {
            idx_map.insert(pref.clone(), i);
            let d = pref.len();
            if !depths.contains(&d) {
                depths.push(d);
            }
        }
        depths.sort_unstable();
        (idx_map, depths)
    };

    let eval_parent_col_totals_for_cm =
        |cols_map: &RowCols, row_sub_agg: Option<Agg>| -> ParentColumnTotals {
            let mut out = HashMap::new();
            if !need_true_parent_col || cols_map.is_empty() {
                return None;
            }
            // Single O(C * depth) pass over `cols_map` instead of O(|prefixes| * C).
            let mut acc_by_pref: FxHashMap<usize, CellBucket> = Default::default();
            cols_map.for_each(|cp, b| {
                for &d in &col_parent_depths {
                    if d <= cp.len()
                        && let Some(&pi) = col_parent_prefix_idx.get(&cp[..d])
                    {
                        let entry = acc_by_pref.entry(pi).or_insert_with(make_bucket);
                        merge_bucket(entry, b);
                    }
                }
            });
            for (pi, merged) in acc_by_pref {
                let pref = &col_parent_prefixes[pi];
                for &vi in &parent_col_values {
                    let v = finish_slot_agg(&merged, vi, row_sub_agg);
                    if !matches!(v, Value::Empty) {
                        out.insert((pref.clone(), vi), v);
                    }
                }
            }
            (!out.is_empty()).then(|| Arc::new(out))
        };

    let eval_row_totals_for_cm = |cols_map: &RowCols, row_sub_agg: Option<Agg>| -> Vec<Value> {
        if let Some(b) = cols_map.single_bucket() {
            return (0..total_val_count)
                .map(|vi| finish_slot_agg(b, vi, row_sub_agg))
                .collect();
        }
        let mut row_all = make_bucket();
        let mut matched = false;
        cols_map.for_each(|_, b| {
            merge_bucket(&mut row_all, b);
            matched = true;
        });
        if !matched {
            return vec![Value::Empty; total_val_count];
        }
        (0..total_val_count)
            .map(|vi| finish_slot_agg(&row_all, vi, row_sub_agg))
            .collect()
    };

    // Pre-index Collapsed/Subtotal column slot prefixes once so `fill_row_values_for_agg` runs in
    // O(C * depth) per row instead of O(C^2).
    let (col_slot_prefix_map, col_slot_to_pidx, col_slot_prefix_depths, has_grand_col_entry): (
        FxHashMap<Vec<String>, usize>,
        Vec<Option<usize>>,
        Vec<usize>,
        bool,
    ) = if spec.cols.is_empty() {
        (Default::default(), Vec::new(), Vec::new(), false)
    } else {
        let mut pmap: FxHashMap<Vec<String>, usize> = Default::default();
        let mut slot_pidx: Vec<Option<usize>> = Vec::with_capacity(col_slots.len());
        let mut depths: Vec<usize> = Vec::new();
        for slot in &col_slots {
            match slot {
                ActiveColSlot::Leaf(_) => slot_pidx.push(None),
                ActiveColSlot::Collapsed { prefix, .. }
                | ActiveColSlot::Subtotal { prefix, .. } => {
                    let next = pmap.len();
                    let pidx = *pmap.entry(prefix.clone()).or_insert(next);
                    slot_pidx.push(Some(pidx));
                    let d = prefix.len();
                    if !depths.contains(&d) {
                        depths.push(d);
                    }
                }
            }
        }
        depths.sort_unstable();
        let has_grand = col_entries.iter().any(|e| e.is_grand);
        (pmap, slot_pidx, depths, has_grand)
    };
    let has_col_prefix_slots = !col_slot_prefix_map.is_empty();

    let fill_row_values_for_agg = |cols_map: &RowCols,
                                   row_vi: Option<usize>,
                                   row_sub_agg: Option<Agg>,
                                   out: &mut [Value]| {
        if cols_map.is_empty() {
            return;
        }
        if spec.cols.is_empty() {
            let Some(b) = cols_map.single_bucket() else {
                return;
            };
            for (cell, entry) in out.iter_mut().zip(col_entries.iter()) {
                let Some(vi) = row_vi.or(entry.val_idx) else {
                    continue;
                };
                *cell = finish_slot_agg(b, vi, row_sub_agg);
            }
            return;
        }
        // Single O(C * depth) pass to pre-aggregate every needed column subtotal/collapsed prefix
        // (and row grand total simultaneously if present).
        let mut pref_buckets: FxHashMap<usize, CellBucket> = Default::default();
        let mut row_all_cache: Option<CellBucket> = None;
        let need_row_all = has_grand_col_entry && cols_map.single_bucket().is_none();
        if has_col_prefix_slots || need_row_all {
            cols_map.for_each(|cp, b| {
                if need_row_all {
                    let acc = row_all_cache.get_or_insert_with(make_bucket);
                    merge_bucket(acc, b);
                }
                if has_col_prefix_slots {
                    for &d in &col_slot_prefix_depths {
                        if d <= cp.len()
                            && let Some(&pidx) = col_slot_prefix_map.get(&cp[..d])
                        {
                            let entry = pref_buckets.entry(pidx).or_insert_with(make_bucket);
                            merge_bucket(entry, b);
                        }
                    }
                }
            });
        }
        for (cell, entry) in out.iter_mut().zip(col_entries.iter()) {
            let Some(vi) = row_vi.or(entry.val_idx) else {
                continue;
            };
            if entry.is_grand {
                if let Some(b) = cols_map.single_bucket() {
                    *cell = finish_slot_agg(b, vi, row_sub_agg);
                } else if let Some(row_all) = row_all_cache.as_ref() {
                    *cell = finish_slot_agg(row_all, vi, row_sub_agg);
                }
            } else if let Some(si) = entry.slot_idx {
                let col_agg = col_slots[si].subtotal_agg();
                match &col_slots[si] {
                    ActiveColSlot::Leaf(cp) => {
                        if let Some(b) = cols_map.get(cp) {
                            *cell = finish_slot_agg(b, vi, row_sub_agg.or(col_agg));
                        }
                    }
                    ActiveColSlot::Collapsed { .. } | ActiveColSlot::Subtotal { .. } => {
                        if let Some(pidx) = col_slot_to_pidx[si]
                            && let Some(b) = pref_buckets.get(&pidx)
                        {
                            *cell = finish_slot_agg(b, vi, row_sub_agg.or(col_agg));
                        }
                    }
                }
            }
        }
    };

    let merge_cols_maps = |ids: &[usize]| -> RowCols {
        if spec.cols.is_empty() {
            let mut acc: Option<CellBucket> = None;
            for &rid in ids {
                if let Some(b) = data.rows[rid].1.single_bucket() {
                    let entry = acc.get_or_insert_with(make_bucket);
                    merge_bucket(entry, b);
                }
            }
            return match acc {
                Some(b) => RowCols::Single(Vec::new(), b),
                None => RowCols::Empty,
            };
        }
        let mut out = RowCols::Empty;
        for &rid in ids {
            out.merge_from(&data.rows[rid].1, &make_bucket);
        }
        out
    };
    // 开启「分类汇总中包含隐藏项目」时，预构建 O(R * depth) 前缀聚合表，避免每个小计 O(R) 全扫 unfiltered_data。
    let (unfiltered_prefix_index, unfiltered_leaf_index): (
        FxHashMap<Vec<String>, RowCols>,
        FxHashMap<&[String], usize>,
    ) = if track_hidden_for_subtotals {
        let mut pmap: FxHashMap<Vec<String>, RowCols> = Default::default();
        let mut lmap: FxHashMap<&[String], usize> =
            FxHashMap::with_capacity_and_hasher(unfiltered_data.rows.len(), Default::default());
        for (uid, (rp, cm)) in unfiltered_data.rows.iter().enumerate() {
            lmap.insert(rp.as_slice(), uid);
            // Aggregate every strict prefix `0..rp.len()` (including grand total `&[]`).
            for d in 0..rp.len() {
                pmap.entry(rp[..d].to_vec())
                    .or_default()
                    .merge_from(cm, &make_bucket);
            }
        }
        (pmap, lmap)
    } else {
        (Default::default(), Default::default())
    };
    static EMPTY_ROW_COLS: RowCols = RowCols::Empty;
    let merge_prefix_for_subtotal = |prefix: &[String], fallback_ids: &[usize]| -> RowColsRef<'_> {
        if !track_hidden_for_subtotals {
            return RowColsRef::Owned(merge_cols_maps(fallback_ids));
        }
        if prefix.len() == spec.rows.len() {
            if let Some(&uid) = unfiltered_leaf_index.get(prefix) {
                return RowColsRef::Borrowed(&unfiltered_data.rows[uid].1);
            }
            return RowColsRef::Borrowed(&EMPTY_ROW_COLS);
        }
        match unfiltered_prefix_index.get(prefix) {
            Some(cm) => RowColsRef::Borrowed(cm),
            None => RowColsRef::Borrowed(&EMPTY_ROW_COLS),
        }
    };

    let leaf_row_cm = |rp: &[String], rid: usize| -> &RowCols {
        if track_hidden_for_subtotals {
            unfiltered_leaf_index
                .get(rp)
                .map_or(&EMPTY_ROW_COLS, |&uid| &unfiltered_data.rows[uid].1)
        } else {
            &data.rows[rid].1
        }
    };

    // 预计算多级行路径所有非空真前缀的真实聚合分母，供任意层级「占父行汇总% / 占父级汇总%」使用
    let uses_parent_row = |vi: usize| spec.values.get(vi).is_some_and(|value| {
        matches!(value.show_as, ShowAs::PercentOfParentRow | ShowAs::PercentOfParent)
    });
    if spec.rows.len() >= 2 && (0..spec.values.len()).any(uses_parent_row) {
        let mut vals_buf = vec![Value::Empty; col_entries.len()];
        let mut record_parent = |pref: &Vec<String>, cm: &RowCols| {
            if values_on_rows {
                for vi in (0..spec.values.len()).filter(|&vi| uses_parent_row(vi)) {
                    vals_buf.fill(Value::Empty);
                    fill_row_values_for_agg(cm, Some(vi), None, &mut vals_buf);
                    for (ci, v) in vals_buf.iter().enumerate() {
                        if !matches!(v, Value::Empty) {
                            true_parent_row_totals
                                .insert((pref.clone(), row_label_cols + ci, vi), v.clone());
                        }
                    }
                }
            } else {
                vals_buf.fill(Value::Empty);
                fill_row_values_for_agg(cm, None, None, &mut vals_buf);
                for (ci, v) in vals_buf.iter().enumerate() {
                    if !matches!(v, Value::Empty)
                        && let Some(vi) = col_value_idx.get(row_label_cols + ci).copied().flatten()
                        && uses_parent_row(vi)
                    {
                        true_parent_row_totals
                            .insert((pref.clone(), row_label_cols + ci, vi), v.clone());
                    }
                }
            }
        };
        if track_hidden_for_subtotals {
            let mut seen_prefs: FxHashSet<Vec<String>> = FxHashSet::default();
            for rp in &row_paths {
                for depth in 1..rp.len() {
                    let pref = rp[..depth].to_vec();
                    if seen_prefs.insert(pref.clone())
                        && let Some(cm) = unfiltered_prefix_index.get(&pref)
                    {
                        record_parent(&pref, cm);
                    }
                }
            }
        } else {
            let mut prefix_cms: FxHashMap<Vec<String>, RowCols> = FxHashMap::default();
            for (idx, rp) in row_paths.iter().enumerate() {
                let cm = &data.rows[row_ids[idx]].1;
                if cm.is_empty() {
                    continue;
                }
                for depth in 1..rp.len() {
                    let pref = rp[..depth].to_vec();
                    prefix_cms.entry(pref).or_default().merge_from(cm, &make_bucket);
                }
            }
            for (pref, cm) in &prefix_cms {
                record_parent(pref, cm);
            }
        }
    }

    let data_start_row = head_start_row + meta.header_rows;
    let compact = opts.report_layout == ReportLayout::Compact;

    if values_on_rows {
        if spec.rows.is_empty() {
            // Σ 值单独位于行区：每项值字段独立成行
            let all_cm = merge_prefix_for_subtotal(&[], &row_ids);
            let rt = need_true_row_totals.then(|| eval_row_totals_for_cm(&all_cm, None));
            let pct = eval_parent_col_totals_for_cm(&all_cm, None);
            for vi in 0..total_val_count {
                let mut line = vec![Value::Empty; total_cols];
                line[0] = Value::text(val_caption(vi));
                fill_row_values_for_agg(&all_cm, Some(vi), None, &mut line[row_label_cols..]);
                rows.push(line);
                row_kinds_data.push(PivotRowKind::Detail);
                row_indents_data.push(0);
                row_paths_data.push(Some(Vec::new()));
                row_value_idx_data.push(Some(vi));
                row_subtotal_agg_data.push(None);
                if let Some(rt) = &rt {
                    true_row_totals.push(rt.clone());
                }
                if need_true_parent_col {
                    true_parent_col_totals.push(pct.clone());
                }
            }
        } else if val_row_pos >= spec.rows.len() {
            // Σ 值位于行区最末（最常见：`[区域, Σ 值]` 或 `[区域, 城市, Σ 值]`）
            if spec.rows.len() == 1 {
                let repeat_0 = opts.repeat_labels
                    || opts.row_ext.first().is_some_and(|e| e.repeat_labels);
                for (idx, rp) in row_paths.iter().enumerate() {
                    let cm = leaf_row_cm(rp, row_ids[idx]);
                    let rt = need_true_row_totals.then(|| eval_row_totals_for_cm(cm, None));
                    let pct = eval_parent_col_totals_for_cm(cm, None);
                    if compact || opts.report_layout == ReportLayout::Outline {
                        let mut hdr_line = vec![Value::Empty; total_cols];
                        hdr_line[0] = cached_row_label(0, &rp[0]);
                        rows.push(hdr_line);
                        row_kinds_data.push(PivotRowKind::GroupHeader(0));
                        row_indents_data.push(0);
                        row_paths_data.push(Some(rp.clone()));
                        row_value_idx_data.push(None);
                        row_subtotal_agg_data.push(None);
                        if need_true_row_totals {
                            true_row_totals.push(Vec::new());
                        }
                        if need_true_parent_col {
                            true_parent_col_totals.push(None);
                        }
                    }
                    for vi in 0..total_val_count {
                        let mut line = vec![Value::Empty; total_cols];
                        if compact {
                            line[0] = Value::text(val_caption(vi));
                        } else {
                            if (opts.report_layout == ReportLayout::Tabular && vi == 0) || repeat_0 {
                                line[0] = cached_row_label(0, &rp[0]);
                            }
                            line[1] = Value::text(val_caption(vi));
                        }
                        fill_row_values_for_agg(cm, Some(vi), None, &mut line[row_label_cols..]);
                        rows.push(line);
                        row_kinds_data.push(PivotRowKind::Detail);
                        row_indents_data.push(if compact { compact_indent(1) } else { 0 });
                        row_paths_data.push(Some(rp.clone()));
                        row_value_idx_data.push(Some(vi));
                        row_subtotal_agg_data.push(None);
                        if let Some(rt) = &rt {
                            true_row_totals.push(rt.clone());
                        }
                        if need_true_parent_col {
                            true_parent_col_totals.push(pct.clone());
                        }
                    }
                }
            } else {
                let (layout, buttons) = row_layout;
                let mut layout_to_emitted: Vec<usize> = Vec::with_capacity(layout.len());
                let mut previous: &[String] = &[];
                let val_col_idx = spec.rows.len();
                for row in layout {
                    layout_to_emitted.push(rows.len());
                    let depth = row.depth;
                    let path = &row_paths[row.leaves.start][..=depth];
                    match row.kind {
                        PivotRowKind::Blank => {
                            rows.push(vec![Value::Empty; total_cols]);
                            row_kinds_data.push(PivotRowKind::Blank);
                            row_indents_data.push(0);
                            row_paths_data.push(Some(path.to_vec()));
                            row_value_idx_data.push(None);
                            row_subtotal_agg_data.push(None);
                            if need_true_row_totals {
                                true_row_totals.push(Vec::new());
                            }
                            if need_true_parent_col {
                                true_parent_col_totals.push(None);
                            }
                        }
                        PivotRowKind::GroupHeader(_) => {
                            let mut line = vec![Value::Empty; total_cols];
                            let col = if compact { 0 } else { depth };
                            line[col] = cached_row_label(depth, &path[depth]);
                            if !compact {
                                for d in 0..depth {
                                    let repeated = opts.repeat_labels
                                        || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                    if repeated {
                                        line[d] = cached_row_label(d, &path[d]);
                                    }
                                }
                            }
                            previous = path;
                            rows.push(line);
                            row_kinds_data.push(row.kind);
                            row_indents_data.push(if compact { compact_indent(depth) } else { 0 });
                            row_paths_data.push(Some(path.to_vec()));
                            row_value_idx_data.push(None);
                            row_subtotal_agg_data.push(None);
                            if need_true_row_totals {
                                true_row_totals.push(Vec::new());
                            }
                            if need_true_parent_col {
                                true_parent_col_totals.push(None);
                            }
                        }
                        PivotRowKind::Detail => {
                            let cm = leaf_row_cm(path, row_ids[row.leaves.start]);
                            let rt = need_true_row_totals.then(|| eval_row_totals_for_cm(cm, None));
                            let pct = eval_parent_col_totals_for_cm(cm, None);
                            if compact || opts.report_layout == ReportLayout::Outline {
                                let mut gh = vec![Value::Empty; total_cols];
                                gh[if compact { 0 } else { depth }] =
                                    cached_row_label(depth, &path[depth]);
                                if !compact {
                                    for d in 0..depth {
                                        let repeated = opts.repeat_labels
                                            || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                        if repeated {
                                            gh[d] = cached_row_label(d, &path[d]);
                                        }
                                    }
                                }
                                rows.push(gh);
                                row_kinds_data.push(PivotRowKind::GroupHeader(depth));
                                row_indents_data.push(if compact { compact_indent(depth) } else { 0 });
                                row_paths_data.push(Some(path.to_vec()));
                                row_value_idx_data.push(None);
                                row_subtotal_agg_data.push(None);
                                if need_true_row_totals {
                                    true_row_totals.push(Vec::new());
                                }
                                if need_true_parent_col {
                                    true_parent_col_totals.push(None);
                                }
                            }
                            for vi in 0..total_val_count {
                                let mut line = vec![Value::Empty; total_cols];
                                if compact {
                                    line[0] = Value::text(val_caption(vi));
                                } else {
                                    let repeat_leaf = opts.repeat_labels
                                        || opts.row_ext.get(depth).is_some_and(|e| e.repeat_labels);
                                    if (opts.report_layout == ReportLayout::Tabular && vi == 0)
                                        || repeat_leaf
                                    {
                                        line[depth] = cached_row_label(depth, &path[depth]);
                                    }
                                    for d in 0..depth {
                                        let repeated = opts.repeat_labels
                                            || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                        let new_tabular_group = opts.report_layout
                                            == ReportLayout::Tabular
                                            && vi == 0
                                            && !previous.starts_with(&path[..=d]);
                                        if repeated || new_tabular_group {
                                            line[d] = cached_row_label(d, &path[d]);
                                        }
                                    }
                                    line[val_col_idx] = Value::text(val_caption(vi));
                                }
                                fill_row_values_for_agg(
                                    cm,
                                    Some(vi),
                                    None,
                                    &mut line[row_label_cols..],
                                );
                                rows.push(line);
                                row_kinds_data.push(PivotRowKind::Detail);
                                row_indents_data.push(if compact {
                                    compact_indent(depth + 1)
                                } else {
                                    0
                                });
                                row_paths_data.push(Some(path.to_vec()));
                                row_value_idx_data.push(Some(vi));
                                row_subtotal_agg_data.push(None);
                                if let Some(rt) = &rt {
                                    true_row_totals.push(rt.clone());
                                }
                                if need_true_parent_col {
                                    true_parent_col_totals.push(pct.clone());
                                }
                            }
                            previous = path;
                        }
                        PivotRowKind::Subtotal(_) => {
                            let merged = merge_prefix_for_subtotal(path, &row_ids[row.leaves]);
                            let cm = &merged;
                            let rt = need_true_row_totals.then(|| eval_row_totals_for_cm(cm, row.subtotal_agg));
                            let pct = eval_parent_col_totals_for_cm(cm, row.subtotal_agg);
                            let agg_suffix = row.subtotal_agg.map(|a| a.label());
                            for vi in 0..total_val_count {
                                let mut line = vec![Value::Empty; total_cols];
                                let col = if compact { 0 } else { depth };
                                if row.trailing_total {
                                    line[col] = if let Some(s) = agg_suffix {
                                        Value::text(format!(
                                            "{} {} ({s})",
                                            fmt_row_key(depth, &path[depth]),
                                            val_caption(vi)
                                        ))
                                    } else {
                                        Value::text(format!(
                                            "{} {}",
                                            fmt_row_key(depth, &path[depth]),
                                            val_caption(vi)
                                        ))
                                    };
                                } else if vi == 0 {
                                    line[col] = cached_row_label(depth, &path[depth]);
                                    if !compact {
                                        line[val_col_idx] = Value::text(val_caption(vi));
                                    }
                                } else if compact {
                                    line[0] = Value::text(format!(
                                        "{} {}",
                                        fmt_row_key(depth, &path[depth]),
                                        val_caption(vi)
                                    ));
                                } else {
                                    line[val_col_idx] = Value::text(val_caption(vi));
                                }
                                if !compact && !row.trailing_total {
                                    for d in 0..depth {
                                        let repeated = opts.repeat_labels
                                            || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                        let new_tabular_group = opts.report_layout
                                            == ReportLayout::Tabular
                                            && vi == 0
                                            && !previous.starts_with(&path[..=d]);
                                        if repeated || new_tabular_group {
                                            line[d] = cached_row_label(d, &path[d]);
                                        }
                                    }
                                }
                                fill_row_values_for_agg(
                                    cm,
                                    Some(vi),
                                    row.subtotal_agg,
                                    &mut line[row_label_cols..],
                                );
                                rows.push(line);
                                row_kinds_data.push(row.kind);
                                row_indents_data.push(if compact {
                                    compact_indent(depth)
                                } else {
                                    0
                                });
                                row_paths_data.push(Some(path.to_vec()));
                                row_value_idx_data.push(Some(vi));
                                row_subtotal_agg_data.push(row.subtotal_agg);
                                if let Some(rt) = &rt {
                                    true_row_totals.push(rt.clone());
                                }
                                if need_true_parent_col {
                                    true_parent_col_totals.push(pct.clone());
                                }
                            }
                            previous = path;
                        }
                        _ => {}
                    }
                }
                for button in buttons {
                    let mapped = layout_to_emitted
                        .get(button.row)
                        .copied()
                        .unwrap_or(button.row);
                    meta.collapse_buttons.push(PivotCollapseButton {
                        row: data_start_row + mapped as u32,
                        col: if compact { c0 } else { c0 + button.depth as u32 },
                        is_row: true,
                        path: row_paths[button.leaf][..=button.depth].to_vec(),
                        collapsed: button.collapsed,
                    });
                }
            }
        } else {
            // Σ 值位于行区开头或中间（例如 `[Σ 值, 区域]` 或 `[区域, Σ 值, 城市]`）
            let mut outer_start = 0usize;
            let mut prev_outer: &[String] = &[];
            while outer_start < row_paths.len() {
                let outer_pref = &row_paths[outer_start][..val_row_pos];
                let mut outer_end = outer_start + 1;
                while outer_end < row_paths.len()
                    && &row_paths[outer_end][..val_row_pos] == outer_pref
                {
                    outer_end += 1;
                }
                let group_slice = &row_paths[outer_start..outer_end];
                let group_ids = &row_ids[outer_start..outer_end];
                if (compact || opts.report_layout == ReportLayout::Outline) && val_row_pos > 0 {
                    for d in 0..val_row_pos {
                        if !prev_outer.starts_with(&outer_pref[..=d]) {
                            let mut gh = vec![Value::Empty; total_cols];
                            gh[if compact { 0 } else { d }] = cached_row_label(d, &outer_pref[d]);
                            rows.push(gh);
                            row_kinds_data.push(PivotRowKind::GroupHeader(d));
                            row_indents_data.push(if compact { compact_indent(d) } else { 0 });
                            row_paths_data.push(Some(outer_pref[..=d].to_vec()));
                            row_value_idx_data.push(None);
                            row_subtotal_agg_data.push(None);
                            if need_true_row_totals {
                                true_row_totals.push(Vec::new());
                            }
                            if need_true_parent_col {
                                true_parent_col_totals.push(None);
                            }
                        }
                    }
                }
                for vi in 0..total_val_count {
                    if compact || opts.report_layout == ReportLayout::Outline {
                        let mut gh = vec![Value::Empty; total_cols];
                        gh[if compact { 0 } else { val_row_pos }] = Value::text(val_caption(vi));
                        rows.push(gh);
                        row_kinds_data.push(PivotRowKind::GroupHeader(val_row_pos));
                        row_indents_data.push(if compact {
                            compact_indent(val_row_pos)
                        } else {
                            0
                        });
                        row_paths_data.push(Some(outer_pref.to_vec()));
                        row_value_idx_data.push(None);
                        row_subtotal_agg_data.push(None);
                        if need_true_row_totals {
                            true_row_totals.push(Vec::new());
                        }
                        if need_true_parent_col {
                            true_parent_col_totals.push(None);
                        }
                    }
                    let mut prev_inner: &[String] = &[];
                    for (idx, rp) in group_slice.iter().enumerate() {
                        let cm = leaf_row_cm(rp, group_ids[idx]);
                        let mut line = vec![Value::Empty; total_cols];
                        if compact {
                            let leaf_d = rp.len() - 1;
                            // With Σ before a parent, that parent starts afresh for
                            // each measure. Count the same prefixes in preflight.
                            for depth in val_row_pos..leaf_d {
                                if prev_inner.starts_with(&rp[..=depth]) { continue; }
                                let mut heading = vec![Value::Empty; total_cols];
                                heading[0] = cached_row_label(depth, &rp[depth]);
                                rows.push(heading);
                                row_kinds_data.push(PivotRowKind::GroupHeader(depth));
                                row_indents_data.push(compact_indent(depth + 1));
                                row_paths_data.push(Some(rp[..=depth].to_vec()));
                                row_value_idx_data.push(None);
                                row_subtotal_agg_data.push(None);
                                if need_true_row_totals { true_row_totals.push(Vec::new()); }
                                if need_true_parent_col { true_parent_col_totals.push(None); }
                            }
                            line[0] = cached_row_label(leaf_d, &rp[leaf_d]);
                        } else {
                            for d in 0..val_row_pos {
                                let repeated = opts.repeat_labels
                                    || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                if repeated
                                    || (opts.report_layout == ReportLayout::Tabular
                                        && vi == 0
                                        && idx == 0
                                        && !prev_outer.starts_with(&rp[..=d]))
                                {
                                    line[d] = cached_row_label(d, &rp[d]);
                                }
                            }
                            if (opts.report_layout == ReportLayout::Tabular && idx == 0)
                                || opts.repeat_labels
                            {
                                line[val_row_pos] = Value::text(val_caption(vi));
                            }
                            for d in val_row_pos..rp.len() {
                                let repeated = opts.repeat_labels
                                    || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                                let is_leaf = d + 1 == rp.len();
                                if is_leaf || repeated || !prev_inner.starts_with(&rp[..=d]) {
                                    line[d + 1] = cached_row_label(d, &rp[d]);
                                }
                            }
                        }
                        prev_inner = rp;
                        fill_row_values_for_agg(cm, Some(vi), None, &mut line[row_label_cols..]);
                        rows.push(line);
                        row_kinds_data.push(PivotRowKind::Detail);
                        row_indents_data.push(if compact {
                            compact_indent(rp.len())
                        } else {
                            0
                        });
                        row_paths_data.push(Some(rp.clone()));
                        row_value_idx_data.push(Some(vi));
                        row_subtotal_agg_data.push(None);
                        if need_true_row_totals {
                            true_row_totals.push(eval_row_totals_for_cm(cm, None));
                        }
                        if need_true_parent_col {
                            true_parent_col_totals.push(eval_parent_col_totals_for_cm(cm, None));
                        }
                    }
                }
                if val_row_pos > 0 && opts.subtotal_pos != SubtotalPos::Off {
                    let depth = val_row_pos - 1;
                    let sub_mode = opts
                        .row_ext
                        .get(depth)
                        .map(AxisFieldExt::effective_subtotal_mode)
                        .unwrap_or(SubtotalMode::Auto);
                    if sub_mode.is_enabled() {
                        let sub_cm = merge_prefix_for_subtotal(outer_pref, group_ids);
                        let agg_list: Vec<Option<Agg>> = match sub_mode.custom_aggs() {
                            Some(aggs) => aggs.iter().copied().map(Some).collect(),
                            None => vec![None],
                        };
                        for sub_agg in agg_list {
                            let rt = need_true_row_totals.then(|| eval_row_totals_for_cm(&sub_cm, sub_agg));
                            let pct = eval_parent_col_totals_for_cm(&sub_cm, sub_agg);
                            for vi in 0..total_val_count {
                                let mut line = vec![Value::Empty; total_cols];
                                line[if compact { 0 } else { depth }] = if let Some(a) = sub_agg {
                                    Value::text(format!(
                                        "{} {} ({})",
                                        fmt_row_key(depth, &outer_pref[depth]),
                                        val_caption(vi),
                                        a.label()
                                    ))
                                } else {
                                    Value::text(format!(
                                        "{} {}",
                                        fmt_row_key(depth, &outer_pref[depth]),
                                        val_caption(vi)
                                    ))
                                };
                                fill_row_values_for_agg(
                                    &sub_cm,
                                    Some(vi),
                                    sub_agg,
                                    &mut line[row_label_cols..],
                                );
                                rows.push(line);
                                row_kinds_data.push(PivotRowKind::Subtotal(depth));
                                row_indents_data.push(if compact { compact_indent(depth) } else { 0 });
                                row_paths_data.push(Some(outer_pref.to_vec()));
                                row_value_idx_data.push(Some(vi));
                                row_subtotal_agg_data.push(sub_agg);
                                if let Some(rt) = &rt {
                                    true_row_totals.push(rt.clone());
                                }
                                if need_true_parent_col {
                                    true_parent_col_totals.push(pct.clone());
                                }
                            }
                        }
                    }
                }
                prev_outer = outer_pref;
                outer_start = outer_end;
            }
        }
    } else if spec.rows.is_empty() {
        // 无行字段：输出单行汇总
        if total_val_count > 0 {
            let all_cm = merge_prefix_for_subtotal(&[], &row_ids);
            let mut line = vec![Value::Empty; total_cols];
            if row_label_cols > 0 {
                line[0] = Value::Text(val_caption(0).into());
            }
            fill_row_values_for_agg(&all_cm, None, None, &mut line[row_label_cols..]);
            rows.push(line);
            row_kinds_data.push(PivotRowKind::Detail);
            row_indents_data.push(0);
            row_paths_data.push(Some(Vec::new()));
            row_value_idx_data.push(None);
            row_subtotal_agg_data.push(None);
            if need_true_row_totals {
                true_row_totals.push(eval_row_totals_for_cm(&all_cm, None));
            }
            if need_true_parent_col {
                true_parent_col_totals.push(eval_parent_col_totals_for_cm(&all_cm, None));
            }
        }
    } else if spec.rows.len() == 1 {
        for (idx, rp) in row_paths.iter().enumerate() {
            let cm = leaf_row_cm(rp, row_ids[idx]);
            let mut line = vec![Value::Empty; total_cols];
            line[0] = cached_row_label(0, &rp[0]);
            fill_row_values_for_agg(cm, None, None, &mut line[row_label_cols..]);
            rows.push(line);
            row_kinds_data.push(PivotRowKind::Detail);
            row_indents_data.push(0);
            row_paths_data.push(Some(rp.clone()));
            row_value_idx_data.push(None);
            row_subtotal_agg_data.push(None);
            if need_true_row_totals {
                true_row_totals.push(eval_row_totals_for_cm(cm, None));
            }
            if need_true_parent_col {
                true_parent_col_totals.push(eval_parent_col_totals_for_cm(cm, None));
            }
        }
    } else {
        let (layout, buttons) = row_layout;
        for button in buttons {
            meta.collapse_buttons.push(PivotCollapseButton {
                row: data_start_row + button.row as u32,
                col: if compact { c0 } else { c0 + button.depth as u32 },
                is_row: true,
                path: row_paths[button.leaf][..=button.depth].to_vec(),
                collapsed: button.collapsed,
            });
        }
        let mut previous: &[String] = &[];
        for row in layout {
            let depth = row.depth;
            let path = &row_paths[row.leaves.start][..=depth];
            let mut line = vec![Value::Empty; total_cols];
            if row.kind != PivotRowKind::Blank {
                let col = if compact { 0 } else { depth };
                line[col] = if row.trailing_total {
                    let suffix = row.subtotal_agg.map(|a| a.label()).unwrap_or("汇总");
                    Value::text(format!("{} {suffix}", fmt_row_key(depth, &path[depth])))
                } else {
                    cached_row_label(depth, &path[depth])
                };
                if !compact {
                    for d in 0..depth {
                        let repeated = opts.repeat_labels
                            || opts.row_ext.get(d).is_some_and(|e| e.repeat_labels);
                        let new_tabular_group = opts.report_layout == ReportLayout::Tabular
                            && !row.trailing_total
                            && !previous.starts_with(&path[..=d]);
                        if repeated || new_tabular_group {
                            line[d] = cached_row_label(d, &path[d]);
                        }
                    }
                }
                previous = path;
            }
            if matches!(row.kind, PivotRowKind::Detail | PivotRowKind::Subtotal(_)) {
                let merged: RowColsRef<'_>;
                let cm: &RowCols = if matches!(row.kind, PivotRowKind::Subtotal(_)) && track_hidden_for_subtotals {
                    merged = merge_prefix_for_subtotal(path, &row_ids[row.leaves]);
                    &merged
                } else if row.kind == PivotRowKind::Detail && track_hidden_for_subtotals {
                    leaf_row_cm(path, row_ids[row.leaves.start])
                } else if row.leaves.len() == 1 {
                    &data.rows[row_ids[row.leaves.start]].1
                } else {
                    merged = RowColsRef::Owned(merge_cols_maps(&row_ids[row.leaves]));
                    &merged
                };
                fill_row_values_for_agg(cm, None, row.subtotal_agg, &mut line[row_label_cols..]);
                if need_true_row_totals {
                    true_row_totals.push(eval_row_totals_for_cm(cm, row.subtotal_agg));
                }
                if need_true_parent_col {
                    true_parent_col_totals.push(eval_parent_col_totals_for_cm(cm, row.subtotal_agg));
                }
            } else {
                if need_true_row_totals {
                    true_row_totals.push(Vec::new());
                }
                if need_true_parent_col {
                    true_parent_col_totals.push(None);
                }
            }
            rows.push(line);
            row_kinds_data.push(row.kind);
            row_indents_data.push(if compact { compact_indent(depth) } else { 0 });
            row_paths_data.push(Some(path.to_vec()));
            row_value_idx_data.push(None);
            row_subtotal_agg_data.push(row.subtotal_agg);
        }
    }

    // 8. 总计行与真实整表/列聚合分母（即使隐藏总计行也保持一致；无隐藏项回流时直接复用 col_totals_map 避免二次扫描）
    let mut true_grand_totals: Vec<Value> = Vec::new();
    let mut true_col_totals: HashMap<(usize, usize), Value> = HashMap::new();
    if need_grand_row || has_show_as {
        let all_cm_total = if !track_hidden_for_subtotals {
            col_totals_map.retain(|_, b| b.2 > 0);
            RowColsRef::Owned(RowCols::from_map(col_totals_map))
        } else {
            merge_prefix_for_subtotal(&[], &row_ids)
        };
        if has_show_as {
            true_grand_totals = eval_row_totals_for_cm(&all_cm_total, None);
        }
        if values_on_rows {
            let all_pct = eval_parent_col_totals_for_cm(&all_cm_total, None);
            for vi in 0..total_val_count {
                let mut gline = vec![Value::Empty; total_cols];
                fill_row_values_for_agg(&all_cm_total, Some(vi), None, &mut gline[row_label_cols..]);
                if has_show_as {
                    for (ci, v) in gline[row_label_cols..].iter().enumerate() {
                        if !matches!(v, Value::Empty) {
                            true_col_totals.insert((row_label_cols + ci, vi), v.clone());
                        }
                    }
                }
                if need_grand_row {
                    gline[0] = Value::text(format!("{grand_caption} {}", val_caption(vi)));
                    if grand_total_row.is_none() {
                        grand_total_row = Some(rows.len());
                    }
                    rows.push(gline);
                    row_kinds_data.push(PivotRowKind::GrandTotal);
                    row_indents_data.push(0);
                    row_paths_data.push(Some(Vec::new()));
                    row_value_idx_data.push(Some(vi));
                    row_subtotal_agg_data.push(None);
                    if need_true_row_totals {
                        true_row_totals.push(true_grand_totals.clone());
                    }
                    if need_true_parent_col {
                        true_parent_col_totals.push(all_pct.clone());
                    }
                }
            }
        } else {
            let mut gline = vec![Value::Empty; total_cols];
            fill_row_values_for_agg(&all_cm_total, None, None, &mut gline[row_label_cols..]);
            if has_show_as {
                for (ci, v) in gline[row_label_cols..].iter().enumerate() {
                    if !matches!(v, Value::Empty)
                        && let Some(vi) = col_value_idx.get(row_label_cols + ci).copied().flatten()
                    {
                        true_col_totals.insert((row_label_cols + ci, vi), v.clone());
                    }
                }
            }
            if need_grand_row {
                gline[0] = Value::text(grand_caption);
                grand_total_row = Some(rows.len());
                rows.push(gline);
                row_kinds_data.push(PivotRowKind::GrandTotal);
                row_indents_data.push(0);
                row_paths_data.push(Some(Vec::new()));
                row_value_idx_data.push(None);
                row_subtotal_agg_data.push(None);
                if need_true_row_totals {
                    true_row_totals.push(true_grand_totals.clone());
                }
                if need_true_parent_col {
                    true_parent_col_totals.push(eval_parent_col_totals_for_cm(&all_cm_total, None));
                }
            }
        }
    }

    // 9. 构造 PivotGrid，先执行回退计算项（在 ShowAs 之前！），再应用 15 种 ShowAs
    let col_labels: Vec<String> = col_paths
        .iter()
        .map(|p| {
            p.iter()
                .enumerate()
                .map(|(i, k)| fmt_col_key(i, k))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .collect();
    debug_assert_eq!(rows.len(), estimated_rows);
    let mut grid = PivotGrid {
        headers,
        rows,
        row_depth: row_label_cols,
        value_cols: total_val_count,
        col_labels,
        col_paths,
        grand_total_row,
        page_filters,
    };

    // 9a. 回退路径计算项（遵循 solve_order 求解次序；在 ShowAs 之前求值，支持 values_on_rows 并拒绝同名/自引用）
    if !opts.calc_items.is_empty() && !spec.rows.is_empty() {
        let mut ordered_calc_items: Vec<(usize, &(String, String))> =
            opts.calc_items.iter().enumerate().collect();
        if !opts.solve_order.is_empty() {
            ordered_calc_items.sort_by_key(|(decl_idx, (cname, _))| {
                let order = opts
                    .solve_order
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(cname))
                    .map(|(_, o)| *o)
                    .unwrap_or(i32::MAX);
                (order, *decl_idx)
            });
        }
        let mut existing_names: FxHashSet<String> = FxHashSet::default();
        for (ri, rk) in row_kinds_data.iter().enumerate() {
            if !matches!(rk, PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem) {
                continue;
            }
            if let Some(p) = row_paths_data.get(ri).and_then(|o| o.as_ref())
                && let Some(first) = p.first()
            {
                existing_names.insert(crate::pivot::fold_case(first).into_owned());
                existing_names.insert(crate::pivot::fold_case(&member_caption(first)).into_owned());
                existing_names.insert(crate::pivot::fold_case(&fmt_row_key(0, first)).into_owned());
            }
        }
        let row0_field_name = hdr(spec.rows[0].col);
        let compute_calc_row_totals = |line: &[Value]| -> Vec<Value> {
            let mut totals = vec![Value::Empty; total_val_count];
            for vi in 0..total_val_count {
                if let Some(gc) = (row_label_cols..total_cols).find(|&c| {
                    col_is_grand_total[c]
                        && (values_on_rows || col_value_idx.get(c) == Some(&Some(vi)))
                }) {
                    totals[vi] = line[gc].clone();
                } else {
                    let mut sum = 0.0f64;
                    let mut any = false;
                    let mut err = None;
                    for c in row_label_cols..total_cols {
                        if col_is_grand_total[c] || col_is_subtotal[c] {
                            continue;
                        }
                        if !values_on_rows && col_value_idx.get(c) != Some(&Some(vi)) {
                            continue;
                        }
                        match &line[c] {
                            Value::Number(n) if n.is_finite() => {
                                sum += *n;
                                any = true;
                            }
                            Value::Error(e) => {
                                err.get_or_insert(*e);
                                any = true;
                            }
                            _ => {}
                        }
                    }
                    totals[vi] = if let Some(e) = err {
                        Value::Error(e)
                    } else if any {
                        if sum.is_finite() {
                            Value::Number(if sum == 0.0 { 0.0 } else { sum })
                        } else {
                            Value::Error(crate::formula::ErrKind::Num)
                        }
                    } else {
                        Value::Empty
                    };
                }
            }
            totals
        };
        let compute_calc_parent_col_totals = |line: &[Value]| -> ParentColumnTotals {
            let mut out = HashMap::new();
            if !need_true_parent_col {
                return None;
            }
            for pref in &col_parent_prefixes {
                for &vi in &parent_col_values {
                    let mut sum = 0.0f64;
                    let mut any = false;
                    let mut err = None;
                    for c in row_label_cols..total_cols {
                        if col_is_grand_total[c] || col_is_subtotal[c] {
                            continue;
                        }
                        if !values_on_rows && col_value_idx.get(c) != Some(&Some(vi)) {
                            continue;
                        }
                        let Some(cp) = col_paths_by_grid_col.get(c).and_then(|o| o.as_ref()) else {
                            continue;
                        };
                        if cp.len() >= pref.len() && &cp[..pref.len()] == pref.as_slice() {
                            match &line[c] {
                                Value::Number(n) if n.is_finite() => {
                                    sum += *n;
                                    any = true;
                                }
                                Value::Error(e) => {
                                    err.get_or_insert(*e);
                                    any = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(e) = err {
                        out.insert((pref.clone(), vi), Value::Error(e));
                    } else if any {
                        out.insert(
                            (pref.clone(), vi),
                            if sum.is_finite() {
                                Value::Number(if sum == 0.0 { 0.0 } else { sum })
                            } else {
                                Value::Error(crate::formula::ErrKind::Num)
                            },
                        );
                    }
                }
            }
            (!out.is_empty()).then(|| Arc::new(out))
        };

        for (_, (cname, cexpr)) in ordered_calc_items {
            let trimmed = cname.trim();
            if trimmed.is_empty() {
                continue;
            }
            let folded = crate::pivot::fold_case(trimmed).into_owned();
            if existing_names.contains(&folded) {
                continue;
            }
            // Totals of outer items that no row of the report shows, numbered after its rows.
            let shown_rows = grid.rows.len();
            let unshown_totals = std::cell::RefCell::new(Vec::<Vec<Value>>::new());
            let find_row_for_vi = |owner: Option<&str>, item: &str, target_vi: Option<usize>| -> Option<usize> {
                if let Some(ow) = owner
                    && crate::pivot::fold_case(ow.trim()) != crate::pivot::fold_case(row0_field_name.trim())
                {
                    return None;
                }
                let item_folded = crate::pivot::fold_case(item.trim());
                let is_item = |first: &str| {
                    crate::pivot::fold_case(first) == item_folded
                        || crate::pivot::fold_case(&member_caption(first)) == item_folded
                        || crate::pivot::fold_case(&fmt_row_key(0, first)) == item_folded
                };
                // A row standing for the whole item: its default subtotal, a calculated item, or
                // the only row it has when this is the innermost field.
                let shown = |kind: fn(PivotRowKind) -> bool| (0..shown_rows).find(|&ri| {
                    kind(row_kinds_data[ri])
                        && row_subtotal_agg_data[ri].is_none()
                        && (!values_on_rows || row_value_idx_data[ri] == target_vi)
                        && row_paths_data.get(ri).and_then(|o| o.as_ref()).is_some_and(|p| {
                            (p.len() == 1 || matches!(row_kinds_data[ri], PivotRowKind::Subtotal(0)))
                                && p.first().is_some_and(|first| is_item(first))
                        })
                });
                if let Some(r) = shown(|k| k == PivotRowKind::Subtotal(0))
                    .or_else(|| shown(|k| matches!(k, PivotRowKind::Detail | PivotRowKind::CalcItem)))
                {
                    return Some(r);
                }
                // Subtotals can be off, moved or replaced by another function. The item is still
                // the total of its visible leaves, never the first one of them.
                let outer = row_paths.iter().find_map(|p| p.first().filter(|first| is_item(first)))?;
                let leaves: Vec<usize> = row_paths.iter().zip(&row_ids)
                    .filter(|(p, _)| p.first() == Some(outer))
                    .map(|(_, &rid)| rid)
                    .collect();
                let merged = merge_prefix_for_subtotal(std::slice::from_ref(outer), &leaves);
                let mut line = vec![Value::Empty; total_cols];
                fill_row_values_for_agg(&merged, target_vi, None, &mut line[row_label_cols..]);
                let mut unshown = unshown_totals.borrow_mut();
                unshown.push(line);
                Some(shown_rows + unshown.len() - 1)
            };

            let eval_line = |ast: &crate::pivot_multi::CalcItemAst, has_ref: bool, line: &mut [Value]| {
                for c in row_label_cols..total_cols {
                    let seen = std::cell::Cell::new(!has_ref);
                    let unshown = unshown_totals.borrow();
                    let line_of = |r: usize| r.checked_sub(shown_rows).map_or_else(|| &grid.rows[r], |i| &unshown[i]);
                    let res = crate::pivot_multi::eval_item_formula(ast, &|r| match line_of(r).get(c) {
                        Some(Value::Number(n)) if n.is_finite() => {
                            seen.set(true);
                            Ok(*n)
                        }
                        Some(Value::Error(e)) => {
                            seen.set(true);
                            Err(*e)
                        }
                        _ => Ok(0.0),
                    });
                    match res {
                        Ok(v) if seen.get() && v.is_finite() => {
                            line[c] = Value::Number(if v == 0.0 { 0.0 } else { v });
                        }
                        Ok(_) if seen.get() => {
                            line[c] = Value::Error(crate::formula::ErrKind::Num);
                        }
                        Err(e) if seen.get() => line[c] = Value::Error(e),
                        _ => {}
                    }
                }
            };

            if values_on_rows {
                let mut compiled_per_vi: Vec<Option<(crate::pivot_multi::CalcItemAst, bool)>> =
                    Vec::with_capacity(total_val_count);
                let mut any_ok = false;
                for vi in 0..total_val_count {
                    let has_ref = std::cell::Cell::new(false);
                    let find = |owner: Option<&str>, item: &str| {
                        let r = find_row_for_vi(owner, item, Some(vi))?;
                        has_ref.set(true);
                        Some(r)
                    };
                    let ast = crate::pivot_multi::parse_item_formula(cexpr, &find);
                    if let Some(a) = ast {
                        any_ok = true;
                        compiled_per_vi.push(Some((a, has_ref.get())));
                    } else {
                        compiled_per_vi.push(None);
                    }
                }
                if !any_ok {
                    continue;
                }
                let inserted = total_val_count + usize::from(compact || opts.report_layout == ReportLayout::Outline);
                check_grid(total_cols, grid.rows.len().checked_add(inserted).ok_or(SheetBoundary)?, empty_path_bytes)?;
                let mut lines_to_insert: Vec<(Vec<Value>, PivotRowKind, u8, Option<usize>)> = Vec::with_capacity(inserted);
                if compact || opts.report_layout == ReportLayout::Outline {
                    let mut gh = vec![Value::Empty; total_cols];
                    gh[0] = Value::text(trimmed);
                    lines_to_insert.push((gh, PivotRowKind::GroupHeader(0), 0, None));
                }
                let repeat_0 = opts.repeat_labels
                    || opts.row_ext.first().is_some_and(|e| e.repeat_labels);
                for (vi, comp_opt) in compiled_per_vi.into_iter().enumerate() {
                    let mut line = vec![Value::Empty; total_cols];
                    if compact {
                        line[0] = Value::text(val_caption(vi));
                    } else {
                        if (opts.report_layout == ReportLayout::Tabular && vi == 0) || repeat_0 {
                            line[0] = Value::text(trimmed);
                        }
                        if row_label_cols >= 2 {
                            line[row_label_cols - 1] = Value::text(val_caption(vi));
                        }
                    }
                    if let Some((ast, has_ref)) = comp_opt {
                        eval_line(&ast, has_ref, &mut line);
                    }
                    let indent = if compact { compact_indent(1) } else { 0 };
                    lines_to_insert.push((line, PivotRowKind::CalcItem, indent, Some(vi)));
                }
                for (line, rk, indent, vi_opt) in lines_to_insert {
                    let at = grid.grand_total_row.unwrap_or(grid.rows.len());
                    let rt = (need_true_row_totals && rk == PivotRowKind::CalcItem)
                        .then(|| compute_calc_row_totals(&line));
                    let pct = if need_true_parent_col && rk == PivotRowKind::CalcItem {
                        compute_calc_parent_col_totals(&line)
                    } else { None };
                    grid.rows.insert(at, line);
                    if let Some(g) = grid.grand_total_row.as_mut() {
                        *g += 1;
                    }
                    row_kinds_data.insert(at, rk);
                    row_indents_data.insert(at, indent);
                    row_paths_data.insert(at, Some(vec![trimmed.to_owned()]));
                    row_value_idx_data.insert(at, vi_opt);
                    row_subtotal_agg_data.insert(at, None);
                    if need_true_row_totals {
                        true_row_totals.insert(at, rt.unwrap_or_default());
                    }
                    if need_true_parent_col {
                        true_parent_col_totals.insert(at, pct);
                    }
                }
                existing_names.insert(folded);
            } else {
                let has_ref = std::cell::Cell::new(false);
                let find = |owner: Option<&str>, item: &str| {
                    let r = find_row_for_vi(owner, item, None)?;
                    has_ref.set(true);
                    Some(r)
                };
                let Some(ast) = crate::pivot_multi::parse_item_formula(cexpr, &find) else {
                    continue;
                };
                check_grid(total_cols, grid.rows.len().checked_add(1).ok_or(SheetBoundary)?, empty_path_bytes)?;
                let mut line = vec![Value::Empty; total_cols];
                if !line.is_empty() {
                    line[0] = Value::text(trimmed);
                }
                eval_line(&ast, has_ref.get(), &mut line);
                let at = grid.grand_total_row.unwrap_or(grid.rows.len());
                let rt = need_true_row_totals.then(|| compute_calc_row_totals(&line));
                let pct = compute_calc_parent_col_totals(&line);
                grid.rows.insert(at, line);
                if let Some(g) = grid.grand_total_row.as_mut() {
                    *g += 1;
                }
                row_kinds_data.insert(at, PivotRowKind::CalcItem);
                row_indents_data.insert(at, 0);
                row_paths_data.insert(at, Some(vec![trimmed.to_owned()]));
                row_value_idx_data.insert(at, None);
                row_subtotal_agg_data.insert(at, None);
                if let Some(rt) = rt {
                    true_row_totals.insert(at, rt);
                }
                if need_true_parent_col {
                    true_parent_col_totals.insert(at, pct);
                }
                existing_names.insert(folded);
            }
        }
    }

    // 10. 应用 15 种 ShowAs（位于计算项之后，确保排名/占比/累计对计算项一视同仁）
    apply_rich_show_as(
        &mut grid,
        spec,
        &row_kinds_data,
        &row_paths_data,
        &row_value_idx_data,
        &row_subtotal_agg_data,
        &col_paths_by_grid_col,
        &col_value_idx,
        &col_is_grand_total,
        &col_is_subtotal,
        &col_subtotal_agg,
        total_val_count,
        values_on_rows,
        &true_col_totals,
        &true_grand_totals,
        &true_row_totals,
        &true_parent_row_totals,
        &true_parent_col_totals,
    );

    if !opts.show_drill {
        meta.collapse_buttons.clear();
    }
    if !opts.show_drop_downs {
        meta.filter_buttons.clear();
    }

    // 11. 空单元格与错误值替换（含回退路径计算项行）
    if !opts.empty_cell_text.is_empty() || opts.error_cell_text.is_some() {
        let empty = (!opts.empty_cell_text.is_empty()).then(|| {
            opts.empty_cell_text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(Value::Number)
                .unwrap_or_else(|| Value::text(opts.empty_cell_text.as_str()))
        });
        for (ri, line) in grid.rows.iter_mut().enumerate() {
            let rk = row_kinds_data.get(ri).copied().unwrap_or(PivotRowKind::Detail);
            if matches!(
                rk,
                PivotRowKind::Detail
                    | PivotRowKind::Subtotal(_)
                    | PivotRowKind::GrandTotal
                    | PivotRowKind::CalcItem
            ) {
                for c in row_label_cols..line.len() {
                    match &line[c] {
                        Value::Empty => {
                            if let Some(value) = &empty {
                                line[c] = value.clone();
                            }
                        }
                        Value::Error(_) if opts.error_cell_text.is_some() => {
                            line[c] = Value::text(opts.error_cell_text.as_deref().unwrap_or_default());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // 12. 计算每列数值统计（供 Sparkbar 与异常高亮使用；O(N) 一次求 min/max + select_nth 求 p90）
    let palette = pivot_style_palette(opts.style_name.as_deref(), opts.style_theme);
    let mut value_col_stats = Vec::new();
    // Each detail contributes exactly once per column, even when measures
    // alternate on rows. Release samples before advancing to the next column.
    let mut samples = vec![Vec::<f64>::new(); if values_on_rows { total_val_count } else { 1 }];
    for gc in row_label_cols..total_cols {
        let col_vi = col_value_idx.get(gc).copied().flatten();
        if !values_on_rows && col_vi.is_none() { continue; }
        for (ri, line) in grid.rows.iter().enumerate() {
            if row_kinds_data.get(ri) == Some(&PivotRowKind::Detail)
                && let Some(Value::Number(n)) = line.get(gc)
                && n.is_finite()
            {
                let bucket = if values_on_rows { row_value_idx_data.get(ri).copied().flatten() } else { Some(0) };
                if let Some(nums) = bucket.and_then(|i| samples.get_mut(i)) {
                    nums.push(*n);
                }
            }
        }
        for (slot, nums) in samples.iter_mut().enumerate() {
            if nums.is_empty() { continue; }
            let vi = col_vi.unwrap_or(slot);
            let (min, max) = nums.iter().fold((f64::INFINITY, f64::NEG_INFINITY),
                |(lo, hi), &v| (lo.min(v), hi.max(v)));
            let p90_idx = ((nums.len() as f64 * 0.90) as usize).min(nums.len() - 1);
            let p90 = *nums.select_nth_unstable_by(p90_idx, |a, b| a.total_cmp(b)).1;
            let vext = opts.val_ext.get(vi);
            value_col_stats.push(ValueColStats {
                col: c0 + gc as u32,
                value_idx: vi,
                min,
                max,
                max_abs: min.abs().max(max.abs()),
                p90,
                data_bar: opts.show_data_bars || vext.is_some_and(|e| e.data_bar),
                bar_color: vext.and_then(|e| e.bar_color).unwrap_or(palette.bar_color),
                highlight_outliers: opts.highlight_outliers,
            });
            nums.clear();
        }
    }

    meta.row_kinds.extend(row_kinds_data.iter().copied());
    meta.row_indents.extend(row_indents_data.iter().copied());
    meta.row_paths_by_grid_row.extend(row_paths_data);
    meta.row_value_idx.extend(row_value_idx_data);
    meta.row_subtotal_agg.extend(row_subtotal_agg_data);
    meta.col_paths_by_grid_col = col_paths_by_grid_col;
    meta.col_is_grand_total = col_is_grand_total;
    meta.col_is_subtotal = col_is_subtotal;
    meta.col_subtotal_agg = col_subtotal_agg;
    meta.col_value_idx = col_value_idx;
    meta.value_col_stats = value_col_stats;
    let total_rows_u32 = meta.row_kinds.len().max(1) as u32;
    let max_page_rel_col = meta
        .page_filter_offsets
        .iter()
        .map(|&(_, _, c2)| c2)
        .max()
        .unwrap_or(0);
    meta.rect = (
        r0,
        c0,
        r0 + total_rows_u32.saturating_sub(1),
        c0 + (total_cols.max(1) as u32).saturating_sub(1).max(max_page_rel_col),
    );
    let mut meta = PivotGridMeta::from_inner(meta);

    if opts.merge_labels {
        meta.label_merges = crate::pivot_row_layout::label_merges(&meta, opts.report_layout, &grid.rows);
        meta.label_merges.extend(column_merges);
    }

    // 确定每个值槽的默认数字格式
    let value_formats: Vec<Option<String>> = (0..total_val_count)
        .map(|vi| {
            if let Some(fmt) = opts
                .val_ext
                .get(vi)
                .and_then(|e| e.num_format.as_ref())
                .filter(|s| !s.is_empty())
            {
                return Some(fmt.clone());
            }
            if let Some(vf) = spec.values.get(vi) {
                if vf.show_as.percent_format() {
                    return Some("0.0%".into());
                }
                if matches!(vf.show_as, ShowAs::RankAsc | ShowAs::RankDesc) {
                    return Some("0".into());
                }
                if vf.agg.is_count_like() {
                    return Some("#,##0".into());
                }
                if matches!(vf.show_as, ShowAs::Index) {
                    return Some("0.00".into());
                }
            }
            None
        })
        .collect();

    Ok(ComputedPivot {
        capacity_error: None,
        grid,
        header_values,
        meta,
        row_kinds_data,
        row_indents_data,
        value_formats,
    })
}

/// Group siblings by every axis field except the specified base field. This keeps
/// a comparison within the same region/year and supports both horizontal and vertical axes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_base_field(
    grid: &mut PivotGrid,
    spec: &PivotSpec2,
    vi: usize,
    mode: ShowAs,
    kinds: &[PivotRowKind],
    rows: &[Option<Vec<String>>],
    row_values: &[Option<usize>],
    row_subtotal_agg: &[Option<Agg>],
    cols: &[Option<Vec<String>>],
    values: &[Option<usize>],
    grand: &[bool],
    col_subtotal_agg: &[Option<Agg>],
    values_on_rows: bool,
    orig: &[Vec<Value>],
) -> bool {
    use crate::formula::ErrKind;
    use crate::pivot_multi::{NEXT_ITEM, PREVIOUS_ITEM};
    let difference = matches!(
        mode,
        ShowAs::DifferencePrev | ShowAs::PercentDifferencePrev | ShowAs::PercentOfItem
    );
    let ordered = matches!(
        mode,
        ShowAs::RunningTotal | ShowAs::PercentRunningTotal | ShowAs::RankAsc | ShowAs::RankDesc
    );
    if !difference && !ordered {
        return false;
    }
    let target = spec.values[vi]
        .base
        .as_ref()
        .map_or(PREVIOUS_ITEM, |x| x.1.as_str());
    let (across, axis, paths) = if let Some((base_col, _)) = spec.values[vi].base.as_ref() {
        let find_axis = |axis_fields: &[AxisField], axis_paths: &[Option<Vec<String>>]| -> Option<usize> {
            let matches: Vec<usize> = axis_fields
                .iter()
                .enumerate()
                .filter_map(|(i, f)| (f.col == *base_col).then_some(i))
                .collect();
            if matches.len() > 1
                && target != PREVIOUS_ITEM
                && target != NEXT_ITEM
                && !target.is_empty()
            {
                if let Some(&idx) = matches.iter().find(|&&i| {
                    axis_paths.iter().flatten().any(|p| {
                        p.get(i).is_some_and(|v| {
                            member_matches(v, target) || v.eq_ignore_ascii_case(target)
                        })
                    })
                }) {
                    return Some(idx);
                }
            }
            // For repeated same-column date groupings (e.g. [Year, Month]) without an explicit
            // item disambiguator, default to the innermost grouping level.
            matches.last().copied()
        };
        if let Some(n) = find_axis(&spec.cols, cols) {
            (true, n, cols)
        } else if let Some(n) = find_axis(&spec.rows, rows) {
            (false, n, rows)
        } else {
            return false;
        }
    } else if difference {
        if !spec.cols.is_empty() {
            (true, spec.cols.len() - 1, cols)
        } else if !spec.rows.is_empty() {
            (false, spec.rows.len() - 1, rows)
        } else {
            return false;
        }
    } else if !spec.rows.is_empty() {
        (false, spec.rows.len() - 1, rows)
    } else if !spec.cols.is_empty() {
        (true, spec.cols.len() - 1, cols)
    } else {
        return false;
    };

    let row_depth = grid.row_depth;
    let row_matches_vi = |r: usize| !values_on_rows || row_values.get(r) == Some(&Some(vi));
    let col_matches_vi = |c: usize| {
        if values_on_rows {
            c >= row_depth
        } else {
            values.get(c) == Some(&Some(vi))
        }
    };
    let is_live_pos = |pos: usize| {
        if across {
            col_matches_vi(pos) && !grand[pos]
        } else {
            row_matches_vi(pos)
                && matches!(
                    kinds[pos],
                    PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem
                )
        }
    };
    let sub_agg_at = |pos: usize| -> Option<Agg> {
        if across {
            col_subtotal_agg.get(pos).copied().flatten()
        } else {
            row_subtotal_agg.get(pos).copied().flatten()
        }
    };

    let rank = matches!(mode, ShowAs::RankAsc | ShowAs::RankDesc);
    // Ordered domain of base-field members per outer prefix `path[..axis]` so sparse inner
    // members still see their true previous/next base item instead of skipping empty parents.
    let mut domain_by_outer: HashMap<&[String], Vec<&str>> = HashMap::new();
    let mut known_by_outer: HashMap<&[String], FxHashSet<&str>> = HashMap::new();
    // Separate sibling groups by `(outer_prefix, inner_suffix, subtotal_agg)` so custom
    // multi-agg subtotals (e.g. [Sum, Avg]) never mix in running totals, ranks, or diffs.
    let mut groups: HashMap<(&[String], Vec<&str>, Option<Agg>), FxHashMap<&str, usize>> =
        HashMap::new();
    for (pos, path) in paths.iter().enumerate() {
        let Some(path) = path.as_ref().filter(|p| p.len() > axis) else {
            continue;
        };
        if !is_live_pos(pos) {
            continue;
        }
        let outer = &path[..axis];
        let member = path[axis].as_str();
        if !rank && known_by_outer.entry(outer).or_default().insert(member) {
            domain_by_outer.entry(outer).or_default().push(member);
        }
        let inner: Vec<&str> = path[axis + 1..].iter().map(String::as_str).collect();
        groups
            .entry((outer, inner, sub_agg_at(pos)))
            .or_default()
            .entry(member)
            .or_insert(pos);
    }

    for (r, line) in grid.rows.iter_mut().enumerate() {
        if !row_matches_vi(r) {
            continue;
        }
        for (c, cell) in line
            .iter_mut()
            .enumerate()
            .filter(|(c, _)| col_matches_vi(*c))
        {
            if across && (grand[c] || cols[c].as_ref().is_none_or(|p| p.len() <= axis))
                || !across
                    && (kinds[r] == PivotRowKind::GrandTotal
                        || rows[r].as_ref().is_none_or(|p| p.len() <= axis))
            {
                *cell = Value::Empty;
            }
        }
    }

    let cross = if across {
        (0..orig.len())
            .filter(|&r| {
                row_matches_vi(r)
                    && matches!(
                        kinds[r],
                        PivotRowKind::Detail
                            | PivotRowKind::Subtotal(_)
                            | PivotRowKind::CalcItem
                            | PivotRowKind::GrandTotal
                    )
            })
            .collect::<Vec<_>>()
    } else {
        (0..values.len()).filter(|&c| col_matches_vi(c)).collect::<Vec<_>>()
    };

    #[derive(Clone, Copy)]
    enum BaseCell {
        Empty,
        Num(f64),
        Err(ErrKind),
    }
    let finite_or_num = |v: f64| -> Value {
        if v.is_finite() {
            Value::Number(if v == 0.0 { 0.0 } else { v })
        } else {
            Value::Error(ErrKind::Num)
        }
    };

    for ((outer, _, _), pos_by_member) in &groups {
        // Rank sorts its own numeric values and writes back by position. Missing siblings
        // cannot affect it. Previous/next and cumulative operations still use the full order.
        let (slot_pos, explicit): (Vec<Option<usize>>, _) = if rank {
            (pos_by_member.values().copied().map(Some).collect(), None)
        } else {
            let Some(domain) = domain_by_outer.get(outer) else {
                continue;
            };
            let explicit = domain
                .iter()
                .position(|v| member_matches(v, target) || v.eq_ignore_ascii_case(target));
            (domain.iter().map(|m| pos_by_member.get(m).copied()).collect(), explicit)
        };
        #[cfg(test)]
        crate::m5p2b_s_work::add(slot_pos.len());
        // Files store no name for a base item they do not use. That is not a missing item.
        let is_explicit = !target.is_empty() && target != PREVIOUS_ITEM && target != NEXT_ITEM;

        for &fixed in &cross {
            let coord = |pos: usize| {
                if across { (fixed, pos) } else { (pos, fixed) }
            };
            let vals: Vec<BaseCell> = slot_pos
                .iter()
                .map(|opt_pos| match opt_pos {
                    Some(pos) => {
                        let (r, c) = coord(*pos);
                        match orig[r][c] {
                            Value::Number(n) if n.is_finite() => BaseCell::Num(n),
                            Value::Number(_) => BaseCell::Err(ErrKind::Num),
                            Value::Error(e) => BaseCell::Err(e),
                            _ => BaseCell::Empty,
                        }
                    }
                    None => BaseCell::Empty,
                })
                .collect();

            let mut total = 0.0f64;
            let mut total_err: Option<ErrKind> = None;
            let mut ranked: Vec<f64> = Vec::new();
            for &bc in &vals {
                match bc {
                    BaseCell::Num(n) => {
                        total += n;
                        if matches!(mode, ShowAs::RankAsc | ShowAs::RankDesc) {
                            ranked.push(n);
                        }
                    }
                    BaseCell::Err(e) => {
                        total_err.get_or_insert(e);
                    }
                    BaseCell::Empty => {}
                }
            }
            if matches!(mode, ShowAs::RankAsc | ShowAs::RankDesc) {
                ranked.sort_by(f64::total_cmp);
            }

            let mut running = 0.0f64;
            let mut running_err: Option<ErrKind> = None;
            let mut has_started = false;
            for (i, &cur) in vals.iter().enumerate() {
                match cur {
                    BaseCell::Num(n) => {
                        has_started = true;
                        running += n;
                    }
                    BaseCell::Err(e) => {
                        has_started = true;
                        running_err.get_or_insert(e);
                    }
                    BaseCell::Empty => {}
                }
                let Some(pos) = slot_pos[i] else {
                    continue;
                };
                let (r, c) = coord(pos);
                let out_val = match mode {
                    ShowAs::RunningTotal => {
                        if !has_started {
                            Value::Empty
                        } else if let Some(e) = running_err {
                            Value::Error(e)
                        } else {
                            finite_or_num(running)
                        }
                    }
                    ShowAs::PercentRunningTotal => {
                        if !has_started {
                            Value::Empty
                        } else if let Some(e) = running_err.or(total_err) {
                            Value::Error(e)
                        } else if !total.is_finite() {
                            Value::Error(ErrKind::Num)
                        } else if total == 0.0 {
                            Value::Error(ErrKind::Div0)
                        } else {
                            finite_or_num(running / total)
                        }
                    }
                    ShowAs::RankAsc => match cur {
                        BaseCell::Empty => Value::Empty,
                        BaseCell::Err(e) => Value::Error(e),
                        BaseCell::Num(n) => {
                            Value::Number((1 + ranked.partition_point(|x| *x < n)) as f64)
                        }
                    },
                    ShowAs::RankDesc => match cur {
                        BaseCell::Empty => Value::Empty,
                        BaseCell::Err(e) => Value::Error(e),
                        BaseCell::Num(n) => Value::Number(
                            (1 + ranked.len() - ranked.partition_point(|x| *x <= n)) as f64,
                        ),
                    },
                    ShowAs::DifferencePrev | ShowAs::PercentDifferencePrev | ShowAs::PercentOfItem => {
                        let j = match target {
                            PREVIOUS_ITEM => i.checked_sub(1),
                            NEXT_ITEM => (i + 1 < slot_pos.len()).then_some(i + 1),
                            _ => explicit,
                        };
                        match j {
                            None => {
                                if is_explicit {
                                    match cur {
                                        BaseCell::Err(e) => Value::Error(e),
                                        BaseCell::Num(_) => Value::Error(ErrKind::Na),
                                        BaseCell::Empty => Value::Empty,
                                    }
                                } else {
                                    Value::Empty
                                }
                            }
                            Some(j_idx) => {
                                let base_cell = vals[j_idx];
                                match (mode, cur, base_cell) {
                                    (_, BaseCell::Empty, BaseCell::Empty) => Value::Empty,
                                    (_, BaseCell::Err(e), _) | (_, _, BaseCell::Err(e)) => {
                                        Value::Error(e)
                                    }
                                    (ShowAs::DifferencePrev, BaseCell::Num(n), BaseCell::Num(b)) => {
                                        finite_or_num(n - b)
                                    }
                                    (ShowAs::DifferencePrev, BaseCell::Num(n), BaseCell::Empty) => {
                                        finite_or_num(n)
                                    }
                                    (ShowAs::DifferencePrev, BaseCell::Empty, BaseCell::Num(b)) => {
                                        finite_or_num(-b)
                                    }
                                    (ShowAs::PercentDifferencePrev, BaseCell::Num(_), BaseCell::Empty) => {
                                        Value::Error(ErrKind::Div0)
                                    }
                                    (ShowAs::PercentDifferencePrev, BaseCell::Empty, BaseCell::Num(b)) => {
                                        if b == 0.0 {
                                            Value::Error(ErrKind::Div0)
                                        } else {
                                            Value::Number(-1.0)
                                        }
                                    }
                                    (ShowAs::PercentDifferencePrev, BaseCell::Num(n), BaseCell::Num(b)) => {
                                        if b == 0.0 {
                                            Value::Error(ErrKind::Div0)
                                        } else {
                                            finite_or_num((n - b) / b)
                                        }
                                    }
                                    (ShowAs::PercentOfItem, BaseCell::Empty, _) => Value::Empty,
                                    (ShowAs::PercentOfItem, BaseCell::Num(_), BaseCell::Empty) => {
                                        Value::Error(ErrKind::Div0)
                                    }
                                    (ShowAs::PercentOfItem, BaseCell::Num(n), BaseCell::Num(b)) => {
                                        if b == 0.0 {
                                            Value::Error(ErrKind::Div0)
                                        } else {
                                            finite_or_num(n / b)
                                        }
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        }
                    }
                    _ => unreachable!(),
                };
                grid.rows[r][c] = out_val;
            }
        }
    }
    true
}

type ParentColumnTotals = Option<Arc<HashMap<(Vec<String>, usize), Value>>>;

#[allow(clippy::too_many_arguments)]
fn apply_rich_show_as(
    grid: &mut PivotGrid,
    spec: &PivotSpec2,
    row_kinds: &[PivotRowKind],
    row_paths: &[Option<Vec<String>>],
    row_value_idx: &[Option<usize>],
    row_subtotal_agg: &[Option<Agg>],
    col_paths_by_grid_col: &[Option<Vec<String>>],
    col_value_idx: &[Option<usize>],
    col_is_grand: &[bool],
    col_is_sub: &[bool],
    col_subtotal_agg: &[Option<Agg>],
    total_val_count: usize,
    values_on_rows: bool,
    true_col_totals: &HashMap<(usize, usize), Value>,
    true_grand_totals: &[Value],
    true_row_totals: &[Vec<Value>],
    true_parent_row_totals: &HashMap<(Vec<String>, usize, usize), Value>,
    true_parent_col_totals: &[ParentColumnTotals],
) {
    use crate::formula::ErrKind;
    use crate::pivot_multi::{NEXT_ITEM, PREVIOUS_ITEM};
    if total_val_count == 0
        || grid.rows.is_empty()
        || !spec.values.iter().any(|v| v.show_as != ShowAs::Normal)
    {
        return;
    }
    let orig = grid.rows.clone();
    let num_at = |r: usize, c: usize| -> Option<f64> {
        match orig.get(r).and_then(|row| row.get(c)) {
            Some(Value::Number(n)) if n.is_finite() => Some(*n),
            _ => None,
        }
    };
    let finite_or_num = |v: f64| -> Value {
        if v.is_finite() {
            Value::Number(if v == 0.0 { 0.0 } else { v })
        } else {
            Value::Error(ErrKind::Num)
        }
    };
    let ratio_val = |num: f64, den: &Value| -> Value {
        match den {
            Value::Error(e) => Value::Error(*e),
            Value::Number(d) if d.is_finite() => {
                if *d == 0.0 {
                    Value::Error(ErrKind::Div0)
                } else {
                    finite_or_num(num / *d)
                }
            }
            Value::Number(_) => Value::Error(ErrKind::Num),
            _ => Value::Error(ErrKind::Div0),
        }
    };
    let sum_vals = |iter: &mut dyn Iterator<Item = Option<&Value>>| -> Value {
        let mut s = 0.0f64;
        let mut any = false;
        for opt in iter {
            match opt {
                Some(Value::Error(e)) => return Value::Error(*e),
                Some(Value::Number(n)) if n.is_finite() => {
                    s += *n;
                    any = true;
                }
                Some(Value::Number(_)) => return Value::Error(ErrKind::Num),
                _ => {}
            }
        }
        if any { finite_or_num(s) } else { Value::Number(0.0) }
    };

    for vi in 0..spec.values.len() {
        let mode = spec.values[vi].show_as;
        if mode == ShowAs::Normal {
            continue;
        }
        let row_matches_vi = |r: usize| !values_on_rows || row_value_idx.get(r) == Some(&Some(vi));
        let leaf_cols: Vec<usize> = if values_on_rows {
            (grid.row_depth..col_value_idx.len())
                .filter(|&c| !col_is_grand[c] && !col_is_sub[c])
                .collect()
        } else {
            col_value_idx
                .iter()
                .enumerate()
                .filter_map(|(c, v)| {
                    (*v == Some(vi) && !col_is_grand[c] && !col_is_sub[c]).then_some(c)
                })
                .collect()
        };
        let all_cols: Vec<usize> = if values_on_rows {
            (grid.row_depth..col_value_idx.len()).collect()
        } else {
            col_value_idx
                .iter()
                .enumerate()
                .filter_map(|(c, v)| (*v == Some(vi)).then_some(c))
                .collect()
        };
        if leaf_cols.is_empty() {
            continue;
        }

        // 每列总计：优先使用基于完整原始记录桶聚合出的真实列总计（含错误值，不再静默回退求和其余叶子）
        let mut col_tot: HashMap<usize, Value> = HashMap::new();
        for &c in &all_cols {
            let tot = true_col_totals
                .get(&(c, vi))
                .cloned()
                .unwrap_or_else(|| {
                    let mut it = (0..orig.len())
                        .filter(|&r| {
                            row_matches_vi(r)
                                && matches!(
                                    row_kinds.get(r),
                                    Some(PivotRowKind::Detail | PivotRowKind::CalcItem)
                                )
                        })
                        .map(|r| orig.get(r).and_then(|row| row.get(c)));
                    sum_vals(&mut it)
                });
            col_tot.insert(c, tot);
        }
        let grand_total: Value = true_grand_totals
            .get(vi)
            .filter(|v| !matches!(v, Value::Empty))
            .cloned()
            .unwrap_or_else(|| {
                let mut it = leaf_cols.iter().map(|c| col_tot.get(c));
                sum_vals(&mut it)
            });

        // 父行分组总计（仅在 PercentOfParentRow / PercentOfParent 时构建，保留错误值）
        let mut parent_row_tot: HashMap<(Vec<String>, usize), Value> = HashMap::new();
        if matches!(mode, ShowAs::PercentOfParentRow | ShowAs::PercentOfParent) {
            let mut key_buf: (Vec<String>, usize, usize) = (Vec::new(), 0, vi);
            for r in 0..orig.len() {
                if !row_matches_vi(r) || row_kinds.get(r) != Some(&PivotRowKind::Detail) {
                    continue;
                }
                let Some(rp) = row_paths.get(r).and_then(|o| o.as_ref()) else {
                    continue;
                };
                if rp.len() < 2 {
                    continue;
                }
                for depth in 1..rp.len() {
                    key_buf.0.clear();
                    key_buf.0.extend_from_slice(&rp[..depth]);
                    for &c in &all_cols {
                        // 空交叉点没有可显示的比率。真实分母在读取时优先，
                        // 无须再按每个明细行复制，也不为空格建立兜底项。
                        let Some(val @ (Value::Number(_) | Value::Error(_))) =
                            orig.get(r).and_then(|row| row.get(c)) else { continue };
                        key_buf.1 = c;
                        if true_parent_row_totals.contains_key(&key_buf) {
                            continue;
                        }
                        let entry = parent_row_tot
                            .entry((key_buf.0.clone(), c))
                            .or_insert(Value::Number(0.0));
                        match (&*entry, val) {
                            (Value::Error(_), _) => {}
                            (_, Value::Error(e)) => *entry = Value::Error(*e),
                            (Value::Number(a), Value::Number(b)) => *entry = finite_or_num(*a + *b),
                            _ => {}
                        }
                    }
                }
            }
        }

        #[cfg(test)]
        capacity_tests::observe_parent_totals(
            true_parent_col_totals, true_parent_row_totals.len(), parent_row_tot.len(),
        );
        if apply_base_field(
            grid,
            spec,
            vi,
            mode,
            row_kinds,
            row_paths,
            row_value_idx,
            row_subtotal_agg,
            col_paths_by_grid_col,
            col_value_idx,
            col_is_grand,
            col_subtotal_agg,
            values_on_rows,
            &orig,
        ) {
            continue;
        }
        // 每列 Detail/CalcItem 行排名表（用于基准字段不在轴上时的回退 RankDesc / RankAsc）
        let mut rank_maps: HashMap<usize, HashMap<usize, usize>> = HashMap::new();
        if matches!(mode, ShowAs::RankDesc | ShowAs::RankAsc) {
            for &c in &all_cols {
                let mut pairs: Vec<(usize, f64)> = (0..orig.len())
                    .filter(|&r| {
                        row_matches_vi(r)
                            && matches!(
                                row_kinds.get(r),
                                Some(PivotRowKind::Detail | PivotRowKind::CalcItem)
                            )
                    })
                    .filter_map(|r| num_at(r, c).map(|v| (r, v)))
                    .collect();
                if mode == ShowAs::RankDesc {
                    pairs.sort_by(|a, b| b.1.total_cmp(&a.1));
                } else {
                    pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
                }
                let mut map = HashMap::new();
                let mut cur_rank = 1usize;
                for (idx, (r, v)) in pairs.iter().enumerate() {
                    if idx > 0 && (v - pairs[idx - 1].1).abs() > 1e-12 {
                        cur_rank = idx + 1;
                    }
                    map.insert(*r, cur_rank);
                }
                rank_maps.insert(c, map);
            }
        }

        let mut running_acc: HashMap<usize, f64> = HashMap::new();
        let base_item_name = spec.values[vi].base.as_ref().map(|(_, s)| s.as_str());
        let is_explicit_base_item = base_item_name
            .is_some_and(|s| !s.is_empty() && s != PREVIOUS_ITEM && s != NEXT_ITEM);
        let base_row_idx = base_item_name
            .filter(|&s| !s.is_empty() && s != PREVIOUS_ITEM && s != NEXT_ITEM)
            .and_then(|target| {
                (0..orig.len()).find(|&r| {
                    row_matches_vi(r)
                        && matches!(
                            row_kinds.get(r),
                            Some(PivotRowKind::Detail | PivotRowKind::CalcItem)
                        )
                        && row_paths
                            .get(r)
                            .and_then(|o| o.as_ref())
                            .is_some_and(|p| p.iter().any(|s| member_matches(s, target)))
                })
            });
        let mut prev_row_val: HashMap<usize, f64> = HashMap::new();

        for r in 0..orig.len() {
            if !row_matches_vi(r) {
                continue;
            }
            let rk = row_kinds.get(r).copied().unwrap_or(PivotRowKind::Detail);
            let row_sum: Value = true_row_totals
                .get(r)
                .and_then(|row| row.get(vi))
                .filter(|v| !matches!(v, Value::Empty))
                .cloned()
                .unwrap_or_else(|| {
                    let mut it = leaf_cols
                        .iter()
                        .map(|&c| orig.get(r).and_then(|row| row.get(c)));
                    sum_vals(&mut it)
                });
            let parent_row_key: Option<Vec<String>> = row_paths
                .get(r)
                .and_then(|o| o.as_ref())
                .filter(|p| p.len() >= 2)
                .map(|p| p[..p.len() - 1].to_vec());
            let mut prev_in_row: Option<f64> = None;

            for &c in &all_cols {
                let raw_opt = num_at(r, c);
                let Some(v) = raw_opt else {
                    continue;
                };
                let ctot = col_tot.get(&c).cloned().unwrap_or(Value::Number(0.0));
                let new_val = match mode {
                    ShowAs::Normal => Value::Number(v),
                    ShowAs::PercentOfRow => ratio_val(v, &row_sum),
                    ShowAs::PercentOfColumn => ratio_val(v, &ctot),
                    ShowAs::PercentOfTotal => ratio_val(v, &grand_total),
                    ShowAs::PercentOfParentRow => {
                        let p = parent_row_key
                            .as_ref()
                            .and_then(|pk| {
                                true_parent_row_totals
                                    .get(&(pk.clone(), c, vi))
                                    .or_else(|| parent_row_tot.get(&(pk.clone(), c)))
                                    .cloned()
                            })
                            .unwrap_or_else(|| ctot.clone());
                        ratio_val(v, &p)
                    }
                    ShowAs::PercentOfParentCol => {
                        let p = col_paths_by_grid_col
                            .get(c)
                            .and_then(|o| o.as_ref())
                            .filter(|cp| cp.len() >= 2 && !col_is_grand[c])
                            .and_then(|cp| {
                                let pk = cp[..cp.len() - 1].to_vec();
                                true_parent_col_totals
                                    .get(r)
                                    .and_then(Option::as_deref)
                                    .and_then(|m| m.get(&(pk, vi)).cloned())
                            })
                            .unwrap_or_else(|| row_sum.clone());
                        ratio_val(v, &p)
                    }
                    ShowAs::PercentOfParent => {
                        let base_col = spec.values[vi]
                            .base
                            .as_ref()
                            .map(|(col, _)| *col)
                            .or_else(|| spec.rows.first().or_else(|| spec.cols.first()).map(|f| f.col));
                        if let Some(bc) = base_col
                            && let Some(axis) = spec.rows.iter().position(|f| f.col == bc)
                        {
                            let p = row_paths
                                .get(r)
                                .and_then(|o| o.as_ref())
                                .and_then(|rp| {
                                    let prefix_len = if rp.len() > axis + 1 {
                                        axis + 1
                                    } else if rp.len() == axis + 1 && axis > 0 {
                                        axis
                                    } else {
                                        0
                                    };
                                    (prefix_len > 0).then(|| rp[..prefix_len].to_vec())
                                })
                                .and_then(|pk| {
                                    true_parent_row_totals
                                        .get(&(pk.clone(), c, vi))
                                        .or_else(|| parent_row_tot.get(&(pk, c)))
                                        .cloned()
                                })
                                .unwrap_or_else(|| ctot.clone());
                            ratio_val(v, &p)
                        } else if let Some(bc) = base_col
                            && let Some(axis) = spec.cols.iter().position(|f| f.col == bc)
                        {
                            let p = col_paths_by_grid_col
                                .get(c)
                                .and_then(|o| o.as_ref())
                                .filter(|_| !col_is_grand[c])
                                .and_then(|cp| {
                                    let prefix_len = if cp.len() > axis + 1 {
                                        axis + 1
                                    } else if cp.len() == axis + 1 && axis > 0 {
                                        axis
                                    } else {
                                        0
                                    };
                                    (prefix_len > 0).then(|| cp[..prefix_len].to_vec())
                                })
                                .and_then(|pk| {
                                    true_parent_col_totals
                                        .get(r)
                                        .and_then(Option::as_deref)
                                        .and_then(|m| m.get(&(pk, vi)).cloned())
                                })
                                .unwrap_or_else(|| row_sum.clone());
                            ratio_val(v, &p)
                        } else {
                            ratio_val(v, &grand_total)
                        }
                    }
                    ShowAs::RunningTotal => {
                        if matches!(rk, PivotRowKind::Detail | PivotRowKind::CalcItem) {
                            let acc = running_acc.entry(c).or_insert(0.0);
                            *acc += v;
                            finite_or_num(*acc)
                        } else {
                            Value::Number(v)
                        }
                    }
                    ShowAs::PercentRunningTotal => {
                        if matches!(rk, PivotRowKind::Detail | PivotRowKind::CalcItem) {
                            let acc = running_acc.entry(c).or_insert(0.0);
                            *acc += v;
                            ratio_val(*acc, &ctot)
                        } else {
                            ratio_val(v, &ctot)
                        }
                    }
                    ShowAs::RankDesc | ShowAs::RankAsc => {
                        if matches!(rk, PivotRowKind::Detail | PivotRowKind::CalcItem) {
                            rank_maps
                                .get(&c)
                                .and_then(|m| m.get(&r))
                                .map(|&rk_num| Value::Number(rk_num as f64))
                                .unwrap_or(Value::Empty)
                        } else {
                            Value::Empty
                        }
                    }
                    ShowAs::PercentOfItem => {
                        if is_explicit_base_item {
                            match base_row_idx.and_then(|br| orig.get(br).and_then(|row| row.get(c))) {
                                Some(base_val) => ratio_val(v, base_val),
                                None => Value::Error(ErrKind::Na),
                            }
                        } else {
                            let base_v = if leaf_cols.len() > 1 {
                                prev_in_row
                            } else {
                                prev_row_val.get(&c).copied()
                            };
                            match base_v {
                                Some(b) => ratio_val(v, &Value::Number(b)),
                                None => Value::Empty,
                            }
                        }
                    }
                    ShowAs::DifferencePrev => {
                        if is_explicit_base_item && base_row_idx.is_none() {
                            Value::Error(ErrKind::Na)
                        } else if let Some(br) = base_row_idx {
                            match orig.get(br).and_then(|row| row.get(c)) {
                                Some(Value::Error(e)) => Value::Error(*e),
                                Some(Value::Number(b)) if b.is_finite() => finite_or_num(v - *b),
                                _ => finite_or_num(v),
                            }
                        } else {
                            let base_v = if leaf_cols.len() > 1 {
                                prev_in_row
                            } else {
                                prev_row_val.get(&c).copied()
                            };
                            match base_v {
                                Some(b) => finite_or_num(v - b),
                                None => Value::Empty,
                            }
                        }
                    }
                    ShowAs::PercentDifferencePrev => {
                        if is_explicit_base_item && base_row_idx.is_none() {
                            Value::Error(ErrKind::Na)
                        } else if let Some(br) = base_row_idx {
                            match orig.get(br).and_then(|row| row.get(c)) {
                                Some(Value::Error(e)) => Value::Error(*e),
                                Some(Value::Number(b)) if b.is_finite() => {
                                    ratio_val(v - *b, &Value::Number(*b))
                                }
                                _ => Value::Error(ErrKind::Div0),
                            }
                        } else {
                            let base_v = if leaf_cols.len() > 1 {
                                prev_in_row
                            } else {
                                prev_row_val.get(&c).copied()
                            };
                            match base_v {
                                Some(b) => ratio_val(v - b, &Value::Number(b)),
                                None => Value::Empty,
                            }
                        }
                    }
                    ShowAs::Index => match (&grand_total, &row_sum, &ctot) {
                        (Value::Error(e), _, _)
                        | (_, Value::Error(e), _)
                        | (_, _, Value::Error(e)) => Value::Error(*e),
                        (Value::Number(g), Value::Number(rs), Value::Number(ct)) => {
                            if !g.is_finite() || !rs.is_finite() || !ct.is_finite() {
                                Value::Error(ErrKind::Num)
                            } else if *rs == 0.0 || *ct == 0.0 {
                                Value::Error(ErrKind::Div0)
                            } else if v == 0.0 || *g == 0.0 {
                                Value::Number(0.0)
                            } else {
                                let num = v * *g;
                                let den = *rs * *ct;
                                if num.is_normal() && den.is_normal() {
                                    finite_or_num(num / den)
                                } else {
                                    let q1 = (v / *rs) * (*g / *ct);
                                    if q1.is_finite() && q1 != 0.0 {
                                        finite_or_num(q1)
                                    } else {
                                        let q2 = (v / *ct) * (*g / *rs);
                                        if q2.is_finite() {
                                            finite_or_num(q2)
                                        } else {
                                            finite_or_num(q1)
                                        }
                                    }
                                }
                            }
                        }
                        _ => Value::Error(ErrKind::Div0),
                    },
                };
                grid.rows[r][c] = new_val;
                if !col_is_grand[c] && !col_is_sub[c] {
                    prev_in_row = Some(v);
                }
                if matches!(rk, PivotRowKind::Detail | PivotRowKind::CalcItem) {
                    prev_row_val.insert(c, v);
                }
            }
        }
    }
}

// =========================================================================
// 5. 专业视觉样式写入器（表头/小计/总计/斑马纹/缩进/数字格式/自动列宽）
// =========================================================================

pub fn write_table_styled(
    sheet: &mut Sheet,
    styles: &mut StyleTable,
    anchor: (u32, u32),
    computed: &ComputedPivot,
    model: &PivotTableModel,
) -> (u32, u32, u32, u32) {
    if computed.check_capacity().is_err() {
        return model.rect;
    }
    let (r0, c0) = anchor;
    let opts = &model.options;
    model.last_meta.remove_label_merges(sheet);
    let pal = pivot_style_palette(opts.style_name.as_deref(), opts.style_theme);
    let total_cols = computed
        .grid
        .headers
        .iter()
        .map(|h| h.len())
        .chain(computed.grid.rows.iter().map(|r| r.len()))
        .max()
        .unwrap_or(1);
    let label_cols = computed.meta.row_label_cols as usize;

    let thin_b = Border {
        style: 1,
        color: pal.border,
    };
    let med_b = Border {
        style: 2,
        color: pal.border,
    };
    let dbl_b = Border {
        style: 4,
        color: pal.border,
    };

    // 预建公用样式
    let filter_label_st = styles.intern(CellStyle {
        bold: true,
        color: pal.header_fg,
        fill: Some(pal.filter_bg),
        halign: 1,
        valign: 2,
        border: [thin_b, thin_b, thin_b, thin_b],
        ..CellStyle::default_dark()
    });
    let filter_val_st = styles.intern(CellStyle {
        color: [30, 41, 59],
        fill: Some([255, 255, 255]),
        halign: 1,
        valign: 2,
        border: [thin_b, thin_b, thin_b, thin_b],
        ..CellStyle::default_dark()
    });
    let header_left_st = styles.intern(CellStyle {
        bold: opts.show_col_headers,
        color: if opts.show_col_headers { pal.header_fg } else { CellStyle::default_dark().color },
        fill: opts.show_col_headers.then_some(pal.header_bg),
        halign: 1,
        valign: 2,
        border: [Border::default(), Border::default(), thin_b, med_b],
        ..CellStyle::default_dark()
    });
    let header_left_collapse_st = styles.intern(CellStyle {
        bold: opts.show_col_headers,
        color: if opts.show_col_headers { pal.header_fg } else { CellStyle::default_dark().color },
        fill: opts.show_col_headers.then_some(pal.header_bg),
        halign: 1,
        valign: 2,
        indent: 2,
        border: [Border::default(), Border::default(), thin_b, med_b],
        ..CellStyle::default_dark()
    });
    let header_right_st = styles.intern(CellStyle {
        bold: opts.show_col_headers,
        color: if opts.show_col_headers { pal.header_fg } else { CellStyle::default_dark().color },
        fill: opts.show_col_headers.then_some(pal.header_bg),
        halign: 3,
        valign: 2,
        border: [Border::default(), Border::default(), thin_b, med_b],
        ..CellStyle::default_dark()
    });

    let filter_cells: FxHashSet<(u32, u32)> = computed
        .meta
        .filter_buttons
        .iter()
        .map(|b| (b.row, b.col))
        .collect();
    let collapse_cells: FxHashSet<(u32, u32)> = computed
        .meta
        .collapse_buttons
        .iter()
        .map(|b| (b.row, b.col))
        .collect();
    let has_collapse_cells = !collapse_cells.is_empty();
    let has_overrides = opts.preserve_formatting && !opts.cell_style_overrides.is_empty();

    // 记录每列最大文本视觉宽度用于自动列宽
    let page_cols = computed
        .meta
        .page_filter_offsets
        .iter()
        .map(|&(_, _, c2)| c2 as usize + 1)
        .max()
        .unwrap_or_else(|| if computed.grid.page_filters.is_empty() { 0 } else { 2 });
    let mut col_max_px: Vec<f32> = vec![76.0; total_cols.max(page_cols)];
    let measure_px = |s: &str, extra: f32| -> f32 {
        let mut w = 0.0f32;
        for ch in s.chars() {
            w += if ch.is_ascii() { 7.4 } else { 13.5 };
        }
        (w + 22.0 + extra).clamp(72.0, 260.0)
    };
    // The grid moves a label by two characters per indent level, whatever its length.
    const INDENT_PX: f32 = 11.0 * 4.0 / 3.0 * 2.0;

    let mut r = r0;
    let override_style = |r: u32, c: u32, default_st: u16, styles: &mut StyleTable| -> u16 {
        if opts.preserve_formatting
            && !opts.cell_style_overrides.is_empty()
            && let Some(override_cs) = computed.meta.style_override_at(opts, r, c)
        {
            return styles.intern(override_cs.clone());
        }
        default_st
    };
    // 1. 页筛选区（按 page_filter_offsets 支持多列环绕与先列后行/先行后列）
    for (fi, (name, val)) in computed.grid.page_filters.iter().enumerate() {
        let (rel_r, rel_lbl_c, rel_val_c) = computed
            .meta
            .page_filter_offsets
            .get(fi)
            .copied()
            .unwrap_or((fi as u32, 0, 1));
        let pr = r0 + rel_r;
        let pc_lbl = c0 + rel_lbl_c;
        let pc_val = c0 + rel_val_c;
        sheet.set(
            pr,
            pc_lbl,
            Cell {
                value: Value::Text(name.clone().into()),
                formula: None,
            },
        );
        let st_lbl = override_style(pr, pc_lbl, filter_label_st, styles);
        sheet.set_style(pr, pc_lbl, st_lbl);
        if let Some(slot) = col_max_px.get_mut(rel_lbl_c as usize) {
            *slot = slot.max(measure_px(name, 8.0));
        }

        sheet.set(
            pr,
            pc_val,
            Cell {
                value: Value::Text(val.clone().into()),
                formula: None,
            },
        );
        let st_val = override_style(pr, pc_val, filter_val_st, styles);
        sheet.set_style(pr, pc_val, st_val);
        if let Some(slot) = col_max_px.get_mut(rel_val_c as usize) {
            *slot = slot.max(measure_px(val, 22.0));
        }
    }
    if !computed.grid.page_filters.is_empty() {
        r = r0 + computed.meta.page_filter_rows;
    }

    // 2. 表头行
    for (hi, h) in computed.grid.headers.iter().enumerate() {
        for ci in 0..total_cols {
            let text = h.get(ci).map(String::as_str).unwrap_or("");
            let has_flt = filter_cells.contains(&(r, c0 + ci as u32));
            let has_col_collapse = collapse_cells.contains(&(r, c0 + ci as u32));
            if !text.is_empty() {
                sheet.set(
                    r,
                    c0 + ci as u32,
                    Cell {
                        value: computed.header_values.get(&(hi, ci)).cloned().unwrap_or_else(|| Value::text(text)),
                        formula: None,
                    },
                );
                let extra = if has_flt {
                    28.0
                } else if has_col_collapse {
                    32.0
                } else if ci < label_cols {
                    22.0
                } else {
                    14.0
                };
                col_max_px[ci] = col_max_px[ci].max(measure_px(text, extra));
            } else if sheet.contains(r, c0 + ci as u32) {
                sheet.remove(r, c0 + ci as u32);
            }
            let st = if has_col_collapse {
                header_left_collapse_st
            } else if ci < label_cols || has_flt {
                header_left_st
            } else {
                header_right_st
            };
            let st = override_style(r, c0 + ci as u32, st, styles);
            sheet.set_style(r, c0 + ci as u32, st);
        }
        r += 1;
    }

    // 3. 数据行（按行类型 + 列类型 + 斑马纹 + 缩进 + 数字格式精准套样式；零字符串键缓存 + 列向连续样式批量写入）
    let mut style_cache: FxHashMap<(u8, bool, bool, u8, Option<usize>), u16> = FxHashMap::default();
    // 选了「无」样式时保持原来的近白底色，不额外加底纹。
    let unstyled = opts.style_name.as_deref().is_some_and(|n| n.is_empty() || n.eq_ignore_ascii_case("None"));
    let subtotal_fill = if unstyled { pal.subtotal_bg } else { pal.subtotal_row_bg() };
    let mut get_body_style = |styles: &mut StyleTable,
                              kind_code: u8,
                              is_num_col: bool,
                              banded: bool,
                              indent: u8,
                              fmt_vi: Option<usize>,
                              fmt: &str|
     -> u16 {
        let key = (kind_code, is_num_col, banded, indent, fmt_vi);
        if let Some(&id) = style_cache.get(&key) {
            return id;
        }
        let mut cs = CellStyle::default_dark();
        cs.valign = 2;
        cs.halign = if is_num_col { 3 } else { 1 };
        cs.indent = indent;
        if is_num_col && !fmt.is_empty() {
            cs.format = fmt.to_string();
        }
        match kind_code {
            // 0 = Detail
            0 => {
                if banded {
                    cs.fill = Some(pal.banded_bg);
                }
            }
            // 1 = Subtotal / CalcItem
            1 => {
                cs.bold = true;
                cs.color = pal.subtotal_fg;
                cs.fill = Some(subtotal_fill);
                cs.border[BorderSide::Top.idx()] = thin_b;
            }
            // 2 = GrandTotal row
            2 => {
                cs.bold = true;
                cs.color = pal.grand_fg;
                cs.fill = Some(pal.grand_bg);
                cs.border[BorderSide::Top.idx()] = thin_b;
                cs.border[BorderSide::Bottom.idx()] = dbl_b;
            }
            // 4 = GroupHeader（压缩/大纲父级分组标题行，行标题开关控制加粗）
            4 => {
                if !is_num_col && opts.show_row_headers {
                    cs.bold = true;
                }
            }
            // 3 = GrandTotal col on detail row
            _ => {
                cs.bold = true;
                cs.color = pal.subtotal_fg;
                cs.fill = Some(if banded { pal.subtotal_bg } else { pal.banded_bg });
                cs.border[BorderSide::Left.idx()] = thin_b;
            }
        }
        let id = styles.intern(cs);
        style_cache.insert(key, id);
        id
    };

    let col_vi: Vec<Option<usize>> = (0..total_cols)
        .map(|ci| computed.meta.col_value_idx.get(ci).copied().flatten())
        .collect();
    let col_is_special: Vec<bool> = (0..total_cols)
        .map(|ci| {
            computed
                .meta
                .col_is_grand_total
                .get(ci)
                .copied()
                .unwrap_or(false)
                || computed
                    .meta
                    .col_is_subtotal
                    .get(ci)
                    .copied()
                    .unwrap_or(false)
        })
        .collect();
    let val_fmt_nonempty: Vec<bool> = computed
        .value_formats
        .iter()
        .map(|o| o.as_deref().is_some_and(|s| !s.is_empty()))
        .collect();
    let mut col_style_runs: Vec<Option<(u32, u32, u16)>> = vec![None; total_cols];

    let mut detail_seq = 0usize;
    for (ri, line) in computed.grid.rows.iter().enumerate() {
        let rk = computed
            .row_kinds_data
            .get(ri)
            .copied()
            .unwrap_or(PivotRowKind::Detail);
        let indent = computed.row_indents_data.get(ri).copied().unwrap_or(0);
        let is_banded_row = opts.banded_rows && rk == PivotRowKind::Detail && (detail_seq % 2 == 1);
        if rk == PivotRowKind::Detail {
            detail_seq += 1;
        }
        let rel_row = (r - r0) as usize;
        let row_vi = computed.meta.row_value_idx.get(rel_row).copied().flatten();
        for ci in 0..total_cols {
            let v = line.get(ci).cloned().unwrap_or(Value::Empty);
            let is_num_col = ci >= label_cols;
            let fmt_vi = if is_num_col {
                row_vi
                    .or(col_vi[ci])
                    .filter(|&vi| val_fmt_nonempty.get(vi).copied().unwrap_or(false))
            } else {
                None
            };
            let fmt = fmt_vi
                .and_then(|vi| computed.value_formats.get(vi))
                .and_then(|o| o.as_deref())
                .unwrap_or("");
            let kind_code = match rk {
                PivotRowKind::GrandTotal => 2,
                PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem => 1,
                PivotRowKind::GroupHeader(_) => 4,
                PivotRowKind::Blank => 0,
                _ if col_is_special[ci] => 3,
                _ => 0,
            };
            let col_band = opts.banded_cols
                && rk != PivotRowKind::Blank
                && is_num_col
                && ((ci - label_cols) % 2 == 1);
            let col = c0 + ci as u32;
            let has_collapse = has_collapse_cells && collapse_cells.contains(&(r, col));
            let cell_indent = if ci == 0 {
                if has_collapse {
                    indent.saturating_add(2)
                } else {
                    indent
                }
            } else if has_collapse {
                2
            } else {
                0
            };
            let default_st_id = get_body_style(
                styles,
                kind_code,
                is_num_col,
                is_banded_row || col_band,
                cell_indent,
                fmt_vi,
                fmt,
            );
            let st_id = if has_overrides
                && let Some(override_cs) = computed.meta.style_override_at(opts, r, col)
            {
                styles.intern(override_cs.clone())
            } else {
                default_st_id
            };
            if matches!(v, Value::Empty) {
                if sheet.contains(r, col) {
                    sheet.remove(r, col);
                }
            } else {
                let indent_px = cell_indent as f32 * INDENT_PX;
                if opts.autofit_cols && col_max_px[ci] < 260.0 + indent_px {
                    let extra = if ci == 0 { 18.0 } else { 12.0 };
                    match &v {
                        Value::Number(_) if !fmt.is_empty() => {
                            let disp_len = crate::style::format_value(&v, fmt);
                            col_max_px[ci] = col_max_px[ci].max(measure_px(&disp_len, extra) + indent_px);
                        }
                        other => {
                            let px = other.with_display_str(|s| measure_px(s, extra) + indent_px);
                            col_max_px[ci] = col_max_px[ci].max(px);
                        }
                    }
                }
                sheet.set(
                    r,
                    col,
                    Cell {
                        value: v,
                        formula: None,
                    },
                );
            }
            match col_style_runs[ci] {
                Some((start_r, end_r, prev_st)) if prev_st == st_id && r == end_r + 1 => {
                    col_style_runs[ci] = Some((start_r, r, prev_st));
                }
                Some((start_r, end_r, prev_st)) => {
                    if start_r == end_r {
                        sheet.set_style(start_r, col, prev_st);
                    } else {
                        sheet.set_style_rect(start_r, col, end_r, col, prev_st);
                    }
                    col_style_runs[ci] = Some((r, r, st_id));
                }
                None => {
                    col_style_runs[ci] = Some((r, r, st_id));
                }
            }
        }
        r += 1;
    }
    for (ci, run) in col_style_runs.into_iter().enumerate() {
        if let Some((start_r, end_r, st_id)) = run {
            let col = c0 + ci as u32;
            if start_r == end_r {
                sheet.set_style(start_r, col, st_id);
            } else {
                sheet.set_style_rect(start_r, col, end_r, col, st_id);
            }
        }
    }

    if !computed.meta.label_merges.is_empty() {
        sheet.merge_ranges(computed.meta.label_merge_ranges());
        for (row, col, _, _) in computed.meta.label_merge_ranges() {
            let mut style = styles.get(sheet.style_of(row, col)).clone();
            style.halign = 2;
            style.valign = 2;
            sheet.set_style(row, col, styles.intern(style));
        }
    }
    if opts.autofit_cols {
        let widths_before = sheet.cols.revision();
        for (ci, &px) in col_max_px.iter().enumerate() {
            let cur = sheet.cols.size(c0 + ci as u32);
            // 仅扩大不缩窄，防止同表透视表压扁上方或用户手工调宽的源数据列
            if px > cur {
                sheet.cols.set(c0 + ci as u32, px);
            }
        }
        // A rewrite which keeps every width is no layout edit: a room guest has no width to sync
        // for it, so the flag would keep its workbook unsaved after the room saved.
        sheet.layout_dirty |= sheet.cols.revision() != widths_before;
    }
    sheet.styles_dirty = true;
    sheet.bump_display_style_revision();

    let max_page_rel_col = computed
        .meta
        .page_filter_offsets
        .iter()
        .map(|&(_, _, c2)| c2)
        .max()
        .unwrap_or(0);
    (
        r0,
        c0,
        r.saturating_sub(1).max(r0),
        c0 + (total_cols.max(1) as u32)
            .saturating_sub(1)
            .max(max_page_rel_col),
    )
}

struct RectPageSnapshot {
    pi: u32,
    /// Sorted by ascending `col`; only columns inside `rect.1..=rect.3` with a cell slab or style col.
    cols: Vec<(
        u32,
        Option<std::sync::Arc<crate::store::ColSlab>>,
        Option<std::sync::Arc<crate::store::StyleColumn>>,
    )>,
}

/// Sparse page-and-slab CoW snapshot of a rectangular cell + style region for pivot delta computation.
/// Borrows `Arc<ColSlab>` / `Arc<StyleColumn>` and CoW `AxisStyles` without allocating blank cells
/// or cloning unchanged payloads, even for arbitrarily large rects.
pub struct RectCellsSnapshot {
    rect: (u32, u32, u32, u32),
    pages: Vec<RectPageSnapshot>,
    row_styles: crate::layout::AxisStyles,
    col_styles: crate::layout::AxisStyles,
}

#[inline]
fn range_row_mask(lo: u32, hi: u32) -> [u64; 4] {
    let mut mask = [0u64; 4];
    if lo > hi || lo >= crate::store::PAGE_ROWS {
        return mask;
    }
    let hi = hi.min(crate::store::PAGE_ROWS - 1);
    for w in 0..4u32 {
        let w_lo = w * 64;
        let w_hi = w_lo + 63;
        if hi < w_lo || lo > w_hi {
            continue;
        }
        let a = lo.saturating_sub(w_lo);
        let b = hi.min(w_hi) - w_lo;
        let bits = if a == 0 && b == 63 {
            u64::MAX
        } else {
            ((1u64 << (b - a + 1)) - 1) << a
        };
        mask[w as usize] = bits;
    }
    mask
}

#[inline]
fn same_cell_views(
    a: Option<crate::store::CellView<'_>>,
    b: Option<crate::store::CellView<'_>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(av), None) => av.is_blank(),
        (None, Some(bv)) => bv.is_blank(),
        (Some(av), Some(bv)) => {
            let af = av.formula();
            let bf = bv.formula();
            if af.is_some() || bf.is_some() {
                af == bf
            } else {
                av.value().as_ref().same_stored_value(bv.value().as_ref())
            }
        }
    }
}

impl RectCellsSnapshot {
    /// Approximate heap bytes owned by this snapshot's sparse directory (excluding shared CoW slabs).
    pub fn approx_heap_bytes(&self) -> usize {
        let mut bytes = self.pages.capacity() * std::mem::size_of::<RectPageSnapshot>();
        for p in &self.pages {
            bytes += p.cols.capacity()
                * std::mem::size_of::<(
                    u32,
                    Option<std::sync::Arc<crate::store::ColSlab>>,
                    Option<std::sync::Arc<crate::store::StyleColumn>>,
                )>();
        }
        bytes
    }

    /// Calls `f(row, col, cell, style)` in strict ascending `(row, col)` order for every cell in
    /// `self.rect` that has a non-blank cell or non-zero effective style.
    pub fn for_each_occupied(&self, mut f: impl FnMut(u32, u32, Cell, u16)) {
        use crate::store::{PAGE_ROWS, StyleColumn};
        let (r1, c1, r2, c2) = self.rect;
        if r1 > r2 || c1 > c2 {
            return;
        }
        let has_row_styles = !self.row_styles.is_empty();
        let has_col_styles = !self.col_styles.is_empty();
        let styled_cols: Vec<u32> = if has_col_styles {
            (c1..=c2)
                .filter(|c| self.col_styles.get(c).copied().unwrap_or(0) != 0)
                .collect()
        } else {
            Vec::new()
        };

        let start_page = r1 / PAGE_ROWS;
        let end_page = r2 / PAGE_ROWS;
        let mut bp_idx = 0usize;
        let mut cand_cols: Vec<u32> = Vec::new();
        struct ActiveCol<'a> {
            col: u32,
            slab: Option<&'a crate::store::ColSlab>,
            st_col: Option<&'a StyleColumn>,
            col_def: u16,
            mask: [u64; 4],
        }
        let mut active: Vec<ActiveCol<'_>> = Vec::new();

        for pi in start_page..=end_page {
            while bp_idx < self.pages.len() && self.pages[bp_idx].pi < pi {
                bp_idx += 1;
            }
            let bpage = self.pages.get(bp_idx).filter(|p| p.pi == pi);
            let base = pi * PAGE_ROWS;
            let r_lo = r1.max(base);
            let r_hi = r2.min(base + PAGE_ROWS - 1);
            let range_mask = range_row_mask(r_lo - base, r_hi - base);

            let mut row_def_mask = [0u64; 4];
            if has_row_styles {
                for r in r_lo..=r_hi {
                    if self.row_styles.get(&r).copied().unwrap_or(0) != 0 {
                        let ro = (r - base) as usize;
                        row_def_mask[ro / 64] |= 1u64 << (ro % 64);
                    }
                }
            }
            let has_page_row_def = row_def_mask != [0; 4];
            if bpage.is_none() && !has_page_row_def && styled_cols.is_empty() {
                continue;
            }

            cand_cols.clear();
            if has_page_row_def {
                cand_cols.extend(c1..=c2);
            } else {
                if let Some(bp) = bpage {
                    cand_cols.extend(bp.cols.iter().map(|&(col, _, _)| col));
                }
                cand_cols.extend_from_slice(&styled_cols);
                cand_cols.sort_unstable();
                cand_cols.dedup();
            }

            active.clear();
            let mut page_mask = [0u64; 4];
            let mut bcol_idx = 0usize;
            for &col in &cand_cols {
                let (slab, st_col) = if let Some(bp) = bpage {
                    while bcol_idx < bp.cols.len() && bp.cols[bcol_idx].0 < col {
                        bcol_idx += 1;
                    }
                    bp.cols
                        .get(bcol_idx)
                        .filter(|e| e.0 == col)
                        .map(|e| (e.1.as_deref(), e.2.as_deref()))
                        .unwrap_or((None, None))
                } else {
                    (None, None)
                };
                let col_def = if has_col_styles {
                    self.col_styles.get(&col).copied().unwrap_or(0)
                } else {
                    0
                };
                let mut mask = slab.map_or([0; 4], |s| s.row_mask());
                match st_col {
                    Some(StyleColumn::Uniform(id)) => {
                        if *id != 0 {
                            for w in 0..4 {
                                mask[w] |= range_mask[w];
                            }
                        }
                    }
                    Some(StyleColumn::Sparse { rows, .. }) => {
                        for w in 0..4 {
                            mask[w] |= rows[w];
                        }
                        if col_def != 0 {
                            for w in 0..4 {
                                mask[w] |= range_mask[w];
                            }
                        } else if has_page_row_def {
                            for w in 0..4 {
                                mask[w] |= row_def_mask[w];
                            }
                        }
                    }
                    None => {
                        if col_def != 0 {
                            for w in 0..4 {
                                mask[w] |= range_mask[w];
                            }
                        } else if has_page_row_def {
                            for w in 0..4 {
                                mask[w] |= row_def_mask[w];
                            }
                        }
                    }
                }
                for w in 0..4 {
                    mask[w] &= range_mask[w];
                    page_mask[w] |= mask[w];
                }
                if mask != [0; 4] {
                    active.push(ActiveCol {
                        col,
                        slab,
                        st_col,
                        col_def,
                        mask,
                    });
                }
            }

            if page_mask == [0; 4] {
                continue;
            }
            for w in 0..4 {
                let mut bits = page_mask[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    let bit = 1u64 << tz;
                    bits &= bits - 1;
                    let ro = w * 64 + tz;
                    let r = base + ro as u32;
                    let row_def = if has_row_styles {
                        self.row_styles.get(&r).copied()
                    } else {
                        None
                    };
                    for ac in &active {
                        if (ac.mask[w] & bit) == 0 {
                            continue;
                        }
                        let st = style_from_page_col(ac.st_col, ro, row_def, ac.col_def);
                        let view = ac.slab.and_then(|s| s.get_view(ro as u32));
                        let blank = view.is_none_or(|v| v.is_blank());
                        if !blank || st != 0 {
                            let cell = view.map_or_else(Cell::default, |v| v.to_cell());
                            f(r, ac.col, cell, st);
                        }
                    }
                }
            }
        }
    }
}

#[inline]
fn style_from_page_col(
    style_col: Option<&crate::store::StyleColumn>,
    r_off: usize,
    row_def: Option<u16>,
    col_def: u16,
) -> u16 {
    use crate::store::StyleColumn;
    match style_col {
        Some(StyleColumn::Uniform(id)) => *id,
        Some(StyleColumn::Sparse { rows, ids }) => {
            let bw = r_off / 64;
            let bm = 1u64 << (r_off % 64);
            if (rows[bw] & bm) != 0 {
                let mut rank = 0usize;
                for &pw in &rows[..bw] {
                    rank += pw.count_ones() as usize;
                }
                rank += (rows[bw] & (bm - 1)).count_ones() as usize;
                ids[rank]
            } else {
                row_def.unwrap_or(col_def)
            }
        }
        None => row_def.unwrap_or(col_def),
    }
}

/// Sparse page-and-slab CoW snapshot of cells and effective styles in `rect` (O(present slabs), zero blank allocation).
pub fn capture_rect_cells_fast(sh: &Sheet, rect: (u32, u32, u32, u32)) -> RectCellsSnapshot {
    use crate::store::PAGE_ROWS;
    if rect.0 > rect.2 || rect.1 > rect.3 {
        return RectCellsSnapshot {
            rect,
            pages: Vec::new(),
            row_styles: crate::layout::AxisStyles::default(),
            col_styles: crate::layout::AxisStyles::default(),
        };
    }
    let start_page = rect.0 / PAGE_ROWS;
    let end_page = rect.2 / PAGE_ROWS;
    let mut pages = Vec::new();
    for pi in start_page..=end_page {
        let cpage = sh.cells.page(pi);
        let spage = sh.styles.page(pi);
        if cpage.is_none() && spage.is_none() {
            continue;
        }
        let mut c_iter = cpage
            .into_iter()
            .flat_map(|p| p.cols.iter_entries_in(rect.1, rect.3))
            .peekable();
        let mut s_iter = spage
            .into_iter()
            .flat_map(|p| p.cols.iter_entries_in(rect.1, rect.3))
            .peekable();
        let mut cols = Vec::new();
        loop {
            match (c_iter.peek(), s_iter.peek()) {
                (Some(&(cc, _)), Some(&(sc, _))) => {
                    if cc < sc {
                        let (c, slab) = c_iter.next().unwrap();
                        cols.push((c, Some(std::sync::Arc::clone(slab)), None));
                    } else if sc < cc {
                        let (c, scol) = s_iter.next().unwrap();
                        cols.push((c, None, Some(std::sync::Arc::clone(scol))));
                    } else {
                        let (c, slab) = c_iter.next().unwrap();
                        let (_, scol) = s_iter.next().unwrap();
                        cols.push((
                            c,
                            Some(std::sync::Arc::clone(slab)),
                            Some(std::sync::Arc::clone(scol)),
                        ));
                    }
                }
                (Some(_), None) => {
                    let (c, slab) = c_iter.next().unwrap();
                    cols.push((c, Some(std::sync::Arc::clone(slab)), None));
                }
                (None, Some(_)) => {
                    let (c, scol) = s_iter.next().unwrap();
                    cols.push((c, None, Some(std::sync::Arc::clone(scol))));
                }
                (None, None) => break,
            }
        }
        if !cols.is_empty() {
            pages.push(RectPageSnapshot { pi, cols });
        }
    }
    RectCellsSnapshot {
        rect,
        pages,
        row_styles: sh.row_styles.clone(),
        col_styles: sh.col_styles.clone(),
    }
}

fn for_each_rect_diff(
    before: &RectCellsSnapshot,
    after_sh: &Sheet,
    rect: (u32, u32, u32, u32),
    mut emit: impl FnMut(
        u32,
        u32,
        Option<crate::store::CellView<'_>>,
        u16,
        Option<crate::store::CellView<'_>>,
        u16,
    ),
) {
    use crate::store::{ColSlab, PAGE_ROWS, StyleColumn};
    if rect.0 > rect.2 || rect.1 > rect.3 {
        return;
    }
    let b_valid = before.rect.0 <= before.rect.2 && before.rect.1 <= before.rect.3;
    let same_row_styles = before.row_styles == after_sh.row_styles;
    let same_col_styles = before.col_styles == after_sh.col_styles;
    let b_has_row_styles = !before.row_styles.is_empty();
    let a_has_row_styles = !after_sh.row_styles.is_empty();
    let b_has_col_styles = !before.col_styles.is_empty();
    let a_has_col_styles = !after_sh.col_styles.is_empty();

    let mut diff_or_oob_col_defaults: Vec<u32> = Vec::new();
    let any_vertical_oob = !b_valid || rect.0 < before.rect.0 || rect.2 > before.rect.2;
    let any_horiz_oob = !b_valid || rect.1 < before.rect.1 || rect.3 > before.rect.3;
    if !same_col_styles || ((any_vertical_oob || any_horiz_oob) && a_has_col_styles) {
        for c in rect.1..=rect.3 {
            let in_b_col = b_valid && c >= before.rect.1 && c <= before.rect.3;
            let b_def = if in_b_col && b_has_col_styles {
                before.col_styles.get(&c).copied().unwrap_or(0)
            } else {
                0
            };
            let a_def = if a_has_col_styles {
                after_sh.col_styles.get(&c).copied().unwrap_or(0)
            } else {
                0
            };
            if b_def != a_def || (any_vertical_oob && a_def != 0) {
                diff_or_oob_col_defaults.push(c);
            }
        }
    }

    let start_page = rect.0 / PAGE_ROWS;
    let end_page = rect.2 / PAGE_ROWS;
    let mut bp_idx = 0usize;
    let mut cand_cols: Vec<u32> = Vec::new();
    struct ActiveDiffCol<'a> {
        col: u32,
        in_b_col: bool,
        b_slab: Option<&'a ColSlab>,
        a_slab: Option<&'a ColSlab>,
        b_st: Option<&'a StyleColumn>,
        a_st: Option<&'a StyleColumn>,
        b_col_def: u16,
        a_col_def: u16,
        mask: [u64; 4],
    }
    let mut active: Vec<ActiveDiffCol<'_>> = Vec::new();

    for pi in start_page..=end_page {
        while bp_idx < before.pages.len() && before.pages[bp_idx].pi < pi {
            bp_idx += 1;
        }
        let bpage = before.pages.get(bp_idx).filter(|p| p.pi == pi);
        let after_cpage = after_sh.cells.page(pi);
        let after_spage = after_sh.styles.page(pi);

        let base = pi * PAGE_ROWS;
        let r_lo = rect.0.max(base);
        let r_hi = rect.2.min(base + PAGE_ROWS - 1);
        let range_mask = range_row_mask(r_lo - base, r_hi - base);
        let in_b_row_mask = if b_valid && r_hi >= before.rect.0 && r_lo <= before.rect.2 {
            range_row_mask(
                r_lo.max(before.rect.0) - base,
                r_hi.min(before.rect.2) - base,
            )
        } else {
            [0; 4]
        };
        let all_rows_in_before = in_b_row_mask == range_mask;

        let mut row_def_diff_mask = [0u64; 4];
        let mut a_row_def_oob_mask = [0u64; 4];
        if !same_row_styles || ((!all_rows_in_before || any_horiz_oob) && a_has_row_styles) {
            for r in r_lo..=r_hi {
                let ro = (r - base) as usize;
                let in_b_row = b_valid && r >= before.rect.0 && r <= before.rect.2;
                let b_rd = if in_b_row && b_has_row_styles {
                    before.row_styles.get(&r).copied()
                } else {
                    None
                };
                let a_rd = if a_has_row_styles {
                    after_sh.row_styles.get(&r).copied()
                } else {
                    None
                };
                if b_rd != a_rd {
                    row_def_diff_mask[ro / 64] |= 1u64 << (ro % 64);
                }
                if any_horiz_oob && a_rd.is_some_and(|s| s != 0) {
                    a_row_def_oob_mask[ro / 64] |= 1u64 << (ro % 64);
                }
            }
        }
        let has_row_def_diff = row_def_diff_mask != [0; 4];
        let has_horiz_oob_row_def = a_row_def_oob_mask != [0; 4];

        if bpage.is_none()
            && after_cpage.is_none()
            && after_spage.is_none()
            && !has_row_def_diff
            && !has_horiz_oob_row_def
            && diff_or_oob_col_defaults.is_empty()
        {
            continue;
        }

        cand_cols.clear();
        if has_row_def_diff {
            cand_cols.extend(rect.1..=rect.3);
        } else {
            if let Some(bp) = bpage {
                for &(c, _, _) in &bp.cols {
                    if c >= rect.1 && c <= rect.3 {
                        cand_cols.push(c);
                    }
                }
            }
            if let Some(ac) = after_cpage {
                for (c, _) in ac.cols.iter_entries_in(rect.1, rect.3) {
                    cand_cols.push(c);
                }
            }
            if let Some(as_) = after_spage {
                for (c, _) in as_.cols.iter_entries_in(rect.1, rect.3) {
                    cand_cols.push(c);
                }
            }
            cand_cols.extend_from_slice(&diff_or_oob_col_defaults);
            if has_horiz_oob_row_def {
                for c in rect.1..=rect.3 {
                    if !b_valid || c < before.rect.1 || c > before.rect.3 {
                        cand_cols.push(c);
                    }
                }
            }
            cand_cols.sort_unstable();
            cand_cols.dedup();
        }

        active.clear();
        let mut page_mask = [0u64; 4];
        let mut bcol_idx = 0usize;
        for &col in &cand_cols {
            let in_b_col = b_valid && col >= before.rect.1 && col <= before.rect.3;
            let (b_slab_arc, b_st_arc) = if in_b_col
                && let Some(bp) = bpage
            {
                while bcol_idx < bp.cols.len() && bp.cols[bcol_idx].0 < col {
                    bcol_idx += 1;
                }
                bp.cols
                    .get(bcol_idx)
                    .filter(|e| e.0 == col)
                    .map(|e| (e.1.as_ref(), e.2.as_ref()))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            let a_slab_arc = after_cpage.and_then(|p| p.cols.get(col));
            let a_st_arc = after_spage.and_then(|p| p.cols.get(col));

            let b_col_def = if in_b_col && b_has_col_styles {
                before.col_styles.get(&col).copied().unwrap_or(0)
            } else {
                0
            };
            let a_col_def = if a_has_col_styles {
                after_sh.col_styles.get(&col).copied().unwrap_or(0)
            } else {
                0
            };

            let all_in_before = in_b_col && all_rows_in_before;
            let same_slab = all_in_before
                && match (b_slab_arc, a_slab_arc) {
                    (None, None) => true,
                    (Some(x), Some(y)) => std::sync::Arc::ptr_eq(x, y),
                    _ => false,
                };
            let same_st = all_in_before
                && !has_row_def_diff
                && b_col_def == a_col_def
                && match (b_st_arc, a_st_arc) {
                    (None, None) => true,
                    (Some(x), Some(y)) => {
                        std::sync::Arc::ptr_eq(x, y)
                            || matches!(
                                (x.as_ref(), y.as_ref()),
                                (StyleColumn::Uniform(u1), StyleColumn::Uniform(u2)) if u1 == u2
                            )
                    }
                    (Some(x), None) | (None, Some(x)) => matches!(
                        x.as_ref(),
                        StyleColumn::Uniform(0)
                            if b_col_def == 0 && !b_has_row_styles && !a_has_row_styles
                    ),
                };
            if same_slab && same_st {
                continue;
            }

            let mut mask = [0u64; 4];
            if !same_slab {
                if let Some(s) = b_slab_arc {
                    let rm = s.row_mask();
                    for w in 0..4 {
                        mask[w] |= rm[w] & in_b_row_mask[w];
                    }
                }
                if let Some(s) = a_slab_arc {
                    let rm = s.row_mask();
                    for w in 0..4 {
                        mask[w] |= rm[w];
                    }
                }
            }
            if !same_st {
                let any_uniform_or_col_def = b_col_def != a_col_def
                    || (!all_in_before && a_col_def != 0)
                    || matches!(b_st_arc.map(std::sync::Arc::as_ref), Some(StyleColumn::Uniform(_)))
                    || matches!(a_st_arc.map(std::sync::Arc::as_ref), Some(StyleColumn::Uniform(_)));
                if any_uniform_or_col_def {
                    for w in 0..4 {
                        mask[w] |= range_mask[w];
                    }
                } else {
                    if let Some(StyleColumn::Sparse { rows, .. }) =
                        b_st_arc.map(std::sync::Arc::as_ref)
                    {
                        for w in 0..4 {
                            mask[w] |= rows[w] & in_b_row_mask[w];
                        }
                    }
                    if let Some(StyleColumn::Sparse { rows, .. }) =
                        a_st_arc.map(std::sync::Arc::as_ref)
                    {
                        for w in 0..4 {
                            mask[w] |= rows[w];
                        }
                    }
                    for w in 0..4 {
                        mask[w] |= row_def_diff_mask[w];
                    }
                    if !in_b_col && has_horiz_oob_row_def {
                        for w in 0..4 {
                            mask[w] |= a_row_def_oob_mask[w];
                        }
                    }
                }
            }

            for w in 0..4 {
                mask[w] &= range_mask[w];
                page_mask[w] |= mask[w];
            }
            if mask != [0; 4] {
                active.push(ActiveDiffCol {
                    col,
                    in_b_col,
                    b_slab: b_slab_arc.map(std::sync::Arc::as_ref),
                    a_slab: a_slab_arc.map(std::sync::Arc::as_ref),
                    b_st: b_st_arc.map(std::sync::Arc::as_ref),
                    a_st: a_st_arc.map(std::sync::Arc::as_ref),
                    b_col_def,
                    a_col_def,
                    mask,
                });
            }
        }

        if page_mask == [0; 4] {
            continue;
        }
        for w in 0..4 {
            let mut bits = page_mask[w];
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let bit = 1u64 << tz;
                bits &= bits - 1;
                let ro = w * 64 + tz;
                let ro_u32 = ro as u32;
                let r = base + ro_u32;
                let in_b_row = b_valid && r >= before.rect.0 && r <= before.rect.2;
                let b_row_def = if in_b_row && b_has_row_styles {
                    before.row_styles.get(&r).copied()
                } else {
                    None
                };
                let a_row_def = if a_has_row_styles {
                    after_sh.row_styles.get(&r).copied()
                } else {
                    None
                };
                for ac in &active {
                    if (ac.mask[w] & bit) == 0 {
                        continue;
                    }
                    let in_b = in_b_row && ac.in_b_col;
                    let b_st = if in_b {
                        style_from_page_col(ac.b_st, ro, b_row_def, ac.b_col_def)
                    } else {
                        0
                    };
                    let a_st = style_from_page_col(ac.a_st, ro, a_row_def, ac.a_col_def);
                    let b_view = if in_b {
                        ac.b_slab.and_then(|s| s.get_view(ro_u32))
                    } else {
                        None
                    };
                    let a_view = ac.a_slab.and_then(|s| s.get_view(ro_u32));
                    if b_st != a_st || !same_cell_views(b_view, a_view) {
                        emit(r, ac.col, b_view, b_st, a_view, a_st);
                    }
                }
            }
        }
    }
}

/// Fast sparse slab-and-bitmask delta builder in exact row-major `(r, c)` order.
/// Skips unchanged `Arc<ColSlab>` / `Arc<StyleColumn>` and blank-to-blank gaps in O(1),
/// materializing `Cell` values only for cells that actually changed.
pub fn build_rect_deltas_fast(
    sheet_idx: usize,
    before: &RectCellsSnapshot,
    after_sh: &Sheet,
    rect: (u32, u32, u32, u32),
) -> Vec<crate::undo::CellDelta> {
    let mut deltas = Vec::new();
    for_each_rect_diff(before, after_sh, rect, |r, c, b_view, b_st, a_view, a_st| {
        let b_cell = b_view.map_or_else(Cell::default, |cv| cv.to_cell());
        let a_cell = a_view.map_or_else(Cell::default, |cv| cv.to_cell());
        deltas.push(crate::undo::CellDelta {
            dynamic: None,
            sheet: sheet_idx,
            row: r,
            col: c,
            before: b_cell,
            after: a_cell,
            before_style: b_st,
            after_style: a_st,
        });
    });
    deltas
}

/// Sparse coordinate-only diff for solo `!record_undo` refreshes (`RecalcScope::Cells`):
/// returns the exact same `(sheet_idx, r, c)` list as `build_rect_deltas_fast` without
/// allocating or cloning any `Cell` / `CellDelta` payloads.
pub fn build_rect_changed_coords_fast(
    sheet_idx: usize,
    before: &RectCellsSnapshot,
    after_sh: &Sheet,
    rect: (u32, u32, u32, u32),
) -> Vec<(usize, u32, u32)> {
    let mut coords = Vec::new();
    for_each_rect_diff(before, after_sh, rect, |r, c, _, _, _, _| {
        coords.push((sheet_idx, r, c));
    });
    coords
}

/// The pages and journals a prepared report can replace. All handles are shared
/// or scalar. A note, view change or save receipt is not a new report input.
pub struct PivotWritebackBase {
    cells: crate::store::CellVersion,
    styles: crate::store::CellVersion,
    display: u64,
    row_styles: crate::layout::AxisStyles,
    col_styles: crate::layout::AxisStyles,
    cleared: crate::model::CellJournal,
    style_edits: crate::model::CellJournal,
    merges: u64,
    widths: u64,
    rich: u64,
    vm: u64,
    spilled: crate::model::CellSet<crate::CellRef>,
    declarations: crate::model::CellSet<crate::CellRef>,
    spill_shapes: u64,
}

impl PivotWritebackBase {
    pub fn capture(sheet: &Sheet) -> Self {
        Self {
            cells: sheet.cell_version().clone(),
            styles: sheet.styles.version().clone(),
            display: sheet.display_style_revision(),
            row_styles: sheet.row_styles.clone(),
            col_styles: sheet.col_styles.clone(),
            cleared: sheet.cleared.clone(),
            style_edits: sheet.style_edits.clone(),
            merges: sheet.merges_revision(),
            widths: sheet.cols.revision(),
            rich: sheet.rich.revision(),
            vm: sheet.rich_vm.revision(),
            spilled: sheet.spilled.clone(),
            declarations: sheet.declared_dynamic_formulas.clone(),
            spill_shapes: sheet.spill_shapes.revision(),
        }
    }

    pub fn matches(&self, sheet: &Sheet) -> bool {
        &self.cells == sheet.cell_version()
            && &self.styles == sheet.styles.version()
            && self.display == sheet.display_style_revision()
            && self.row_styles.ptr_eq(&sheet.row_styles)
            && self.col_styles.ptr_eq(&sheet.col_styles)
            && self.cleared.ptr_eq(&sheet.cleared)
            && self.style_edits.ptr_eq(&sheet.style_edits)
            && self.merges == sheet.merges_revision()
            && self.widths == sheet.cols.revision()
            && self.rich == sheet.rich.revision()
            && self.vm == sheet.rich_vm.revision()
            && self.spilled.ptr_eq(&sheet.spilled)
            && self.declarations.ptr_eq(&sheet.declared_dynamic_formulas)
            && self.spill_shapes == sheet.spill_shapes.revision()
    }
}

impl crate::model::Workbook {
    /// Install the fields written by clear_cells_rect and write_table_styled
    /// after checking PivotWritebackBase. Keep the live sheet's notes, threads,
    /// objects, view, source parts and unrelated dirty flags. Return retired
    /// pages in the worker snapshot for disposal off the UI thread.
    pub fn adopt_prepared_pivot_sheet(
        &mut self,
        target_sheet: usize,
        mut target_after: Sheet,
        styles_after: StyleTable,
    ) -> Sheet {
        use std::mem::swap;
        let live = &mut self.sheets[target_sheet];
        self.styles = styles_after;
        swap(&mut live.cells, &mut target_after.cells);
        swap(&mut live.cleared, &mut target_after.cleared);
        swap(&mut live.formula_revision, &mut target_after.formula_revision);
        swap(&mut live.spilled, &mut target_after.spilled);
        swap(&mut live.spill_shapes, &mut target_after.spill_shapes);
        swap(&mut live.declared_dynamic_formulas, &mut target_after.declared_dynamic_formulas);
        live.spill_tail_overwritten |= target_after.spill_tail_overwritten;
        live.removed_spill_requires_recalc.merge(target_after.removed_spill_requires_recalc);
        swap(&mut live.styles, &mut target_after.styles);
        swap(&mut live.style_edits, &mut target_after.style_edits);
        swap(&mut live.display_style_revision, &mut target_after.display_style_revision);
        live.edited = true;
        live.styles_dirty = true;
        if live.rich.revision() != target_after.rich.revision() {
            swap(&mut live.rich, &mut target_after.rich);
            live.rich_dirty = true;
        }
        if live.rich_vm.revision() != target_after.rich_vm.revision() {
            swap(&mut live.rich_vm, &mut target_after.rich_vm);
            swap(&mut live.overwritten_vm, &mut target_after.overwritten_vm);
        }
        if live.merges_revision() != target_after.merges_revision() {
            swap(&mut live.merges, &mut target_after.merges);
            live.merges_dirty = true;
        }
        if live.cols.revision() != target_after.cols.revision() {
            swap(&mut live.cols, &mut target_after.cols);
            live.layout_dirty = true;
        }
        target_after
    }

    /// 清除旧透视表占用的单元格与样式并写入新透视报表，统一封装目标表与样式表的协同变更。
    pub fn replace_pivot_report_rect<F>(
        &mut self,
        target_sheet: usize,
        old_rect: (u32, u32, u32, u32),
        write_fn: F,
    ) -> (u32, u32, u32, u32)
    where
        F: FnOnce(&mut Sheet, &mut StyleTable) -> (u32, u32, u32, u32),
    {
        let sh = &mut self.sheets[target_sheet];
        sh.clear_cells_rect(old_rect.0, old_rect.1, old_rect.2, old_rect.3);
        sh.set_style_rect(old_rect.0, old_rect.1, old_rect.2, old_rect.3, 0);
        write_fn(&mut self.sheets[target_sheet], &mut self.styles)
    }
}

// =========================================================================
// 6. 双击下钻明细（提取构成任意汇总格的全部源数据明细行）
// =========================================================================

struct DrillAxisMatcher<'a> {
    col: u32,
    group: &'a GroupBy,
    hidden: &'a MemberSelection<'a>,
    target: Option<&'a str>,
    ext: Option<&'a AxisFieldExt>,
    fmt_is_date_col: bool,
    empty_res: Option<bool>,
    bool_res: [Option<bool>; 2],
    err_res: Vec<(crate::formula::ErrKind, bool)>,
    ptr_map: FxHashMap<usize, bool>,
    str_map: FxHashMap<&'a str, bool>,
    num_map: FxHashMap<u64, bool>,
    date_map: FxHashMap<u64, bool>,
}

impl<'a> DrillAxisMatcher<'a> {
    fn new(
        col: u32,
        group: &'a GroupBy,
        hidden: &'a MemberSelection<'a>,
        target: Option<&'a str>,
        ext: Option<&'a AxisFieldExt>,
        fmt_is_date_col: bool,
    ) -> Self {
        Self {
            col,
            group,
            hidden,
            target,
            ext,
            fmt_is_date_col,
            empty_res: None,
            bool_res: [None; 2],
            err_res: Vec::new(),
            ptr_map: Default::default(),
            str_map: Default::default(),
            num_map: Default::default(),
            date_map: Default::default(),
        }
    }

    #[inline]
    fn check_key(&self, k: &str) -> bool {
        !self.hidden.contains(k)
            && matches_axis_label(self.ext, k, self.fmt_is_date_col, self.group)
            && self.target.is_none_or(|t| member_matches(k, t))
    }

    #[inline]
    fn eval_empty(&mut self) -> bool {
        if let Some(res) = self.empty_res {
            return res;
        }
        let k = crate::pivot::typed_member_key(&Value::Empty, self.group, false);
        let res = self.check_key(&k);
        self.empty_res = Some(res);
        res
    }

    #[inline]
    fn eval_num(&mut self, n: f64, is_date_style: bool) -> bool {
        let bits = n.to_bits();
        if is_date_style {
            if let Some(&res) = self.date_map.get(&bits) {
                return res;
            }
            let is_date = crate::formula::serial_to_date_pub(n).is_some();
            let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, is_date);
            let res = self.check_key(&k);
            self.date_map.insert(bits, res);
            res
        } else {
            if let Some(&res) = self.num_map.get(&bits) {
                return res;
            }
            let k = crate::pivot::typed_member_key(&Value::Number(n), self.group, false);
            let res = self.check_key(&k);
            self.num_map.insert(bits, res);
            res
        }
    }

    #[inline]
    fn eval_val(&mut self, v: &'a Value, is_date_style: bool) -> bool {
        match v {
            Value::Empty => self.eval_empty(),
            Value::Number(n) => self.eval_num(*n, is_date_style),
            Value::Text(s) => {
                if Arc::strong_count(s) > 1 {
                    let ptr = Arc::as_ptr(s) as *const () as usize;
                    if let Some(&res) = self.ptr_map.get(&ptr) {
                        return res;
                    }
                    let res = match self.str_map.get(s.as_ref()) {
                        Some(&r) => r,
                        None => {
                            let k = crate::pivot::typed_member_key(v, self.group, false);
                            let r = self.check_key(&k);
                            self.str_map.insert(s.as_ref(), r);
                            r
                        }
                    };
                    self.ptr_map.insert(ptr, res);
                    return res;
                }
                if let Some(&res) = self.str_map.get(s.as_ref()) {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let res = self.check_key(&k);
                self.str_map.insert(s.as_ref(), res);
                res
            }
            Value::Bool(b) => {
                let idx = usize::from(*b);
                if let Some(res) = self.bool_res[idx] {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let res = self.check_key(&k);
                self.bool_res[idx] = Some(res);
                res
            }
            Value::Error(e) => {
                if let Some(&(_, res)) = self.err_res.iter().find(|(ek, _)| ek == e) {
                    return res;
                }
                let k = crate::pivot::typed_member_key(v, self.group, false);
                let res = self.check_key(&k);
                self.err_res.push((*e, res));
                res
            }
        }
    }
}

/// 构造下钻明细工作表：仅对前 300 条采样列宽，按 `u16` 源样式 ID 缓存目标样式，
/// 并在 `loading = true` 下写入以保持撤销快照的 CoW 低开销。
pub fn build_drill_down_sheet(
    src_sh: &Sheet,
    styles: &mut crate::style::StyleTable,
    date_system: crate::model::DateSystem,
    model: &PivotTableModel,
    drill: &DrillFilter,
    sh_name: &str,
) -> (Sheet, usize) {
    const DRILL_DOWN_WIDTH_SAMPLE_ROWS: usize = 300;
    let matched_rows = crate::formula::with_date_system(date_system, || {
        drill_down_row_indices_with_styles(src_sh, Some(styles), model, drill)
    });
    let (_, c1, _, c2) = model.spec.source;
    let width = (c2.saturating_sub(c1) + 1) as usize;
    let data_rows = matched_rows.len();

    let mut detail_sh = Sheet::new_blank(sh_name.to_owned());
    detail_sh.loading = true;
    let pal = model.options.style_theme.palette();
    let thin_b = crate::style::Border {
        style: 1,
        color: pal.border,
    };
    let hdr_st = styles.intern(crate::style::CellStyle {
        bold: true,
        color: pal.header_fg,
        fill: Some(pal.header_bg),
        halign: 1,
        valign: 2,
        border: [thin_b, thin_b, thin_b, thin_b],
        ..crate::style::CellStyle::default_dark()
    });
    let band_st = styles.intern(crate::style::CellStyle {
        fill: Some(pal.banded_bg),
        ..crate::style::CellStyle::default_dark()
    });
    let mut col_w: Vec<f32> = vec![76.0; width];
    let mut sid_style_cache: HashMap<(u16, bool), u16> = HashMap::new();
    let mut fmt_style_cache: HashMap<(String, bool), u16> = HashMap::new();

    for (ci, hdr_txt) in source_field_names(src_sh, model.spec.source)
        .into_iter()
        .enumerate()
    {
        let px: f32 = hdr_txt
            .chars()
            .map(|ch| if ch.is_ascii() { 7.5 } else { 13.5 })
            .sum::<f32>()
            + 28.0;
        col_w[ci] = col_w[ci].max(px.clamp(72.0, 260.0));
        detail_sh.set(
            0,
            ci as u32,
            Cell {
                value: Value::Text(hdr_txt.into()),
                formula: None,
            },
        );
        detail_sh.set_style(0, ci as u32, hdr_st);
    }

    for (idx, &src_r) in matched_rows.iter().enumerate() {
        let dst_r = (idx + 1) as u32;
        let is_banded = dst_r % 2 == 0;
        let sample_width = idx < DRILL_DOWN_WIDTH_SAMPLE_ROWS;
        for ci in 0..width {
            let src_c = c1 + ci as u32;
            let val_cow = src_sh.value_ref(src_r, src_c);
            if !matches!(val_cow.as_ref(), Value::Empty) {
                if sample_width {
                    let disp =
                        crate::style::format_cell_display(src_sh, styles, date_system, src_r, src_c);
                    let px: f32 = disp
                        .chars()
                        .map(|ch| if ch.is_ascii() { 7.5 } else { 13.5 })
                        .sum::<f32>()
                        + 26.0;
                    col_w[ci] = col_w[ci].max(px.clamp(72.0, 260.0));
                }
                detail_sh.set(
                    dst_r,
                    ci as u32,
                    Cell {
                        value: val_cow.into_owned(),
                        formula: None,
                    },
                );
            }
            let src_sid = src_sh.style_of(src_r, src_c);
            let dst_sid = if src_sid == 0 {
                if is_banded { band_st } else { 0 }
            } else if let Some(&cached) = sid_style_cache.get(&(src_sid, is_banded)) {
                cached
            } else {
                let src_fmt = styles.get(src_sid).format.clone();
                let resolved = if !src_fmt.is_empty() {
                    *fmt_style_cache
                        .entry((src_fmt.clone(), is_banded))
                        .or_insert_with(|| {
                            let mut cs = crate::style::CellStyle::default_dark();
                            cs.format = src_fmt;
                            if is_banded {
                                cs.fill = Some(pal.banded_bg);
                            }
                            styles.intern(cs)
                        })
                } else if is_banded {
                    band_st
                } else {
                    0
                };
                sid_style_cache.insert((src_sid, is_banded), resolved);
                resolved
            };
            if dst_sid != 0 {
                detail_sh.set_style(dst_r, ci as u32, dst_sid);
            }
        }
    }
    for (ci, w) in col_w.iter().enumerate() {
        detail_sh.cols.set(ci as u32, *w);
    }
    if !col_w.is_empty() && data_rows > 0 {
        detail_sh.filter = Some(crate::sort_filter::Filter::new(
            0,
            0,
            data_rows as u32,
            col_w.len() as u32 - 1,
        ));
        detail_sh.filter_dirty = true;
    }
    detail_sh.loading = false;
    detail_sh.edited = true;
    detail_sh.layout_dirty = true;
    detail_sh.styles_dirty = true;
    detail_sh.bump_display_style_revision();
    (detail_sh, data_rows)
}

/// 统计透视表某字段的候选项在「其他字段的筛选」之后各剩多少条源记录，供筛选列表逐级联动。
///
/// 目标字段自己的筛选不计入，否则用户无法重新勾选已隐藏的项目。页筛选、切片器、手动隐藏项、
/// 标签/日期/值筛选与前 N 项均按报表当前口径生效。没有其他筛选时返回 `None`，调用方沿用整列统计；
/// 模拟报表本身超出布局预算时也返回 `None`，调用方保留整列项目并提示不可用。
/// 返回 `Some` 时，未出现在结果中的项目表示在当前筛选下没有任何记录。
pub fn cascading_field_item_counts(
    source_sheet: &Sheet,
    styles: &StyleTable,
    model: &PivotTableModel,
    target: PivotFilterTarget,
) -> Option<HashMap<String, u32>> {
    let (mut scoped, col, group) = model_without_field_filter(model, target)?;
    if !scoped.has_active_filter() {
        return None;
    }
    let needs_members = scoped.options.row_ext.iter().chain(&scoped.options.col_ext).any(|f| {
        f.top_n.is_some() || f.value_filter.is_some() || f.label_filter.is_some() || f.date_filter.is_some()
    });
    if needs_members {
        // This hypothetical report supplies member filters only. It will
        // never be written at the current report's anchor.
        scoped.anchor = (0, 0);
        let computed = compute_table_with_styles(source_sheet, styles, &scoped);
        computed.check_capacity().ok()?;
        scoped.last_meta = computed.meta;
    }
    scoped.last_meta.date_styles = Some(crate::pivot_field_filter::date::DateStyles::new(styles));
    scoped.options.subtotal_hidden_items = false;
    let every_record = DrillFilter {
        row_path: Vec::new(),
        col_path: Vec::new(),
        is_grand_row: true,
        is_grand_col: true,
        label: String::new(),
    };
    let canonical = crate::pivot_source::canonical_source(source_sheet, model.spec.source, col);
    let mut members = SourceMembers::new(&canonical, styles, col, &group);
    let mut counts: Vec<u32> = Vec::new();
    for row in drill_down_row_indices_with_styles(source_sheet, Some(styles), &scoped, &every_record) {
        let id = members.id(row) as usize;
        if id >= counts.len() {
            counts.resize(id + 1, 0);
        }
        counts[id] = counts[id].saturating_add(1);
    }
    Some(members.ids.into_iter().map(|(key, id)| (key, counts[id as usize])).collect())
}

/// 除目标字段外是否还有筛选在生效。只读取模型，不扫描源数据。
pub fn has_filter_outside_field(model: &PivotTableModel, target: PivotFilterTarget) -> bool {
    model_without_field_filter(model, target).is_some_and(|(scoped, _, _)| scoped.has_active_filter())
}

fn model_without_field_filter(
    model: &PivotTableModel,
    target: PivotFilterTarget,
) -> Option<(PivotTableModel, u32, GroupBy)> {
    let mut scoped = model.clone_for_compute();
    scoped.ensure_ext_synced();
    let (axis, ext) = match target {
        PivotFilterTarget::PageFilter(i) => {
            let field = scoped.spec.filters.get_mut(i)?;
            field.keep.clear();
            let col = field.col;
            // A slicer on this field shows the same selection.
            scoped.options.slicer_filters.remove(&col);
            return Some((scoped, col, GroupBy::None));
        }
        PivotFilterTarget::RowField(i) => (scoped.spec.rows.get(i)?, scoped.options.row_ext.get_mut(i)?),
        PivotFilterTarget::ColField(i) => (scoped.spec.cols.get(i)?, scoped.options.col_ext.get_mut(i)?),
    };
    let (col, group) = (axis.col, axis.group.clone());
    ext.hidden_items.clear();
    ext.top_n = None;
    ext.label_filter = None;
    ext.date_filter = None;
    ext.value_filter = None;
    if group == GroupBy::None {
        scoped.options.slicer_filters.remove(&col);
    }
    Some((scoped, col, group))
}

/// 返回构成下钻汇总格的全部源数据行号（0-based，不含表头行）。
pub fn drill_down_row_indices(
    source_sheet: &Sheet,
    model: &PivotTableModel,
    drill: &DrillFilter,
) -> Vec<u32> {
    drill_down_row_indices_with_styles(source_sheet, None, model, drill)
}

/// 带样式表的下钻源数据行号查询：在 `last_meta` 尚未填充或经 `pivot_source::effective` 归一化后
/// 仍能准确保留 `DateStyles` 与日期列判定，并在 `subtotal_hidden_items = true` 时使小计/总计下钻
/// 与报表汇总口径一致。
pub fn drill_down_row_indices_with_styles(
    source_sheet: &Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
    drill: &DrillFilter,
) -> Vec<u32> {
    let mut real = crate::pivot_source::effective(source_sheet, styles, model);
    let (source_sheet, model) = match &mut real {
        Some(real) => {
            real.model.last_meta = model.last_meta.clone();
            // Calculated items are no source records and have no detail rows.
            real.model.spec.source = model.spec.source;
            real.model.options.calc_items.clone_from(&model.options.calc_items);
            (real.sheet.as_ref(), &real.model)
        }
        None => (source_sheet, model),
    };
    let spec = &model.spec;
    let opts = &model.options;
    let (r1, c1, r2, c2) = spec.source;
    let first_row = r1.saturating_add(1);
    let max_used = source_sheet.used_bounds().map(|b| b.2).unwrap_or(r1);
    let eff_r2 = r2.min(max_used);
    if first_row > eff_r2 {
        return Vec::new();
    }
    let computed_meta;
    let meta = if model.last_meta.row_kinds.is_empty()
        && opts.row_ext.iter().chain(&opts.col_ext).any(|f| {
            f.top_n.is_some()
                || f.value_filter.is_some()
                || f.label_filter.is_some()
                || f.date_filter.is_some()
        }) {
        let computed = compute_table_inner(source_sheet, styles, model, None);
        if computed.check_capacity().is_err() {
            return Vec::new();
        }
        computed_meta = computed.meta;
        &computed_meta
    } else {
        &model.last_meta
    };

    let mut compiled_page_filters: Vec<(u32, FxHashSet<&str>)> = spec
        .filters
        .iter()
        .filter(|f| !f.keep.is_empty())
        .map(|f| (f.col, f.keep.iter().map(String::as_str).collect()))
        .collect();
    for (&col, keep) in &opts.slicer_filters {
        if !keep.is_empty() && !spec.filters.iter().any(|f| f.col == col) {
            compiled_page_filters.push((col, keep.iter().map(String::as_str).collect()));
        }
    }
    let row_hidden: Vec<MemberSelection<'_>> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.row_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();
    let col_hidden: Vec<MemberSelection<'_>> = spec
        .cols
        .iter()
        .enumerate()
        .map(|(i, _)| {
            opts.col_ext
                .get(i)
                .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                .unwrap_or_default()
        })
        .collect();

    let live_ds = styles.map(crate::pivot_field_filter::date::DateStyles::new);
    let ds_ref = live_ds.as_ref().or(meta.date_styles.as_ref());
    let any_row_date = ds_ref.is_some_and(|ds| {
        ds.has_dates()
            && source_sheet
                .row_styles
                .span_style_ids()
                .any(|sid| ds.contains(sid))
    });
    let col_is_fb_date = |col: u32| -> bool {
        ds_ref.is_some_and(|ds| {
            ds.has_dates()
                && ds.contains(source_sheet.col_styles.get(&col).copied().unwrap_or(0))
        })
    };
    let mut date_cols: FxHashSet<u32> = FxHashSet::default();
    if let Some(ds) = ds_ref
        && ds.has_dates()
    {
        for field in spec.rows.iter().chain(&spec.cols) {
            if field.group == GroupBy::None
                && !date_cols.contains(&field.col)
                && is_date_formatted_col_with_ds(source_sheet, ds, spec.source, field.col)
            {
                date_cols.insert(field.col);
            }
        }
    }

    let date_system = crate::formula::current_date_system();
    let owned_date_predicates;
    let active_date_predicates: &[(u32, crate::pivot_field_filter::date::PreparedDate)] =
        if !meta.date_predicates.is_empty() {
            &meta.date_predicates
        } else {
            let ref_day = meta
                .date_reference_day
                .unwrap_or_else(|| crate::pivot_field_filter::date::today(date_system));
            owned_date_predicates = spec
                .rows
                .iter()
                .zip(&opts.row_ext)
                .chain(spec.cols.iter().zip(&opts.col_ext))
                .filter_map(|(axis, ext)| {
                    let predicate = ext.date_filter?.prepare(date_system, ref_day)?;
                    Some((axis.col, predicate))
                })
                .collect::<Vec<_>>();
            &owned_date_predicates
        };

    let mut pf_evals: Vec<PageFilterEval<'_>> = compiled_page_filters
        .iter()
        .map(|(fc, allowed)| PageFilterEval::new(*fc, allowed))
        .collect();
    let pf_fb_date: Vec<bool> = pf_evals.iter().map(|p| col_is_fb_date(p.col)).collect();
    let dp_fb_date: Vec<bool> = active_date_predicates
        .iter()
        .map(|(c, _)| col_is_fb_date(*c))
        .collect();

    let empty_hidden = MemberSelection::default();
    let mut row_matchers: Vec<DrillAxisMatcher<'_>> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let target = (!drill.is_grand_row)
                .then(|| drill.row_path.get(i).map(String::as_str))
                .flatten();
            let hidden = if opts.subtotal_hidden_items && target.is_none() {
                &empty_hidden
            } else {
                &row_hidden[i]
            };
            DrillAxisMatcher::new(
                field.col,
                &field.group,
                hidden,
                target,
                opts.row_ext.get(i),
                date_cols.contains(&field.col),
            )
        })
        .collect();
    let row_fb_date: Vec<bool> = spec.rows.iter().map(|f| col_is_fb_date(f.col)).collect();

    let mut col_matchers: Vec<DrillAxisMatcher<'_>> = spec
        .cols
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let target = (!drill.is_grand_col)
                .then(|| drill.col_path.get(i).map(String::as_str))
                .flatten();
            let hidden = if opts.subtotal_hidden_items && target.is_none() {
                &empty_hidden
            } else {
                &col_hidden[i]
            };
            DrillAxisMatcher::new(
                field.col,
                &field.group,
                hidden,
                target,
                opts.col_ext.get(i),
                date_cols.contains(&field.col),
            )
        })
        .collect();
    let col_fb_date: Vec<bool> = spec.cols.iter().map(|f| col_is_fb_date(f.col)).collect();

    // With `subtotal_hidden_items` and a hidden item on either axis, the report adds up its totals
    // before Top-N and value filters, so they hold the rows those filters drop. A cell that names
    // its items on every level belongs to kept paths anyway. `DrillAxisMatcher` checks label filters.
    let totals_before_ranking = opts.subtotal_hidden_items
        && row_hidden.iter().chain(&col_hidden).any(|hidden| !hidden.is_empty());
    let use_ranked_rows = meta.ranked_rows.is_some() && !totals_before_ranking;
    let use_ranked_cols = meta.ranked_cols.is_some() && !totals_before_ranking;

    // Only needed when Top-N / value / label filter restricted rows or cols (`meta.ranked_*`).
    let mut row_rank_encs: Vec<AxisFieldEncoder<'_>> = if use_ranked_rows {
        spec.rows
            .iter()
            .enumerate()
            .map(|(i, f)| {
                AxisFieldEncoder::new(f.col, &f.group, &row_hidden[i], false, None, false)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut col_rank_encs: Vec<AxisFieldEncoder<'_>> = if use_ranked_cols {
        spec.cols
            .iter()
            .enumerate()
            .map(|(i, f)| {
                AxisFieldEncoder::new(f.col, &f.group, &col_hidden[i], false, None, false)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut ranked_row_cache: FxHashMap<AxisPathId, bool> = Default::default();
    let mut ranked_col_cache: FxHashMap<AxisPathId, bool> = Default::default();
    let mut rank_ids_buf: Vec<u32> = Vec::with_capacity(spec.rows.len().max(spec.cols.len()));
    let mut rank_path_buf: Vec<String> = Vec::with_capacity(spec.rows.len().max(spec.cols.len()));

    let mut pf_dict_caches: Vec<[u8; crate::store::DICT_TEXT_TABLE_LEN]> =
        vec![[0u8; crate::store::DICT_TEXT_TABLE_LEN]; pf_evals.len()];
    let mut row_dict_caches: Vec<[u8; crate::store::DICT_TEXT_TABLE_LEN]> =
        vec![[0u8; crate::store::DICT_TEXT_TABLE_LEN]; row_matchers.len()];
    let mut col_dict_caches: Vec<[u8; crate::store::DICT_TEXT_TABLE_LEN]> =
        vec![[0u8; crate::store::DICT_TEXT_TABLE_LEN]; col_matchers.len()];
    let mut row_rank_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; row_rank_encs.len()];
    let mut col_rank_dict_caches: Vec<[u32; crate::store::DICT_TEXT_TABLE_LEN]> =
        vec![[AxisFieldEncoder::UNSEEN; crate::store::DICT_TEXT_TABLE_LEN]; col_rank_encs.len()];

    let mut pf_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(pf_evals.len());
    let mut pf_modes: Vec<PageDateMode> = Vec::with_capacity(pf_evals.len());
    let mut dp_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(active_date_predicates.len());
    let mut dp_modes: Vec<PageDateMode> = Vec::with_capacity(active_date_predicates.len());
    let mut row_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(row_matchers.len());
    let mut row_modes: Vec<PageDateMode> = Vec::with_capacity(row_matchers.len());
    let mut col_slabs: Vec<Option<&ColSlab>> = Vec::with_capacity(col_matchers.len());
    let mut col_modes: Vec<PageDateMode> = Vec::with_capacity(col_matchers.len());

    let mut matched = Vec::new();
    let p_lo = first_row / PAGE_ROWS;
    let p_hi = eff_r2 / PAGE_ROWS;

    'page_loop: for (pi, page) in source_sheet.cells().iter_pages_in(p_lo, p_hi) {
        let base = pi * PAGE_ROWS;
        let lo = first_row.saturating_sub(base) as usize;
        let hi = (eff_r2 - base).min(PAGE_ROWS - 1) as usize;
        if lo > hi {
            continue;
        }
        let mut range_mask = [0u64; 4];
        for w in (lo / 64)..=(hi / 64) {
            let mut m = !0u64;
            if w == lo / 64 {
                m &= !0u64 << (lo % 64);
            }
            if w == hi / 64 && (hi % 64) < 63 {
                m &= (1u64 << ((hi % 64) + 1)) - 1;
            }
            range_mask[w] = m;
        }
        let mut any_mask = [0u64; 4];
        let accumulate_slab = |slab: &ColSlab, any_mask: &mut [u64; 4]| match slab {
            ColSlab::Numbers(ns) => {
                for w in 0..4 {
                    any_mask[w] |= ns.present[w] & range_mask[w];
                }
            }
            ColSlab::Values(vs) => {
                for w in 0..4 {
                    any_mask[w] |= vs.present[w] & range_mask[w];
                }
            }
            ColSlab::Mixed(cs) => {
                let pm = cs.row_mask();
                for w in 0..4 {
                    let mut rem = (pm[w] & range_mask[w]) & !any_mask[w];
                    while rem != 0 {
                        let tz = rem.trailing_zeros() as usize;
                        rem &= rem - 1;
                        let r_off = w * 64 + tz;
                        if cs
                            .value_ref(r_off)
                            .is_some_and(|v| !matches!(v.as_ref(), Value::Empty))
                        {
                            any_mask[w] |= 1u64 << tz;
                        }
                    }
                }
            }
        };
        if c2.saturating_sub(c1) <= 64 {
            for c in c1..=c2 {
                if let Some(slab) = page.cols.get(c) {
                    accumulate_slab(slab.as_ref(), &mut any_mask);
                    if any_mask == range_mask {
                        break;
                    }
                }
            }
        } else {
            for (c, slab) in page.cols.iter_entries() {
                if c >= c1 && c <= c2 {
                    accumulate_slab(slab.as_ref(), &mut any_mask);
                    if any_mask == range_mask {
                        break;
                    }
                }
            }
        }
        if any_mask == [0u64; 4] {
            continue;
        }

        dp_slabs.clear();
        dp_modes.clear();
        for (i, &(dp_col, _)) in active_date_predicates.iter().enumerate() {
            let mode = resolve_page_date_mode(
                source_sheet,
                ds_ref,
                any_row_date,
                pi,
                dp_col,
                dp_fb_date[i],
            );
            if ds_ref.is_some() && matches!(mode, PageDateMode::AllFalse) {
                continue 'page_loop;
            }
            let slab = page.cols.get(dp_col).map(Arc::as_ref);
            if slab.is_none()
                || matches!(slab, Some(ColSlab::Values(vs)) if vs.dict_text().is_some())
            {
                continue 'page_loop;
            }
            dp_slabs.push(slab);
            dp_modes.push(mode);
        }

        pf_slabs.clear();
        pf_modes.clear();
        for (i, pf) in pf_evals.iter_mut().enumerate() {
            let slab = page.cols.get(pf.col).map(Arc::as_ref);
            if slab.is_none() {
                if !pf.eval_empty() {
                    continue 'page_loop;
                }
            } else if let Some(ColSlab::Values(vs)) = slab
                && let Some((_, dict)) = vs.dict_text()
            {
                pf_dict_caches[i][..dict.len()].fill(0);
            }
            pf_slabs.push(slab);
            pf_modes.push(resolve_page_date_mode(
                source_sheet,
                ds_ref,
                any_row_date,
                pi,
                pf.col,
                pf_fb_date[i],
            ));
        }

        row_slabs.clear();
        row_modes.clear();
        for (i, rm) in row_matchers.iter_mut().enumerate() {
            let slab = page.cols.get(rm.col).map(Arc::as_ref);
            if slab.is_none() {
                if !rm.eval_empty() {
                    continue 'page_loop;
                }
            } else if let Some(ColSlab::Values(vs)) = slab
                && let Some((_, dict)) = vs.dict_text()
            {
                row_dict_caches[i][..dict.len()].fill(0);
                if !row_rank_dict_caches.is_empty() {
                    row_rank_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                }
            }
            row_slabs.push(slab);
            row_modes.push(resolve_page_date_mode(
                source_sheet,
                ds_ref,
                any_row_date,
                pi,
                rm.col,
                row_fb_date[i],
            ));
        }

        col_slabs.clear();
        col_modes.clear();
        for (i, cm) in col_matchers.iter_mut().enumerate() {
            let slab = page.cols.get(cm.col).map(Arc::as_ref);
            if slab.is_none() {
                if !cm.eval_empty() {
                    continue 'page_loop;
                }
            } else if let Some(ColSlab::Values(vs)) = slab
                && let Some((_, dict)) = vs.dict_text()
            {
                col_dict_caches[i][..dict.len()].fill(0);
                if !col_rank_dict_caches.is_empty() {
                    col_rank_dict_caches[i][..dict.len()].fill(AxisFieldEncoder::UNSEEN);
                }
            }
            col_slabs.push(slab);
            col_modes.push(resolve_page_date_mode(
                source_sheet,
                ds_ref,
                any_row_date,
                pi,
                cm.col,
                col_fb_date[i],
            ));
        }

        for w in (lo / 64)..=(hi / 64) {
            let mut bits = any_mask[w];
            'row_loop: while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let r_off = w * 64 + tz;
                let abs_row = base + r_off as u32;
                let bit_w = r_off / 64;
                let bit_m = 1u64 << (r_off % 64);

                // 1. Date predicates
                for (i, &(dp_col, filter)) in active_date_predicates.iter().enumerate() {
                    if let Some(ds) = ds_ref
                        && matches!(dp_modes[i], PageDateMode::PerRow)
                        && !ds.contains(source_sheet.style_of(abs_row, dp_col))
                    {
                        continue 'row_loop;
                    }
                    let num_opt = match dp_slabs[i].unwrap() {
                        ColSlab::Numbers(ns) => {
                            ((ns.present[bit_w] & bit_m) != 0).then(|| ns.get_present(r_off))
                        }
                        ColSlab::Values(vs) => {
                            if (vs.present[bit_w] & bit_m) != 0 {
                                vs.get_f64(r_off)
                            } else {
                                None
                            }
                        }
                        ColSlab::Mixed(cs) => cs.get_f64(r_off),
                    };
                    let Some(n) = num_opt else {
                        continue 'row_loop;
                    };
                    if !filter.matches(&Value::Number(n), date_system) {
                        continue 'row_loop;
                    }
                }

                // 2. Page / slicer filters
                for i in 0..pf_evals.len() {
                    let Some(slab) = pf_slabs[i] else { continue };
                    let pass = match slab {
                        ColSlab::Values(vs) => {
                            if let Some((codes, dict)) = vs.dict_text() {
                                let code = if r_off < codes.len() {
                                    codes[r_off] as usize
                                } else {
                                    0
                                };
                                let cached = pf_dict_caches[i][code];
                                if cached != 0 {
                                    cached == 1
                                } else {
                                    let ok = pf_evals[i].eval_val(&dict[code], false);
                                    pf_dict_caches[i][code] = if ok { 1 } else { 2 };
                                    ok
                                }
                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                match vs.get_view(r_off) {
                                    Some(crate::store::CellView::Number(n)) => {
                                        let is_d = match pf_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                            }),
                                        };
                                        pf_evals[i].eval_num(n, is_d)
                                    }
                                    Some(crate::store::CellView::Value(v)) => {
                                        let is_d = matches!(v, Value::Number(_))
                                            && match pf_modes[i] {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                                }),
                                            };
                                        pf_evals[i].eval_val(v, is_d)
                                    }
                                    _ => pf_evals[i].eval_empty(),
                                }
                            } else {
                                pf_evals[i].eval_empty()
                            }
                        }
                        ColSlab::Numbers(ns) => {
                            if (ns.present[bit_w] & bit_m) != 0 {
                                let is_d = match pf_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                    }),
                                };
                                pf_evals[i].eval_num(ns.get_present(r_off), is_d)
                            } else {
                                pf_evals[i].eval_empty()
                            }
                        }
                        ColSlab::Mixed(cs) => match cs.get_view(r_off) {
                            Some(crate::store::CellView::Number(n))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Number(n),
                                ..
                            }) => {
                                let is_d = match pf_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                    }),
                                };
                                pf_evals[i].eval_num(n, is_d)
                            }
                            Some(crate::store::CellView::Value(val))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Value(val),
                                ..
                            }) => {
                                let is_d = matches!(val, Value::Number(_))
                                    && match pf_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                        }),
                                    };
                                pf_evals[i].eval_val(val, is_d)
                            }
                            Some(crate::store::CellView::Cell(cell)) => {
                                let is_d = matches!(cell.value, Value::Number(_))
                                    && match pf_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, pf_evals[i].col))
                                        }),
                                    };
                                pf_evals[i].eval_val(&cell.value, is_d)
                            }
                            Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Empty,
                                ..
                            })
                            | None => pf_evals[i].eval_empty(),
                        },
                    };
                    if !pass {
                        continue 'row_loop;
                    }
                }

                // 3. Row axis matchers
                for i in 0..row_matchers.len() {
                    let Some(slab) = row_slabs[i] else { continue };
                    let pass = match slab {
                        ColSlab::Values(vs) => {
                            if let Some((codes, dict)) = vs.dict_text() {
                                let code = if r_off < codes.len() {
                                    codes[r_off] as usize
                                } else {
                                    0
                                };
                                let cached = row_dict_caches[i][code];
                                if cached != 0 {
                                    cached == 1
                                } else {
                                    let ok = row_matchers[i].eval_val(&dict[code], false);
                                    row_dict_caches[i][code] = if ok { 1 } else { 2 };
                                    ok
                                }
                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                match vs.get_view(r_off) {
                                    Some(crate::store::CellView::Number(n)) => {
                                        let is_d = match row_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                            }),
                                        };
                                        row_matchers[i].eval_num(n, is_d)
                                    }
                                    Some(crate::store::CellView::Value(v)) => {
                                        let is_d = matches!(v, Value::Number(_))
                                            && match row_modes[i] {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                                }),
                                            };
                                        row_matchers[i].eval_val(v, is_d)
                                    }
                                    _ => row_matchers[i].eval_empty(),
                                }
                            } else {
                                row_matchers[i].eval_empty()
                            }
                        }
                        ColSlab::Numbers(ns) => {
                            if (ns.present[bit_w] & bit_m) != 0 {
                                let is_d = match row_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                    }),
                                };
                                row_matchers[i].eval_num(ns.get_present(r_off), is_d)
                            } else {
                                row_matchers[i].eval_empty()
                            }
                        }
                        ColSlab::Mixed(cs) => match cs.get_view(r_off) {
                            Some(crate::store::CellView::Number(n))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Number(n),
                                ..
                            }) => {
                                let is_d = match row_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                    }),
                                };
                                row_matchers[i].eval_num(n, is_d)
                            }
                            Some(crate::store::CellView::Value(val))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Value(val),
                                ..
                            }) => {
                                let is_d = matches!(val, Value::Number(_))
                                    && match row_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                        }),
                                    };
                                row_matchers[i].eval_val(val, is_d)
                            }
                            Some(crate::store::CellView::Cell(cell)) => {
                                let is_d = matches!(cell.value, Value::Number(_))
                                    && match row_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, row_matchers[i].col))
                                        }),
                                    };
                                row_matchers[i].eval_val(&cell.value, is_d)
                            }
                            Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Empty,
                                ..
                            })
                            | None => row_matchers[i].eval_empty(),
                        },
                    };
                    if !pass {
                        continue 'row_loop;
                    }
                }

                // 4. Col axis matchers
                for i in 0..col_matchers.len() {
                    let Some(slab) = col_slabs[i] else { continue };
                    let pass = match slab {
                        ColSlab::Values(vs) => {
                            if let Some((codes, dict)) = vs.dict_text() {
                                let code = if r_off < codes.len() {
                                    codes[r_off] as usize
                                } else {
                                    0
                                };
                                let cached = col_dict_caches[i][code];
                                if cached != 0 {
                                    cached == 1
                                } else {
                                    let ok = col_matchers[i].eval_val(&dict[code], false);
                                    col_dict_caches[i][code] = if ok { 1 } else { 2 };
                                    ok
                                }
                            } else if (vs.present[bit_w] & bit_m) != 0 {
                                match vs.get_view(r_off) {
                                    Some(crate::store::CellView::Number(n)) => {
                                        let is_d = match col_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                            }),
                                        };
                                        col_matchers[i].eval_num(n, is_d)
                                    }
                                    Some(crate::store::CellView::Value(v)) => {
                                        let is_d = matches!(v, Value::Number(_))
                                            && match col_modes[i] {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                                }),
                                            };
                                        col_matchers[i].eval_val(v, is_d)
                                    }
                                    _ => col_matchers[i].eval_empty(),
                                }
                            } else {
                                col_matchers[i].eval_empty()
                            }
                        }
                        ColSlab::Numbers(ns) => {
                            if (ns.present[bit_w] & bit_m) != 0 {
                                let is_d = match col_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                    }),
                                };
                                col_matchers[i].eval_num(ns.get_present(r_off), is_d)
                            } else {
                                col_matchers[i].eval_empty()
                            }
                        }
                        ColSlab::Mixed(cs) => match cs.get_view(r_off) {
                            Some(crate::store::CellView::Number(n))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Number(n),
                                ..
                            }) => {
                                let is_d = match col_modes[i] {
                                    PageDateMode::AllFalse => false,
                                    PageDateMode::AllTrue => true,
                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                        ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                    }),
                                };
                                col_matchers[i].eval_num(n, is_d)
                            }
                            Some(crate::store::CellView::Value(val))
                            | Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Value(val),
                                ..
                            }) => {
                                let is_d = matches!(val, Value::Number(_))
                                    && match col_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                        }),
                                    };
                                col_matchers[i].eval_val(val, is_d)
                            }
                            Some(crate::store::CellView::Cell(cell)) => {
                                let is_d = matches!(cell.value, Value::Number(_))
                                    && match col_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, col_matchers[i].col))
                                        }),
                                    };
                                col_matchers[i].eval_val(&cell.value, is_d)
                            }
                            Some(crate::store::CellView::Shared {
                                value: crate::store::SharedCellValue::Empty,
                                ..
                            })
                            | None => col_matchers[i].eval_empty(),
                        },
                    };
                    if !pass {
                        continue 'row_loop;
                    }
                }

                // 5. Optional Top-N / value / label ranked-members check (cached by AxisPathId)
                if use_ranked_rows && let Some(ranked) = &meta.ranked_rows {
                    rank_ids_buf.clear();
                    for i in 0..row_rank_encs.len() {
                        let id = match row_slabs[i] {
                            None => row_rank_encs[i].encode_empty(),
                            Some(ColSlab::Values(vs)) => {
                                if let Some((codes, dict)) = vs.dict_text() {
                                    let code = if r_off < codes.len() {
                                        codes[r_off] as usize
                                    } else {
                                        0
                                    };
                                    let cached = row_rank_dict_caches[i][code];
                                    if cached != AxisFieldEncoder::UNSEEN {
                                        cached
                                    } else {
                                        let id = row_rank_encs[i].encode_val(&dict[code], false);
                                        row_rank_dict_caches[i][code] = id;
                                        id
                                    }
                                } else if (vs.present[bit_w] & bit_m) != 0 {
                                    match vs.get_view(r_off) {
                                        Some(crate::store::CellView::Number(n)) => {
                                            let is_d = match row_modes[i] {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                                }),
                                            };
                                            row_rank_encs[i].encode_num(n, is_d)
                                        }
                                        Some(crate::store::CellView::Value(v)) => {
                                            let is_d = matches!(v, Value::Number(_))
                                                && match row_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                                    }),
                                                };
                                            row_rank_encs[i].encode_val(v, is_d)
                                        }
                                        _ => row_rank_encs[i].encode_empty(),
                                    }
                                } else {
                                    row_rank_encs[i].encode_empty()
                                }
                            }
                            Some(ColSlab::Numbers(ns)) => {
                                if (ns.present[bit_w] & bit_m) != 0 {
                                    let is_d = match row_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                        }),
                                    };
                                    row_rank_encs[i].encode_num(ns.get_present(r_off), is_d)
                                } else {
                                    row_rank_encs[i].encode_empty()
                                }
                            }
                            Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                Some(crate::store::CellView::Number(n))
                                | Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Number(n),
                                    ..
                                }) => {
                                    let is_d = match row_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                        }),
                                    };
                                    row_rank_encs[i].encode_num(n, is_d)
                                }
                                Some(crate::store::CellView::Value(val))
                                | Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Value(val),
                                    ..
                                }) => {
                                    let is_d = matches!(val, Value::Number(_))
                                        && match row_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                            }),
                                        };
                                    row_rank_encs[i].encode_val(val, is_d)
                                }
                                Some(crate::store::CellView::Cell(cell)) => {
                                    let is_d = matches!(cell.value, Value::Number(_))
                                        && match row_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, row_rank_encs[i].col))
                                            }),
                                        };
                                    row_rank_encs[i].encode_val(&cell.value, is_d)
                                }
                                Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Empty,
                                    ..
                                })
                                | None => row_rank_encs[i].encode_empty(),
                            },
                        };
                        if id == AxisFieldEncoder::REJECTED {
                            continue 'row_loop;
                        }
                        rank_ids_buf.push(id);
                    }
                    let pid = AxisPathId::from_slice(&rank_ids_buf);
                    let in_ranked = match ranked_row_cache.get(&pid) {
                        Some(&ok) => ok,
                        None => {
                            rank_path_buf.clear();
                            for (d, &id) in rank_ids_buf.iter().enumerate() {
                                rank_path_buf.push(row_rank_encs[d].keys[id as usize].clone());
                            }
                            let ok = ranked.contains(&rank_path_buf);
                            ranked_row_cache.insert(pid, ok);
                            ok
                        }
                    };
                    if !in_ranked {
                        continue 'row_loop;
                    }
                }

                if use_ranked_cols && let Some(ranked) = &meta.ranked_cols {
                    rank_ids_buf.clear();
                    for i in 0..col_rank_encs.len() {
                        let id = match col_slabs[i] {
                            None => col_rank_encs[i].encode_empty(),
                            Some(ColSlab::Values(vs)) => {
                                if let Some((codes, dict)) = vs.dict_text() {
                                    let code = if r_off < codes.len() {
                                        codes[r_off] as usize
                                    } else {
                                        0
                                    };
                                    let cached = col_rank_dict_caches[i][code];
                                    if cached != AxisFieldEncoder::UNSEEN {
                                        cached
                                    } else {
                                        let id = col_rank_encs[i].encode_val(&dict[code], false);
                                        col_rank_dict_caches[i][code] = id;
                                        id
                                    }
                                } else if (vs.present[bit_w] & bit_m) != 0 {
                                    match vs.get_view(r_off) {
                                        Some(crate::store::CellView::Number(n)) => {
                                            let is_d = match col_modes[i] {
                                                PageDateMode::AllFalse => false,
                                                PageDateMode::AllTrue => true,
                                                PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                    ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                                }),
                                            };
                                            col_rank_encs[i].encode_num(n, is_d)
                                        }
                                        Some(crate::store::CellView::Value(v)) => {
                                            let is_d = matches!(v, Value::Number(_))
                                                && match col_modes[i] {
                                                    PageDateMode::AllFalse => false,
                                                    PageDateMode::AllTrue => true,
                                                    PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                        ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                                    }),
                                                };
                                            col_rank_encs[i].encode_val(v, is_d)
                                        }
                                        _ => col_rank_encs[i].encode_empty(),
                                    }
                                } else {
                                    col_rank_encs[i].encode_empty()
                                }
                            }
                            Some(ColSlab::Numbers(ns)) => {
                                if (ns.present[bit_w] & bit_m) != 0 {
                                    let is_d = match col_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                        }),
                                    };
                                    col_rank_encs[i].encode_num(ns.get_present(r_off), is_d)
                                } else {
                                    col_rank_encs[i].encode_empty()
                                }
                            }
                            Some(ColSlab::Mixed(cs)) => match cs.get_view(r_off) {
                                Some(crate::store::CellView::Number(n))
                                | Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Number(n),
                                    ..
                                }) => {
                                    let is_d = match col_modes[i] {
                                        PageDateMode::AllFalse => false,
                                        PageDateMode::AllTrue => true,
                                        PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                            ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                        }),
                                    };
                                    col_rank_encs[i].encode_num(n, is_d)
                                }
                                Some(crate::store::CellView::Value(val))
                                | Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Value(val),
                                    ..
                                }) => {
                                    let is_d = matches!(val, Value::Number(_))
                                        && match col_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                            }),
                                        };
                                    col_rank_encs[i].encode_val(val, is_d)
                                }
                                Some(crate::store::CellView::Cell(cell)) => {
                                    let is_d = matches!(cell.value, Value::Number(_))
                                        && match col_modes[i] {
                                            PageDateMode::AllFalse => false,
                                            PageDateMode::AllTrue => true,
                                            PageDateMode::PerRow => ds_ref.is_some_and(|ds| {
                                                ds.contains(source_sheet.style_of(abs_row, col_rank_encs[i].col))
                                            }),
                                        };
                                    col_rank_encs[i].encode_val(&cell.value, is_d)
                                }
                                Some(crate::store::CellView::Shared {
                                    value: crate::store::SharedCellValue::Empty,
                                    ..
                                })
                                | None => col_rank_encs[i].encode_empty(),
                            },
                        };
                        if id == AxisFieldEncoder::REJECTED {
                            continue 'row_loop;
                        }
                        rank_ids_buf.push(id);
                    }
                    let pid = AxisPathId::from_slice(&rank_ids_buf);
                    let in_ranked = match ranked_col_cache.get(&pid) {
                        Some(&ok) => ok,
                        None => {
                            rank_path_buf.clear();
                            for (d, &id) in rank_ids_buf.iter().enumerate() {
                                rank_path_buf.push(col_rank_encs[d].keys[id as usize].clone());
                            }
                            let ok = ranked.contains(&rank_path_buf);
                            ranked_col_cache.insert(pid, ok);
                            ok
                        }
                    };
                    if !in_ranked {
                        continue 'row_loop;
                    }
                }

                matched.push(abs_row);
            }
        }
    }
    matched
}

pub fn drill_down_rows(
    source_sheet: &Sheet,
    model: &PivotTableModel,
    drill: &DrillFilter,
) -> Vec<Vec<Value>> {
    let (_, c1, _, c2) = model.spec.source;
    let width = (c2.saturating_sub(c1) + 1) as usize;
    let mut out = Vec::new();
    out.push(source_field_names(source_sheet, model.spec.source).into_iter()
        .map(|name| Value::Text(name.into())).collect());
    for r in drill_down_row_indices(source_sheet, model, drill) {
        let mut row_vals = Vec::with_capacity(width);
        for c in c1..=c2 {
            row_vals.push(source_sheet.value_ref(r, c).into_owned());
        }
        out.push(row_vals);
    }
    out
}

#[cfg(test)]
std::thread_local! {
    // Count starts of aggregation scans on the calling thread, before chunking.
    static AGGREGATION_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod capacity_tests;

#[cfg(test)]
mod m5p1_product;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn full_sheet_sparse_source_skips_blank_rows_but_preserves_order_and_totals() {
        let mut source = Sheet::new("Sparse");
        let last = crate::sync::MAX_ROWS - 1;
        for (r, label, amount) in [(1, "north", 2.), (last, "south", 3.)] {
            source.set(r, 0, Cell {value:Value::Text(label.into()), formula:None});
            source.set(r, 1, Cell {value:Value::Number(amount), formula:None});
        }
        let spec = PivotSpec2 {
            source:(0,0,last,crate::sync::MAX_COLS-1),
            rows:vec![AxisField::plain(0)],cols:vec![],
            values:vec![ValueField {col:1, agg:Agg::Sum,label:None,show_as:ShowAs::Normal,base:None}],
            filters:vec![],layout:Default::default()
        };
        let model = PivotTableModel::new("Summary".into(),"Sparse".into(),Some(source.identity),1,(0,0),spec);
        let computed = compute_table(&source,&model);
        assert_eq!(computed.meta.source_row_count,last as usize);
        assert_eq!(computed.meta.matched_row_count,2);
        assert!(computed.grid.rows.iter().flatten().any(|v|*v==Value::Number(5.)));
    }

    fn sample_sales_sheet() -> Sheet {
        let mut sh = Sheet::new("销售明细");
        let headers = ["日期", "区域", "品类", "客户", "金额", "数量"];
        for (c, h) in headers.iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        let rows: &[(&str, &str, &str, &str, f64, f64)] = &[
            ("2026-01-10", "华东", "手机", "甲公司", 100.0, 2.0),
            ("2026-01-18", "华东", "电脑", "乙公司", 300.0, 3.0),
            ("2026-02-05", "华东", "手机", "甲公司", 200.0, 4.0),
            ("2026-02-20", "华北", "手机", "丙公司", 500.0, 5.0),
            ("2026-04-12", "华北", "电脑", "丙公司", 400.0, 2.0),
            ("2026-05-01", "华南", "平板", "丁公司", 50.0, 1.0),
        ];
        for (i, &(dt, reg, cat, cust, amt, qty)) in rows.iter().enumerate() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Text(dt.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(reg.into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(cat.into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Text(cust.into()), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(amt), formula: None });
            sh.set(r, 5, Cell { value: Value::Number(qty), formula: None });
        }
        sh
    }

    #[test]
    fn engine_supports_value_sort_topn_distinct_median_calc_field_collapse_and_drilldown() {
        let sh = sample_sales_sheet();
        let spec = PivotSpec2 {
            source: (0, 0, 6, 5),
            rows: vec![AxisField::plain(1), AxisField::plain(2)],
            cols: vec![],
            values: vec![
                ValueField { col: 4, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ValueField { col: 3, agg: Agg::DistinctCount, label: Some("客户数".into()), show_as: ShowAs::Normal, base: None },
                ValueField { col: 4, agg: Agg::Median, label: Some("中位额".into()), show_as: ShowAs::Normal, base: None },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("透视1".into(), "销售明细".into(), Some(sh.identity), 1, (0, 0), spec);
        model.options.row_ext[0].sort = FieldSortMode::ValueDesc(0);
        model.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 2, 0));
        model.options.calc_fields.push(("单价".into(), "金额/数量".into()));

        let res = compute_table(&sh, &model);
        // Top 2 区域按金额降序：华北 (900) 在前，华东 (600) 其次，华南 (50) 被 Top 2 滤掉！
        assert_eq!(res.grid.rows[0][0], Value::Text("华北".into()));
        // 华北汇总行应在 2 条品类明细后
        let huabei_sub = res.grid.rows.iter().find(|r| r[0].display() == "华北 汇总").unwrap();
        assert_eq!(huabei_sub[2], Value::Number(900.0));
        assert_eq!(huabei_sub[3], Value::Number(1.0)); // 丙公司非重复计数=1
        assert_eq!(huabei_sub[4], Value::Number(450.0)); // (500+400)/2 = 450
        // 计算字段 单价 = 900 / 7
        if let Value::Number(u) = huabei_sub[5] {
            assert!((u - 900.0 / 7.0).abs() < 1e-9);
        } else {
            panic!("单价计算字段应为数值");
        }
        assert!(!res.grid.rows.iter().any(|r| r[0].display().starts_with("华南")));

        // 折叠「华北」后，华北只占 1 行，且有 [+] 按钮
        model.options.collapsed_rows.push(vec!["华北".into()]);
        let res_col = compute_table(&sh, &model);
        assert_eq!(res_col.grid.rows[0][0], Value::Text("华北".into()));
        assert_eq!(res_col.grid.rows[0][2], Value::Number(900.0));
        assert!(res_col.meta.collapse_buttons.iter().any(|b| b.path == vec!["华北".to_string()] && b.collapsed));

        // 对折叠的华北数据格下钻明细：应返回表头 + 华北的 2 条原始明细
        let drill = res_col.meta.drill_filter_at(1, 2).expect("数据格应支持下钻");
        let detail = drill_down_rows(&sh, &model, &drill);
        assert_eq!(detail.len(), 3); // 1 表头 + 2 行华北明细
        assert_eq!(detail[1][1], Value::Text("华北".into()));
        assert_eq!(detail[2][1], Value::Text("华北".into()));
    }

    #[test]
    fn engine_supports_quarter_week_running_total_rank_and_smart_presets() {
        let sh = sample_sales_sheet();
        let styles = StyleTable::new();
        let profiles = profile_source_fields(&sh, &styles, (0, 0, 6, 5));
        assert_eq!(profiles[0].kind, FieldKind::Date);
        assert_eq!(profiles[1].kind, FieldKind::Text);
        assert_eq!(profiles[4].kind, FieldKind::Numeric);

        let presets = suggest_presets((0, 0, 6, 5), &profiles);
        assert!(presets.len() >= 2, "应自动生成多个推荐透视预设");

        // 季度分组 + 累计汇总 + 降序排名
        let spec = PivotSpec2 {
            source: (0, 0, 6, 5),
            rows: vec![AxisField { col: 0, group: GroupBy::Quarter }],
            cols: vec![],
            values: vec![
                ValueField { col: 4, agg: Agg::Sum, label: None, show_as: ShowAs::RunningTotal, base: None },
                ValueField { col: 4, agg: Agg::Sum, label: Some("排名".into()), show_as: ShowAs::RankDesc, base: None },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("季度".into(), "销售明细".into(), None, 0, (10, 0), spec);
        let res = compute_table(&sh, &model);
        // Q1 = 100+300+200+500 = 1100; Q2 = 400+50 = 450 -> RunningTotal: 1100, 1550; RankDesc: 1, 2
        assert_eq!(res.grid.rows[0][0], Value::Text("2026-Q1".into()));
        assert_eq!(res.grid.rows[0][1], Value::Number(1100.0));
        assert_eq!(res.grid.rows[0][2], Value::Number(1.0));
        assert_eq!(res.grid.rows[1][0], Value::Text("2026-Q2".into()));
        assert_eq!(res.grid.rows[1][1], Value::Number(1550.0));
        assert_eq!(res.grid.rows[1][2], Value::Number(2.0));
    }

    #[test]
    fn date_serial_column_formats_labels_chronologically_and_filters_accurately() {
        let mut sh = Sheet::new("-202506");
        let mut styles = StyleTable::new();
        let date_sid = styles.intern(CellStyle {
            format: "yyyy/mm".into(),
            ..Default::default()
        });
        let set_t = |sh: &mut Sheet, r: u32, c: u32, s: &str| {
            sh.set(r, c, Cell { value: Value::Text(s.into()), formula: None });
        };
        let set_n = |sh: &mut Sheet, r: u32, c: u32, n: f64| {
            sh.set(r, c, Cell { value: Value::Number(n), formula: None });
        };
        set_t(&mut sh, 0, 0, "关联编号");
        set_t(&mut sh, 0, 1, "数值编号");
        set_t(&mut sh, 0, 2, "日期");

        // 乱序写入 Excel 日期序列号（含同月不同日 2023/6/1 与 2023/6/2）
        let samples = [
            (1u32, "A1", 44409.0, 44562.0), // 2022/1/1
            (2, "A2", 44440.0, 44409.0),    // 2021/8/1
            (3, "A3", 44531.0, 44531.0),    // 2021/12/1
            (4, "A4", 44562.0, 44440.0),    // 2021/9/1
            (5, "A5", 45078.0, 45079.0),    // 2023/6/2
            (6, "A6", 45079.0, 45078.0),    // 2023/6/1
        ];
        for (r, id, plain_num, date_serial) in samples {
            set_t(&mut sh, r, 0, id);
            set_n(&mut sh, r, 1, plain_num);
            set_n(&mut sh, r, 2, date_serial);
            sh.set_style(r, 2, date_sid);
        }

        // 模拟整列引用 A1:C1048576（百万行稀疏源表）
        let src = (0, 0, 1_048_575, 2);
        let date_items = distinct_field_items_with_styles(&sh, Some(&styles), src, 2, &GroupBy::None);
        let labels: Vec<&str> = date_items.iter().map(|i| i.label.as_str()).collect();
        let keys: Vec<_> = date_items.iter().map(|i| member_caption(&i.key)).collect();
        assert_eq!(
            labels,
            vec!["2021/8/1", "2021/9/1", "2021/12/1", "2022/1/1", "2023/6/1", "2023/6/2", "(空白)"],
            "日期格式列应按时间先后展示可读日期且不得把同月不同日折叠"
        );
        assert_eq!(
            keys,
            vec!["44409", "44440", "44531", "44562", "45078", "45079", "(空白)"],
            "原序列号可继续用于历史筛选，日期的显示标签单独格式化"
        );

        // 非日期格式的普通数值列必须保留数字，不得误转成日期
        let plain_items = distinct_field_items_with_styles(&sh, Some(&styles), src, 1, &GroupBy::None);
        assert_eq!(plain_items[0].label, "44409");

        // 搜索辅助兼容 2023/6、2023-06、2023/06/02
        let june2 = &date_items[5];
        assert!(pivot_item_matches_query(june2, "2023/6/2"));
        assert!(pivot_item_matches_query(june2, "2023-06"));
        assert!(pivot_item_matches_query(june2, "2023/06/02"));
        assert!(!pivot_item_matches_query(june2, "2022"));

        // 单选一个日期作为页筛选，并且用日期做行字段时，展示格都应为 2023/6/2 而非 45079
        let spec = PivotSpec2 {
            source: src,
            rows: vec![AxisField::plain(2)],
            cols: vec![],
            values: vec![ValueField {
                col: 0,
                agg: Agg::Count,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![crate::pivot_multi::FilterField {
                col: 2,
                keep: vec!["45079".into()],
            }],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("日期筛选".into(), "-202506".into(), None, 0, (0, 5), spec);
        let computed = compute_table_with_styles(&sh, &styles, &model);
        assert_eq!(computed.grid.page_filters[0].1, "2023/6/2");
        assert_eq!(computed.grid.rows[0][0], Value::Text("2023/6/2".into()));
        assert_eq!(computed.grid.rows[0][1], Value::Number(1.0));
    }

    #[test]
    fn audit_core_engine_accuracy_layout_and_expand_fixes() {
        // 1. detect_expanded_source_excluding 不吞并紧邻源表下方的同表透视表
        {
            let mut sh = sample_sales_sheet();
            // 第 7 行（row 7）追加 1 条真数据，第 8..12 行放同表透视表
            sh.set(7, 1, Cell { value: Value::Text("华西".into()), formula: None });
            sh.set(7, 4, Cell { value: Value::Number(88.0), formula: None });
            sh.set(8, 1, Cell { value: Value::Text("透视汇总".into()), formula: None });
            sh.set(9, 1, Cell { value: Value::Text("总计".into()), formula: None });
            let expanded = detect_expanded_source_excluding(&sh, (0, 0, 6, 5), &[(8, 0, 12, 5)]);
            assert_eq!(expanded, Some((0, 0, 7, 5)), "应仅扩展到新增行 row 7，不得吞并 row 8 起的透视表");
            let blocked = detect_expanded_source_excluding(&sh, (0, 0, 6, 5), &[(7, 0, 12, 5)]);
            assert_eq!(blocked, None, "紧贴透视表时不应继续向下扩展");
        }

        // 2. 空交叉格不得对 Avg / StdDev / CalcField 输出 #DIV/0! 或常数
        {
            let mut sh = Sheet::new("交叉");
            for (c, h) in ["区域", "季度", "金额"].iter().enumerate() {
                sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            }
            let data = [("华东", "Q1", 100.0), ("华东", "Q2", 200.0), ("华北", "Q2", 300.0)];
            for (i, &(r, q, amt)) in data.iter().enumerate() {
                let row = i as u32 + 1;
                sh.set(row, 0, Cell { value: Value::Text(r.into()), formula: None });
                sh.set(row, 1, Cell { value: Value::Text(q.into()), formula: None });
                sh.set(row, 2, Cell { value: Value::Number(amt), formula: None });
            }
            let spec = PivotSpec2 {
                source: (0, 0, 3, 2),
                rows: vec![AxisField::plain(0)],
                cols: vec![AxisField::plain(1)],
                values: vec![
                    ValueField { col: 2, agg: Agg::Avg, label: None, show_as: ShowAs::Normal, base: None },
                    ValueField { col: 2, agg: Agg::StdDev, label: None, show_as: ShowAs::Normal, base: None },
                ],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let mut model = PivotTableModel::new("交叉均值".into(), "交叉".into(), None, 0, (6, 0), spec);
            model.options.calc_fields.push(("加百".into(), "金额+100".into()));
            let res = compute_table(&sh, &model);
            let huabei = res.grid.rows.iter().find(|r| r[0] == Value::Text("华北".into())).unwrap();
            // 华北在 Q1 无记录 -> 列槽 0 (Avg/StdDev/加百 = col 1,2,3) 全部应为空，绝不能是 #DIV/0! 或 100
            assert_eq!(huabei[1], Value::Empty, "无匹配交叉格 Avg 应为空");
            assert_eq!(huabei[2], Value::Empty, "无匹配交叉格 StdDev 应为空");
            assert_eq!(huabei[3], Value::Empty, "无匹配交叉格计算字段应为空");
        }

        // 3. RichAcc 抵御 NaN/inf 文本并保持 18 位身份证/前导零编码非重复计数不碰撞
        {
            let mut sh = Sheet::new("精度");
            sh.set(0, 0, Cell { value: Value::Text("组".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("编号".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("值".into()), formula: None });
            let samples = [
                ("A", "001", "10"),
                ("A", "1", "20"),
                ("A", "110101199001011234", "NaN"),
                ("A", "110101199001011235", "inf"),
                ("A", "110101199001011236", "-infinity"),
                ("A", "001", "30"),
            ];
            for (i, &(g, id, val)) in samples.iter().enumerate() {
                let r = i as u32 + 1;
                sh.set(r, 0, Cell { value: Value::Text(g.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(id.into()), formula: None });
                let value = val.parse::<f64>().ok().filter(|n| n.is_finite())
                    .map(Value::Number).unwrap_or_else(|| Value::text(val));
                sh.set(r, 2, Cell { value, formula: None });
            }
            let spec = PivotSpec2 {
                source: (0, 0, 6, 2),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![
                    ValueField { col: 1, agg: Agg::DistinctCount, label: None, show_as: ShowAs::Normal, base: None },
                    ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let model = PivotTableModel::new("精度测试".into(), "精度".into(), None, 0, (10, 0), spec);
            let res = compute_table(&sh, &model);
            assert_eq!(res.grid.rows[0][1], Value::Number(5.0), "001/1/3个18位号应精确区分出 5 个唯一项");
            assert_eq!(res.grid.rows[0][2], Value::Number(60.0), "NaN/inf/-infinity 不得污染求和结果");
        }

        // 4. 无行字段透视表不输出重复「总计」行；列 Top-N 同步约束行总计列
        {
            let sh = sample_sales_sheet();
            let spec = PivotSpec2 {
                source: (0, 0, 6, 5),
                rows: vec![],
                cols: vec![AxisField::plain(1)],
                values: vec![ValueField { col: 4, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let mut model = PivotTableModel::new("无行".into(), "销售明细".into(), None, 0, (10, 0), spec);
            model.options.row_grand_totals = true;
            model.options.col_grand_totals = true;
            model.options.col_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 2, 0));
            let res = compute_table(&sh, &model);
            assert_eq!(res.grid.rows.len(), 1, "无行字段时只应有一行值，不再输出额外的总计行");
            assert_eq!(res.grid.rows[0][0], Value::Text("求和项:金额".into()));
            // 华北 900 + 华东 600 = 1500（华南 50 已被列 Top 2 过滤）
            assert_eq!(res.grid.rows[0].last(), Some(&Value::Number(1500.0)), "总计列应仅汇总列 Top-N 保留项");
        }

        // 5. GroupBy::Bucket 空白与非数值文本不再落入 0~W
        assert_eq!(group_key(&Value::Empty, &GroupBy::Bucket(100.0)), "");
        assert_eq!(group_key(&Value::Text("未知".into()), &GroupBy::Bucket(100.0)), "未知");
        assert_eq!(group_key(&Value::Number(150.0), &GroupBy::Bucket(100.0)), "100~200");

        // 6. 3 级行字段 Compact 保留中间层 & GroupHeader 不填 0；Outline 同名叶节点跨父组不隐藏
        {
            let mut sh = Sheet::new("三级");
            for (c, h) in ["区域", "省份", "品类", "金额"].iter().enumerate() {
                sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            }
            let recs = [
                ("华东", "浙江", "手机", 100.0),
                ("华东", "浙江", "电脑", 200.0),
                ("华东", "江苏", "手机", 300.0),
            ];
            for (i, &(r, p, c, a)) in recs.iter().enumerate() {
                let row = i as u32 + 1;
                sh.set(row, 0, Cell { value: Value::Text(r.into()), formula: None });
                sh.set(row, 1, Cell { value: Value::Text(p.into()), formula: None });
                sh.set(row, 2, Cell { value: Value::Text(c.into()), formula: None });
                sh.set(row, 3, Cell { value: Value::Number(a), formula: None });
            }
            let spec = PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2)],
                cols: vec![],
                values: vec![ValueField { col: 3, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let mut m_compact = PivotTableModel::new("三级压缩".into(), "三级".into(), None, 0, (6, 0), spec.clone());
            m_compact.options.report_layout = ReportLayout::Compact;
            m_compact.options.subtotal_pos = SubtotalPos::Bottom;
            m_compact.options.empty_cell_text = "0".into();
            let rc = compute_table(&sh, &m_compact);
            let labels: Vec<String> = rc.grid.rows.iter().map(|r| r[0].display()).collect();
            assert!(labels.contains(&"浙江".to_string()) && labels.contains(&"江苏".to_string()), "压缩形式 3 级必须保留中间层省份：{labels:?}");
            // GroupHeader 行不得被 empty_cell_text 填 0
            assert_eq!(rc.row_kinds_data[0], PivotRowKind::GroupHeader(0));
            assert_eq!(rc.grid.rows[0][1], Value::Empty, "空分组头行不应被 empty_cell_text 填 0");

            let mut m_outline = PivotTableModel::new("三级大纲".into(), "三级".into(), None, 0, (6, 0), spec);
            m_outline.options.report_layout = ReportLayout::Outline;
            m_outline.options.subtotal_pos = SubtotalPos::Off;
            let ro = compute_table(&sh, &m_outline);
            // 江苏 -> 手机 这一行的第 2 列（品类）必须显示「手机」，不得因前一行也是手机而隐藏
            let phone_rows: Vec<&Vec<Value>> = ro.grid.rows.iter().filter(|r| r[2] == Value::Text("手机".into())).collect();
            assert_eq!(phone_rows.len(), 2, "大纲形式下不同省份的同名叶项「手机」均须显示");
        }

        // 7. write_table_styled 包含页筛选宽度且不把更宽的既有列压窄
        {
            let sh = sample_sales_sheet();
            let mut out_sh = Sheet::new("输出");
            out_sh.cols.set(0, 220.0);
            let mut styles = StyleTable::new();
            let spec = PivotSpec2 {
                source: (0, 0, 6, 5),
                rows: vec![AxisField::plain(1)],
                cols: vec![],
                values: vec![],
                filters: vec![crate::pivot_multi::FilterField { col: 2, keep: vec![] }],
                layout: PivotLayout::default(),
            };
            let model = PivotTableModel::new("单列页筛选".into(), "销售明细".into(), None, 0, (0, 0), spec);
            let comp = compute_table_with_styles(&sh, &styles, &model);
            let rect = write_table_styled(&mut out_sh, &mut styles, (0, 0), &comp, &model);
            assert!(rect.3 >= 1, "单列主体带页筛选时返回矩形应覆盖页筛选值列 c0+1：{rect:?}");
            assert!((out_sh.cols.size(0) - 220.0).abs() < 1e-3, "自动列宽不应压窄本已更宽的同表列");
        }
    }

    #[test]
    fn pivot_grid_meta_clone_shares_arc_and_splits_on_mut() {
        let sh = sample_sales_sheet();
        let spec = PivotSpec2 {
            source: (0, 0, 6, 5),
            rows: vec![AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField {
                col: 4,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("CoW".into(), "销售明细".into(), None, 0, (0, 0), spec);
        let comp = compute_table(&sh, &model);
        model.last_meta = comp.meta;

        let mut cloned = model.clone();
        assert!(
            model.last_meta.ptr_eq(&cloned.last_meta),
            "PivotTableModel::clone must share PivotGridMeta via Arc CoW"
        );
        cloned.last_meta.anchor = (9, 9);
        assert!(!model.last_meta.ptr_eq(&cloned.last_meta));
        assert_eq!(model.last_meta.anchor, (0, 0));
        assert_eq!(cloned.last_meta.anchor, (9, 9));
    }

    #[test]
    fn wave3_calc_field_ast_topo_and_fallback_parity() {
        let mut sh = Sheet::new("CalcSrc");
        let headers = ["Region", "Revenue", "Cost", "Unit Price", "Qty", "UnusedNote"];
        for (c, h) in headers.iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        // Populate 600 rows across 3 regions including a zero-revenue region ("Zero") to test IF/IFERROR
        let mut rev_a = 0.0;
        let mut cost_a = 0.0;
        let mut up_a = 0.0;
        let mut qty_a = 0.0;
        for r in 1..=600u32 {
            let (reg, rev, cost, up, qty) = match r % 3 {
                0 => ("North", (r as f64) * 10.0, (r as f64) * 6.0, 2.5, 4.0),
                1 => ("South", (r as f64) * 5.0, (r as f64) * 2.0, 1.5, 2.0),
                _ => ("Zero", 0.0, 10.0, 0.0, 1.0),
            };
            sh.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(rev), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(cost), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(up), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(qty), formula: None });
            sh.set(r, 5, Cell { value: Value::Text("ignored".into()), formula: None });
            if reg == "North" {
                rev_a += rev;
                cost_a += cost;
                up_a += up;
                qty_a += qty;
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, 600, 5),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("SumRev".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("CalcAst".into(), "CalcSrc".into(), None, 0, (0, 0), spec);
        model.options.calc_fields = vec![
            ("Margin".into(), "=Revenue - Cost".into()),
            ("MarginPct".into(), "=IF(Revenue=0, 0, ROUND(Margin / Revenue, 4))".into()),
            ("QuotedProd".into(), "='Unit Price' * Qty".into()),
            ("SafeDiv".into(), "=IFERROR(Margin / (Revenue - Revenue), -99)".into()),
            // Downstream fields referencing a div-by-zero error field propagate #DIV/0! (Excel semantics)
            ("BadDiv".into(), "=Revenue / 0".into()),
            ("AfterBad".into(), "=BadDiv + 7".into()),
            ("CatchBad".into(), "=IFERROR(BadDiv, -1)".into()),
        ];
        let comp = compute_table(&sh, &model);
        let find_row = |label: &str| -> &[Value] {
            comp.grid
                .rows
                .iter()
                .find(|r| r.first() == Some(&Value::Text(label.into())))
                .unwrap_or_else(|| panic!("row {label:?} not found in {:?}", comp.grid.rows))
        };
        let as_num = |v: &Value| match v {
            Value::Number(n) => *n,
            other => panic!("expected Number, got {other:?}"),
        };

        let north = find_row("North");
        let margin_a = rev_a - cost_a;
        assert!((as_num(&north[1]) - rev_a).abs() < 1e-6);
        assert!((as_num(&north[2]) - margin_a).abs() < 1e-6);
        assert!((as_num(&north[3]) - ((margin_a / rev_a) * 10000.0).round() / 10000.0).abs() < 1e-9);
        assert!((as_num(&north[4]) - (up_a * qty_a)).abs() < 1e-6);
        assert!((as_num(&north[5]) - (-99.0)).abs() < 1e-9);
        assert!(matches!(north[6], Value::Error(crate::formula::ErrKind::Div0)));
        assert!(matches!(north[7], Value::Error(crate::formula::ErrKind::Div0)));
        assert!((as_num(&north[8]) - (-1.0)).abs() < 1e-9);

        let zero = find_row("Zero");
        assert!((as_num(&zero[1]) - 0.0).abs() < 1e-9);
        assert!((as_num(&zero[2]) - (-2000.0)).abs() < 1e-6);
        assert!((as_num(&zero[3]) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn wave3_subtotal_hidden_items_parallel_path_parity() {
        // >= 10,000 rows (>= 40 pages) triggers multi-worker parallel chunk aggregation (`n_pages >= 32`)
        let rows = 10_000u32;
        let mut sh = Sheet::new("BigHidden");
        sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Product".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Quarter".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("Sales".into()), formula: None });

        let regs = ["East", "West"];
        let prods = ["Phone", "Tablet", "Laptop"];
        let qtrs = ["Q1", "Q2", "Q3"];

        let mut total_all = 0.0;
        let mut total_east_all = 0.0;
        let mut total_east_visible_prods = 0.0;
        let mut total_east_visible_prods_visible_qtrs = 0.0;
        let mut total_east_q1_all = 0.0;
        let mut total_east_q1_visible = 0.0;
        let mut total_east_q1_laptop = 0.0;
        let mut total_east_phone_q1 = 0.0;

        // Use independent strides (2, 2*3=6) so every (Region, Product, Quarter) cell
        // — especially hidden (East, Laptop, Q1) — is genuinely populated!
        for r in 1..=rows {
            let reg = regs[(r as usize) % regs.len()];
            let prod = prods[(r as usize / 2) % prods.len()];
            let qtr = qtrs[(r as usize / 6) % qtrs.len()];
            let val = ((r % 17) as f64) + 1.0;
            sh.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(prod.into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(qtr.into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(val), formula: None });

            total_all += val;
            if reg == "East" {
                total_east_all += val;
                if prod != "Laptop" {
                    total_east_visible_prods += val;
                    if qtr != "Q3" {
                        total_east_visible_prods_visible_qtrs += val;
                    }
                }
                if qtr == "Q1" {
                    total_east_q1_all += val;
                    if prod == "Laptop" {
                        total_east_q1_laptop += val;
                    } else {
                        total_east_q1_visible += val;
                    }
                    if prod == "Phone" {
                        total_east_phone_q1 += val;
                    }
                }
            }
        }
        assert!(
            total_east_q1_laptop > 0.0,
            "(East, Q1) must contain non-zero hidden Laptop rows"
        );
        assert!(
            (total_east_q1_all - (total_east_q1_visible + total_east_q1_laptop)).abs() < 1e-6
        );
        assert!(total_east_q1_all > total_east_q1_visible);

        let spec = PivotSpec2 {
            source: (0, 0, rows, 3),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![AxisField::plain(2)],
            values: vec![ValueField {
                col: 3,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout {
                tabular: true,
                subtotals: true,
                grand_totals: true,
                ..PivotLayout::default()
            },
        };
        let mut model = PivotTableModel::new("ParHidden".into(), "BigHidden".into(), None, 0, (0, 0), spec);
        model.ensure_ext_synced();
        // Hide "Laptop" on row level 1 and "Q3" on col level 0
        model.options.row_ext[1].hidden_items = vec!["Laptop".into()];
        model.options.col_ext[0].hidden_items = vec!["Q3".into()];
        model.options.subtotal_hidden_items = true;

        let comp = compute_table(&sh, &model);
        let as_num = |v: &Value| match v {
            Value::Number(n) => *n,
            other => panic!("expected Number, got {other:?}"),
        };
        // Visible headers: [Region, Product, Q1, Q2, 总计] -> 5 columns (Q3 hidden!)
        let hdr = comp.grid.headers.last().unwrap();
        assert!(hdr.iter().any(|h| h == "Q1") && hdr.iter().any(|h| h == "Q2"));
        assert!(!hdr.iter().any(|h| h == "Q3"), "Q3 must be hidden from visible columns");
        let q1_col = hdr.iter().position(|h| h == "Q1").unwrap();
        let grand_col = hdr.len() - 1;

        // Laptop must not appear in visible detail rows
        assert!(
            !comp.grid.rows.iter().any(|r| r.get(1) == Some(&Value::Text("Laptop".into()))),
            "hidden item Laptop must not appear in detail rows"
        );
        // Visible detail row: East + Phone -> Q1 must equal exact East+Phone+Q1 sum
        let east_phone = comp
            .grid
            .rows
            .iter()
            .find(|r| {
                r.first() == Some(&Value::Text("East".into()))
                    && r.get(1) == Some(&Value::Text("Phone".into()))
            })
            .expect("East/Phone detail row");
        assert!((as_num(&east_phone[q1_col]) - total_east_phone_q1).abs() < 1e-6);

        // East subtotal row must INCLUDE hidden Laptop AND hidden Q3 in grand column!
        let east_sub = comp
            .grid
            .rows
            .iter()
            .find(|r| matches!(r.first(), Some(Value::Text(t)) if t.starts_with("East") && t.contains("汇总")))
            .expect("East subtotal row");
        assert!(
            (as_num(&east_sub[q1_col]) - total_east_q1_all).abs() < 1e-6,
            "East subtotal Q1 must include hidden Laptop"
        );
        assert!(
            (as_num(&east_sub[grand_col]) - total_east_all).abs() < 1e-6,
            "East subtotal grand col must include hidden Laptop and Q3"
        );
        assert!(total_east_all > total_east_visible_prods);

        // Compare directly against subtotal_hidden_items = false: (East, Q1) cross-subtotals MUST strictly differ by total_east_q1_laptop!
        let mut model_excl = model.clone();
        model_excl.options.subtotal_hidden_items = false;
        let comp_excl = compute_table(&sh, &model_excl);
        let east_sub_excl = comp_excl
            .grid
            .rows
            .iter()
            .find(|r| matches!(r.first(), Some(Value::Text(t)) if t.starts_with("East") && t.contains("汇总")))
            .expect("East subtotal row when subtotal_hidden_items=false");
        assert!(
            (as_num(&east_sub_excl[q1_col]) - total_east_q1_visible).abs() < 1e-6,
            "East subtotal Q1 with subtotal_hidden_items=false must exclude hidden Laptop"
        );
        assert!(
            (as_num(&east_sub_excl[grand_col]) - total_east_visible_prods_visible_qtrs).abs() < 1e-6,
            "East subtotal grand col with subtotal_hidden_items=false must exclude hidden Laptop and Q3"
        );
        assert!(
            as_num(&east_sub[q1_col]) > as_num(&east_sub_excl[q1_col])
                && ((as_num(&east_sub[q1_col]) - as_num(&east_sub_excl[q1_col])) - total_east_q1_laptop)
                    .abs()
                    < 1e-6,
            "subtotal_hidden_items=true vs false must differ on (East, Q1) by exact hidden Laptop sum {total_east_q1_laptop}"
        );

        // Grand total row must equal full unfiltered sum across all regions, products, and quarters
        let grand_row = comp.grid.rows.last().expect("grand total row");
        assert!(
            (as_num(&grand_row[grand_col]) - total_all).abs() < 1e-6,
            "Grand total must include all hidden items when subtotal_hidden_items=true"
        );
    }

    #[test]
    fn m417_page_partition_scans_once_after_case_normalization() {
        let styles = StyleTable::default();
        let mut sh = Sheet::new("Sales");
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        for (c, field) in ["Store", "Product", "Sales"].iter().enumerate() {
            sh.set(0, c as u32, text(field));
        }
        let base = PivotTableModel::new(
            "Report".into(), "Sales".into(), Some(sh.identity), 0, (0, 0),
            PivotSpec2 {
                source: (0, 0, 4096, 2),
                rows: vec![AxisField::plain(1)],
                cols: vec![],
                filters: vec![crate::pivot_multi::FilterField { col: 0, keep: vec![] }],
                values: vec![ValueField {
                    col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None,
                }],
                layout: Default::default(),
            },
        );
        for count in [4, 16, 32] {
            for r in 1..=4096 {
                sh.set(r, 0, text(&format!("p{}", r % count)));
                sh.set(r, 1, text("abc"));
                sh.set(r, 2, Cell { value: Value::Number(f64::from(r % count + 1)), formula: None });
            }
            let models: Vec<_> = (0..count).map(|i| {
                let mut model = base.clone();
                model.spec.filters[0].keep = vec![format!("p{i}")];
                model
            }).collect();
            for last in ["abc", "ABC"] {
                sh.set(4096, 1, text(last));
                AGGREGATION_SCANS.set(0);
                let pages = compute_filter_pages_with_styles(&sh, Some(&styles), &base, 0, &models);
                assert_eq!(pages.len(), count as usize);
                for (i, page) in pages.iter().enumerate() {
                    assert_eq!(page.meta.matched_row_count, 4096 / count as usize);
                    let amount = ((i + 1) * 4096 / count as usize) as f64;
                    assert_eq!(page.grid.rows.last().unwrap().last(), Some(&Value::Number(amount)));
                }
                assert_eq!(AGGREGATION_SCANS.get(), 1, "{count} pages with {last}");
                assert_eq!(sh.value(4096, 1), Value::text(last));
            }
        }
    }

    #[test]
    fn compute_filter_pages_matches_per_page_compute_with_subtotals_and_hidden() {
        let mut sh = Sheet::new("Sales");
        for (c, h) in ["Store", "Region", "Category", "Quarter", "SubQ", "Amount"]
            .into_iter()
            .enumerate()
        {
            sh.set(0, c as u32, Cell { value: Value::text(h), formula: None });
        }
        let stores = ["S01", "S02", "S03", "S04", "S05", "S06"];
        let regions = ["East", "West"];
        let cats = ["Phone", "Laptop", "Tablet"];
        let quarters = ["Q1", "Q2"];
        let subqs = ["M1", "M2"];
        let mut r = 1u32;
        for (si, st) in stores.iter().enumerate() {
            for (ri, reg) in regions.iter().enumerate() {
                for (ci, cat) in cats.iter().enumerate() {
                    for (qi, q) in quarters.iter().enumerate() {
                        for (mi, m) in subqs.iter().enumerate() {
                            let amt = ((si + 1) * 100 + (ri + 1) * 10 + ci * 3 + qi * 2 + mi + 1) as f64;
                            sh.set(r, 0, Cell { value: Value::text(*st), formula: None });
                            sh.set(r, 1, Cell { value: Value::text(*reg), formula: None });
                            sh.set(r, 2, Cell { value: Value::text(*cat), formula: None });
                            sh.set(r, 3, Cell { value: Value::text(*q), formula: None });
                            sh.set(r, 4, Cell { value: Value::text(*m), formula: None });
                            sh.set(r, 5, Cell { value: Value::Number(amt), formula: None });
                            r += 1;
                        }
                    }
                }
            }
        }
        let styles = StyleTable::default();
        let mut base = PivotTableModel::new(
            "P".into(),
            "Sales".into(),
            Some(sh.identity),
            0,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, r - 1, 5),
                rows: vec![AxisField::plain(1), AxisField::plain(2)],
                cols: vec![AxisField::plain(3), AxisField::plain(4)],
                filters: vec![crate::pivot_multi::FilterField { col: 0, keep: vec![] }],
                values: vec![ValueField {
                    col: 5,
                    agg: Agg::Sum,
                    label: Some("Sales".into()),
                    show_as: ShowAs::PercentOfParentCol,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        base.ensure_ext_synced();
        base.options.subtotal_hidden_items = true;
        base.options.row_ext[1].hidden_items = vec!["Laptop".into()];
        base.options.col_ext[0].subtotal_mode = SubtotalMode::Auto;

        let page_models: Vec<PivotTableModel> = stores
            .iter()
            .map(|st| {
                let mut m = base.clone();
                m.spec.filters[0].keep = vec![(*st).to_owned()];
                m
            })
            .collect();

        let batch = compute_filter_pages_with_styles(&sh, Some(&styles), &base, 0, &page_models);
        assert_eq!(batch.len(), page_models.len());
        for (i, m) in page_models.iter().enumerate() {
            let single = compute_table_with_styles(&sh, &styles, m);
            assert_eq!(batch[i].grid.rows.len(), single.grid.rows.len(), "page {i} row count");
            for (ri, (br, sr)) in batch[i].grid.rows.iter().zip(&single.grid.rows).enumerate() {
                assert_eq!(br.len(), sr.len(), "page {i} row {ri} len");
                for (ci, (bv, sv)) in br.iter().zip(sr).enumerate() {
                    match (bv, sv) {
                        (Value::Number(a), Value::Number(b)) => {
                            assert!((a - b).abs() < 1e-9, "page {i} ({ri},{ci}): {a} vs {b}");
                        }
                        _ => assert_eq!(bv, sv, "page {i} ({ri},{ci})"),
                    }
                }
            }
        }
    }

    #[test]
    fn pivot_item_matches_query_ascii_cjk_and_padded_date() {
        let ascii = DistinctFieldItem { key: "EastRegion".into(), label: "EastRegion".into() };
        assert!(pivot_item_matches_query(&ascii, "east"));
        assert!(pivot_item_matches_query(&ascii, "REGION"));
        assert!(pivot_item_matches_query(&ascii, "e*gion"));
        assert!(!pivot_item_matches_query(&ascii, "west"));

        let cjk = DistinctFieldItem { key: "华东区Sales".into(), label: "华东区Sales".into() };
        assert!(pivot_item_matches_query(&cjk, "华东"));
        assert!(pivot_item_matches_query(&cjk, "sales"));
        assert!(!pivot_item_matches_query(&cjk, "华北"));

        let dt = DistinctFieldItem { key: "44409".into(), label: "2021/8/1".into() };
        assert!(pivot_item_matches_query(&dt, "2021-08"));
        assert!(pivot_item_matches_query(&dt, "2021/08/01"));
        assert!(pivot_item_matches_query(&dt, "2021/8"));
    }

    #[test]
    fn drill_down_row_indices_slab_fast_path_matches_filters_and_hidden() {
        let mut sh = Sheet::new("Data");
        for (c, h) in ["Region", "Dept", "Amount"].into_iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::text(h), formula: None });
        }
        let rows_data = [
            ("East", "A", 10.0),
            ("East", "B", 20.0),
            ("West", "A", 30.0),
            ("East", "A", 40.0),
            ("East", "Hidden", 50.0),
        ];
        for (i, (reg, dept, amt)) in rows_data.iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, Cell { value: Value::text(*reg), formula: None });
            sh.set(r, 1, Cell { value: Value::text(*dept), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(*amt), formula: None });
        }
        let mut model = PivotTableModel::new(
            "D".into(),
            "Data".into(),
            Some(sh.identity),
            0,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 5, 2),
                rows: vec![AxisField::plain(1)],
                cols: vec![],
                filters: vec![crate::pivot_multi::FilterField { col: 0, keep: vec!["East".into()] }],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        model.ensure_ext_synced();
        model.options.row_ext[0].hidden_items = vec!["Hidden".into()];
        let comp = compute_table(&sh, &model);
        model.last_meta = comp.meta;

        let drill_a = DrillFilter {
            row_path: vec!["A".into()],
            col_path: vec![],
            is_grand_row: false,
            is_grand_col: true,
            label: "A".into(),
        };
        assert_eq!(drill_down_row_indices(&sh, &model, &drill_a), vec![1, 4]);

        let drill_grand = DrillFilter {
            row_path: vec![],
            col_path: vec![],
            is_grand_row: true,
            is_grand_col: true,
            label: "Total".into(),
        };
        assert_eq!(drill_down_row_indices(&sh, &model, &drill_grand), vec![1, 2, 4]);
    }

    #[test]
    fn sparse_rect_snapshot_and_deltas_match_dense_reference_across_styles_and_boundaries() {
        let mut sh = Sheet::new("Diff");
        // Populate across 2 pages (rows 250..=262) with values, formulas, uniform/sparse/row/col styles.
        sh.set(250, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(252, 2, Cell { value: Value::Text("keep".into()), formula: None });
        sh.set(255, 3, Cell { value: Value::Number(0.0), formula: Some("=B251*2".into()) });
        sh.set(258, 1, Cell { value: Value::Bool(true), formula: None });
        sh.set_style(250, 1, 3);
        sh.set_style_rect(0, 4, 511, 4, 7); // Uniform style column across pages 0 & 1
        sh.row_styles.insert(254, 5);
        sh.col_styles.insert(2, 9);

        let before_rect = (250u32, 1u32, 260u32, 4u32);
        let snap = capture_rect_cells_fast(&sh, before_rect);

        // Verify `for_each_occupied` matches cell-by-cell ground truth in ascending (r, c) order.
        let mut ref_occupied = Vec::new();
        for r in before_rect.0..=before_rect.2 {
            for c in before_rect.1..=before_rect.3 {
                let cell = sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
                let st = sh.style_of(r, c);
                if !cell.is_blank() || st != 0 {
                    ref_occupied.push((r, c, cell, st));
                }
            }
        }
        let mut got_occupied = Vec::new();
        snap.for_each_occupied(|r, c, cell, st| got_occupied.push((r, c, cell, st)));
        assert_eq!(got_occupied, ref_occupied);

        // Mutate: edit cell, clear cell, change uniform style, add cell outside before_rect (full_r > before_rect).
        let before_sh = sh.clone();
        sh.set(250, 1, Cell { value: Value::Number(99.0), formula: None });
        sh.remove(258, 1);
        sh.set_style(252, 2, 11);
        sh.set_style_rect(250, 4, 255, 4, 0);
        sh.set(262, 5, Cell { value: Value::Text("expanded".into()), formula: None });
        sh.set_style(262, 5, 13);

        let full_r = (249u32, 1u32, 263u32, 5u32); // extends above, below, and right of before_rect
        let deltas = build_rect_deltas_fast(2, &snap, &sh, full_r);
        let coords = build_rect_changed_coords_fast(2, &snap, &sh, full_r);

        // Ground truth row-major reference diff matching original `before.get(r, c)` boundary semantics.
        let mut ref_deltas = Vec::new();
        for r in full_r.0..=full_r.2 {
            for c in full_r.1..=full_r.3 {
                let in_b = r >= before_rect.0
                    && r <= before_rect.2
                    && c >= before_rect.1
                    && c <= before_rect.3;
                let (b_cell, b_st) = if in_b {
                    (
                        before_sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default(),
                        before_sh.style_of(r, c),
                    )
                } else {
                    (Cell::default(), 0u16)
                };
                let a_cell = sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
                let a_st = sh.style_of(r, c);
                let same_content = if b_cell.formula.is_some() || a_cell.formula.is_some() {
                    b_cell.formula == a_cell.formula
                } else {
                    b_cell.value.same_stored_value(&a_cell.value)
                };
                if !same_content || b_st != a_st {
                    ref_deltas.push(crate::undo::CellDelta {
                        dynamic: None,
                        sheet: 2,
                        row: r,
                        col: c,
                        before: b_cell,
                        after: a_cell,
                        before_style: b_st,
                        after_style: a_st,
                    });
                }
            }
        }
        assert_eq!(deltas.len(), ref_deltas.len());
        for (got, want) in deltas.iter().zip(ref_deltas.iter()) {
            assert_eq!(
                (got.sheet, got.row, got.col, got.before_style, got.after_style),
                (want.sheet, want.row, want.col, want.before_style, want.after_style)
            );
            assert_eq!(got.before, want.before);
            assert_eq!(got.after, want.after);
        }
        let delta_coords: Vec<(usize, u32, u32)> =
            deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect();
        assert_eq!(coords, delta_coords);
    }

    #[test]
    fn sparse_rect_snapshot_2m_rect_stays_compact_and_skips_unchanged_slabs() {
        let mut sh = Sheet::new("BigSparse");
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sh.set(25_000, 15, Cell { value: Value::Text("mid".into()), formula: None });
        sh.set(49_999, 39, Cell { value: Value::Number(42.0), formula: None });
        sh.set_style(25_000, 15, 4);

        // 50,000 × 40 = 2,000,000 cells (previously allocated a 112 MB dense Vec).
        let big_rect = (0u32, 0u32, 49_999u32, 39u32);
        let snap = capture_rect_cells_fast(&sh, big_rect);
        assert!(
            snap.approx_heap_bytes() < 16 * 1024,
            "sparse 2M-cell snapshot should take a few KB, got {} bytes",
            snap.approx_heap_bytes()
        );
        assert!(build_rect_deltas_fast(0, &snap, &sh, big_rect).is_empty());

        // Edit 1 cell out of 2,000,000: must emit exactly 1 delta / 1 coord.
        sh.set(25_000, 15, Cell { value: Value::Text("updated".into()), formula: None });
        let deltas = build_rect_deltas_fast(0, &snap, &sh, big_rect);
        assert_eq!(deltas.len(), 1);
        assert_eq!((deltas[0].row, deltas[0].col), (25_000, 15));
        assert_eq!(
            build_rect_changed_coords_fast(0, &snap, &sh, big_rect),
            vec![(0, 25_000, 15)]
        );
    }

    #[test]
    fn missing_cross_points_require_finite_numbers_or_preserve_literal_text() {
        use crate::pivot::Agg;
        use crate::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};
        use crate::{Cell, Sheet, Value, Workbook, xlsx};
        use std::io::Read;
        for (raw, expected) in [
            ("NaN", Value::text("NaN")),
            ("1e309", Value::text("1e309")),
            ("N/A", Value::text("N/A")),
            ("0", Value::Number(0.)),
            ("", Value::Empty),
            ("2.5", Value::Number(2.5)),
        ] {
            let mut w = Workbook::new_blank();
            let s = w.sheet_mut(0);
            s.name = "Data".into();
            for (r, row) in [
                [
                    Value::text("Store"),
                    Value::text("Region"),
                    Value::text("Sales"),
                ],
                [
                    Value::text("Main"),
                    Value::text("East"),
                    Value::Number(100.),
                ],
                [
                    Value::text("Flag"),
                    Value::text("West"),
                    Value::Number(200.),
                ],
            ]
            .into_iter()
            .enumerate()
            {
                for (c, value) in row.into_iter().enumerate() {
                    s.set(
                        r as u32,
                        c as u32,
                        Cell {
                            value,
                            formula: None,
                        },
                    );
                }
            }
            let mut p = PivotTableModel::new(
                "Sales".into(),
                s.name.clone(),
                Some(s.identity()),
                1,
                (0, 0),
                PivotSpec2 {
                    source: (0, 0, 2, 2),
                    rows: vec![AxisField::plain(0)],
                    cols: vec![AxisField::plain(1)],
                    values: vec![ValueField {
                        col: 2,
                        agg: Agg::Sum,
                        show_as: ShowAs::Normal,
                        label: None,
                        base: None,
                    }],
                    filters: vec![],
                    layout: Default::default(),
                },
            );
            w.sheets.push(Sheet::new("Report"));
            p.options.auto_expand_source = false;
            p.options.auto_refresh = false;
            p.options.empty_cell_text = raw.into();
            p.ensure_ext_synced();
            let mut cp = compute_table_with_styles(w.sheet(0), &w.styles, &p);
            assert_eq!(cp.grid.rows[0][0], Value::text("Flag"));
            assert_eq!(cp.grid.rows[0][1], expected, "{raw}");
            assert_eq!(cp.grid.rows[1][2], expected, "{raw}");
            assert_eq!(cp.grid.rows[2][3], Value::Number(300.));
            p.rect = write_table_styled(&mut w.sheets[1], &mut w.styles, p.anchor, &cp, &p);
            cp.meta.rect = p.rect;
            p.last_meta = cp.meta;
            p.last_source_rev = w.sheet(0).cell_revision();
            p.modified = true;
            w.pivots.push(p);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("missing.xlsx");
            xlsx::save_atomic(&path, &w).unwrap();
            let mut xml = String::new();
            let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            archive
                .by_name("xl/worksheets/sheet2.xml")
                .unwrap()
                .read_to_string(&mut xml)
                .unwrap();
            assert!(!xml.contains("#NUM!"));
            let opened = xlsx::load(&path).unwrap();
            for b in [&w, &opened] {
                assert_eq!(b.sheet(1).value(2, 1), expected);
                assert_eq!(b.sheet(1).value(3, 2), expected);
                assert_eq!(b.sheet(1).value(4, 3), Value::Number(300.));
            }
        }
    }
}

#[cfg(test)]
mod m5p2d_sync;
