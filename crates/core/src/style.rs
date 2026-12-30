//! 单元格样式：把 xlsx 的样式表压成一个小结构，供渲染与数字格式化使用。
//!
//! 设计取舍：不做完整的 OOXML 样式模型（字体家族、边框、图案填充……），
//! 只保留「看得见且常用」的部分：粗斜体、字号、字色、底色、对齐、自动换行、数字格式。
//! 每格只存一个 u16 索引，相同样式去重后共享一份。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub mod regions;

/// 单条边的线型和 RGB 颜色。线型编号与 OOXML 名称的映射见 BORDER_NAMES。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub struct Border {
    pub style: u8,
    pub color: [u8; 3],
}

/// 边框数组的命名下标，避免各处裸写 0/1/2/3 把左右、上下写反。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum BorderSide {
    Left = 0,
    Right = 1,
    Top = 2,
    Bottom = 3,
}

impl BorderSide {
    pub fn idx(self) -> usize {
        self as usize
    }
}

const BORDER_NAMES: [&str; 14] = [
    "none", "thin", "medium", "thick", "double", "dashed", "dotted", "hair",
    "dashDot", "dashDotDot", "mediumDashed", "mediumDashDot", "mediumDashDotDot", "slantDashDot",
];

impl Border {
    pub fn ooxml_name(style: u8) -> &'static str {
        BORDER_NAMES.get(usize::from(style)).copied().unwrap_or("thin")
    }

    pub fn from_ooxml_name(name: &str) -> u8 {
        BORDER_NAMES.iter().position(|&s| s == name).map_or(1, |i| i as u8)
    }

    pub fn is_none(&self) -> bool {
        self.style == 0
    }
    pub fn px(&self) -> f32 {
        match self.style {
            1 => 1.0,
            2 => 1.6,
            3 => 2.4,
            4 => 1.0,
            5 | 6 | 8 | 9 => 1.0,
            7 => 0.65,
            10..=13 => 1.6,
            _ => 0.0,
        }
    }
}

/// 字体下拉的候选：内嵌四款 + 常用中英文系统字体（与 `system_fonts` 零拷贝映射表对齐）。
///
/// 系统字体在 Windows 上按需零拷贝加载，缺失时按 `font_class` 回退到最接近的内嵌字族；
/// 写盘时始终保留用户选择的原字体名。
pub const FONT_CHOICES: &[&str] = &[
    "",
    "宋体",
    "黑体",
    "微软雅黑",
    "等线",
    "楷体",
    "仿宋",
    "思源黑体",
    "思源宋体",
    "Arial",
    "Calibri",
    "Times New Roman",
    "Cambria",
    "Consolas",
    "Segoe UI",
    "Verdana",
    "Tahoma",
    "Georgia",
    "Courier New",
    "Inter",
    "JetBrains Mono",
];

/// 字体名归一：Excel 里中英文名混用（宋体 / SimSun），统一折成列表里的写法。
///
/// 认不出来的名字原样保留——渲染时按未知字体回退默认，写盘时也不改用户的选择。
pub fn normalize_font(name: &str) -> String {
    let t = name.trim().trim_matches('"').trim();
    match t.to_lowercase().as_str() {
        "" => String::new(),
        "simsun" | "宋体" => "宋体".into(),
        "simhei" | "黑体" => "黑体".into(),
        "microsoft yahei" | "微软雅黑" => "微软雅黑".into(),
        "dengxian" | "等线" => "等线".into(),
        "kaiti" | "楷体" | "楷体_gb2312" => "楷体".into(),
        "fangsong" | "仿宋" | "仿宋_gb2312" => "仿宋".into(),
        "noto sans sc" | "source han sans sc" | "思源黑体" => "思源黑体".into(),
        "noto serif sc" | "source han serif sc" | "思源宋体" => "思源宋体".into(),
        "arial" => "Arial".into(),
        "calibri" => "Calibri".into(),
        "times new roman" => "Times New Roman".into(),
        "cambria" => "Cambria".into(),
        "consolas" => "Consolas".into(),
        "segoe ui" => "Segoe UI".into(),
        "verdana" => "Verdana".into(),
        "tahoma" => "Tahoma".into(),
        "georgia" => "Georgia".into(),
        "courier new" => "Courier New".into(),
        "inter" => "Inter".into(),
        "jetbrains mono" => "JetBrains Mono".into(),
        _ => t.to_string(),
    }
}

/// 渲染用的字体族归类。`key()` 就是 egui 里注册的 family 名。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontClass {
    /// 默认：跟随界面字体（内嵌 Inter + 思源黑体）
    Default,
    /// 黑体系：思源黑体 / 黑体 / 微软雅黑 / 等线
    Sans,
    /// 宋体系：思源宋体 / 宋体 / 楷体 / 仿宋 / Times New Roman / Cambria / Georgia
    Serif,
    /// 英文正文：Inter / Arial / Calibri / Segoe UI / Verdana / Tahoma
    Latin,
    /// 等宽：JetBrains Mono / Consolas / Courier New
    Mono,
}

impl FontClass {
    pub fn key(self) -> &'static str {
        match self {
            FontClass::Default => "default",
            FontClass::Sans => "cjk-sans",
            FontClass::Serif => "cjk-serif",
            FontClass::Latin => "latin",
            FontClass::Mono => "mono",
        }
    }
}

/// 名字 → 字体族：常用系统字体映射到最接近的内嵌子集，未知字体回退默认。
pub fn font_class(name: &str) -> FontClass {
    match normalize_font(name).as_str() {
        "" => FontClass::Default,
        "宋体" | "思源宋体" | "楷体" | "仿宋" | "Times New Roman" | "Cambria" | "Georgia" => {
            FontClass::Serif
        }
        "黑体" | "微软雅黑" | "等线" | "思源黑体" => FontClass::Sans,
        "Inter" | "Arial" | "Calibri" | "Segoe UI" | "Verdana" | "Tahoma" => FontClass::Latin,
        "JetBrains Mono" | "Consolas" | "Courier New" => FontClass::Mono,
        _ => FontClass::Default,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CellStyle {
    pub bold: bool,
    pub italic: bool,
    /// 单下划线（Excel 的 U）
    #[serde(default)]
    pub underline: bool,
    /// 双下划线（underline 打开时生效）
    #[serde(default)]
    pub double_underline: bool,
    /// Accounting underlines span the cell's content width, independently of text length.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accounting_underline: bool,
    /// 竖排文字（OOXML textRotation=255，字符正立纵向排列）
    #[serde(default)]
    pub vertical_text: bool,
    /// 删除线
    #[serde(default)]
    pub strikethrough: bool,
    /// 上下标：0 常规，1 上标 (superscript)，2 下标 (subscript)
    #[serde(default)]
    pub vert_align: u8,
    /// 文字旋转角度（度，逆时针为正：0 / 45 / 90 / -45 / -90）
    #[serde(default)]
    pub rotation: i16,
    /// 字体名（见 `normalize_font`；空串 = 默认字体）
    #[serde(default)]
    pub font: String,
    pub size: f32,
    /// 字体颜色 RGB
    pub color: [u8; 3],
    /// 底色，None 表示无填充
    pub fill: Option<[u8; 3]>,
    /// 图案填充（非纯色条纹/网点，与 `fill` 底色可叠加；`None` 表示无图案）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_pattern: Option<crate::style_ext::SimpleFillPattern>,
    /// 0 常规 1 左 2 中 3 右 4 跨列居中 5 分散对齐
    pub halign: u8,
    /// 0 常规 1 上 2 中 3 下
    pub valign: u8,
    pub wrap: bool,
    /// 缩小字体填充（Excel/WPS ShrinkToFit）
    #[serde(default)]
    pub shrink_to_fit: bool,
    /// 缩进级数（Excel 的 IndentLevel，1 级约 3 个字符宽）
    #[serde(default)]
    pub indent: u8,
    /// 数字格式代码，空串表示常规
    pub format: String,
    /// 左、右、上、下
    pub border: [Border; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagonal: Option<crate::style_ext::DiagBorder>,
    /// 单元格保护：Excel 默认锁定
    #[serde(default = "default_locked")]
    pub locked: bool,
    /// 单元格保护：隐藏公式/内容
    #[serde(default)]
    pub hidden: bool,
}

impl PartialEq for CellStyle {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            bold,
            italic,
            underline,
            double_underline,
            accounting_underline,
            vertical_text,
            strikethrough,
            vert_align,
            rotation,
            font,
            size,
            color,
            fill,
            fill_pattern,
            halign,
            valign,
            wrap,
            shrink_to_fit,
            indent,
            format,
            border,
            diagonal,
            locked,
            hidden,
        } = self;
        *bold == other.bold
            && *italic == other.italic
            && *underline == other.underline
            && *double_underline == other.double_underline
            && *accounting_underline == other.accounting_underline
            && *vertical_text == other.vertical_text
            && *strikethrough == other.strikethrough
            && *vert_align == other.vert_align
            && *rotation == other.rotation
            && *font == other.font
            && (*size == other.size || (size.is_nan() && other.size.is_nan()))
            && *color == other.color
            && *fill == other.fill
            && *fill_pattern == other.fill_pattern
            && *halign == other.halign
            && *valign == other.valign
            && *wrap == other.wrap
            && *shrink_to_fit == other.shrink_to_fit
            && *indent == other.indent
            && *format == other.format
            && *border == other.border
            && *diagonal == other.diagonal
            && *locked == other.locked
            && *hidden == other.hidden
    }
}

fn default_locked() -> bool {
    true
}

impl Default for CellStyle {
    fn default() -> Self {
        Self {
            bold: false,
            italic: false,
            underline: false,
            double_underline: false,
            accounting_underline: false,
            vertical_text: false,
            strikethrough: false,
            vert_align: 0,
            rotation: 0,
            font: String::new(),
            size: 0.0,
            color: [0, 0, 0],
            fill: None,
            fill_pattern: None,
            halign: 0,
            valign: 0,
            wrap: false,
            shrink_to_fit: false,
            indent: 0,
            format: String::new(),
            border: [Border::default(); 4],
            diagonal: None,
            locked: true,
            hidden: false,
        }
    }
}

impl CellStyle {
    pub fn default_dark() -> Self {
        Self { size: 11.0, color: [0, 0, 0], ..Default::default() }
    }
}

impl CellStyle {
    pub fn set_all_borders(&mut self, style: u8, color: [u8; 3]) {
        for b in self.border.iter_mut() {
            *b = Border { style, color };
        }
    }
    pub fn clear_borders(&mut self) {
        self.diagonal = None;
        for b in self.border.iter_mut() {
            *b = Border::default();
        }
    }
}

static NEXT_STYLE_TABLE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[inline]
fn next_style_table_id() -> u64 {
    NEXT_STYLE_TABLE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

const MAX_STYLE_ANCESTORS: usize = 32;

/// Compact hash bucket for `StyleTableInner::ext_index` with zero heap allocation
/// in the common (collision-free) single-entry case. IDs are kept strictly ascending
/// so lookups deterministically return the lowest matching style ID.
#[derive(Clone, Debug)]
enum StyleBucket {
    One(u16),
    Many(Vec<u16>),
}

impl StyleBucket {
    #[inline]
    fn as_slice(&self) -> &[u16] {
        match self {
            StyleBucket::One(id) => std::slice::from_ref(id),
            StyleBucket::Many(ids) => ids.as_slice(),
        }
    }

    fn insert(&mut self, id: u16) {
        match self {
            StyleBucket::One(first) => {
                if *first == id {
                    return;
                }
                if id > *first {
                    *self = StyleBucket::Many(vec![*first, id]);
                } else {
                    *self = StyleBucket::Many(vec![id, *first]);
                }
            }
            StyleBucket::Many(ids) => {
                if ids.last().is_none_or(|&last| id > last) {
                    ids.push(id);
                } else if let Err(pos) = ids.binary_search(&id) {
                    ids.insert(pos, id);
                }
            }
        }
    }

    /// Removes `id` from this bucket. Returns `true` if the bucket is now empty.
    fn remove(&mut self, id: u16) -> bool {
        match self {
            StyleBucket::One(first) => *first == id,
            StyleBucket::Many(ids) => {
                if let Ok(pos) = ids.binary_search(&id) {
                    ids.remove(pos);
                }
                match ids.len() {
                    0 => true,
                    1 => {
                        *self = StyleBucket::One(ids[0]);
                        false
                    }
                    _ => false,
                }
            }
        }
    }
}

#[inline]
fn insert_bucket(map: &mut crate::sort_filter::FxHashMap<u64, StyleBucket>, key: u64, id: u16) {
    match map.entry(key) {
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(StyleBucket::One(id));
        }
        std::collections::hash_map::Entry::Occupied(mut e) => {
            e.get_mut().insert(id);
        }
    }
}

#[inline]
fn remove_bucket(map: &mut crate::sort_filter::FxHashMap<u64, StyleBucket>, key: u64, id: u16) {
    if let std::collections::hash_map::Entry::Occupied(mut e) = map.entry(key) {
        if e.get_mut().remove(id) {
            e.remove();
        }
    }
}

#[derive(Debug)]
struct StyleTableInner {
    styles: Vec<CellStyle>,
    // Kept across COW forks so a composed operation can detect any failed
    // allocation before publishing IDs, including from a remap cache.
    allocation_failures: u64,
    // OOXML cellXfs[0] supplies the display font of implicit cells. Keep the
    // model's style 0 sentinel intact for edits, history and file round trips.
    implicit_display: Option<Box<CellStyle>>,
    /// Complete hash-bucketed index over every entry `(CellStyle, XfTheme, FillPattern, quotePrefix)`.
    /// Invariant: every `i in 0..styles.len()` is indexed under its exact current `ext_hash_of`,
    /// and no stale IDs exist, so hash misses are guaranteed O(1) with no linear fallback scan.
    ext_index: crate::sort_filter::FxHashMap<u64, StyleBucket>,
    /// 与 styles 同长：每个样式号对应的主题色引用（读盘时记，保存时按它写回）
    themes: Vec<crate::style_theme::XfTheme>,
    /// 与 styles 同长：图案填充（未进 CellStyle，保存时按原 patternType 写回）
    patterns: Vec<Option<crate::style_ext::FillPattern>>,
    /// Workbook palettes for rendering and editing raw OOXML fill references.
    fill_palette: Option<Box<FillPalette>>,
    /// 与 styles 同长：该样式是否带 quotePrefix（未建模属性，保存后单独补）
    quotes: Vec<bool>,
    /// Unique identifier for this table's current in-place state.
    /// Freshly minted on creation, CoW fork (`Clone`), and in-place mutations
    /// (`set_theme`/`set_pattern`/`set_diag`/`set_quote`), never changed on pure appends.
    snapshot_id: u64,
    /// `(ancestor_snapshot_id, valid_prefix_len)` pairs guaranteed unchanged relative
    /// to that ancestor for all style IDs `< valid_prefix_len`.
    ancestors: Vec<(u64, usize)>,
}

impl Default for StyleTableInner {
    fn default() -> Self {
        Self {
            styles: Vec::new(),
            allocation_failures: 0,
            implicit_display: None,
            ext_index: crate::sort_filter::FxHashMap::default(),
            themes: Vec::new(),
            patterns: Vec::new(),
            fill_palette: None,
            quotes: Vec::new(),
            snapshot_id: next_style_table_id(),
            ancestors: Vec::new(),
        }
    }
}

impl Clone for StyleTableInner {
    fn clone(&self) -> Self {
        let mut ancestors = self.ancestors.clone();
        let cur_len = self.styles.len();
        if cur_len > 0 {
            if ancestors.len() >= MAX_STYLE_ANCESTORS {
                // Keep index 0 (earliest loaded/saved checkpoint) and drop the next oldest.
                ancestors.remove(1);
            }
            ancestors.push((self.snapshot_id, cur_len));
        }
        Self {
            styles: self.styles.clone(),
            allocation_failures: self.allocation_failures,
            implicit_display: self.implicit_display.clone(),
            ext_index: self.ext_index.clone(),
            themes: self.themes.clone(),
            patterns: self.patterns.clone(),
            fill_palette: self.fill_palette.clone(),
            quotes: self.quotes.clone(),
            snapshot_id: next_style_table_id(),
            ancestors,
        }
    }
}

impl StyleTableInner {
    #[inline]
    fn record_in_place_mutation(&mut self, mutated_idx: usize) {
        self.snapshot_id = next_style_table_id();
        self.ancestors.retain_mut(|(_, valid_len)| {
            if *valid_len > mutated_idx {
                *valid_len = mutated_idx;
            }
            *valid_len > 0
        });
    }
}

#[derive(Clone, Debug)]
struct FillPalette {
    theme: Vec<[u8; 3]>,
    indexed: [[u8; 3]; 64],
}

/// Copy-on-write style table: cloning a `Workbook` or snapshot only bumps an `Arc`.
#[derive(Clone, Debug, Default)]
pub struct StyleTable(std::sync::Arc<StyleTableInner>);

impl StyleTable {
    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    /// Changes whenever an existing ID may mean something else. Appending keeps it.
    pub(crate) fn snapshot_id(&self) -> u64 {
        self.0.snapshot_id
    }

    /// Cheap proof that all IDs in a recorded prefix still have their original
    /// meaning. Unknown lineage invalidates the cache without retaining a table.
    pub(crate) fn contains_prefix(&self, snapshot: u64, count: usize) -> bool {
        self.snapshot_id() == snapshot
            || self.0.ancestors.iter().rev().any(|&(id, len)| id == snapshot && len >= count)
    }

    /// Every ID of this table still means the same style in `later`, which may have
    /// gained new ones.
    pub fn is_unchanged_in(&self, later: &Self) -> bool {
        self.len() <= later.len()
            && (self.unchanged_prefix_len(later)..self.len()).all(|i| {
                let id = i as u16;
                self.get(id) == later.get(id)
                    && self.theme_of(id) == later.theme_of(id)
                    && self.pattern_of(id) == later.pattern_of(id)
                    && self.quote_of(id) == later.quote_of(id)
            })
    }

    /// Returns a guaranteed lower bound `n` such that for every style ID `< n`,
    /// `self` and `other` have identical `CellStyle`, `XfTheme`, `FillPattern`,
    /// `DiagBorder`, and `quotePrefix`.
    ///
    /// O(1) fast path via `Arc::ptr_eq` and CoW lineage tracking; never produces
    /// false positives, so callers fall back to field comparison only for `id >= n`.
    pub(crate) fn unchanged_prefix_len(&self, other: &Self) -> usize {
        if self.ptr_eq(other) {
            return self.0.styles.len();
        }
        let common_len = self.0.styles.len().min(other.0.styles.len());
        if common_len == 0 {
            return 0;
        }
        let self_id = self.0.snapshot_id;
        for &(anc_id, valid_len) in other.0.ancestors.iter().rev() {
            if anc_id == self_id {
                return valid_len.min(common_len);
            }
        }
        let other_id = other.0.snapshot_id;
        for &(anc_id, valid_len) in self.0.ancestors.iter().rev() {
            if anc_id == other_id {
                return valid_len.min(common_len);
            }
        }
        0
    }

    /// 工作簿里实际出现的字体名（去重前的原始顺序），供 UI 按需加载系统字体。
    pub fn font_names(&self) -> impl Iterator<Item = &str> {
        self.0
            .styles
            .iter()
            .map(|s| s.font.as_str())
            .chain(self.0.implicit_display.iter().map(|s| s.font.as_str()))
            .filter(|f| !f.trim().is_empty())
    }
}

#[inline]
fn f32_hash_bits(v: f32) -> u32 {
    // Canonicalize -0.0 and +0.0 so `a == b` always implies `hash(a) == hash(b)`.
    if v == 0.0 { 0 } else { v.to_bits() }
}

#[inline]
fn hash_mix(h: u64, v: u64) -> u64 {
    const K: u64 = 0x517cc1b727220a95;
    (h.rotate_left(5) ^ v).wrapping_mul(K)
}

#[inline]
fn hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    h = hash_mix(h, bytes.len() as u64);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let v = u64::from_ne_bytes(chunk.try_into().unwrap());
        h = hash_mix(h, v);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        h = hash_mix(h, u64::from_ne_bytes(tail));
    }
    h
}

#[inline]
fn hash_finalize(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h
}

#[inline]
fn border_u32(b: Border) -> u32 {
    (b.style as u32)
        | ((b.color[0] as u32) << 8)
        | ((b.color[1] as u32) << 16)
        | ((b.color[2] as u32) << 24)
}

fn hash_of_raw(s: &CellStyle) -> u64 {
    let flags: u64 = (s.bold as u64)
        | ((s.italic as u64) << 1)
        | ((s.underline as u64) << 2)
        | ((s.double_underline as u64) << 3)
        | ((s.accounting_underline as u64) << 4)
        | ((s.vertical_text as u64) << 5)
        | ((s.strikethrough as u64) << 6)
        | ((s.wrap as u64) << 7)
        | ((s.shrink_to_fit as u64) << 8)
        | ((s.locked as u64) << 9)
        | ((s.hidden as u64) << 10)
        | ((s.vert_align as u64) << 11)
        | ((s.halign as u64) << 19)
        | ((s.valign as u64) << 27)
        | ((s.indent as u64) << 35)
        | (((s.rotation as u16) as u64) << 43);

    let size_color: u64 = (f32_hash_bits(s.size) as u64)
        | ((s.color[0] as u64) << 32)
        | ((s.color[1] as u64) << 40)
        | ((s.color[2] as u64) << 48);

    let fill_word: u64 = match s.fill {
        None => 0,
        Some([r, g, b]) => 1 | ((r as u64) << 1) | ((g as u64) << 9) | ((b as u64) << 17),
    } | match s.fill_pattern {
        None => 0,
        Some(fp) => {
            (1u64 << 25)
                | ((fp.kind as u64) << 26)
                | ((fp.fg[0] as u64) << 34)
                | ((fp.fg[1] as u64) << 42)
                | ((fp.fg[2] as u64) << 50)
        }
    };

    let b01: u64 = (border_u32(s.border[0]) as u64) | ((border_u32(s.border[1]) as u64) << 32);
    let b23: u64 = (border_u32(s.border[2]) as u64) | ((border_u32(s.border[3]) as u64) << 32);

    let mut h = hash_mix(0, flags);
    h = hash_mix(h, size_color);
    h = hash_mix(h, fill_word);
    if (b01 | b23) != 0 {
        h = hash_mix(h, b01);
        h = hash_mix(h, b23);
    } else {
        h = hash_mix(h, 0);
    }
    if !s.font.is_empty() {
        h = hash_bytes(h, s.font.as_bytes());
    } else {
        h = hash_mix(h, 0);
    }
    if !s.format.is_empty() {
        h = hash_bytes(h, s.format.as_bytes());
    } else {
        h = hash_mix(h, 0);
    }
    if let Some(d) = &s.diagonal {
        let d_word: u64 = 1
            | ((d.up as u64) << 1)
            | ((d.down as u64) << 2)
            | ((d.color[0] as u64) << 8)
            | ((d.color[1] as u64) << 16)
            | ((d.color[2] as u64) << 24);
        h = hash_mix(h, d_word);
        h = hash_bytes(h, d.style.as_bytes());
        if let Some((id, tint)) = d.color_theme {
            h = hash_mix(h, 1 | ((id as u64) << 8) | ((f32_hash_bits(tint) as u64) << 16));
        } else {
            h = hash_mix(h, 0);
        }
    } else {
        h = hash_mix(h, 0);
    }
    h
}

fn ext_hash_of(
    s: &CellStyle,
    theme: crate::style_theme::XfTheme,
    pattern: Option<&crate::style_ext::FillPattern>,
    quote: bool,
) -> u64 {
    let mut h = hash_of_raw(s);
    if theme.font.is_none() && theme.fill.is_none() && pattern.is_none() && !quote {
        return hash_finalize(h);
    }
    h = hash_mix(h, 0x9e37_79b9_7f4a_7c15u64 ^ (quote as u64));
    if let Some(r) = theme.font {
        h = hash_mix(h, 1 | ((r.idx as u64) << 8) | ((f32_hash_bits(r.tint) as u64) << 16));
    } else {
        h = hash_mix(h, 0);
    }
    if let Some(r) = theme.fill {
        h = hash_mix(h, 1 | ((r.idx as u64) << 8) | ((f32_hash_bits(r.tint) as u64) << 16));
    } else {
        h = hash_mix(h, 0);
    }
    if let Some(p) = pattern {
        h = hash_bytes(h, p.kind.as_bytes());
        let fg_bg: u64 = match p.fg {
            None => 0,
            Some([r, g, b]) => 1 | ((r as u64) << 8) | ((g as u64) << 16) | ((b as u64) << 24),
        } | match p.bg {
            None => 0,
            Some([r, g, b]) => {
                (1u64 << 32) | ((r as u64) << 40) | ((g as u64) << 48) | ((b as u64) << 56)
            }
        };
        h = hash_mix(h, fg_bg);
        let idx_word: u64 = p.fg_indexed.map_or(0, |i| 1 | ((i as u64) << 8))
            | p.bg_indexed.map_or(0, |i| (1u64 << 16) | ((i as u64) << 24));
        h = hash_mix(h, idx_word);
        if let Some((i, t)) = p.fg_theme {
            h = hash_mix(h, 1 | ((i as u64) << 8) | ((f32_hash_bits(t) as u64) << 16));
        } else {
            h = hash_mix(h, 0);
        }
        if let Some((i, t)) = p.bg_theme {
            h = hash_mix(h, 1 | ((i as u64) << 8) | ((f32_hash_bits(t) as u64) << 16));
        } else {
            h = hash_mix(h, 0);
        }
    } else {
        h = hash_mix(h, 0);
    }
    hash_finalize(h)
}

impl StyleTable {
    pub fn new() -> Self {
        let mut t = Self::default();
        t.intern(CellStyle::default_dark());
        t
    }

    #[inline]
    fn entry_matches(
        inner: &StyleTableInner,
        id: u16,
        style: &CellStyle,
        theme: crate::style_theme::XfTheme,
        pattern: Option<&crate::style_ext::FillPattern>,
        quote: bool,
    ) -> bool {
        let i = id as usize;
        inner.styles.get(i) == Some(style)
            && inner.themes.get(i).copied().unwrap_or_default() == theme
            && inner.patterns.get(i).and_then(|p| p.as_ref()) == pattern
            && inner.quotes.get(i).copied().unwrap_or(false) == quote
    }

    #[inline]
    fn lookup_by_hash(
        inner: &StyleTableInner,
        ek: u64,
        style: &CellStyle,
        theme: crate::style_theme::XfTheme,
        pattern: Option<&crate::style_ext::FillPattern>,
        quote: bool,
    ) -> Option<u16> {
        let bucket = inner.ext_index.get(&ek)?;
        for &id in bucket.as_slice() {
            if Self::entry_matches(inner, id, style, theme, pattern, quote) {
                return Some(id);
            }
        }
        None
    }

    pub(crate) fn find_style_with_ext(
        &self,
        style: &CellStyle,
        theme: crate::style_theme::XfTheme,
        pattern: Option<&crate::style_ext::FillPattern>,
        quote: bool,
    ) -> Option<u16> {
        let ek = ext_hash_of(style, theme, pattern, quote);
        Self::lookup_by_hash(&self.0, ek, style, theme, pattern, quote)
    }

    /// 计算样式条目的完整 4 维等价哈希（含 `CellStyle`、主题色、图案填充、前导撇号），供工作簿瘦身去重。
    pub fn equivalence_hash(&self, id: u16) -> u64 {
        let i = id as usize;
        let style = self.get(id);
        let theme = self.0.themes.get(i).copied().unwrap_or_default();
        let pattern = self.0.patterns.get(i).and_then(|p| p.as_ref());
        let quote = self.0.quotes.get(i).copied().unwrap_or(false);
        ext_hash_of(style, theme, pattern, quote)
    }

    /// 判断两个样式 ID 在全部 4 维属性（`CellStyle`、`XfTheme`、`FillPattern`、`quotePrefix`）上是否严格等价。
    pub fn strictly_equivalent(&self, a: u16, b: u16) -> bool {
        if a == b {
            return true;
        }
        let (ia, ib) = (a as usize, b as usize);
        self.0.styles.get(ia) == self.0.styles.get(ib)
            && self.0.themes.get(ia).copied().unwrap_or_default()
                == self.0.themes.get(ib).copied().unwrap_or_default()
            && self.0.patterns.get(ia).and_then(|p| p.as_ref())
                == self.0.patterns.get(ib).and_then(|p| p.as_ref())
            && self.0.quotes.get(ia).copied().unwrap_or(false)
                == self.0.quotes.get(ib).copied().unwrap_or(false)
    }

    pub fn intern(&mut self, s: CellStyle) -> u16 {
        self.intern_with_ext(s, crate::style_theme::XfTheme::default(), None, false)
    }

    /// Map a sparse style from a snapshot without losing its theme, pattern or
    /// quote prefix. The explicit default remains a clear in the target table.
    pub fn import_sparse_style(&mut self, source: &Self, id: u16) -> u16 {
        if id == 0 || self.ptr_eq(source) {
            return id;
        }
        self.intern_with_ext(
            source.get(id).clone(),
            source.theme_of(id),
            source.pattern_of(id).cloned(),
            source.quote_of(id),
        )
    }

    /// Compare before and after a group of style edits, before committing it.
    pub fn allocation_failures(&self) -> u64 {
        self.0.allocation_failures
    }

    /// 完整保留扩展元数据（主题色、图案填充、quotePrefix）的样式驻留。
    pub fn intern_with_ext(
        &mut self,
        s: CellStyle,
        theme: crate::style_theme::XfTheme,
        pattern: Option<crate::style_ext::FillPattern>,
        quote: bool,
    ) -> u16 {
        self.try_intern_with_ext(s, theme, pattern, quote)
            .unwrap_or(0)
    }

    pub fn try_intern_with_ext(
        &mut self,
        mut s: CellStyle,
        theme: crate::style_theme::XfTheme,
        pattern: Option<crate::style_ext::FillPattern>,
        quote: bool,
    ) -> Option<u16> {
        if s.fill_pattern.is_some_and(|p| p.kind == 0) {
            s.fill_pattern = None;
        }
        let ek = ext_hash_of(&s, theme, pattern.as_ref(), quote);
        if let Some(id) = Self::lookup_by_hash(&self.0, ek, &s, theme, pattern.as_ref(), quote) {
            return Some(id);
        }
        let inner = std::sync::Arc::make_mut(&mut self.0);
        // 保留 u16::MAX (65535) 作为流式加载器 AtomicU16 未初始化哨兵，避免 id 回绕污染索引
        if inner.styles.len() >= u16::MAX as usize {
            inner.allocation_failures = inner.allocation_failures.wrapping_add(1);
            return None;
        }
        let id = inner.styles.len() as u16;
        inner.styles.push(s);
        inner.themes.push(theme);
        inner.patterns.push(pattern);
        inner.quotes.push(quote);
        insert_bucket(&mut inner.ext_index, ek, id);
        Some(id)
    }

    /// 基于已有样式 ID 派生修改后的新样式：凡未改动的颜色/填充/前导撇号，自动继承原主题色、图案与 quotePrefix。
    pub fn intern_derived(&mut self, base_id: u16, s: CellStyle) -> u16 {
        self.try_intern_derived(base_id, s).unwrap_or(base_id)
    }

    /// 完整样式命中仍可复用。表满且无法新建时明确返回 None。
    pub fn try_intern_derived(&mut self, base_id: u16, mut s: CellStyle) -> Option<u16> {
        let clear_pattern = s.fill_pattern.is_some_and(|p| p.kind == 0);
        if clear_pattern {
            s.fill_pattern = None;
        }
        let base = self.get(base_id).clone();
        if s == base
            && (!clear_pattern
                || (self.pattern_of(base_id).is_none() && self.theme_of(base_id).fill.is_none()))
        {
            return Some(base_id);
        }
        let mut theme = self.theme_of(base_id);
        if s.color != base.color {
            theme.font = None;
        }
        let changed = clear_pattern || s.fill != base.fill || s.fill_pattern != base.fill_pattern;
        let pattern = if !changed {
            self.pattern_of(base_id).cloned()
        } else if self.pattern_of(base_id).is_some() || theme.fill.is_some() {
            // The dialog edits the RGB projection. Retain raw OOXML references
            // independently for every unchanged layer, including mixed selections.
            let edit = crate::style_ext::FillEdit {
                background: (s.fill != base.fill).then_some(s.fill),
                kind: (clear_pattern || s.fill_pattern.map(|p| p.kind) != base.fill_pattern.map(|p| p.kind))
                    .then(|| s.fill_pattern.map_or(0, |p| p.kind)),
                foreground: s.fill_pattern.filter(|p| Some(p.fg) != base.fill_pattern.map(|b| b.fg)).map(|p| p.fg),
            };
            let pattern = self.apply_fill_edit(base_id, &mut s, edit);
            theme.fill = pattern.as_ref().and_then(|p| p.fg_theme)
                .map(|(idx, tint)| crate::style_theme::ThemeRef { idx, tint });
            pattern
        } else {
            None
        };
        let quote = self.quote_of(base_id);
        self.try_intern_with_ext(s, theme, pattern, quote)
    }

    pub(crate) fn set_implicit_display_font(&mut self, xf: &CellStyle) {
        if xf.font.is_empty() && xf.size == 11.0 {
            return;
        }
        let mut style = CellStyle::default_dark();
        style.font.clone_from(&xf.font);
        if xf.size.is_finite() && xf.size > 0.0 {
            style.size = xf.size;
        }
        std::sync::Arc::make_mut(&mut self.0).implicit_display = Some(Box::new(style));
    }

    /// Read only for grid painting, editor typography, printing and AutoFit.
    /// Style edits and serialization always use the original value from get().
    #[inline]
    pub fn for_display(&self, id: u16) -> &CellStyle {
        if id == 0 && let Some(style) = &self.0.implicit_display {
            return style;
        }
        self.get(id)
    }

    pub(crate) fn set_fill_palette(&mut self, theme: &[[u8; 3]], indexed: [[u8; 3]; 64]) {
        std::sync::Arc::make_mut(&mut self.0).fill_palette = Some(Box::new(FillPalette {
            theme: theme.to_vec(),
            indexed,
        }));
    }

    fn fill_rgb(
        &self,
        rgb: Option<[u8; 3]>,
        theme: Option<(u8, f32)>,
        indexed: Option<u8>,
    ) -> Option<[u8; 3]> {
        use crate::style_theme::{DEFAULT_INDEXED_PALETTE, DEFAULT_THEME_PALETTE, scheme_index, tint_rgb};
        let palette = self.0.fill_palette.as_deref();
        if let Some((idx, tint)) = theme {
            let colors = palette.map_or(DEFAULT_THEME_PALETTE.as_slice(), |p| p.theme.as_slice());
            return colors.get(scheme_index(idx)).map(|&c| tint_rgb(c, tint)).or(rgb);
        }
        if let Some(i) = indexed {
            let colors = palette.map_or(&DEFAULT_INDEXED_PALETTE, |p| &p.indexed);
            return colors.get(i as usize).copied().or(rgb);
        }
        rgb
    }

    /// Project a non-solid OOXML fill for style-only snapshots and peers that
    /// receive CellStyle without the source workbook's parallel metadata.
    pub(crate) fn project_pattern(&self, s: &mut CellStyle, p: &crate::style_ext::FillPattern) {
        use crate::style_ext::SimpleFillPattern;
        let kind = SimpleFillPattern::from_ooxml_name(&p.kind);
        if kind != 0 {
            s.fill = self.fill_rgb(p.bg, p.bg_theme, p.bg_indexed);
            s.fill_pattern = Some(SimpleFillPattern {
                kind,
                fg: self.fill_rgb(p.fg, p.fg_theme, p.fg_indexed).unwrap_or([0; 3]),
            });
        }
    }

    /// Resolve a display copy only. Writers must keep using the original OOXML references.
    pub fn display_pattern_of(&self, id: u16) -> Option<std::borrow::Cow<'_, crate::style_ext::FillPattern>> {
        let mut p = self.effective_pattern_of(id)?;
        if p.fg_theme.is_some() || p.fg_indexed.is_some() {
            p.to_mut().fg = self.fill_rgb(p.fg, p.fg_theme, p.fg_indexed);
        }
        if p.bg_theme.is_some() || p.bg_indexed.is_some() {
            p.to_mut().bg = self.fill_rgb(p.bg, p.bg_theme, p.bg_indexed);
        }
        Some(p)
    }

    /// Merge individual controls with this cell's own fill. OOXML solid fills store
    /// their only color in fgColor, whereas patterned fills use bgColor for the base.
    fn apply_fill_edit(
        &self,
        id: u16,
        s: &mut CellStyle,
        edit: crate::style_ext::FillEdit,
    ) -> Option<crate::style_ext::FillPattern> {
        use crate::style_ext::{FillPattern, SimpleFillPattern};
        let old = self.effective_pattern_of(id);
        let was_patterned = old.as_deref().is_some_and(|p| !matches!(p.kind.as_str(), "" | "solid" | "none"));
        let mut p = if was_patterned {
            old.unwrap().into_owned()
        } else {
            let mut p = FillPattern::default();
            if let Some(solid) = old.as_deref().filter(|p| p.kind == "solid") {
                p.bg = solid.fg;
                p.bg_theme = solid.fg_theme;
                p.bg_indexed = solid.fg_indexed;
            } else if let Some(t) = self.theme_of(id).fill {
                p.bg_theme = Some((t.idx, t.tint));
            } else {
                p.bg = s.fill;
            }
            p.fg = Some([0, 0, 0]);
            p
        };
        if let Some(bg) = edit.background {
            p.bg = bg;
            p.bg_theme = None;
            p.bg_indexed = None;
        }
        if let Some(kind) = edit.kind {
            p.kind = SimpleFillPattern { kind, fg: [0; 3] }.ooxml_name().into();
        }
        s.fill = self.fill_rgb(p.bg, p.bg_theme, p.bg_indexed);
        if matches!(p.kind.as_str(), "" | "none" | "solid") {
            s.fill_pattern = None;
            return (p.bg_theme.is_some() || p.bg_indexed.is_some()).then(|| FillPattern {
                kind: "solid".into(),
                fg: p.bg,
                fg_theme: p.bg_theme,
                fg_indexed: p.bg_indexed,
                ..Default::default()
            });
        }
        if let Some(fg) = edit.foreground {
            p.fg = Some(fg);
            p.fg_theme = None;
            p.fg_indexed = None;
        }
        self.project_pattern(s, &p);
        // The compact RGB projection also travels over the existing style wire.
        // Retain a parallel entry whenever that projection would lose information.
        (s.fill_pattern.is_none() || p.fg.is_none() || p.bg_theme.is_some() || p.bg_indexed.is_some()
            || p.fg_theme.is_some() || p.fg_indexed.is_some()).then_some(p)
    }

    /// 将另一工作簿的样式 ID（含主题色、图案填充、quotePrefix）迁移驻留到本样式表。
    pub fn copy_from(&mut self, other: &StyleTable, sid: u16) -> u16 {
        if sid == 0 {
            return 0;
        }
        let s = other.get(sid).clone();
        let theme = other.theme_of(sid);
        let pattern = other.pattern_of(sid).cloned();
        let quote = other.quote_of(sid);
        self.intern_with_ext(s, theme, pattern, quote)
    }

    /// 记录样式号的主题色引用（不参与去重键：主题不同的两格颜色已由解析结果区分）
    pub fn set_theme(&mut self, id: u16, t: crate::style_theme::XfTheme) {
        let i = id as usize;
        if i >= self.0.styles.len() || self.0.themes.get(i).copied() == Some(t) {
            return;
        }
        let inner = std::sync::Arc::make_mut(&mut self.0);
        let old_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        remove_bucket(&mut inner.ext_index, old_ek, id);
        inner.themes[i] = t;
        let new_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        insert_bucket(&mut inner.ext_index, new_ek, id);
        inner.record_in_place_mutation(i);
    }

    pub fn theme_of(&self, id: u16) -> crate::style_theme::XfTheme {
        self.0.themes.get(id as usize).copied().unwrap_or_default()
    }

    pub fn set_pattern(&mut self, id: u16, p: crate::style_ext::FillPattern) {
        let i = id as usize;
        if i >= self.0.styles.len()
            || self.0.patterns.get(i).and_then(|x| x.as_ref()) == Some(&p)
        {
            return;
        }
        let inner = std::sync::Arc::make_mut(&mut self.0);
        let old_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        remove_bucket(&mut inner.ext_index, old_ek, id);
        inner.patterns[i] = Some(p);
        let new_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        insert_bucket(&mut inner.ext_index, new_ek, id);
        inner.record_in_place_mutation(i);
    }

    pub fn pattern_of(&self, id: u16) -> Option<&crate::style_ext::FillPattern> {
        self.0.patterns.get(id as usize).and_then(|p| p.as_ref())
    }

    /// 统一的生效图案填充视图：优先返回平行表中的无损外部图案（保留主题色/索引色），
    /// 否则将用户在 `CellStyle.fill_pattern` 中设置的图案转换为 `FillPattern`。
    pub fn effective_pattern_of(&self, id: u16) -> Option<std::borrow::Cow<'_, crate::style_ext::FillPattern>> {
        if let Some(p) = self.pattern_of(id) {
            return Some(std::borrow::Cow::Borrowed(p));
        }
        let st = self.0.styles.get(id as usize)?;
        st.fill_pattern
            .filter(|fp| fp.kind != 0)
            .map(|fp| std::borrow::Cow::Owned(fp.to_fill_pattern(st.fill)))
    }

    pub fn set_diag(&mut self, id: u16, d: crate::style_ext::DiagBorder) {
        let i = id as usize;
        if i >= self.0.styles.len() || self.0.styles[i].diagonal.as_ref() == Some(&d) {
            return;
        }
        let inner = std::sync::Arc::make_mut(&mut self.0);
        let old_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        remove_bucket(&mut inner.ext_index, old_ek, id);
        inner.styles[i].diagonal = Some(d);
        let new_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        insert_bucket(&mut inner.ext_index, new_ek, id);
        inner.record_in_place_mutation(i);
    }

    /// Intern a style with explicit `quotePrefix` flag without mutating shared unquoted styles.
    /// `base` 只换数字格式后的样式。样式表已满、登记不了时返回错误。
    pub fn derive_format(&mut self, base: u16, format: &str) -> Result<u16, String> {
        let mut style = self.get(base).clone();
        style.format = format.to_owned();
        let id = self.intern_derived(base, style.clone());
        if self.get(id) != &style
            || self.quote_of(id) != self.quote_of(base)
            || self.theme_of(id) != self.theme_of(base)
            || self.pattern_of(id) != self.pattern_of(base)
        {
            return Err("单元格格式数量已达上限，未写入数据".into());
        }
        Ok(id)
    }

    pub fn intern_with_quote(&mut self, s: CellStyle, quote: bool) -> u16 {
        self.intern_with_ext(s, crate::style_theme::XfTheme::default(), None, quote)
    }

    pub fn set_quote(&mut self, id: u16, q: bool) {
        let i = id as usize;
        if i >= self.0.styles.len() || self.0.quotes.get(i).copied() == Some(q) {
            return;
        }
        let inner = std::sync::Arc::make_mut(&mut self.0);
        let old_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        remove_bucket(&mut inner.ext_index, old_ek, id);
        inner.quotes[i] = q;
        let new_ek = ext_hash_of(
            &inner.styles[i],
            inner.themes[i],
            inner.patterns[i].as_ref(),
            inner.quotes[i],
        );
        insert_bucket(&mut inner.ext_index, new_ek, id);
        inner.record_in_place_mutation(i);
    }

    /// Whether two styles format a cell alike, ignoring the locked and hidden flags that a
    /// protected destination always keeps.
    pub fn same_except_protection(&self, a: u16, b: u16) -> bool {
        a == b || (self.quote_of(a) == self.quote_of(b) && {
            let (x, y) = (self.get(a), self.get(b));
            let mut y = y.clone();
            (y.locked, y.hidden) = (x.locked, x.hidden);
            *x == y
        })
    }

    pub fn quote_of(&self, id: u16) -> bool {
        self.0.quotes.get(id as usize).copied().unwrap_or(false)
    }

    pub fn diag_of(&self, id: u16) -> Option<&crate::style_ext::DiagBorder> {
        self.0.styles.get(id as usize)?.diagonal.as_ref()
    }

    pub fn get(&self, id: u16) -> &CellStyle {
        self.0.styles.get(id as usize).unwrap_or_else(|| &self.0.styles[0])
    }

    pub fn len(&self) -> usize {
        self.0.styles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.styles.is_empty()
    }
}

/// 把值按 Excel 格式代码显示（支持最多四段：正;负;零;文本）
/// 按指定工作簿的日期体系格式化（1904 的序列跟 1900 差 1462 天）
pub fn format_value_in(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    fmt: &str,
) -> String {
    crate::formula::with_date_system(sys, || format_value(v, fmt))
}

/// 面向用户界面的统一单元格展示格式化入口（按单元格样式与工作簿日期体系格式化）。
/// 弹窗、标签、预览、搜索结果、监视窗口、切片器标题等所有面向用户展示的场景都应调用本函数
/// 或 `Workbook::display_cell`，禁止对可能含日期/数字格式的单元格裸调 `Value::display()`。
pub fn format_cell_display(
    sheet: &crate::model::Sheet,
    styles: &StyleTable,
    sys: crate::model::DateSystem,
    row: u32,
    col: u32,
) -> String {
    let v = sheet.value_ref(row, col);
    if matches!(v.as_ref(), crate::model::Value::Empty) {
        return String::new();
    }
    let fmt = &styles.get(sheet.style_of(row, col)).format;
    format_value_in(sys, v.as_ref(), fmt)
}

/// 已知单元格值与样式索引时的统一 UI 展示格式化入口（避免热循环重复查表）。
pub fn format_cell_value_display(
    v: &crate::model::Value,
    style_id: u16,
    styles: &StyleTable,
    sys: crate::model::DateSystem,
) -> String {
    if matches!(v, crate::model::Value::Empty) {
        return String::new();
    }
    let fmt = &styles.get(style_id).format;
    format_value_in(sys, v, fmt)
}

/// Format a value for the Excel `TEXT(value, format_text)` worksheet function.
///
/// Contract (distinct from cell-display `format_value_in`):
/// - Empty `fmt` (`""`) yields `Ok("")` for numbers, blanks, and text (never `General`).
/// - Built-in short-date patterns (e.g. `mm-dd-yy`) are kept literal without OS locale rewriting.
/// - `Value::Empty` formats as `0.0`; `Value::Bool` ignores `fmt` and yields `"TRUE"` / `"FALSE"`.
/// - Numeric `Value::Text` (including Excel-formatted numbers like `"1,234.56"`, `"12.5%"`,
///   `"(123.45)"`, `"$1,234.56"`) is coerced to `f64`. Numbers formatted against a `@`-only
///   text section render as `General` rather than substituting into `@`.
/// - Negative date serials in the 1900 date system (or unrenderable date serials) return `Err(())`
///   so `TEXT()` returns `#VALUE!` instead of cell-display `"###"`.
pub fn format_for_text_fn(
    val: &crate::model::Value,
    fmt: &str,
    date1904: bool,
) -> Result<String, ()> {
    let sys = if date1904 {
        crate::model::DateSystem::D1904
    } else {
        crate::model::DateSystem::D1900
    };
    crate::formula::with_date_system(sys, || format_value_core(val, fmt, false, true, None))
}

/// 按字面格式串格式化（供 `TEXT()` 使用，不把 `mm-dd-yy` 改写成本机区域短日期）。
pub fn format_value_literal_in(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    fmt: &str,
) -> String {
    format_for_text_fn(v, fmt, sys.is_1904()).unwrap_or_else(|()| "###".to_string())
}

/// Fast stack-allocated ASCII integer formatter into `[u8; 24]`.
#[inline]
pub(crate) fn format_i64_into(v: i64, buf: &mut [u8; 24]) -> &str {
    if v == 0 {
        buf[23] = b'0';
        return "0";
    }
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    let mut pos = 24usize;
    while u > 0 {
        pos -= 1;
        buf[pos] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    // SAFETY: only ASCII digits and '-' written into `buf[pos..24]`.
    unsafe { std::str::from_utf8_unchecked(&buf[pos..24]) }
}

/// Excel / WPS「常规」在列宽放不下时的显示规则（实测 Excel 16.0）：
/// 整数 11 位以内原样、12 位起科学计数；小数最多保留 15 位有效数字并按可用宽度
/// 自动四舍五入、去掉尾零（不会在宽列输出 15 位之后的二进制浮点噪声）；
/// 有效位不足 3 位时改科学计数（极窄列若科学计数本身放不下且能显示 `0.x` 则优先定点数）；
/// 科学计数尾零同样去掉。
pub fn general_display(n: f64, cap: usize) -> String {
    use std::fmt::Write;
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return n.to_string();
    }
    let cap = cap.max(1);
    let neg = n < 0.0;
    let a = crate::formula::functions::round_sig15(n.abs());
    if a == 0.0 {
        return "0".into();
    }
    let avail = cap.saturating_sub(usize::from(neg));

    // Fast stack path for exact integers up to 11 digits (covers >80% of IDs/counts/amounts).
    if a.fract() == 0.0 && a < 1e11 {
        let mut ibuf = [0u8; 24];
        let digits = format_i64_into(a as i64, &mut ibuf);
        if digits.len() <= 11.min(avail) {
            if neg {
                let mut out = String::with_capacity(digits.len() + 1);
                out.push('-');
                out.push_str(digits);
                return out;
            }
            return digits.to_owned();
        }
    }

    // 用 15 位有效数字定指数，避免 log10 在 1eN 边界上的浮点误差（栈缓冲零堆分配）
    let mut sci_buf = StackFmt::<48>::new();
    let _ = write!(sci_buf, "{a:.14e}");
    let sci = sci_buf.as_str();
    let (_, exp_s) = sci.split_once('e').unwrap_or((sci, "0"));
    let exp: i32 = exp_s.parse().unwrap_or(0);
    let exp_chars = if exp.abs() >= 100 { 5 } else { 4 }; // E+11 / E+100
    // 列够宽时 Excel 的 11 字符上限只算数字主体，负号另占一格；
    // 窄列（默认 8.43）则连负号一起算进总宽。
    let sci_avail = if neg && cap < 11 {
        cap.saturating_sub(1)
    } else {
        cap
    };
    let mut out_buf = StackFmt::<64>::new();
    if neg {
        let _ = out_buf.write_str("-");
    }
    let body_start = out_buf.len;

    if exp >= 0 {
        let int_digits = exp as usize + 1;
        if int_digits <= 11.min(avail) {
            if a.fract() == 0.0 {
                if write!(out_buf, "{a:.0}").is_err() {
                    let mut fb = format!("{a:.0}");
                    if neg {
                        fb.insert(0, '-');
                    }
                    return fb;
                }
            } else {
                // 限制总有效数字 <= 15（Excel/WPS 精度上限），避免宽列出现二进制浮点尾噪
                let max_sig_dec = 15usize.saturating_sub(int_digits);
                let decimals = avail.saturating_sub(int_digits + 1).min(max_sig_dec);
                if write!(out_buf, "{a:.decimals$}").is_err() {
                    let mut fb = trim_zeros(format!("{a:.decimals$}"));
                    if fb.is_empty() {
                        fb = "0".into();
                    }
                    if neg && fb != "0" {
                        fb.insert(0, '-');
                    }
                    return fb;
                }
                out_buf.trim_decimal_zeros_from(body_start);
                if out_buf.len == body_start {
                    let _ = out_buf.write_str("0");
                }
                // 四舍五入进位导致整数位数超出可用宽度（如 99999.6 在 cap=5 进位成 100000）：
                // 若科学计数更短则切换科学计数。
                if out_buf.len - body_start > avail && sci_avail >= 1 + exp_chars {
                    out_buf.len = body_start;
                    let sci_dec = sci_avail.saturating_sub(1 + 1 + exp_chars).min(5);
                    write_sci_into(&mut out_buf, a, exp, sci_dec);
                }
            }
        } else {
            let decimals = sci_avail.saturating_sub(1 + 1 + exp_chars).min(5);
            write_sci_into(&mut out_buf, a, exp, decimals);
        }
    } else {
        // Use the actual fixed-point budget before choosing between decimal and
        // scientific notation. A wider column must never round 1E-16 to zero.
        let decimals_avail = avail.saturating_sub(2).min(15);
        let leading = (-exp - 1) as usize;
        // 固定小数至少能写出 3 位有效数字，否则 Excel 改科学计数；
        // 极窄列（连最短科学计数 1E-01 都放不下）若能显示 `0.x` 则优先保留定点数。
        let narrow_fixed_ok =
            leading == 0 && decimals_avail >= 1 && sci_avail < 1 + exp_chars;
        if leading + 3 <= decimals_avail || narrow_fixed_ok {
            let decimals = decimals_avail;
            let _ = write!(out_buf, "{a:.decimals$}");
            out_buf.trim_decimal_zeros_from(body_start);
            if out_buf.len == body_start {
                let _ = out_buf.write_str("0");
            }
        } else {
            let decimals = sci_avail.saturating_sub(1 + 1 + exp_chars).min(5);
            write_sci_into(&mut out_buf, a, exp, decimals);
        }
    }
    if out_buf.as_str() == "-0" {
        return "0".into();
    }
    out_buf.as_str().to_owned()
}

fn trim_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

#[inline]
fn write_sci_into<const N: usize>(out: &mut StackFmt<N>, a: f64, mut exp: i32, decimals: usize) {
    use std::fmt::Write;
    let mut m_buf = StackFmt::<32>::new();
    // powi(-309) can underflow while computing the reciprocal of 10^309.
    let mant = if exp < -308 {
        (a * 1e300) / 10f64.powi(exp + 300)
    } else {
        a / 10f64.powi(exp)
    };
    let _ = write!(m_buf, "{mant:.decimals$}");
    m_buf.trim_decimal_zeros_from(0);
    // 9.999…E+10 四舍五入后会变成 10 -> 1E+11，指数要进位
    if m_buf.as_str().starts_with("10") {
        exp += 1;
        m_buf.len = 0;
        let _ = m_buf.write_str("1");
    }
    let _ = write!(
        out,
        "{}E{}{:02}",
        m_buf.as_str(),
        if exp < 0 { '-' } else { '+' },
        exp.abs()
    );
}

/// 带列宽上限的通用入口：只有「常规」受 cap 影响，其他格式原样走 format_value。
pub fn format_value_in_fit(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    fmt: &str,
    cap: usize,
) -> String {
    crate::formula::with_date_system(sys, || format_value_fit(v, fmt, cap))
}

#[inline]
pub fn is_general_format_code(s: &str) -> bool {
    s.eq_ignore_ascii_case("general") || s.eq_ignore_ascii_case("g/通用格式")
}

/// 判断给定格式串对数值 `n` 是否走「常规」自适应小数/科学计数渲染（含空格式、`General`、`G/通用格式` 及多段格式中命中的常规段）。
pub fn format_uses_general_for_number(fmt: &str, n: f64) -> bool {
    let trimmed = fmt.trim();
    if trimmed.is_empty() || is_general_format_code(trimmed) {
        return true;
    }
    if !trimmed.contains("General")
        && !trimmed.contains("general")
        && !trimmed.contains("通用格式")
        && !trimmed.contains('@')
    {
        return false;
    }
    let sections = format_sections(trimmed);
    let Some((sec, _, _)) = select_numeric_section(&sections, n) else {
        return true;
    };
    matches!(sec.kind, SectionKind::General)
        || (matches!(sec.kind, SectionKind::Fallback)
            && has_unquoted_at(&sec.raw)
            && !sec.renders_number())
}

pub fn format_value_fit(v: &crate::model::Value, fmt: &str, cap: usize) -> String {
    use crate::model::Value;
    let trimmed = fmt.trim();
    if trimmed.is_empty() || is_general_format_code(trimmed) {
        return match v {
            Value::Number(n) => general_display(*n, cap),
            other => other.display(),
        };
    }
    format_value_core(v, fmt, true, false, Some(cap)).unwrap_or_else(|()| "###".to_string())
}

// Rendered values vary by cell. The format sections, signs, date token programs,
// and literal parts of ordinary numeric patterns can be shared by all cells using that format.
#[derive(Clone, Copy, Debug)]
enum CondOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug)]
struct SectionCond {
    op: CondOp,
    val: f64,
}

impl SectionCond {
    fn matches(self, n: f64) -> bool {
        match self.op {
            CondOp::Eq => n == self.val,
            CondOp::Ne => n != self.val,
            CondOp::Lt => n < self.val,
            CondOp::Le => n <= self.val,
            CondOp::Gt => n > self.val,
            CondOp::Ge => n >= self.val,
        }
    }
}

const ACCOUNTING_SENTINEL: char = '\u{E000}';

fn find_accounting_star(raw: &str) -> Option<(usize, char, usize)> {
    let mut it = raw.char_indices().peekable();
    while let Some((idx, c)) = it.next() {
        match c {
            '"' => {
                for (_, c2) in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' => {
                let _ = it.next();
            }
            '[' => {
                for (_, c2) in it.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            '*' => {
                if let Some((_, rep)) = it.next() {
                    let after = idx + 1 + rep.len_utf8();
                    return Some((idx, rep, after));
                }
            }
            _ => {}
        }
    }
    None
}

struct FormatSection {
    raw: String,
    color: Option<[u8; 3]>,
    cond: Option<SectionCond>,
    has_neg_marker: bool,
    dbnum: Option<crate::dbnum::DbNumKind>,
    kind: SectionKind,
    /// Pre-compiled accounting-split section (replaces `*<rep>` with `"\u{E000}"`) so
    /// `format_accounting_split` never recompiles per cell per frame.
    accounting_split: Option<(char, Box<FormatSection>)>,
}

enum SectionKind {
    Hidden,
    General,
    Date(DateSection),
    DbNum {
        kind: crate::dbnum::DbNumKind,
        prefix: String,
        suffix: String,
    },
    Scientific {
        prefix: String,
        suffix: String,
        int_slots: usize,
        min_int: usize,
        variable_int: bool,
        dec_slots: Vec<char>,
        exp_digits: usize,
        plus: bool,
        scale: f64,
    },
    Mask(MaskSection),
    Number(NumberSection),
    Fallback,
}

impl FormatSection {
    fn renders_number(&self) -> bool {
        match &self.kind {
            SectionKind::Hidden => false,
            SectionKind::General
            | SectionKind::Date(_)
            | SectionKind::DbNum { .. }
            | SectionKind::Scientific { .. }
            | SectionKind::Mask(_)
            | SectionKind::Number(_) => true,
            SectionKind::Fallback => {
                let cleaned = strip_brackets(self.raw.trim());
                is_fraction_section(&cleaned)
            }
        }
    }

    fn compile(raw: String) -> Self {
        Self::compile_inner(raw, true)
    }

    fn compile_inner(raw: String, allow_accounting_split: bool) -> Self {
        let accounting_split = if allow_accounting_split && raw.contains('*') {
            find_accounting_star(&raw).map(|(spos, rep, after)| {
                let mut marked = String::with_capacity(raw.len() + 4);
                marked.push_str(&raw[..spos]);
                marked.push('"');
                marked.push(ACCOUNTING_SENTINEL);
                marked.push('"');
                marked.push_str(&raw[after..]);
                (rep, Box::new(Self::compile_inner(marked, false)))
            })
        } else {
            None
        };
        let color = section_color(&raw);
        let cond = section_cond(&raw);
        let trimmed = raw.trim();
        let dbnum = crate::dbnum::detect_dbnum(trimmed);
        let cleaned_for_neg = strip_brackets(trimmed);
        let has_neg_marker = section_has_neg_marker(trimmed);
        let kind = if raw.is_empty() {
            SectionKind::Hidden
        } else if is_date_format(trimmed) {
            SectionKind::Date(DateSection::compile(trimmed))
        } else if let Some(kind) = dbnum
            && matches!(kind, crate::dbnum::DbNumKind::Upper { rmb: true })
        {
            SectionKind::DbNum {
                kind,
                prefix: String::new(),
                suffix: String::new(),
            }
        } else if let Some(kind) = dbnum
            && let Some((prefix, suffix)) = dbnum_general_affixes(cleaned_for_neg.trim())
        {
            SectionKind::DbNum {
                kind,
                prefix,
                suffix,
            }
        } else if is_general_format_code(cleaned_for_neg.trim()) {
            SectionKind::General
        } else {
            let sec = cleaned_for_neg.trim();
            let pct = count_unquoted(sec, '%') as i32;
            let permille = count_unquoted(sec, '‰') as i32;
            let base_scale = 100f64.powi(pct) * 1000f64.powi(permille);
            if let Some(epos) = find_unquoted_exp(sec) {
                let before = &sec[..epos];
                let after = &sec[epos + 1..];
                if after.starts_with('+') || after.starts_with('-') {
                    let (prefix, int_slots, min_int, variable_int, dec_slots, scale_commas) =
                        if let Some((ns, ne)) = find_numeric_pattern_span(before) {
                            let pat = &before[ns..ne];
                            let pat_trim = pat.trim_end_matches(',');
                            let mut sc = (pat.len() - pat_trim.len()) as i32;
                            let (raw_i, dec_p) = pat_trim.split_once('.').unwrap_or((pat_trim, ""));
                            let int_trim = raw_i.trim_end_matches(',');
                            sc += (raw_i.len() - int_trim.len()) as i32;
                            let islots = int_trim
                                .chars()
                                .filter(|c| matches!(c, '0' | '#' | '?'))
                                .count()
                                .max(1);
                            let min_i = int_trim.chars().filter(|c| *c == '0').count();
                            let var_i = islots > 1
                                && int_trim.chars().any(|c| matches!(c, '#' | '?'));
                            let dslots: Vec<char> = dec_p
                                .chars()
                                .filter(|c| matches!(c, '0' | '#' | '?'))
                                .collect();
                            (render_literals(&before[..ns]), islots, min_i, var_i, dslots, sc)
                        } else {
                            (
                                String::new(),
                                1,
                                1,
                                false,
                                vec!['0'; decimals_in(before)],
                                0,
                            )
                        };
                    let after_sign = &after[1..];
                    let mut exp_digits = 0usize;
                    let mut exp_end = 1usize;
                    for (rel, ch) in after_sign.char_indices() {
                        if matches!(ch, '0' | '#' | '?') {
                            exp_digits += 1;
                            exp_end = 1 + rel + ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    let suffix = render_literals(&after[exp_end..]);
                    SectionKind::Scientific {
                        prefix,
                        suffix,
                        int_slots,
                        min_int,
                        variable_int,
                        dec_slots,
                        exp_digits: exp_digits.max(1),
                        plus: after.starts_with('+'),
                        scale: base_scale / 1000f64.powi(scale_commas),
                    }
                } else if is_fraction_section(sec) {
                    SectionKind::Fallback
                } else if let Some(mask) = MaskSection::from_pattern(sec, base_scale) {
                    SectionKind::Mask(mask)
                } else if let Some(num) = NumberSection::from_numeric_pattern(sec) {
                    SectionKind::Number(num)
                } else {
                    SectionKind::Fallback
                }
            } else if is_fraction_section(sec) {
                SectionKind::Fallback
            } else if let Some(mask) = MaskSection::from_pattern(sec, base_scale) {
                SectionKind::Mask(mask)
            } else if let Some(num) = NumberSection::from_numeric_pattern(sec) {
                SectionKind::Number(num)
            } else {
                SectionKind::Fallback
            }
        };
        Self {
            raw,
            color,
            cond,
            has_neg_marker,
            dbnum,
            kind,
            accounting_split,
        }
    }
}

/// If a `[DBNumN]` section (after bracket stripping) uses General / `G/通用格式` (or is bare `[DBNumN]`)
/// with optional literal prefix/suffix and no numeric placeholders (`0`/`#`/`?`/`%`/`‰`),
/// returns `Some((prefix, suffix))` so it renders with Chinese place-value General numerals.
/// Otherwise returns `None` so explicit numeric patterns (`0.00`, `0元`, `000000`, `#,##0.00`, ...)
/// compile normally and apply Excel's digit-by-digit `[DBNumN]` mapping.
fn dbnum_general_affixes(sec: &str) -> Option<(String, String)> {
    if sec.is_empty() {
        return Some((String::new(), String::new()));
    }
    if sec.eq_ignore_ascii_case("general") || sec.eq_ignore_ascii_case("g/通用格式") {
        return Some((String::new(), String::new()));
    }
    let mut it = sec.char_indices().peekable();
    let mut found: Option<(usize, usize)> = None;
    while let Some((idx, c)) = it.next() {
        match c {
            '"' => {
                for (_, c2) in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            '0' | '#' | '?' | '%' | '‰' => return None,
            _ if found.is_none() => {
                let rem = &sec[idx..];
                let kw_len = if rem
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.eq_ignore_ascii_case(&b'g'))
                    && rem[1..].starts_with("/通用格式")
                {
                    Some(1 + "/通用格式".len())
                } else if rem.len() >= 7
                    && rem.as_bytes()[..7].eq_ignore_ascii_case(b"general")
                    && !rem.as_bytes().get(7).is_some_and(u8::is_ascii_alphanumeric)
                {
                    Some(7)
                } else {
                    None
                };
                if let Some(len) = kw_len {
                    found = Some((idx, idx + len));
                    let end = idx + len;
                    while let Some(&(next_i, _)) = it.peek() {
                        if next_i < end {
                            it.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let (start, end) = found?;
    Some((render_literals(&sec[..start]), render_literals(&sec[end..])))
}

fn find_numeric_pattern_span(sec: &str) -> Option<(usize, usize)> {
    let mut it = sec.char_indices().peekable();
    let mut start = None;
    while let Some((idx, c)) = it.next() {
        match c {
            '"' => {
                for (_, c2) in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            '.' if matches!(it.peek(), Some(&(_, '0' | '#' | '?'))) => {
                start = Some(idx);
                break;
            }
            '0' | '#' | '?' => {
                start = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let start = start?;
    let mut end = sec.len();
    for (rel, c) in sec[start..].char_indices() {
        if !matches!(c, '0' | '#' | '?' | ',' | '.') {
            end = start + rel;
            break;
        }
    }
    Some((start, end))
}

fn find_unquoted_exp(sec: &str) -> Option<usize> {
    let mut it = sec.char_indices().peekable();
    while let Some((idx, c)) = it.next() {
        match c {
            '"' => {
                for (_, c2) in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            'E' | 'e' => {
                let after = &sec[idx + 1..];
                if after.starts_with('+') || after.starts_with('-') {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn count_unquoted(sec: &str, needle: char) -> usize {
    let mut n = 0usize;
    let mut it = sec.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                for c2 in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            x if x == needle => n += 1,
            _ => {}
        }
    }
    n
}

fn find_unquoted_char(sec: &str, needle: char) -> Option<usize> {
    let mut it = sec.char_indices().peekable();
    while let Some((idx, c)) = it.next() {
        match c {
            '"' => {
                for (_, c2) in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            '[' => {
                for (_, c2) in it.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            x if x == needle => return Some(idx),
            _ => {}
        }
    }
    None
}

/// Whether the section writes the sign of a negative number itself. A quoted or escaped sign does
/// that too when it stands before the digits, as in `[<0]\-0.00`.
fn section_has_neg_marker(sec: &str) -> bool {
    let mut before_digits = true;
    let mut it = sec.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                let text: String = it.by_ref().take_while(|&c2| c2 != '"').collect();
                let text = text.trim();
                if before_digits && (text.starts_with('-') || text.starts_with('(') && !text.contains(')')) {
                    return true;
                }
            }
            '\\' | '!' => {
                if matches!(it.next(), Some('-' | '(')) && before_digits {
                    return true;
                }
            }
            '_' | '*' => {
                let _ = it.next();
            }
            '[' => {
                for c2 in it.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            'E' | 'e' => {
                if matches!(it.peek(), Some(&('-' | '+'))) {
                    let _ = it.next();
                }
            }
            '-' | '(' => return true,
            '0' | '#' | '?' => before_digits = false,
            _ => {}
        }
    }
    false
}

fn section_has_unquoted_minus(sec: &str) -> bool {
    let mut it = sec.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                for c2 in it.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = it.next();
            }
            '[' => {
                for c2 in it.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            'E' | 'e' => {
                if matches!(it.peek(), Some(&('-' | '+'))) {
                    let _ = it.next();
                }
            }
            '-' => return true,
            _ => {}
        }
    }
    false
}

fn section_cond(sec: &str) -> Option<SectionCond> {
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2);
                }
                let t = buf.trim();
                let (op, rest) = if let Some(r) = t.strip_prefix(">=") {
                    (CondOp::Ge, r)
                } else if let Some(r) = t.strip_prefix("<=") {
                    (CondOp::Le, r)
                } else if let Some(r) = t.strip_prefix("<>") {
                    (CondOp::Ne, r)
                } else if let Some(r) = t.strip_prefix('>') {
                    (CondOp::Gt, r)
                } else if let Some(r) = t.strip_prefix('<') {
                    (CondOp::Lt, r)
                } else if let Some(r) = t.strip_prefix('=') {
                    (CondOp::Eq, r)
                } else {
                    continue;
                };
                if let Ok(val) = rest.trim().parse::<f64>()
                    && val.is_finite()
                {
                    return Some(SectionCond { op, val });
                }
            }
            _ => {}
        }
    }
    None
}

fn select_numeric_section(sections: &[FormatSection], n: f64) -> Option<(&FormatSection, f64, bool)> {
    let num_len = sections.len().min(3);
    let num_secs = &sections[..num_len];
    if num_secs.iter().any(|s| s.cond.is_some()) {
        for s in num_secs {
            if s.cond.map_or(true, |c| c.matches(n)) {
                let handles_sign = s.has_neg_marker
                    && (s.cond.is_none()
                        || matches!(
                            s.cond,
                            Some(SectionCond { op: CondOp::Lt | CondOp::Le | CondOp::Eq, val }) if val <= 0.0
                        ));
                let need_minus = n < 0.0 && s.renders_number() && !handles_sign;
                return Some((s, n.abs(), need_minus));
            }
        }
        return None;
    }
    if n < 0.0 {
        if sections.len() >= 2 {
            Some((&sections[1], -n, false))
        } else {
            Some((&sections[0], -n, sections[0].renders_number()))
        }
    } else if n == 0.0 && sections.len() >= 3 {
        Some((&sections[2], 0.0, false))
    } else {
        Some((&sections[0], n, false))
    }
}

enum MaskTok {
    Digit(char),
    Lit(String),
}

/// 掩码数字格式（如 `000-0000`、`0000 0000`、`000-00-0000`、`(000) 000-0000`、`0!.0,"万元"`、`0\.0,"万元"`、`#,##0!.0,"万元"`、`0!.00,,"亿元"`）：
/// 无未转义小数点且数字占位符被字面量分隔为多段时，按右对齐逐位填槽，超出部分挂到最左数字槽前；
/// 支持首段千分位分组（如 `#,##0!.0,"万元"`）以及紧跟末段数字之后的千位缩放逗号（每个 `,` 除以 1000，与 Excel/WPS 万元/亿元格式一致）。
struct MaskSection {
    tokens: Vec<MaskTok>,
    digit_count: usize,
    first_run_slots: usize,
    thousands: bool,
    has_zero: bool,
    scale: f64,
}

impl MaskSection {
    fn from_pattern(sec: &str, scale: f64) -> Option<Self> {
        let mut tokens: Vec<MaskTok> = Vec::new();
        let mut digit_count = 0usize;
        let mut first_run_slots = 0usize;
        let mut digit_runs = 0usize;
        let mut in_run = false;
        let mut thousands = false;
        let mut has_zero = false;
        let mut has_dot = false;
        let mut scale_commas = 0i32;
        let mut lit_buf = String::new();
        let flush_lit = |buf: &mut String, toks: &mut Vec<MaskTok>| {
            if !buf.is_empty() {
                toks.push(MaskTok::Lit(std::mem::take(buf)));
            }
        };
        let mut it = sec.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '"' => {
                    in_run = false;
                    for c2 in it.by_ref() {
                        if c2 == '"' {
                            break;
                        }
                        lit_buf.push(c2);
                    }
                }
                '\\' | '!' => {
                    in_run = false;
                    if let Some(c2) = it.next() {
                        lit_buf.push(c2);
                    }
                }
                '_' => {
                    in_run = false;
                    let _ = it.next();
                    lit_buf.push(' ');
                }
                '*' => {
                    in_run = false;
                    let _ = it.next();
                }
                '[' => {
                    in_run = false;
                    let mut buf = String::new();
                    for c2 in it.by_ref() {
                        if c2 == ']' {
                            break;
                        }
                        buf.push(c2);
                    }
                    if let Some(rest) = buf.strip_prefix('$') {
                        lit_buf.push_str(rest.split('-').next().unwrap_or(""));
                    }
                }
                '.' => {
                    has_dot = true;
                    break;
                }
                '0' | '#' | '?' => {
                    flush_lit(&mut lit_buf, &mut tokens);
                    if !in_run {
                        digit_runs += 1;
                        in_run = true;
                    }
                    if digit_runs == 1 {
                        first_run_slots += 1;
                    }
                    if c == '0' {
                        has_zero = true;
                    }
                    digit_count += 1;
                    tokens.push(MaskTok::Digit(c));
                }
                ',' if in_run => {
                    // 连续逗号若紧跟数字占位符：仅当位于首段整数占位符且为单个 `,` 时视为千分位分组
                    // （支持 `#,##0!.0,"万元"`、`#,##0\.0,"万元"`、`#,##0!.00,,"亿元"`）；
                    // 纯 `#,##0` / `#,##0,"千"` 仅有 1 段数字，末尾 `digit_runs < 2` 会回退给 NumberSection。
                    // 否则为 Excel/WPS 末尾千倍缩放逗号（如 `0!.0,"万"`、`0!.00,,"亿元"`）。
                    let mut commas = 1i32;
                    while matches!(it.peek(), Some(&',')) {
                        let _ = it.next();
                        commas += 1;
                    }
                    if matches!(it.peek(), Some(&('0' | '#' | '?'))) {
                        if digit_runs == 1 && commas == 1 {
                            thousands = true;
                        } else {
                            return None;
                        }
                    } else {
                        scale_commas += commas;
                        in_run = false;
                    }
                }
                '@' => {
                    in_run = false;
                }
                _ => {
                    in_run = false;
                    lit_buf.push(c);
                }
            }
        }
        if has_dot || digit_runs < 2 || digit_count == 0 {
            return None;
        }
        flush_lit(&mut lit_buf, &mut tokens);
        Some(Self {
            tokens,
            digit_count,
            first_run_slots,
            thousands,
            has_zero,
            scale: scale / 1000f64.powi(scale_commas),
        })
    }

    #[inline]
    fn scaled_rounded_abs(&self, val: f64) -> f64 {
        let scaled = (val * self.scale).abs();
        if scaled.is_finite() && scaled < 1e15 {
            crate::formula::functions::round_sig15(scaled).round()
        } else {
            scaled.round()
        }
    }

    #[inline]
    fn rounds_to_zero(&self, val: f64) -> bool {
        self.scaled_rounded_abs(val) == 0.0
    }

    fn render(&self, val: f64) -> String {
        let a = self.scaled_rounded_abs(val);
        let digits: Vec<char> = if a == 0.0 && !self.has_zero {
            Vec::new()
        } else {
            format!("{:.0}", a).chars().collect()
        };
        let n_slots = self.digit_count;
        let overflow = digits.len().saturating_sub(n_slots);
        let pad = n_slots.saturating_sub(digits.len());
        let mut out = String::with_capacity(self.tokens.len() + overflow + 8);
        let mut run1_buf = if self.thousands {
            String::with_capacity(self.first_run_slots + overflow + 4)
        } else {
            String::new()
        };
        let mut slot_idx = 0usize;
        for tok in &self.tokens {
            match tok {
                MaskTok::Lit(s) => out.push_str(s),
                MaskTok::Digit(kind) => {
                    let target = if self.thousands && slot_idx < self.first_run_slots {
                        &mut run1_buf
                    } else {
                        &mut out
                    };
                    if slot_idx == 0 && overflow > 0 {
                        for &ch in &digits[..overflow] {
                            target.push(ch);
                        }
                    }
                    if slot_idx < pad {
                        match kind {
                            '0' => target.push('0'),
                            '?' => target.push(' '),
                            _ => {}
                        }
                    } else {
                        let di = overflow + (slot_idx - pad);
                        if let Some(&ch) = digits.get(di) {
                            target.push(ch);
                        }
                    }
                    slot_idx += 1;
                    if self.thousands && slot_idx == self.first_run_slots && !run1_buf.is_empty() {
                        let lead_spaces = run1_buf.bytes().take_while(|&b| b == b' ').count();
                        out.push_str(&run1_buf[..lead_spaces]);
                        push_grouped_ascii(&mut out, &run1_buf[lead_spaces..]);
                    }
                }
            }
        }
        out
    }
}

struct NumberSection {
    prefix: String,
    suffix: String,
    scale: f64,
    dec: usize,
    dec_slots: Vec<char>,
    min_int: usize,
    q_int: usize,
    thousands: bool,
}

impl NumberSection {
    fn from_numeric_pattern(sec: &str) -> Option<Self> {
        let (start, end) = find_numeric_pattern_span(sec)?;
        let pattern = &sec[start..end];
        let pattern_trimmed = pattern.trim_end_matches(',');
        let mut scale_commas = (pattern.len() - pattern_trimmed.len()) as i32;
        let (raw_int, dec_part) = match pattern_trimmed.split_once('.') {
            Some((i, f)) => (i, f),
            None => (pattern_trimmed, ""),
        };
        let int_trimmed = raw_int.trim_end_matches(',');
        scale_commas += (raw_int.len() - int_trimmed.len()) as i32;
        let dec_slots: Vec<char> = dec_part
            .chars()
            .filter(|c| matches!(c, '0' | '#' | '?'))
            .collect();
        let dec = dec_slots.len();
        let min_int = int_trimmed.chars().filter(|c| *c == '0').count();
        let q_int = int_trimmed
            .chars()
            .filter(|c| matches!(c, '0' | '?'))
            .count();
        let thousands = int_trimmed.contains(',');
        let percent = count_unquoted(sec, '%') as i32;
        let permille = count_unquoted(sec, '‰') as i32;
        let scale = 100f64.powi(percent) * 1000f64.powi(permille) / 1000f64.powi(scale_commas);
        Some(Self {
            prefix: render_literals(&sec[..start]),
            suffix: render_literals(&sec[end..]),
            scale,
            dec,
            dec_slots,
            min_int,
            q_int,
            thousands,
        })
    }

    fn rounded_abs(&self, val: f64) -> f64 {
        let raw_a = (val * self.scale).abs();
        if self.dec <= 15 {
            let p = 10f64.powi(self.dec as i32);
            let scaled = raw_a * p;
            if scaled.is_finite() && scaled < 1e15 {
                crate::formula::functions::round_sig15(scaled).round() / p
            } else {
                raw_a
            }
        } else {
            raw_a
        }
    }

    fn render(&self, val: f64) -> String {
        use std::fmt::Write;
        let a = self.rounded_abs(val);
        let mut out = String::with_capacity(self.prefix.len() + self.suffix.len() + 24);
        out.push_str(&self.prefix);
        let mut stack = StackFmt::<64>::new();
        let owned;
        let raw = if a.is_finite() && a > 0.0 && a.log10().floor() + self.dec as f64 >= 15.0 {
            // Fixed-point rendering would expose the exact binary approximation
            // after the fifteenth significant decimal digit (e.g. a long ledger ID).
            owned = fixed_excel_digits(a, self.dec);
            &owned
        } else if write!(stack, "{:.*}", self.dec, a).is_ok() {
            stack.as_str()
        } else {
            owned = format!("{:.*}", self.dec, a);
            &owned
        };
        let (int_part, frac_part) = match raw.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (raw, None),
        };
        // 整数部分：若整数为 0 且无强制 '0' 槽（仅 '#'/'?' 或纯小数格式），隐藏 "0" 仅保留 '?' 空格
        if int_part == "0" && self.min_int == 0 {
            for _ in 0..self.q_int {
                out.push(' ');
            }
        } else {
            let zero_pad = self.min_int.saturating_sub(int_part.len());
            let int_with_zeros_len = int_part.len() + zero_pad;
            let space_pad = self.q_int.saturating_sub(int_with_zeros_len);
            for _ in 0..space_pad {
                out.push(' ');
            }
            if zero_pad > 0 {
                let mut padded = String::with_capacity(int_with_zeros_len);
                for _ in 0..zero_pad {
                    padded.push('0');
                }
                padded.push_str(int_part);
                if self.thousands {
                    push_grouped_ascii(&mut out, &padded);
                } else {
                    out.push_str(&padded);
                }
            } else if self.thousands {
                push_grouped_ascii(&mut out, int_part);
            } else {
                out.push_str(int_part);
            }
        }
        // 小数部分：精确按每个槽位类型处理 '0'（保留） / '#'（尾零省略） / '?'（尾零转空格对齐）
        if let Some(f) = frac_part {
            append_formatted_frac(&mut out, f, &self.dec_slots);
        }
        out.push_str(&self.suffix);
        out
    }
}

fn fixed_excel_digits(value: f64, decimals: usize) -> String {
    let scientific = format!("{value:.14e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let point = exponent.parse::<i32>().unwrap() + 1;
    let digits: Vec<u8> = mantissa.bytes().filter(u8::is_ascii_digit).collect();
    let digit_at = |index: i32| -> char {
        usize::try_from(index).ok().and_then(|i| digits.get(i)).copied().unwrap_or(b'0') as char
    };
    let mut out = String::new();
    if point <= 0 {
        out.push('0');
    } else {
        out.extend((0..point).map(digit_at));
    }
    if decimals > 0 {
        out.push('.');
        out.extend((0..decimals).map(|i| digit_at(point + i as i32)));
    }
    out
}

fn append_formatted_frac(out: &mut String, frac: &str, slots: &[char]) {
    if frac.is_empty() || slots.is_empty() {
        return;
    }
    let bytes = frac.as_bytes();
    let n = bytes.len().min(slots.len());
    // 找到最后一个显著位（非 '0' 或槽位为 '0'）
    let mut last_sig: Option<usize> = None;
    for i in (0..n).rev() {
        if bytes[i] != b'0' || slots[i] == '0' {
            last_sig = Some(i);
            break;
        }
    }
    let mut rendered = String::with_capacity(n);
    let mut any_digit = false;
    let mut any_space = false;
    for i in 0..n {
        if last_sig.is_some_and(|ls| i <= ls) {
            rendered.push(bytes[i] as char);
            any_digit = true;
        } else if slots[i] == '?' {
            rendered.push(' ');
            any_space = true;
        }
    }
    if any_digit {
        out.push('.');
        out.push_str(&rendered);
    } else if any_space {
        // 小数全为 '?' 空格时，小数点也用空格占位以对齐小数点列
        out.push(' ');
        out.push_str(&rendered);
    }
}

pub(crate) struct StackFmt<const N: usize> {
    pub(crate) buf: [u8; N],
    pub(crate) len: usize,
}

impl<const N: usize> StackFmt<N> {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: only valid UTF-8 chunks from `Write::write_str` are appended.
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }

    #[inline]
    pub(crate) fn trim_decimal_zeros_from(&mut self, start: usize) {
        if self.buf[start..self.len].contains(&b'.') {
            while self.len > start && self.buf[self.len - 1] == b'0' {
                self.len -= 1;
            }
            if self.len > start && self.buf[self.len - 1] == b'.' {
                self.len -= 1;
            }
        }
    }
}

impl<const N: usize> std::fmt::Write for StackFmt<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        if self.len + bytes.len() > N {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

#[inline]
fn push_grouped_ascii(out: &mut String, formatted: &str) {
    let (int_part, frac) = match formatted.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (formatted, None),
    };
    let ib = int_part.as_bytes();
    if ib.len() <= 3 || !ib.iter().all(|b| b.is_ascii_digit()) {
        out.push_str(int_part);
    } else {
        let first = ib.len() % 3;
        let mut pos = if first == 0 { 3 } else { first };
        out.push_str(&int_part[..pos]);
        while pos < ib.len() {
            out.push(',');
            out.push_str(&int_part[pos..pos + 3]);
            pos += 3;
        }
    }
    if let Some(f) = frac {
        out.push('.');
        out.push_str(f);
    }
}

/// Two-generation compiled format cache (2 × 512 = 1024 entries) plus a 1-slot MRU fast path
/// so repeated calls with the same format avoid hashing and >128 distinct formats never thrash.
#[derive(Default)]
struct FormatCache {
    last_key: String,
    last_val: Option<std::rc::Rc<[FormatSection]>>,
    hot: HashMap<String, std::rc::Rc<[FormatSection]>>,
    cold: HashMap<String, std::rc::Rc<[FormatSection]>>,
}

impl FormatCache {
    const GEN_CAP: usize = 512;

    fn get_or_compile(&mut self, fmt: &str) -> std::rc::Rc<[FormatSection]> {
        if let Some(ref hit) = self.last_val
            && self.last_key == fmt
        {
            return hit.clone();
        }
        if let Some(hit) = self.hot.get(fmt) {
            let hit = hit.clone();
            if fmt.len() <= 4096 {
                self.last_key.clear();
                self.last_key.push_str(fmt);
                self.last_val = Some(hit.clone());
            }
            return hit;
        }
        if let Some(hit) = self.cold.remove(fmt) {
            if self.hot.len() >= Self::GEN_CAP {
                self.cold = std::mem::take(&mut self.hot);
            }
            self.hot.insert(fmt.to_owned(), hit.clone());
            if fmt.len() <= 4096 {
                self.last_key.clear();
                self.last_key.push_str(fmt);
                self.last_val = Some(hit.clone());
            }
            return hit;
        }
        let sections: std::rc::Rc<[_]> = split_sections(fmt)
            .into_iter()
            .map(FormatSection::compile)
            .collect();
        if fmt.len() <= 4096 {
            if self.hot.len() >= Self::GEN_CAP {
                self.cold = std::mem::take(&mut self.hot);
            }
            self.hot.insert(fmt.to_owned(), sections.clone());
            self.last_key.clear();
            self.last_key.push_str(fmt);
            self.last_val = Some(sections.clone());
        }
        sections
    }
}

fn format_sections(fmt: &str) -> std::rc::Rc<[FormatSection]> {
    thread_local! {
        static CACHE: std::cell::RefCell<FormatCache> = Default::default();
    }
    CACHE.with(|cache| cache.borrow_mut().get_or_compile(fmt))
}

/// Numeric value consumed by dependent formulas in an Excel precision-as-displayed workbook.
pub fn displayed_precision(n: f64, fmt: &str) -> f64 {
    let n = crate::formula::functions::round_sig15(n);
    if n == 0.0 || !n.is_finite() || fmt.is_empty() || is_general_format_code(fmt.trim()) {
        return n;
    }
    let sections = format_sections(fmt);
    let Some((section, _, _)) = select_numeric_section(&sections, n) else { return n };
    let scale = match &section.kind {
        SectionKind::Number(f) => f.scale * 10f64.powf(f.dec as f64),
        SectionKind::Mask(f) => f.scale,
        SectionKind::Scientific { dec_slots, scale, .. } => {
            // Excel keeps one leading significant digit even with engineering-format slots.
            let exponent = (n.abs() * scale).log10().floor();
            scale * 10f64.powf(dec_slots.len() as f64 - exponent)
        }
        SectionKind::Fallback => {
            let raw = strip_brackets(&section.raw);
            let Some(denominator) = fraction_denominator(&raw) else {
                return n;
            };
            let (num, den) = fraction_parts(n.abs().fract(), denominator);
            let mag = n.abs().trunc() + (num as f64) / (den as f64);
            if mag == 0.0 {
                return 0.0;
            }
            let total = mag.copysign(n);
            return if total.is_finite() {
                crate::formula::functions::round_sig15(total)
            } else {
                n
            };
        }
        // Calendar/time displays, text, and General retain their underlying numeric values.
        _ => return n,
    };
    let scaled = n * scale;
    if !scaled.is_finite() || scale <= 0.0 || scaled.abs() >= 1e15 { return n; }
    let rounded = crate::formula::functions::round_sig15(scaled).round() / scale;
    if rounded.is_finite() { rounded } else { n }
}

fn has_unquoted_at(sec: &str) -> bool {
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            '@' => return true,
            _ => {}
        }
    }
    false
}

pub fn format_value(v: &crate::model::Value, fmt: &str) -> String {
    format_value_core(v, fmt, true, false, None).unwrap_or_else(|()| "###".to_string())
}

fn format_value_core(
    v: &crate::model::Value,
    fmt: &str,
    localize_short_date: bool,
    text_fn_mode: bool,
    general_cap: Option<usize>,
) -> Result<String, ()> {
    use crate::model::Value;
    if text_fn_mode {
        match v {
            Value::Error(_) => return Err(()),
            Value::Bool(b) => return Ok(if *b { "TRUE" } else { "FALSE" }.to_string()),
            _ => {}
        }
        if fmt.is_empty() {
            return Ok(String::new());
        }
        if is_general_format_code(fmt.trim()) {
            return Ok(match v {
                Value::Number(n) => text_general_number(*n),
                Value::Empty => "0".to_string(),
                Value::Text(t) => {
                    if let Some(n) = crate::formula::value::parse_excel_formatted_number(t) {
                        text_general_number(n)
                    } else {
                        t.to_string()
                    }
                }
                other => other.display(),
            });
        }
    } else if fmt.trim().is_empty() || is_general_format_code(fmt.trim()) {
        return Ok(match v {
            Value::Number(n) => general_display(*n, general_cap.unwrap_or(11)),
            other => other.display(),
        });
    }
    // Excel 的内建 14 号格式是「系统区域短日期」，不同机器显示不同；
    // 读盘时它被还原成 mm-dd-yy，这里按系统设置换成本机的写法（和 Excel 一致）。
    let localized = if localize_short_date {
        localize_builtin_date(fmt)
    } else {
        None
    };
    let fmt: &str = localized.as_deref().unwrap_or(fmt);
    let sections = format_sections(fmt);
    format_value_sections(v, &sections, text_fn_mode, general_cap)
}

fn format_value_sections(
    v: &crate::model::Value,
    sections: &[FormatSection],
    text_fn_mode: bool,
    general_cap: Option<usize>,
) -> Result<String, ()> {
    use crate::model::Value;
    let coerced: Option<Value> = if text_fn_mode {
        match v {
            Value::Empty => Some(Value::Number(0.0)),
            Value::Text(t) => crate::formula::value::parse_excel_formatted_number(t).map(Value::Number),
            _ => None,
        }
    } else {
        None
    };
    let eff_v = coerced.as_ref().unwrap_or(v);
    match eff_v {
        Value::Number(n) => {
            let Some((sec, val, need_minus)) = select_numeric_section(sections, *n) else {
                return Ok(if text_fn_mode {
                    text_general_number(*n)
                } else {
                    general_display(*n, general_cap.unwrap_or(11))
                });
            };
            if matches!(sec.kind, SectionKind::Fallback)
                && has_unquoted_at(&sec.raw)
                && !sec.renders_number()
            {
                return Ok(if text_fn_mode {
                    text_general_number(*n)
                } else {
                    general_display(*n, general_cap.unwrap_or(11))
                });
            }
            let mut need_minus = need_minus;
            let mut out = match &sec.kind {
                SectionKind::Hidden => String::new(),
                SectionKind::General => {
                    let signed = if need_minus { -val } else { val };
                    need_minus = false;
                    if text_fn_mode {
                        text_general_number(signed)
                    } else {
                        general_display(signed, general_cap.unwrap_or(11))
                    }
                }
                SectionKind::Date(date) => {
                    let sys = crate::formula::current_date_system();
                    if !sys.is_1904() && *n < 0.0 {
                        return if text_fn_mode {
                            Err(())
                        } else {
                            Ok("###".to_string())
                        };
                    }
                    if let Some(s) = date.render(sys, val) {
                        if s == "###" {
                            return if text_fn_mode { Err(()) } else { Ok(s) };
                        }
                        match sec.dbnum {
                            Some(kind) => crate::dbnum::map_digits_for_date(&s, kind),
                            None => s,
                        }
                    } else if text_fn_mode {
                        return Err(());
                    } else {
                        return Ok("###".to_string());
                    }
                }
                SectionKind::DbNum {
                    kind,
                    prefix,
                    suffix,
                } => {
                    let eff_val = if matches!(kind, crate::dbnum::DbNumKind::Upper { rmb: true }) {
                        let use_rmb_neg = need_minus
                            || (*n < 0.0 && section_has_unquoted_minus(&sec.raw));
                        need_minus = false;
                        if use_rmb_neg { -val } else { val }
                    } else {
                        val
                    };
                    let body = crate::dbnum::format_dbnum(eff_val, *kind, &sec.raw)
                        .unwrap_or_else(|| render_section_numeric(val, &sec.raw).0);
                    if prefix.is_empty() && suffix.is_empty() {
                        body
                    } else {
                        let mut s =
                            String::with_capacity(prefix.len() + body.len() + suffix.len());
                        s.push_str(prefix);
                        s.push_str(&body);
                        s.push_str(suffix);
                        s
                    }
                }
                SectionKind::Scientific {
                    prefix,
                    suffix,
                    int_slots,
                    min_int,
                    variable_int,
                    dec_slots,
                    exp_digits,
                    plus,
                    scale,
                } => {
                    let s = render_scientific_full(
                        val * *scale,
                        prefix,
                        suffix,
                        *int_slots,
                        *min_int,
                        *variable_int,
                        dec_slots,
                        *exp_digits,
                        *plus,
                    );
                    match sec.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Mask(mask) => {
                    if need_minus && mask.rounds_to_zero(val) {
                        need_minus = false;
                    }
                    let s = mask.render(val);
                    match sec.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Number(pattern) => {
                    if need_minus && pattern.rounded_abs(val) == 0.0 {
                        need_minus = false;
                    }
                    let s = pattern.render(val);
                    match sec.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Fallback => {
                    let (s, rounds_to_zero) = render_section_numeric(val, &sec.raw);
                    if need_minus && rounds_to_zero {
                        need_minus = false;
                    }
                    match sec.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
            };
            // Excel 单段格式对负数：先取绝对值套格式，再在最前面补一个负号
            // （`(#,##0.00)` → `-(1,234.50)`；`[Red]-#,##0.00` → `--987.65`）
            if need_minus && !out.is_empty() {
                if matches!(sec.dbnum, Some(crate::dbnum::DbNumKind::Upper { rmb: true })) {
                    if !out.starts_with('负') {
                        out.insert(0, '负');
                    }
                } else {
                    out.insert(0, '-');
                }
            }
            Ok(out)
        }
        Value::Text(t) => {
            // 文本优先用第 4 段；没有第 4 段时，第 1 段里有 @ 也照样套
            if sections.len() >= 4 {
                Ok(render_text_section(t, &sections[3].raw))
            } else if has_unquoted_at(&sections[0].raw) {
                Ok(render_text_section(t, &sections[0].raw))
            } else {
                Ok(t.to_string())
            }
        }
        _ => Ok(eff_v.display()),
    }
}

/// 内建短日期（14 号）在本机的写法；其它格式原样返回 None。
/// Excel 在中文/欧洲区域显示 29/11/2025，在美式区域显示 11-29-25——
/// 我们按系统的 LOCALE_SSHORTDATE 走，打开同一份文件才和 Excel 一致。
fn localize_builtin_date(fmt: &str) -> Option<std::rc::Rc<str>> {
    let t = fmt.trim();
    let is_short_date = t.eq_ignore_ascii_case("mm-dd-yy")
        || t.eq_ignore_ascii_case("m/d/yy")
        || t.eq_ignore_ascii_case("m-d-yy")
        || t.eq_ignore_ascii_case("mm-dd-yyyy");
    if !is_short_date {
        return None;
    }
    thread_local! {
        static SHORT_DATE: std::cell::RefCell<Option<(std::time::Instant, u32, std::rc::Rc<str>)>> =
            const { std::cell::RefCell::new(None) };
    }
    SHORT_DATE.with(|slot| {
        let mut cache = slot.borrow_mut();
        if let Some((checked, calls, pattern)) = &mut *cache {
            *calls = calls.wrapping_add(1);
            if (*calls & 4095) != 0 || checked.elapsed() < std::time::Duration::from_secs(1) {
                return Some(pattern.clone());
            }
        }
        let pattern: std::rc::Rc<str> = system_short_date().into();
        *cache = Some((std::time::Instant::now(), 1, pattern.clone()));
        Some(pattern)
    })
}

#[cfg(windows)]
fn system_short_date() -> String {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocaleInfoW(locale: u32, lctype: u32, buf: *mut u16, cch: i32) -> i32;
    }
    const LOCALE_USER_DEFAULT: u32 = 0x0400;
    const LOCALE_SSHORTDATE: u32 = 0x1F;
    let mut buf = [0u16; 80];
    let n = unsafe {
        GetLocaleInfoW(
            LOCALE_USER_DEFAULT,
            LOCALE_SSHORTDATE,
            buf.as_mut_ptr(),
            buf.len() as i32,
        )
    };
    if n > 1 {
        let s: std::ffi::OsString = std::ffi::OsString::from_wide(&buf[..(n as usize - 1)]);
        let s = s.to_string_lossy().to_lowercase();
        if !s.trim().is_empty() {
            return s;
        }
    }
    "yyyy-mm-dd".into()
}

#[cfg(not(windows))]
fn system_short_date() -> String {
    "yyyy-mm-dd".into()
}

fn format_accounting_split_sections(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    sections: &[FormatSection],
) -> Option<(String, char, String)> {
    use crate::model::Value;
    match v {
        Value::Number(n) => {
            let (sec, val, mut need_minus) = select_numeric_section(sections, *n)?;
            if matches!(sec.kind, SectionKind::Fallback)
                && has_unquoted_at(&sec.raw)
                && !sec.renders_number()
            {
                return None;
            }
            let (rep, compiled) = sec.accounting_split.as_ref()?;
            let mut rendered = match &compiled.kind {
                SectionKind::Hidden => String::new(),
                SectionKind::General => {
                    let signed = if need_minus { -val } else { val };
                    need_minus = false;
                    general_display(signed, 11)
                }
                SectionKind::Date(date) => {
                    if !sys.is_1904() && *n < 0.0 {
                        return None;
                    }
                    let s = date.render(sys, val)?;
                    if s == "###" {
                        return None;
                    }
                    match compiled.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_date(&s, kind),
                        None => s,
                    }
                }
                SectionKind::DbNum {
                    kind,
                    prefix,
                    suffix,
                } => {
                    let eff_val = if matches!(kind, crate::dbnum::DbNumKind::Upper { rmb: true }) {
                        let use_rmb_neg = need_minus
                            || (*n < 0.0 && section_has_unquoted_minus(&sec.raw));
                        need_minus = false;
                        if use_rmb_neg { -val } else { val }
                    } else {
                        val
                    };
                    let body = crate::dbnum::format_dbnum(eff_val, *kind, &compiled.raw)
                        .unwrap_or_else(|| render_section_numeric(val, &compiled.raw).0);
                    if prefix.is_empty() && suffix.is_empty() {
                        body
                    } else {
                        let mut s =
                            String::with_capacity(prefix.len() + body.len() + suffix.len());
                        s.push_str(prefix);
                        s.push_str(&body);
                        s.push_str(suffix);
                        s
                    }
                }
                SectionKind::Scientific {
                    prefix,
                    suffix,
                    int_slots,
                    min_int,
                    variable_int,
                    dec_slots,
                    exp_digits,
                    plus,
                    scale,
                } => {
                    let s = render_scientific_full(
                        val * *scale,
                        prefix,
                        suffix,
                        *int_slots,
                        *min_int,
                        *variable_int,
                        dec_slots,
                        *exp_digits,
                        *plus,
                    );
                    match compiled.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Mask(mask) => {
                    if need_minus && mask.rounds_to_zero(val) {
                        need_minus = false;
                    }
                    let s = mask.render(val);
                    match compiled.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Number(pattern) => {
                    if need_minus && pattern.rounded_abs(val) == 0.0 {
                        need_minus = false;
                    }
                    let s = pattern.render(val);
                    match compiled.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
                SectionKind::Fallback => {
                    let (s, rounds_to_zero) = render_section_numeric(val, &compiled.raw);
                    if need_minus && rounds_to_zero {
                        need_minus = false;
                    }
                    match compiled.dbnum {
                        Some(kind) => crate::dbnum::map_digits_for_number(&s, kind),
                        None => s,
                    }
                }
            };
            if rendered == "###" {
                return None;
            }
            if need_minus && !rendered.is_empty() {
                if matches!(compiled.dbnum, Some(crate::dbnum::DbNumKind::Upper { rmb: true })) {
                    if !rendered.starts_with('负') {
                        rendered.insert(0, '负');
                    }
                } else {
                    rendered.insert(0, '-');
                }
            }
            let (left, right) = rendered.split_once(ACCOUNTING_SENTINEL)?;
            Some((left.to_owned(), *rep, right.to_owned()))
        }
        Value::Text(t) => {
            let sec = if sections.len() >= 4 {
                &sections[3]
            } else if has_unquoted_at(&sections[0].raw) {
                &sections[0]
            } else {
                return None;
            };
            let (rep, compiled) = sec.accounting_split.as_ref()?;
            let rendered = render_text_section(t, &compiled.raw);
            let (left, right) = rendered.split_once(ACCOUNTING_SENTINEL)?;
            Some((left.to_owned(), *rep, right.to_owned()))
        }
        _ => None,
    }
}

/// 会计/重复字符格式（含未加引号的 `*<ch>`）拆分：
/// 返回 `(左段文本, 填充字符, 右段文本)`，供 GPU 网格与打印导出做左右贴边与中间平铺填充。
pub fn format_accounting_split(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    fmt: &str,
) -> Option<(String, char, String)> {
    if !fmt.contains('*') {
        return None;
    }
    let sections = format_sections(fmt);
    format_accounting_split_sections(sys, v, &sections)
}

/// Combined single-cache-lookup display formatter for `display::view_with_merge`:
/// computes `(display_text, section_color, accounting_split)` using at most ONE
/// `format_sections(fmt)` lookup per cell instead of three.
pub(crate) fn format_display_parts(
    sys: crate::model::DateSystem,
    v: &crate::model::Value,
    fmt: &str,
    cap: Option<usize>,
    need_accounting: bool,
) -> (String, Option<[u8; 3]>, Option<(String, char, String)>) {
    use crate::model::Value;
    if matches!(v, Value::Empty) {
        return (String::new(), None, None);
    }
    if fmt.is_empty() || fmt.eq_ignore_ascii_case("general") || fmt.trim().is_empty() {
        let text = match (v, cap) {
            (Value::Number(n), Some(c)) => general_display(*n, c),
            (other, _) => other.display(),
        };
        return (text, None, None);
    }
    let localized = localize_builtin_date(fmt);
    let eff_fmt = localized.as_deref().unwrap_or(fmt);
    let sections = format_sections(eff_fmt);
    let color = if fmt.contains('[') {
        section_color_for_value(v, &sections)
    } else {
        None
    };
    let text = if let Some(c) = cap {
        format_value_in_fit(sys, v, fmt, c)
    } else {
        crate::formula::with_date_system(sys, || {
            format_value_sections(v, &sections, false, None).unwrap_or_else(|()| "###".to_string())
        })
    };
    let accounting = if need_accounting && !text.is_empty() && fmt.contains('*') {
        format_accounting_split_sections(sys, v, &sections)
    } else {
        None
    };
    (text, color, accounting)
}

fn section_color_for_value(
    v: &crate::model::Value,
    sections: &[FormatSection],
) -> Option<[u8; 3]> {
    use crate::model::Value;
    match v {
        Value::Number(n) => select_numeric_section(sections, *n).and_then(|(s, _, _)| s.color),
        Value::Text(_) => {
            if sections.len() >= 4 {
                sections[3].color
            } else if sections.first().is_some_and(|s| has_unquoted_at(&s.raw)) {
                sections[0].color
            } else {
                None
            }
        }
        Value::Bool(_) | Value::Error(_) | Value::Empty => None,
    }
}

/// Active section classification for a numeric value, used by `input_parse` so multi-section
/// formats inspect only the section that actually applies to `n`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActiveSectionKind {
    Other,
    Date(String),
    Percent,
}

pub(crate) fn active_numeric_section_kind(fmt: &str, n: f64) -> ActiveSectionKind {
    let trimmed = fmt.trim();
    if trimmed.is_empty() || is_general_format_code(trimmed) {
        return ActiveSectionKind::Other;
    }
    let sections = format_sections(trimmed);
    let Some((sec, _, _)) = select_numeric_section(&sections, n) else {
        return ActiveSectionKind::Other;
    };
    match &sec.kind {
        SectionKind::Date(_) => ActiveSectionKind::Date(sec.raw.clone()),
        SectionKind::Hidden | SectionKind::General => ActiveSectionKind::Other,
        _ => {
            if is_percent_format(&sec.raw) {
                ActiveSectionKind::Percent
            } else {
                ActiveSectionKind::Other
            }
        }
    }
}

/// 格式代码里指定的文字颜色（[Red] / [Color3] 这类）；没有就返回 None
pub fn format_color(v: &crate::model::Value, fmt: &str) -> Option<[u8; 3]> {
    if !fmt.contains('[') { return None; }
    let sections = format_sections(fmt);
    section_color_for_value(v, &sections)
}

fn section_color(sec: &str) -> Option<[u8; 3]> {
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            for c2 in chars.by_ref() {
                if c2 == '"' {
                    break;
                }
            }
            continue;
        }
        if c == '\\' || c == '!' || c == '_' || c == '*' {
            let _ = chars.next();
            continue;
        }
        if c == '[' {
            let mut buf = String::new();
            for c2 in chars.by_ref() {
                if c2 == ']' {
                    break;
                }
                buf.push(c2);
            }
            let b = buf.to_lowercase();
            let named = match b.as_str() {
                "black" => Some([0, 0, 0]),
                "white" => Some([255, 255, 255]),
                "red" => Some([255, 0, 0]),
                "green" => Some([0, 128, 0]),
                "blue" => Some([0, 0, 255]),
                "yellow" => Some([255, 255, 0]),
                "magenta" => Some([255, 0, 255]),
                "cyan" => Some([0, 255, 255]),
                _ => None,
            };
            if named.is_some() {
                return named;
            }
            if let Some(rest) = b.strip_prefix("color") {
                if let Ok(n) = rest.trim().parse::<usize>()
                    && (1..=56).contains(&n)
                {
                    return Some(crate::style_theme::DEFAULT_INDEXED_PALETTE[8 + (n - 1)]);
                }
            }
        }
    }
    None
}

/// 按顶层分号切段（忽略引号、反斜杠转义和方括号里的内容）
fn split_sections(fmt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = fmt.chars().peekable();
    let mut in_quote = false;
    let mut in_bracket = false;
    while let Some(c) = chars.next() {
        match c {
            '"' if !in_bracket => {
                in_quote = !in_quote;
                cur.push(c);
            }
            '\\' | '!' | '_' | '*' if !in_quote && !in_bracket => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '[' if !in_quote => {
                in_bracket = true;
                cur.push(c);
            }
            ']' if !in_quote => {
                in_bracket = false;
                cur.push(c);
            }
            ';' if !in_quote && !in_bracket => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// 文本段：把 @ 换成文本，其余按字面量处理
fn render_text_section(text: &str, sec: &str) -> String {
    let mut out = String::new();
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '@' => out.push_str(text),
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                    out.push(c2);
                }
            }
            '\\' | '!' => {
                if let Some(c2) = chars.next() {
                    out.push(c2);
                }
            }
            '_' => {
                let _ = chars.next();
                out.push(' ');
            }
            '*' => {
                let _ = chars.next();
            }
            '[' => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2);
                }
                if let Some(rest) = buf.strip_prefix('$') {
                    out.push_str(rest.split('-').next().unwrap_or(""));
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// 去掉 [Red]/[>=100] 这类元数据；[$€-407]/[$B/.-180A]/[$Rs.-439] 换成带双引号的字面货币符号，
/// 防止符号里的 `.`/`/`/`E-` 等字符被后续数字/分数/科学计数解析误当作格式令牌。
fn strip_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_quote = false;
    while let Some(c) = chars.next() {
        if c == '"' {
            in_quote = !in_quote;
            out.push(c);
        } else if !in_quote && matches!(c, '\\' | '!' | '_' | '*') {
            out.push(c);
            if let Some(c2) = chars.next() {
                out.push(c2);
            }
        } else if !in_quote && c == '[' {
            let mut buf = String::new();
            for c2 in chars.by_ref() {
                if c2 == ']' {
                    break;
                }
                buf.push(c2);
            }
            if let Some(rest) = buf.strip_prefix('$') {
                let sym = rest.split('-').next().unwrap_or("");
                if !sym.is_empty() {
                    out.push('"');
                    for sc in sym.chars() {
                        if sc == '"' {
                            out.push_str("\"\\\"\"");
                        } else {
                            out.push(sc);
                        }
                    }
                    out.push('"');
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn render_section_numeric(val: f64, raw: &str) -> (String, bool) {
    if raw.is_empty() {
        return (String::new(), false);
    }
    let trimmed = raw.trim();
    if is_general_format_code(trimmed) {
        return (general_display(val, 11), val == 0.0);
    }
    let cleaned = strip_brackets(raw);
    let sec = cleaned.trim();
    if is_general_format_code(sec) {
        return (general_display(val, 11), val == 0.0);
    }
    // 百分比 / 千分比：值先放大，% 号作为字面量保留在原位
    let mut v = val;
    let pct = count_unquoted(sec, '%') as i32;
    let permille = count_unquoted(sec, '‰') as i32;
    v *= 100f64.powi(pct);
    v *= 1000f64.powi(permille);

    // 科学计数法
    if let Some(epos) = find_unquoted_exp(sec) {
        let before = &sec[..epos];
        let after = &sec[epos + 1..];
        if after.starts_with('+') || after.starts_with('-') {
            let (prefix, int_slots, min_int, variable_int, dec_slots, scale_commas) =
                if let Some((ns, ne)) = find_numeric_pattern_span(before) {
                    let pat = &before[ns..ne];
                    let pat_trim = pat.trim_end_matches(',');
                    let mut sc = (pat.len() - pat_trim.len()) as i32;
                    let (raw_i, dec_p) = pat_trim.split_once('.').unwrap_or((pat_trim, ""));
                    let int_trim = raw_i.trim_end_matches(',');
                    sc += (raw_i.len() - int_trim.len()) as i32;
                    let islots = int_trim
                        .chars()
                        .filter(|c| matches!(c, '0' | '#' | '?'))
                        .count()
                        .max(1);
                    let min_i = int_trim.chars().filter(|c| *c == '0').count();
                    let var_i = islots > 1 && int_trim.chars().any(|c| matches!(c, '#' | '?'));
                    let dslots: Vec<char> = dec_p
                        .chars()
                        .filter(|c| matches!(c, '0' | '#' | '?'))
                        .collect();
                    (render_literals(&before[..ns]), islots, min_i, var_i, dslots, sc)
                } else {
                    (String::new(), 1, 1, false, vec!['0'; decimals_in(before)], 0)
                };
            let after_sign = &after[1..];
            let mut exp_digits = 0usize;
            let mut exp_end = 1usize;
            for (rel, ch) in after_sign.char_indices() {
                if matches!(ch, '0' | '#' | '?') {
                    exp_digits += 1;
                    exp_end = 1 + rel + ch.len_utf8();
                } else {
                    break;
                }
            }
            let suffix = render_literals(&after[exp_end..]);
            return (
                render_scientific_full(
                    v / 1000f64.powi(scale_commas),
                    &prefix,
                    &suffix,
                    int_slots,
                    min_int,
                    variable_int,
                    &dec_slots,
                    exp_digits.max(1),
                    after.starts_with('+'),
                ),
                v == 0.0,
            );
        }
    }

    // 分数
    if is_fraction_section(sec) {
        if let Some((f, rounds_to_zero)) = render_fraction(v, sec) {
            return (f, rounds_to_zero);
        }
    }

    let base_scale = 100f64.powi(pct) * 1000f64.powi(permille);
    if let Some(mask) = MaskSection::from_pattern(sec, base_scale) {
        (mask.render(val), mask.rounds_to_zero(val))
    } else if let Some(pattern) = NumberSection::from_numeric_pattern(sec) {
        (pattern.render(val), pattern.rounded_abs(val) == 0.0)
    } else {
        (render_literals(&cleaned), false)
    }
}

/// General in TEXT uses an eleven-character numeric body regardless of cell width.
fn text_general_number(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    let n = v.abs();
    if n == 0.0 {
        return "0".to_owned();
    }
    let mut body = if n < 0.0001 {
        let fixed = trim_zeros(format!("{n:.9}"));
        if fixed.parse::<f64>().ok() == Some(n) {
            fixed
        } else {
            let mut buf = StackFmt::<48>::new();
            let exp = n.log10().floor() as i32;
            write_sci_into(&mut buf, n, exp, 5);
            buf.as_str().to_owned()
        }
    } else {
        let body = general_display(n, 11);
        if body.len() > 11 && n < 1e11 && n.round() >= 1e11 {
            "1E+11".to_owned()
        } else {
            body
        }
    };
    if v < 0.0 && body != "0" {
        body.insert(0, '-');
    }
    body
}

#[inline]
fn div_pow10(v: f64, exp: i32) -> f64 {
    if exp < -300 {
        (v * 1e300) / 10f64.powi(exp + 300)
    } else if exp > 300 {
        (v / 1e300) / 10f64.powi(exp - 300)
    } else {
        v / 10f64.powi(exp)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_scientific_full(
    val: f64,
    prefix: &str,
    suffix: &str,
    int_slots: usize,
    min_int: usize,
    variable_int: bool,
    dec_slots: &[char],
    exp_digits: usize,
    plus: bool,
) -> String {
    use std::fmt::Write;
    let dec = dec_slots.len();
    let neg = val < 0.0;
    let abs_v = val.abs();
    let k = int_slots.clamp(1, 15);
    let (m, exp) = if abs_v == 0.0 || !abs_v.is_finite() {
        (0.0, 0i32)
    } else {
        let mut sci_buf = StackFmt::<48>::new();
        let _ = write!(sci_buf, "{abs_v:.14e}");
        let raw_exp: i32 = sci_buf
            .as_str()
            .split_once('e')
            .and_then(|(_, e)| e.parse().ok())
            .unwrap_or_else(|| abs_v.log10().floor() as i32);
        if variable_int {
            let step = k as i32;
            let hi = 10f64.powi(step);
            let mut exp = raw_exp.div_euclid(step) * step;
            let mut m = div_pow10(abs_v, exp);
            while m >= hi {
                m /= hi;
                exp += step;
            }
            while m < 1.0 && m > 0.0 {
                m *= hi;
                exp -= step;
            }
            if dec <= 15 {
                let factor = 10f64.powi(dec as i32);
                let scaled = m * factor;
                let rounded = if scaled.is_finite() && scaled < 1e15 {
                    crate::formula::functions::round_sig15(scaled).round() / factor
                } else {
                    m
                };
                if rounded >= hi {
                    m = rounded / hi;
                    exp += step;
                } else {
                    m = rounded;
                }
            }
            (m, exp)
        } else {
            let lo = 10f64.powi((k - 1) as i32);
            let hi = 10f64.powi(k as i32);
            let mut exp = raw_exp - (k as i32 - 1);
            let mut m = div_pow10(abs_v, exp);
            while m >= hi {
                m /= 10.0;
                exp += 1;
            }
            while m < lo && m > 0.0 {
                m *= 10.0;
                exp -= 1;
            }
            if dec <= 15 {
                let factor = 10f64.powi(dec as i32);
                let scaled = m * factor;
                let rounded = if scaled.is_finite() && scaled < 1e15 {
                    crate::formula::functions::round_sig15(scaled).round() / factor
                } else {
                    m
                };
                if rounded >= hi {
                    m = rounded / 10.0;
                    exp += 1;
                } else {
                    m = rounded;
                }
            }
            (m, exp)
        }
    };
    let sign = if exp < 0 {
        "-"
    } else if plus {
        "+"
    } else {
        ""
    };
    let raw = format!("{:.*}", dec, m);
    let (int_p, frac_p) = raw.split_once('.').unwrap_or((&raw, ""));
    let zero_pad = min_int.saturating_sub(int_p.len());
    let mut out =
        String::with_capacity(prefix.len() + suffix.len() + raw.len() + zero_pad + exp_digits + 6);
    if neg && m != 0.0 {
        out.push('-');
    }
    out.push_str(prefix);
    for _ in 0..zero_pad {
        out.push('0');
    }
    out.push_str(int_p);
    if !frac_p.is_empty() {
        append_formatted_frac(&mut out, frac_p, dec_slots);
    }
    let _ = write!(out, "E{}{:0width$}", sign, exp.abs(), width = exp_digits);
    out.push_str(suffix);
    out
}

/// True for one format section whose number is rendered as a fraction.
/// Callers performing decimal edits should leave its numerator and denominator alone.
pub fn is_fraction_section(section: &str) -> bool {
    fraction_denominator(section).is_some()
}

fn fraction_denominator(section: &str) -> Option<&str> {
    if !section.contains('/') {
        return None;
    }
    let slash = find_unquoted_char(section, '/')?;
    let left = &section[..slash];
    // All three numeric placeholders count. Literals and escaped slashes don't.
    if !['?', '#', '0']
        .into_iter()
        .any(|ch| find_unquoted_char(left, ch).is_some())
    {
        return None;
    }
    let right = section[slash + 1..].trim_start_matches(' ');
    let end = right
        .find(|ch: char| !ch.is_ascii_digit() && !matches!(ch, '?' | '#'))
        .unwrap_or(right.len());
    (end != 0).then_some(&right[..end])
}

fn fraction_parts(rest: f64, den_pat: &str) -> (u64, u64) {
    let fixed: Option<u64> = {
        let d: String = den_pat.chars().filter(|c| c.is_ascii_digit()).collect();
        (!d.is_empty())
            .then(|| d.parse::<u64>().ok())
            .flatten()
            .filter(|&v| v > 0)
    };
    if let Some(d) = fixed {
        ((rest * d as f64).round().max(0.0) as u64, d)
    } else {
        let n = den_pat
            .chars()
            .filter(|c| matches!(c, '?' | '#' | '0'))
            .count()
            .max(1) as u32;
        let max = 10u64.pow(n.min(4)).saturating_sub(1).max(9);
        let (mut best_n, mut best_d) = (0u64, 1u64);
        let mut best = f64::MAX;
        for d in 1..=max {
            let cand = (rest * d as f64).round();
            let err = (rest - cand / d as f64).abs();
            if err < best {
                best = err;
                best_n = cand.max(0.0) as u64;
                best_d = d;
            }
            if err < 1e-12 {
                break;
            }
        }
        (best_n, best_d)
    }
}

fn format_nonneg_int_f64(int_part: f64, grouped: bool) -> String {
    let s = if int_part <= 9_007_199_254_740_992.0 {
        (int_part as u64).to_string()
    } else {
        fixed_excel_digits(int_part, 0)
    };
    if grouped {
        let mut out = String::with_capacity(s.len() + s.len() / 3);
        push_grouped_ascii(&mut out, &s);
        out
    } else {
        s
    }
}

fn render_fraction(val: f64, sec: &str) -> Option<(String, bool)> {
    let slash = find_unquoted_char(sec, '/')?;
    let left_all = &sec[..slash];
    let right_all = &sec[slash + 1..];

    // Collect unquoted character positions in `left_all` so quoted literals (e.g. `"B/."` or `"100 bar"`)
    // are never mistaken for numerator/integer placeholders or separating spaces.
    let mut unquoted_left: Vec<(usize, char)> = Vec::new();
    {
        let mut it = left_all.char_indices().peekable();
        while let Some((idx, c)) = it.next() {
            match c {
                '"' => {
                    for (_, c2) in it.by_ref() {
                        if c2 == '"' {
                            break;
                        }
                    }
                }
                '\\' | '!' | '_' | '*' => {
                    let _ = it.next();
                }
                '[' => {
                    for (_, c2) in it.by_ref() {
                        if c2 == ']' {
                            break;
                        }
                    }
                }
                _ => unquoted_left.push((idx, c)),
            }
        }
    }

    // Locate the rightmost unquoted numerator placeholder run (`?`/`#`/`0`).
    let mut num_pos_end = None;
    let mut num_pos_start = None;
    for (ui, &(_, ch)) in unquoted_left.iter().enumerate().rev() {
        if matches!(ch, '?' | '#' | '0') {
            if num_pos_end.is_none() {
                num_pos_end = Some(ui);
            }
            num_pos_start = Some(ui);
        } else if num_pos_end.is_some() {
            break;
        }
    }
    let num_ui_start = num_pos_start?;
    let num_ui_end = num_pos_end?;
    let num_start = unquoted_left[num_ui_start].0;
    let num_end = unquoted_left[num_ui_end].0 + unquoted_left[num_ui_end].1.len_utf8();
    let num_pat = &left_all[num_start..num_end];

    // Check if an unquoted space precedes the numerator run and separates an unquoted integer placeholder run.
    let mut int_pat = "";
    let mut mixed = false;
    let mut prefix_end = num_start;
    if let Some(sp_ui) = unquoted_left[..num_ui_start]
        .iter()
        .rposition(|&(_, ch)| ch == ' ')
    {
        let mut int_ui_end = None;
        let mut int_ui_start = None;
        for (ui, &(_, ch)) in unquoted_left[..sp_ui].iter().enumerate().rev() {
            if matches!(ch, '?' | '#' | '0' | ',') {
                if int_ui_end.is_none() {
                    int_ui_end = Some(ui);
                }
                int_ui_start = Some(ui);
            } else if int_ui_end.is_some() {
                break;
            }
        }
        if let (Some(is), Some(ie)) = (int_ui_start, int_ui_end) {
            let ist = unquoted_left[is].0;
            let ien = unquoted_left[ie].0 + unquoted_left[ie].1.len_utf8();
            int_pat = &left_all[ist..ien];
            prefix_end = ist;
            mixed = true;
        }
    }
    let prefix_raw = &left_all[..prefix_end];

    // 解析分母段和后续字面量
    let mut den_end = 0usize;
    for (idx, ch) in right_all.char_indices() {
        if ch.is_ascii_digit() || matches!(ch, '?' | '#') {
            den_end = idx + ch.len_utf8();
        } else if den_end == 0 && ch == ' ' {
            continue;
        } else {
            break;
        }
    }
    if den_end == 0 {
        return None;
    }
    let den_pat = &right_all[..den_end];
    let suffix_raw = &right_all[den_end..];
    let prefix = render_literals(prefix_raw);
    let suffix = render_literals(suffix_raw);

    let a = val.abs();
    if !a.is_finite() {
        return Some((val.to_string(), false));
    }
    let (mut int_part, rest) = (a.trunc(), a.fract());
    let (mut num, den) = fraction_parts(rest, den_pat);

    // 进位修正：0.9999 四舍五入为 d/d 时归入整数部分，避免输出 "0 1/1"
    if num >= den {
        int_part += (num / den) as f64;
        num %= den;
    }

    let rounds_to_zero = int_part == 0.0 && num == 0;
    let num_q = num_pat.chars().filter(|c| *c == '?').count();
    let den_q = den_pat.chars().filter(|c| *c == '?').count();
    let int_has_zero = int_pat.contains('0');
    let int_grouped = int_pat.contains(',');

    let mut out = String::new();
    if val < 0.0 && !rounds_to_zero {
        out.push('-');
    }
    out.push_str(&prefix);
    if mixed {
        if num == 0 {
            out.push_str(&format_nonneg_int_f64(int_part, int_grouped));
        } else {
            let show_int = int_part != 0.0 || int_has_zero;
            if show_int {
                out.push_str(&format_nonneg_int_f64(int_part, int_grouped));
                out.push(' ');
            }
            let ns = num.to_string();
            let ds = den.to_string();
            for _ in 0..num_q.saturating_sub(ns.len()) {
                out.push(' ');
            }
            out.push_str(&ns);
            out.push('/');
            out.push_str(&ds);
            for _ in 0..den_q.saturating_sub(ds.len()) {
                out.push(' ');
            }
        }
    } else if rounds_to_zero {
        out.push('0');
    } else {
        let ns = if int_part <= (u128::MAX / 2) as f64
            && let Some(total_num) = (int_part as u128)
                .checked_mul(den as u128)
                .and_then(|p| p.checked_add(num as u128))
        {
            total_num.to_string()
        } else {
            let total_f = int_part * (den as f64) + (num as f64);
            if total_f.is_finite() {
                fixed_excel_digits(total_f, 0)
            } else {
                return Some((general_display(val, 11), false));
            }
        };
        let ds = den.to_string();
        for _ in 0..num_q.saturating_sub(ns.len()) {
            out.push(' ');
        }
        out.push_str(&ns);
        out.push('/');
        out.push_str(&ds);
        for _ in 0..den_q.saturating_sub(ds.len()) {
            out.push(' ');
        }
    }
    out.push_str(&suffix);
    Some((out, rounds_to_zero))
}

fn render_literals(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                    out.push(c2);
                }
            }
            '\\' | '!' => {
                if let Some(c2) = chars.next() {
                    out.push(c2);
                }
            }
            '_' => {
                let _ = chars.next();
                out.push(' ');
            }
            '*' => {
                let _ = chars.next();
            }
            '[' => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2);
                }
                if let Some(rest) = buf.strip_prefix('$') {
                    let sym = rest.split('-').next().unwrap_or("");
                    out.push_str(sym);
                }
            }
            '@' => {}
            _ => out.push(c),
        }
    }
    out
}

fn decimals_in(fmt: &str) -> usize {
    let Some(dot) = fmt.find('.') else { return 0 };
    fmt[dot + 1..]
        .chars()
        .take_while(|c| *c == '0' || *c == '#')
        .count()
}

#[inline]
fn is_elapsed_bracket_inner(inner: &str) -> bool {
    !inner.is_empty()
        && (inner.bytes().all(|b| b.eq_ignore_ascii_case(&b'h'))
            || inner.bytes().all(|b| b.eq_ignore_ascii_case(&b'm'))
            || inner.bytes().all(|b| b.eq_ignore_ascii_case(&b's')))
}

fn has_elapsed_bracket(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(open) = rest.find('[') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find(']') else { break };
        if is_elapsed_bracket_inner(&rest[..close]) {
            return true;
        }
        rest = &rest[close + 1..];
    }
    false
}

pub(crate) fn is_elapsed_time_format(fmt: &str) -> bool {
    let tokens = strip_literals(fmt).to_ascii_lowercase();
    has_elapsed_bracket(&tokens)
}

pub fn is_date_format(fmt: &str) -> bool {
    let f = strip_literals(fmt).to_lowercase();
    let has_num_placeholder = f.contains('0') || f.contains('#');
    f.contains('y')
        || f.contains('d')
        || f.contains("h:")
        || f.contains(":s")
        || f.contains("s.0")
        || has_elapsed_bracket(&f)
        || f.contains("am/pm")
        || f.contains("a/p")
        || f.contains("上午/下午")
        || f.contains("aaa")
        || (!has_num_placeholder && (f.contains('m') || f.contains('h') || f.contains('s')))
}

pub fn is_calendar_format(fmt: &str) -> bool {
    let tokens = strip_literals(fmt).to_ascii_lowercase();
    !has_elapsed_bracket(&tokens) && (tokens.contains(['y', 'd']) || tokens.contains("aaa")
        || (tokens.contains('m') && !tokens.contains(['h', 's', ':', '0', '#'])))
}

pub fn is_percent_format(fmt: &str) -> bool {
    strip_literals(fmt).contains('%')
}

/// 去掉引号/转义里的字面量，只留下格式令牌
pub(crate) fn strip_literals(fmt: &str) -> String {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2);
                }
                if is_elapsed_bracket_inner(&buf) {
                    out.push('[');
                    out.push_str(&buf);
                    out.push(']');
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum DateTok {
    Lit(usize, usize),
    Year4,
    Year2,
    MonthInitial,
    MonthFull,
    MonthShort,
    Month2,
    Month1,
    Min2,
    Min1,
    DayFull,
    DayShort,
    CnDayFull,
    CnDayShort,
    Day2,
    Day1,
    Hour2,
    Hour1,
    Sec2,
    Sec1,
    FracSec(u8),
    AmPm,
    ShortAmPm,
    CnAmPm,
    ElapsedHour(u8),
    ElapsedMin(u8),
    ElapsedSec(u8),
}

struct DateSection {
    lits: String,
    tokens: Vec<DateTok>,
    has_ampm: bool,
    needs_time: bool,
    needs_weekday: bool,
    needs_elapsed: bool,
    frac_digits: u8,
    est_len: usize,
}

#[inline]
fn starts_with_ascii_ci(s: &str, pat: &[u8]) -> bool {
    s.len() >= pat.len() && s.as_bytes()[..pat.len()].eq_ignore_ascii_case(pat)
}

#[inline]
fn push_lit_char(lits: &mut String, tokens: &mut Vec<DateTok>, c: char) {
    if let Some(DateTok::Lit(_, end)) = tokens.last_mut()
        && *end == lits.len()
    {
        lits.push(c);
        *end = lits.len();
        return;
    }
    let start = lits.len();
    lits.push(c);
    tokens.push(DateTok::Lit(start, lits.len()));
}

#[inline]
fn push_lit_str(lits: &mut String, tokens: &mut Vec<DateTok>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(DateTok::Lit(_, end)) = tokens.last_mut()
        && *end == lits.len()
    {
        lits.push_str(s);
        *end = lits.len();
        return;
    }
    let start = lits.len();
    lits.push_str(s);
    tokens.push(DateTok::Lit(start, lits.len()));
}

#[inline]
fn push_u32_decimal(out: &mut String, mut v: u32) {
    if v < 10 {
        out.push((b'0' + v as u8) as char);
        return;
    }
    if v < 100 {
        let buf = [b'0' + (v / 10) as u8, b'0' + (v % 10) as u8];
        // SAFETY: ASCII digits only.
        out.push_str(unsafe { std::str::from_utf8_unchecked(&buf) });
        return;
    }
    let mut buf = [0u8; 10];
    let mut pos = buf.len();
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    // SAFETY: ASCII digits only.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[pos..]) });
}

#[inline]
fn push_i64_decimal(out: &mut String, v: i64) {
    if v >= 0 && v <= u32::MAX as i64 {
        push_u32_decimal(out, v as u32);
        return;
    }
    if v < 0 {
        out.push('-');
    }
    let mut mag = v.unsigned_abs();
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    if mag == 0 {
        out.push('0');
        return;
    }
    while mag > 0 {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
    }
    // SAFETY: ASCII digits only.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[pos..]) });
}

#[inline]
fn push_2digits(out: &mut String, v: u32) {
    if v < 100 {
        let buf = [b'0' + (v / 10) as u8, b'0' + (v % 10) as u8];
        // SAFETY: ASCII digits only.
        out.push_str(unsafe { std::str::from_utf8_unchecked(&buf) });
    } else {
        push_u32_decimal(out, v);
    }
}

#[inline]
fn push_2digits_signed(out: &mut String, v: i32) {
    if (0..100).contains(&v) {
        push_2digits(out, v as u32);
    } else {
        use std::fmt::Write;
        let _ = write!(out, "{v:02}");
    }
}

#[inline]
fn push_4digits(out: &mut String, v: i32) {
    if (0..=9999).contains(&v) {
        let n = v as u32;
        let buf = [
            b'0' + (n / 1000) as u8,
            b'0' + ((n / 100) % 10) as u8,
            b'0' + ((n / 10) % 10) as u8,
            b'0' + (n % 10) as u8,
        ];
        // SAFETY: ASCII digits only.
        out.push_str(unsafe { std::str::from_utf8_unchecked(&buf) });
    } else {
        use std::fmt::Write;
        let _ = write!(out, "{v:04}");
    }
}

#[inline]
fn push_frac_digits(out: &mut String, frac: u32, digits: u8) {
    out.push('.');
    match digits {
        1 => out.push((b'0' + (frac % 10) as u8) as char),
        2 => push_2digits(out, frac % 100),
        _ => {
            let n = frac % 1000;
            let buf = [
                b'0' + (n / 100) as u8,
                b'0' + ((n / 10) % 10) as u8,
                b'0' + (n % 10) as u8,
            ];
            // SAFETY: ASCII digits only.
            out.push_str(unsafe { std::str::from_utf8_unchecked(&buf) });
        }
    }
}

impl DateSection {
    fn compile(fmt: &str) -> Self {
        let cn_ampm = fmt.contains("上午/下午");
        let mut lits = String::new();
        let mut tokens = Vec::new();
        let mut has_ampm = false;
        let mut needs_time = false;
        let mut needs_weekday = false;
        let mut needs_elapsed = false;
        let mut frac_digits = 0u8;
        let mut after_sec = false;
        let mut i = 0usize;

        while i < fmt.len() {
            let rem = &fmt[i..];
            let Some(c) = rem.chars().next() else {
                break;
            };
            if c == '"' {
                i += 1;
                let start = i;
                if let Some(rel_end) = fmt[i..].find('"') {
                    push_lit_str(&mut lits, &mut tokens, &fmt[start..i + rel_end]);
                    i += rel_end + 1;
                } else {
                    push_lit_str(&mut lits, &mut tokens, &fmt[start..]);
                    i = fmt.len();
                }
                after_sec = false;
                continue;
            }
            if c == '\\' || c == '!' {
                i += 1;
                if let Some(esc) = fmt[i..].chars().next() {
                    push_lit_char(&mut lits, &mut tokens, esc);
                    i += esc.len_utf8();
                }
                after_sec = false;
                continue;
            }
            if c == '_' {
                push_lit_char(&mut lits, &mut tokens, ' ');
                i += 1;
                if let Some(skip) = fmt[i..].chars().next() {
                    i += skip.len_utf8();
                }
                after_sec = false;
                continue;
            }
            if c == '*' {
                i += 1;
                if let Some(skip) = fmt[i..].chars().next() {
                    i += skip.len_utf8();
                }
                after_sec = false;
                continue;
            }
            if c == '[' {
                i += 1;
                let inner = if let Some(rel_end) = fmt[i..].find(']') {
                    let s = &fmt[i..i + rel_end];
                    i += rel_end + 1;
                    s
                } else {
                    let s = &fmt[i..];
                    i = fmt.len();
                    s
                };
                if !inner.is_empty() && inner.bytes().all(|b| b.eq_ignore_ascii_case(&b'h')) {
                    tokens.push(DateTok::ElapsedHour(inner.len().min(8) as u8));
                    needs_elapsed = true;
                    after_sec = false;
                } else if !inner.is_empty() && inner.bytes().all(|b| b.eq_ignore_ascii_case(&b'm')) {
                    tokens.push(DateTok::ElapsedMin(inner.len().min(8) as u8));
                    needs_elapsed = true;
                    after_sec = false;
                } else if !inner.is_empty() && inner.bytes().all(|b| b.eq_ignore_ascii_case(&b's')) {
                    tokens.push(DateTok::ElapsedSec(inner.len().min(8) as u8));
                    needs_elapsed = true;
                    after_sec = true;
                } else {
                    after_sec = false;
                }
                continue;
            }
            if after_sec && c == '.' {
                let zeros = rem.as_bytes()[1..]
                    .iter()
                    .take_while(|&&b| b == b'0')
                    .count();
                if zeros > 0 {
                    let d = zeros.min(3) as u8;
                    tokens.push(DateTok::FracSec(d));
                    frac_digits = frac_digits.max(d);
                    needs_time = true;
                    if zeros > 3 {
                        for _ in 0..(zeros - 3) {
                            push_lit_char(&mut lits, &mut tokens, '0');
                        }
                    }
                    i += 1 + zeros;
                    after_sec = false;
                    continue;
                }
            }

            let (tok, advance): (DateTok, usize) = if matches!(c, 'y' | 'Y') {
                let run = rem
                    .as_bytes()
                    .iter()
                    .take_while(|b| b.eq_ignore_ascii_case(&b'y'))
                    .count();
                let tok = if run <= 2 {
                    DateTok::Year2
                } else {
                    DateTok::Year4
                };
                (tok, run)
            } else if matches!(c, 'm' | 'M') {
                let run = rem
                    .as_bytes()
                    .iter()
                    .take_while(|b| b.eq_ignore_ascii_case(&b'm'))
                    .count();
                let tok = match run {
                    1 => DateTok::Month1,
                    2 => DateTok::Month2,
                    3 => DateTok::MonthShort,
                    4 => DateTok::MonthFull,
                    5 => DateTok::MonthInitial,
                    _ => DateTok::MonthFull,
                };
                (tok, run)
            } else if starts_with_ascii_ci(rem, b"dddd") {
                needs_weekday = true;
                (DateTok::DayFull, 4)
            } else if starts_with_ascii_ci(rem, b"ddd") {
                needs_weekday = true;
                (DateTok::DayShort, 3)
            } else if starts_with_ascii_ci(rem, b"aaaa") {
                needs_weekday = true;
                (DateTok::CnDayFull, 4)
            } else if starts_with_ascii_ci(rem, b"aaa") {
                needs_weekday = true;
                (DateTok::CnDayShort, 3)
            } else if starts_with_ascii_ci(rem, b"dd") {
                (DateTok::Day2, 2)
            } else if starts_with_ascii_ci(rem, b"hh") {
                needs_time = true;
                (DateTok::Hour2, 2)
            } else if starts_with_ascii_ci(rem, b"ss") {
                needs_time = true;
                (DateTok::Sec2, 2)
            } else if starts_with_ascii_ci(rem, b"am/pm") {
                has_ampm = true;
                needs_time = true;
                (DateTok::AmPm, 5)
            } else if starts_with_ascii_ci(rem, b"a/p") {
                has_ampm = true;
                needs_time = true;
                (DateTok::ShortAmPm, 3)
            } else if cn_ampm && rem.starts_with("上午/下午") {
                has_ampm = true;
                needs_time = true;
                (DateTok::CnAmPm, "上午/下午".len())
            } else if starts_with_ascii_ci(rem, b"d") {
                (DateTok::Day1, 1)
            } else if starts_with_ascii_ci(rem, b"h") {
                needs_time = true;
                (DateTok::Hour1, 1)
            } else if starts_with_ascii_ci(rem, b"s") {
                needs_time = true;
                (DateTok::Sec1, 1)
            } else {
                push_lit_char(&mut lits, &mut tokens, c);
                i += c.len_utf8();
                after_sec = false;
                continue;
            };

            i += advance;
            after_sec = matches!(tok, DateTok::Sec2 | DateTok::Sec1);
            tokens.push(tok);
        }

        // Excel minute vs month disambiguation: an `m`/`mm` token is minutes iff the
        // immediately preceding non-literal token is an hour (`h`/`hh`/`[h]`) OR the
        // immediately following non-literal token is a second (`s`/`ss`/`[s]`),
        // regardless of intervening literals (e.g. `h时mm分ss秒`, `[h]小时mm分`, `mm分ss秒`).
        for idx in 0..tokens.len() {
            if !matches!(tokens[idx], DateTok::Month1 | DateTok::Month2) {
                continue;
            }
            let prev_is_hour = tokens[..idx]
                .iter()
                .rev()
                .find(|t| !matches!(t, DateTok::Lit(..)))
                .is_some_and(|t| {
                    matches!(t, DateTok::Hour1 | DateTok::Hour2 | DateTok::ElapsedHour(_))
                });
            let next_is_sec = tokens[idx + 1..]
                .iter()
                .find(|t| !matches!(t, DateTok::Lit(..)))
                .is_some_and(|t| {
                    matches!(t, DateTok::Sec1 | DateTok::Sec2 | DateTok::ElapsedSec(_))
                });
            if prev_is_hour || next_is_sec {
                tokens[idx] = match tokens[idx] {
                    DateTok::Month1 => DateTok::Min1,
                    DateTok::Month2 => DateTok::Min2,
                    other => other,
                };
                needs_time = true;
            }
        }

        let est_len = tokens
            .iter()
            .map(|t| match *t {
                DateTok::Lit(s, e) => e - s,
                DateTok::Year4 => 4,
                DateTok::MonthInitial => 1,
                DateTok::MonthFull | DateTok::DayFull | DateTok::CnDayFull => 9,
                DateTok::CnDayShort | DateTok::CnAmPm => 6,
                DateTok::MonthShort | DateTok::DayShort => 3,
                DateTok::FracSec(d) => 1 + d as usize,
                _ => 2,
            })
            .sum();

        Self {
            lits,
            tokens,
            has_ampm,
            needs_time,
            needs_weekday,
            needs_elapsed,
            frac_digits,
            est_len,
        }
    }

    fn render(&self, sys: crate::model::DateSystem, serial: f64) -> Option<String> {
        const MONTH_NAMES: [&str; 12] = [
            "January", "February", "March", "April", "May", "June", "July", "August",
            "September", "October", "November", "December",
        ];
        const DAY_NAMES: [&str; 7] = [
            "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
        ];
        const CN_DAY_FULL: [&str; 7] = [
            "星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六",
        ];
        const CN_DAY_SHORT: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

        // 1900 日期体系不支持负序列号（Excel 显示 ###）
        if !sys.is_1904() && serial < 0.0 {
            return Some("###".to_string());
        }

        let scale: u64 = match self.frac_digits {
            0 => 1,
            1 => 10,
            2 => 100,
            _ => 1000,
        };
        let (adj_serial, hh, mi, ss, frac_val, elapsed_h, elapsed_m, elapsed_s) =
            if self.needs_elapsed {
                let total_ticks = (serial.abs() * 86400.0 * scale as f64).round() as u64;
                let total_secs = total_ticks / scale;
                let frac = (total_ticks % scale) as u32;
                let h = ((total_secs / 3600) % 24) as u32;
                let m = ((total_secs % 3600) / 60) as u32;
                let s = (total_secs % 60) as u32;
                (
                    serial,
                    h,
                    m,
                    s,
                    frac,
                    (total_secs / 3600) as i64,
                    (total_secs / 60) as i64,
                    total_secs as i64,
                )
            } else if self.needs_time {
                let mut ticks = (serial.fract().abs() * 86400.0 * scale as f64).round() as u64;
                let mut carry = 0.0f64;
                if ticks >= 86400 * scale {
                    ticks -= 86400 * scale;
                    carry = if serial < 0.0 { -1.0 } else { 1.0 };
                }
                let total = (ticks / scale) as u32;
                let frac = (ticks % scale) as u32;
                (
                    serial.trunc() + carry,
                    total / 3600,
                    (total % 3600) / 60,
                    total % 60,
                    frac,
                    0,
                    0,
                    0,
                )
            } else {
                (serial, 0, 0, 0, 0, 0, 0, 0)
            };

        let (y, mo, d) = crate::formula::serial_to_date_in(sys, adj_serial)?;
        // 1900 体系：serial 25569 = 1970-01-01（周四）；1904 体系：serial 0 = 1904-01-01（周五）
        let wd = if self.needs_weekday {
            if sys.is_1904() {
                (((adj_serial.abs().floor() as i64) % 7 + 7 + 5) % 7) as usize
            } else {
                (((adj_serial.abs().floor() as i64 - 25569) % 7 + 7 + 4) % 7) as usize
            }
        } else {
            0
        };

        let mut out = String::with_capacity(self.est_len);
        for &tok in &self.tokens {
            match tok {
                DateTok::Lit(s, e) => out.push_str(&self.lits[s..e]),
                DateTok::Year4 => push_4digits(&mut out, y),
                DateTok::Year2 => push_2digits_signed(&mut out, y % 100),
                DateTok::MonthInitial => {
                    let initial = MONTH_NAMES[(mo as usize).saturating_sub(1).min(11)].as_bytes()[0];
                    out.push(initial as char);
                }
                DateTok::MonthFull => out.push_str(MONTH_NAMES[(mo as usize).saturating_sub(1).min(11)]),
                DateTok::MonthShort => out.push_str(&MONTH_NAMES[(mo as usize).saturating_sub(1).min(11)][..3]),
                DateTok::Month2 => push_2digits(&mut out, mo),
                DateTok::Month1 => push_u32_decimal(&mut out, mo),
                DateTok::Min2 => push_2digits(&mut out, mi),
                DateTok::Min1 => push_u32_decimal(&mut out, mi),
                DateTok::DayFull => out.push_str(DAY_NAMES[wd]),
                DateTok::DayShort => out.push_str(&DAY_NAMES[wd][..3]),
                DateTok::CnDayFull => out.push_str(CN_DAY_FULL[wd]),
                DateTok::CnDayShort => out.push_str(CN_DAY_SHORT[wd]),
                DateTok::Day2 => push_2digits(&mut out, d),
                DateTok::Day1 => push_u32_decimal(&mut out, d),
                DateTok::Hour2 | DateTok::Hour1 => {
                    let h = if self.has_ampm {
                        if hh % 12 == 0 { 12 } else { hh % 12 }
                    } else {
                        hh
                    };
                    if matches!(tok, DateTok::Hour2) {
                        push_2digits(&mut out, h);
                    } else {
                        push_u32_decimal(&mut out, h);
                    }
                }
                DateTok::Sec2 => push_2digits(&mut out, ss),
                DateTok::Sec1 => push_u32_decimal(&mut out, ss),
                DateTok::FracSec(digits) => {
                    let v = match self.frac_digits.saturating_sub(digits) {
                        0 => frac_val,
                        1 => frac_val / 10,
                        _ => frac_val / 100,
                    };
                    push_frac_digits(&mut out, v, digits);
                }
                DateTok::AmPm => out.push_str(if hh < 12 { "AM" } else { "PM" }),
                DateTok::ShortAmPm => out.push_str(if hh < 12 { "A" } else { "P" }),
                DateTok::CnAmPm => out.push_str(if hh < 12 { "上午" } else { "下午" }),
                DateTok::ElapsedHour(w) => push_padded_i64(&mut out, elapsed_h, w as usize),
                DateTok::ElapsedMin(w) => push_padded_i64(&mut out, elapsed_m, w as usize),
                DateTok::ElapsedSec(w) => push_padded_i64(&mut out, elapsed_s, w as usize),
            }
        }
        Some(out)
    }
}

#[inline]
fn push_padded_i64(out: &mut String, v: i64, min_width: usize) {
    if min_width <= 1 {
        push_i64_decimal(out, v);
        return;
    }
    let start = out.len();
    push_i64_decimal(out, v);
    let written = out.len() - start;
    if written < min_width {
        let pad = min_width - written;
        let zeros = "00000000";
        out.insert_str(start, &zeros[..pad.min(zeros.len())]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Value;

    #[test]
    fn general_matches_excel_width_measurements() {
        // Excel 16.0 实测：宽列（cap 11）与默认列宽 8.43（cap 8）
        let wide: &[(f64, &str)] = &[
            (1.0, "1"),
            (1234567890.0, "1234567890"),
            (12345678901.0, "12345678901"),
            (123456789012.0, "1.23457E+11"),
            (0.1, "0.1"),
            (1234.5678, "1234.5678"),
            (0.000012345, "0.000012345"),
            (1.23456789012, "1.23456789"),
            (-123456789012.0, "-1.23457E+11"),
            (100000000000.0, "1E+11"),
            (99999999999.0, "99999999999"),
        ];
        for (v, want) in wide {
            assert_eq!(&general_display(*v, 11), want, "wide {v}");
        }
        let narrow: &[(f64, &str)] = &[
            (1234567890.0, "1.23E+09"),
            (12345678901.0, "1.23E+10"),
            (123456789012.0, "1.23E+11"),
            (1234.5678, "1234.568"),
            (0.000012345, "1.23E-05"),
            (1.23456789012, "1.234568"),
            (-123456789012.0, "-1.2E+11"),
            (100000000000.0, "1E+11"),
            (99999999999.0, "1E+11"),
        ];
        for (v, want) in narrow {
            assert_eq!(&general_display(*v, 8), want, "narrow {v}");
        }
    }

    #[test]
    fn general_fit_is_ignored_for_explicit_formats() {
        let n = |v: f64| Value::Number(v);
        assert_eq!(format_value_fit(&n(1234.5), "0.00", 8), "1234.50");
        assert_eq!(format_value_fit(&n(123456789012.0), "", 8), "1.23E+11");
        assert_eq!(format_value_fit(&n(123456789012.0), "General", 11), "1.23457E+11");
    }

    #[test]
    fn general_display_caps_wide_precision_and_shortens_decimals_for_narrow_cols() {
        let n = |v: f64| Value::Number(v);
        // 1) 宽列下常规格式最多保留 15 位有效数字，绝不输出二进制浮点尾噪
        assert_eq!(general_display(10.0 / 3.0, 40), "3.33333333333333");
        assert_eq!(general_display(10.0 / 3.0, 80), "3.33333333333333");
        assert_eq!(general_display(1.0 / 3.0, 40), "0.333333333333333");
        assert_eq!(general_display(0.1 + 0.2, 40), "0.3");
        assert_eq!(general_display(-100.0 / 7.0, 40), "-14.2857142857143");

        // 2) 窄列下逐步自动收起小数位，不溢成 ###
        assert_eq!(general_display(10.0 / 3.0, 8), "3.333333");
        assert_eq!(general_display(10.0 / 3.0, 5), "3.333");
        assert_eq!(general_display(10.0 / 3.0, 4), "3.33");
        assert_eq!(general_display(10.0 / 3.0, 3), "3.3");
        assert_eq!(general_display(10.0 / 3.0, 2), "3");
        assert_eq!(general_display(0.5, 4), "0.5");
        assert_eq!(general_display(0.3333333, 4), "0.33");
        // 四舍五入进位导致超宽时自动改科学计数
        assert_eq!(general_display(99999.6, 5), "1E+05");

        // 3) 多段常规格式（WPS 模板常见）同样按列宽收起小数；显式数值格式不受影响
        for gen_fmt in ["", "General", "G/通用格式", "General;General;General;@", "[Red]G/通用格式"] {
            assert!(
                format_uses_general_for_number(gen_fmt, 10.0 / 3.0),
                "should treat {gen_fmt:?} as General"
            );
            assert_eq!(
                format_value_fit(&n(10.0 / 3.0), gen_fmt, 6),
                "3.3333",
                "fmt={gen_fmt:?}"
            );
        }
        for explicit in ["0.00000000", "#,##0.00", "0!.0,\"万元\""] {
            assert!(
                !format_uses_general_for_number(explicit, 10.0 / 3.0),
                "explicit {explicit:?} must not be treated as General"
            );
        }
        assert_eq!(format_value_fit(&n(10.0 / 3.0), "0.000000", 4), "3.333333");
    }

    #[test]
    fn general_wide_columns_preserve_tiny_nonzero_values() {
        for fmt in ["", "General", "G/通用格式", "General;General;General;@"] {
            for cap in [11, 18, 19, 20, 21, 40, 80] {
                for n in [1e-16, 4.9e-16, 1e-15, 1e-14, 1e-309, f64::from_bits(1)] {
                    let text = format_value_fit(&Value::Number(n), fmt, cap);
                    assert_eq!(text.parse::<f64>(), Ok(n), "fmt={fmt} cap={cap} value={n:e} text={text}");
                }
            }
        }
        assert_eq!(general_display(-4.9e-16, 40), "-4.9E-16");
        assert_eq!(general_display(0.0, 40), "0");
        assert_eq!(general_display(1.23e-13, 40), "0.000000000000123");
    }

    #[test]
    fn four_section_and_accounting_formats() {
        let n = |v: f64| Value::Number(v);
        assert_eq!(
            format_value(&n(-1234.5), "#,##0.00;(#,##0.00);\"-\""),
            "(1,234.50)"
        );
        assert_eq!(format_value(&n(0.0), "#,##0.00;(#,##0.00);\"-\""), "-");
        assert_eq!(
            format_value(
                &Value::Text("abc".into()),
                "0.00;\"负\"0.00;0;\"[\"@\"]\""
            ),
            "[abc]"
        );
        let acc = "_-* #,##0.00_-;-* #,##0.00_-;_-* \"-\"??_-;_-@_-";
        assert_eq!(format_value(&n(1234.5), acc), " 1,234.50 ");
        assert_eq!(format_value(&n(-1234.5), acc), "-1,234.50 ");
        assert_eq!(format_value(&n(0.0), acc).trim(), "-");
    }

    #[test]
    fn scientific_fraction_and_optional_decimals() {
        let n = |v: f64| Value::Number(v);
        assert_eq!(format_value(&n(12345.0), "0.00E+00"), "1.23E+04");
        assert_eq!(format_value(&n(0.000123), "0.0E-00"), "1.2E-04");
        assert_eq!(format_value(&n(2.5), "# ?/?"), "2 1/2");
        assert_eq!(format_value(&n(0.75), "?/?"), "3/4");
        assert_eq!(format_value(&n(1.5), "0.##"), "1.5");
        assert_eq!(format_value(&n(1.0), "0.##"), "1");
    }

    #[test]
    fn text_section_and_format_color() {
        assert_eq!(
            format_value(&Value::Text("ABC".into()), "\"[\"@\"]\""),
            "[ABC]"
        );
        assert_eq!(
            format_color(&Value::Number(-1.0), "#,##0;[Red]-#,##0"),
            Some([255, 0, 0])
        );
        assert_eq!(
            format_color(&Value::Number(1.0), "#,##0;[Red]-#,##0"),
            None
        );
    }

    #[test]
    fn date_time_and_currency_placements() {
        let n = |v: f64| Value::Number(v);
        assert_eq!(format_value(&n(25569.0), "yyyy-mm-dd"), "1970-01-01");
        assert_eq!(format_value(&n(25569.0), "m/d/yyyy"), "1/1/1970");
        assert_eq!(format_value(&n(25569.0), "dddd"), "Thursday");
        assert_eq!(format_value(&n(1.5), "[h]:mm:ss"), "36:00:00");
        assert_eq!(format_value(&n(0.5), "h:mm AM/PM"), "12:00 PM");
        assert_eq!(format_value(&n(0.5), "上午/下午 h:mm"), "下午 12:00");
        assert_eq!(format_value(&n(1234.5), "#,##0.00 元"), "1,234.50 元");
        assert_eq!(format_value(&n(1234.5), "[$€-407]#,##0.00"), "€1,234.50");
    }

    #[test]
    fn compiled_date_tokens_and_large_format_cache() {
        let n = |v: f64| Value::Number(v);
        // 1970-01-01 13:05:09.256 (Thursday)
        let s = 25569.0 + (13.0 * 3600.0 + 5.0 * 60.0 + 9.256) / 86400.0;
        assert_eq!(format_value(&n(s), "yyyy-mm-dd hh:mm:ss"), "1970-01-01 13:05:09");
        assert_eq!(format_value(&n(s), "yy/m/d h:m:s a/p"), "70/1/1 1:5:9 P");
        assert_eq!(format_value(&n(s), "mmmm mmm dddd ddd"), "January Jan Thursday Thu");
        assert_eq!(format_value(&n(s), "yyyy-mm-dd aaaa aaa"), "1970-01-01 星期四 周四");
        assert_eq!(format_value(&n(s), "hh:mm:ss.000"), "13:05:09.256");
        assert_eq!(format_value(&n(s), "hh:mm:ss.00"), "13:05:09.26");
        assert_eq!(format_value(&n(s), "hh:mm:ss.0"), "13:05:09.3");
        assert_eq!(format_value(&n(s), "mm:ss.000"), "05:09.256");
        assert_eq!(format_value(&n(1.5), "[h]:mm"), "36:00");
        assert_eq!(format_value(&n(1.5), "[m]:ss"), "2160:00");
        assert_eq!(format_value(&n(1.5), "[s]"), "129600");
        assert_eq!(
            format_value(&n(25569.0), "yyyy\"年\"mm\"月\"dd\"日\"_0\\!"),
            "1970年01月01日 !"
        );
        // 1904 date system: serial 0 = 1904-01-01 (Friday)
        assert_eq!(
            format_value_in(crate::model::DateSystem::D1904, &n(0.0), "yyyy-mm-dd dddd aaaa"),
            "1904-01-01 Friday 星期五"
        );
        // >128 distinct formats must remain accurate across two-generation cache rotation.
        for i in 0..600usize {
            let fmt = format!("yyyy-mm-dd\" #{i}\"");
            assert_eq!(format_value(&n(25569.0), &fmt), format!("1970-01-01 #{i}"));
        }
    }

    #[test]
    fn number_formats() {
        let n = |v: f64| Value::Number(v);
        assert_eq!(format_value(&n(1234.5), "#,##0.00"), "1,234.50");
        assert_eq!(format_value(&n(1234.5), "0.00"), "1234.50");
        assert_eq!(format_value(&n(0.126), "0.0%"), "12.6%");
        assert_eq!(format_value(&n(-9876.5), "#,##0.00"), "-9,876.50");
        assert_eq!(format_value(&n(1234.5), "¥#,##0.00"), "¥1,234.50");
        assert_eq!(format_value(&n(1234.5), ""), "1234.5");
    }

    #[test]
    fn styles_dedup() {
        let mut t = StyleTable::new();
        let a = CellStyle { bold: true, size: 12.0, ..Default::default() };
        let id1 = t.intern(a.clone());
        let id2 = t.intern(a);
        assert_eq!(id1, id2);
        let b = CellStyle { bold: false, size: 12.0, ..Default::default() };
        assert_ne!(t.intern(b), id1);
    }

    #[test]
    fn font_name_normalized_both_ways() {
        assert_eq!(normalize_font("SimSun"), "宋体");
        assert_eq!(normalize_font(" 宋体 "), "宋体");
        assert_eq!(normalize_font("SimHei"), "黑体");
        assert_eq!(normalize_font("Microsoft YaHei"), "微软雅黑");
        assert_eq!(normalize_font("DengXian"), "等线");
        assert_eq!(normalize_font("Noto Sans SC"), "思源黑体");
        assert_eq!(normalize_font("Noto Serif SC"), "思源宋体");
        assert_eq!(normalize_font("inter"), "Inter");
        assert_eq!(normalize_font("JetBrains Mono"), "JetBrains Mono");
        // 认不出来的原样保留，空串保持空
        assert_eq!(normalize_font("Calibri"), "Calibri");
        assert_eq!(normalize_font(""), "");
    }

    #[test]
    fn font_family_mapping() {
        assert_eq!(font_class(""), FontClass::Default);
        assert_eq!(font_class("宋体"), FontClass::Serif);
        assert_eq!(font_class("SimSun"), FontClass::Serif);
        assert_eq!(font_class("黑体"), FontClass::Sans);
        assert_eq!(font_class("微软雅黑"), FontClass::Sans);
        assert_eq!(font_class("等线"), FontClass::Sans);
        assert_eq!(font_class("Inter"), FontClass::Latin);
        assert_eq!(font_class("JetBrains Mono"), FontClass::Mono);
        // 未知字体回退默认
        assert_eq!(font_class("Comic Sans MS"), FontClass::Default);
    }

    #[test]
    fn styles_dedup_separates_fonts() {
        let mut t = StyleTable::new();
        let plain = CellStyle { size: 11.0, ..Default::default() };
        let song = CellStyle { size: 11.0, font: "宋体".into(), ..Default::default() };
        let hei = CellStyle { size: 11.0, font: "黑体".into(), ..Default::default() };
        let a = t.intern(plain.clone());
        assert_ne!(t.intern(song.clone()), a, "换了字体必须是另一个样式");
        assert_ne!(t.intern(hei), a);
        assert_eq!(t.intern(song), t.intern(CellStyle { font: "宋体".into(), size: 11.0, ..Default::default() }));
    }

    #[test]
    fn wave5_stack_number_formatting_matches_excel_general_and_zero_trimming() {
        assert_eq!(general_display(0.0, 11), "0");
        assert_eq!(general_display(-0.0, 11), "0");
        assert_eq!(general_display(99_999_999_999.0, 11), "99999999999");
        assert_eq!(general_display(100_000_000_000.0, 11), "1E+11");
        assert_eq!(general_display(-12345.0, 11), "-12345");
        assert_eq!(general_display(9.9999999999e11, 11), "1E+12");
        assert_eq!(crate::model::format_number(-0.0), "0");
        assert_eq!(crate::model::format_number(123.45000), "123.45");
        assert_eq!(crate::model::format_number(f64::NAN), "#NUM!");
    }

    #[test]
    fn format_cell_display_and_workbook_display_cell_respect_formats_and_date_system() {
        let mut wb = crate::model::Workbook::new_blank();
        let ym_sid = wb.styles.intern(CellStyle {
            format: "yyyy/mm".into(),
            ..Default::default()
        });
        let ymd_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let pct_sid = wb.styles.intern(CellStyle {
            format: "0.0%".into(),
            ..Default::default()
        });
        let money_sid = wb.styles.intern(CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Number(44409.0), formula: None });
            sh.set_style(0, 0, ym_sid);
            sh.set(0, 1, crate::model::Cell { value: crate::model::Value::Number(44409.0), formula: None });
            sh.set_style(0, 1, ymd_sid);
            sh.set(0, 2, crate::model::Cell { value: crate::model::Value::Number(0.25), formula: None });
            sh.set_style(0, 2, pct_sid);
            sh.set(0, 3, crate::model::Cell { value: crate::model::Value::Number(1234.5), formula: None });
            sh.set_style(0, 3, money_sid);
            sh.set(0, 4, crate::model::Cell { value: crate::model::Value::Number(44409.0), formula: None });
        }
        assert_eq!(wb.display_cell(0, 0, 0), "2021/08");
        assert_eq!(wb.display_cell(0, 0, 1), "2021-08-01");
        assert_eq!(wb.display_cell(0, 0, 2), "25.0%");
        assert_eq!(wb.display_cell(0, 0, 3), "1,234.50");
        assert_eq!(wb.display_cell(0, 0, 4), "44409");
        assert_eq!(wb.display_cell(0, 9, 9), "");

        // 1904 日期体系下同一序列号多 1462 天（2025-08-02）
        wb.date_system = crate::model::DateSystem::D1904;
        assert_eq!(wb.display_cell(0, 0, 1), "2025-08-02");
    }

    #[test]
    fn accounting_split_precompiled_and_ext_intern_o1() {
        use crate::model::DateSystem;
        let acc = "_ ¥* #,##0.00_ ;_ ¥* -#,##0.00_ ;_ ¥* \"-\"??_ ;_ @_ ";
        let pos = Value::Number(1234.5);
        let neg = Value::Number(-98.0);
        let zero = Value::Number(0.0);
        let split_pos = format_accounting_split(DateSystem::D1900, &pos, acc).unwrap();
        assert_eq!(split_pos.0, " ¥");
        assert_eq!(split_pos.1, ' ');
        assert_eq!(split_pos.2, "1,234.50 ");
        let split_neg = format_accounting_split(DateSystem::D1900, &neg, acc).unwrap();
        assert_eq!(split_neg.0, " ¥");
        assert_eq!(split_neg.2, "-98.00 ");
        let split_zero = format_accounting_split(DateSystem::D1900, &zero, acc).unwrap();
        assert_eq!(split_zero.0, " ¥");
        assert_eq!(split_zero.2.trim(), "-");

        // format_display_parts single lookup matches separate calls.
        let red_fmt = "#,##0.00;[Red](#,##0.00);\"-\"";
        let (txt, col, split) = format_display_parts(DateSystem::D1900, &neg, red_fmt, Some(11), true);
        assert_eq!(txt, format_value_in(DateSystem::D1900, &neg, red_fmt));
        assert_eq!(col, format_color(&neg, red_fmt));
        assert_eq!(split, format_accounting_split(DateSystem::D1900, &neg, red_fmt));
        // General with cap == None matches Value::display() verbatim.
        let (gen_txt, gen_col, gen_split) =
            format_display_parts(DateSystem::D1900, &Value::Number(123456789012.0), "General", None, false);
        assert_eq!(gen_txt, Value::Number(123456789012.0).display());
        assert_eq!(gen_col, None);
        assert_eq!(gen_split, None);

        // StyleTable ext_index O(1) deduplication across themes, patterns, and quotePrefix.
        let mut table = StyleTable::new();
        let base = CellStyle { bold: true, ..Default::default() };
        let t1 = crate::style_theme::XfTheme {
            font: Some(crate::style_theme::ThemeRef { idx: 4, tint: 0.25 }),
            ..Default::default()
        };
        let p1 = crate::style_ext::FillPattern {
            kind: "gray125".into(),
            fg: Some([10, 20, 30]),
            bg: None,
            fg_theme: None,
            bg_theme: None,
            fg_indexed: None,
            bg_indexed: None,
        };
        let id_plain = table.intern_with_quote(base.clone(), false);
        let id_quoted = table.intern_with_quote(base.clone(), true);
        assert_ne!(id_plain, id_quoted);
        assert_eq!(table.intern_with_quote(base.clone(), false), id_plain);
        assert_eq!(table.intern_with_quote(base.clone(), true), id_quoted);
        let id_ext = table.intern_with_ext(base.clone(), t1, Some(p1.clone()), false);
        assert_ne!(id_ext, id_plain);
        assert_eq!(table.intern_with_ext(base.clone(), t1, Some(p1.clone()), false), id_ext);
        let id_ext_q = table.intern_with_ext(base.clone(), t1, Some(p1.clone()), true);
        assert_ne!(id_ext_q, id_ext);
        assert_eq!(table.intern_with_ext(base.clone(), t1, table.pattern_of(id_ext_q).cloned(), true), id_ext_q);

        // Mutating an existing style's theme/quote/pattern/diag must keep `index` & `ext_index`
        // consistent so subsequent `intern(s)` calls never leak duplicate IDs.
        let plain_s = CellStyle { italic: true, ..Default::default() };
        let id1 = table.intern(plain_s.clone());
        table.set_theme(id1, t1);
        let id2 = table.intern(plain_s.clone());
        assert_ne!(id2, id1);
        assert_eq!(table.intern(plain_s.clone()), id2);
        let count_after_theme = table.len();
        assert_eq!(table.intern(plain_s.clone()), id2);
        assert_eq!(table.len(), count_after_theme);

        table.set_quote(id2, true);
        let id3 = table.intern(plain_s.clone());
        assert_ne!(id3, id2);
        assert_eq!(table.intern(plain_s.clone()), id3);

        table.set_pattern(id3, p1);
        let id4 = table.intern(plain_s.clone());
        assert_ne!(id4, id3);
        assert_eq!(table.intern(plain_s.clone()), id4);

        let diag = crate::style_ext::DiagBorder {
            style: "thin".into(),
            color: [1, 2, 3],
            color_theme: None,
            down: true,
            up: false,
        };
        table.set_diag(id4, diag.clone());
        let id5 = table.intern(plain_s.clone());
        assert_ne!(id5, id4);
        assert_eq!(table.intern(plain_s), id5);
        let mut diag_s = CellStyle { italic: true, ..Default::default() };
        diag_s.diagonal = Some(diag);
        assert_eq!(table.intern(diag_s), id4);
    }

    fn assert_ext_index_invariants(table: &StyleTable) {
        let inner = &table.0;
        assert_eq!(inner.styles.len(), inner.themes.len());
        assert_eq!(inner.styles.len(), inner.patterns.len());
        assert_eq!(inner.styles.len(), inner.quotes.len());
        // 1) Every style ID must be present in its exact current ext_hash bucket.
        for i in 0..inner.styles.len() {
            let id = i as u16;
            let ek = ext_hash_of(
                &inner.styles[i],
                inner.themes[i],
                inner.patterns[i].as_ref(),
                inner.quotes[i],
            );
            let bucket = inner
                .ext_index
                .get(&ek)
                .unwrap_or_else(|| panic!("style id {id} missing from ext_index"));
            assert!(
                bucket.as_slice().contains(&id),
                "style id {id} missing from bucket for hash {ek:#x}"
            );
        }
        // 2) Every bucket must be non-empty, strictly ascending, and match its key.
        let mut total_indexed = 0usize;
        for (&ek, bucket) in &inner.ext_index {
            let ids = bucket.as_slice();
            assert!(!ids.is_empty(), "empty bucket in ext_index for {ek:#x}");
            for w in ids.windows(2) {
                assert!(w[0] < w[1], "bucket not strictly ascending: {ids:?}");
            }
            for &id in ids {
                let i = id as usize;
                assert!(i < inner.styles.len(), "stale out-of-range id {id}");
                let actual = ext_hash_of(
                    &inner.styles[i],
                    inner.themes[i],
                    inner.patterns[i].as_ref(),
                    inner.quotes[i],
                );
                assert_eq!(actual, ek, "stale hash key for style id {id}");
                total_indexed += 1;
            }
        }
        assert_eq!(total_indexed, inner.styles.len(), "indexed id count mismatch");
    }

    #[test]
    fn style_bucket_and_hash_collision_handling() {
        // Direct StyleBucket unit coverage.
        let mut b = StyleBucket::One(10);
        b.insert(10);
        assert_eq!(b.as_slice(), &[10]);
        b.insert(3);
        assert_eq!(b.as_slice(), &[3, 10]);
        b.insert(7);
        b.insert(7);
        b.insert(20);
        assert_eq!(b.as_slice(), &[3, 7, 10, 20]);
        assert!(!b.remove(99));
        assert!(!b.remove(7));
        assert_eq!(b.as_slice(), &[3, 10, 20]);
        assert!(!b.remove(3));
        assert!(!b.remove(20));
        assert!(matches!(b, StyleBucket::One(10)));
        assert!(!b.remove(5));
        assert!(b.remove(10));

        // Forced hash collision inside StyleTable: place three distinct styles under one hash key
        // and verify lookup_by_hash resolves every colliding entry accurately.
        let mut table = StyleTable::new();
        let s_a = CellStyle { bold: true, color: [1, 2, 3], ..Default::default() };
        let s_b = CellStyle { italic: true, color: [4, 5, 6], ..Default::default() };
        let s_c = CellStyle { underline: true, color: [7, 8, 9], ..Default::default() };
        let id_a = table.intern(s_a.clone());
        let id_b = table.intern(s_b.clone());
        let id_c = table.intern(s_c.clone());
        let plain = crate::style_theme::XfTheme::default();
        let forced_key = 0xDEAD_BEEF_CAFE_BABEu64;
        {
            let inner = std::sync::Arc::make_mut(&mut table.0);
            insert_bucket(&mut inner.ext_index, forced_key, id_c);
            insert_bucket(&mut inner.ext_index, forced_key, id_a);
            insert_bucket(&mut inner.ext_index, forced_key, id_b);
        }
        assert_eq!(
            StyleTable::lookup_by_hash(&table.0, forced_key, &s_a, plain, None, false),
            Some(id_a)
        );
        assert_eq!(
            StyleTable::lookup_by_hash(&table.0, forced_key, &s_b, plain, None, false),
            Some(id_b)
        );
        assert_eq!(
            StyleTable::lookup_by_hash(&table.0, forced_key, &s_c, plain, None, false),
            Some(id_c)
        );
        let missing = CellStyle { strikethrough: true, ..Default::default() };
        assert_eq!(
            StyleTable::lookup_by_hash(&table.0, forced_key, &missing, plain, None, false),
            None
        );
    }

    #[test]
    fn style_table_mutators_reindex_and_canonicalize_neg_zero() {
        let mut table = StyleTable::new();
        let plain_s = CellStyle { bold: true, size: 12.0, ..Default::default() };
        let t1 = crate::style_theme::XfTheme {
            font: Some(crate::style_theme::ThemeRef { idx: 4, tint: 0.0 }),
            fill: Some(crate::style_theme::ThemeRef { idx: 5, tint: -0.0 }),
        };
        let t1_neg = crate::style_theme::XfTheme {
            font: Some(crate::style_theme::ThemeRef { idx: 4, tint: -0.0 }),
            fill: Some(crate::style_theme::ThemeRef { idx: 5, tint: 0.0 }),
        };
        let p1 = crate::style_ext::FillPattern {
            kind: "lightGrid".into(),
            fg: Some([10, 20, 30]),
            bg: Some([200, 210, 220]),
            fg_theme: Some((2, -0.0)),
            bg_theme: Some((3, 0.0)),
            fg_indexed: None,
            bg_indexed: None,
        };
        let p1_pos = crate::style_ext::FillPattern {
            fg_theme: Some((2, 0.0)),
            bg_theme: Some((3, -0.0)),
            ..p1.clone()
        };
        let diag_neg = crate::style_ext::DiagBorder {
            style: "thin".into(),
            color: [9, 8, 7],
            color_theme: Some((1, -0.0)),
            up: true,
            down: false,
        };
        let diag_pos = crate::style_ext::DiagBorder {
            color_theme: Some((1, 0.0)),
            ..diag_neg.clone()
        };

        // -0.0 vs +0.0 must hash identically and deduplicate without linear scan.
        let id_zero = table.intern_with_ext(
            CellStyle { size: -0.0, diagonal: Some(diag_neg), ..Default::default() },
            t1,
            Some(p1.clone()),
            false,
        );
        let id_zero_dup = table.intern_with_ext(
            CellStyle { size: 0.0, diagonal: Some(diag_pos.clone()), ..Default::default() },
            t1_neg,
            Some(p1_pos),
            false,
        );
        assert_eq!(id_zero, id_zero_dup);
        assert_eq!(
            table.find_style_with_ext(
                &CellStyle { size: 0.0, diagonal: Some(diag_pos), ..Default::default() },
                t1_neg,
                Some(&p1),
                false,
            ),
            Some(id_zero)
        );
        assert_ext_index_invariants(&table);

        // Mutating style B to equal an existing style A puts both in the same bucket;
        // lookups return the lowest ID, and mutating B away keeps A intact.
        let id_a = table.intern(plain_s.clone());
        let id_b = table.intern_with_ext(plain_s.clone(), t1, None, false);
        assert_ne!(id_a, id_b);
        table.set_theme(id_b, crate::style_theme::XfTheme::default());
        assert_ext_index_invariants(&table);
        assert_eq!(table.intern(plain_s.clone()), id_a);
        assert_eq!(
            table.find_style_with_ext(&plain_s, t1, None, false),
            None,
            "old theme key must be evicted from ext_index"
        );
        // Move id_b to quoted, then patterned, then diagonal — id_a stays findable at every step.
        table.set_quote(id_b, true);
        assert_ext_index_invariants(&table);
        assert_eq!(table.intern(plain_s.clone()), id_a);
        assert_eq!(table.intern_with_quote(plain_s.clone(), true), id_b);

        table.set_pattern(id_b, p1.clone());
        assert_ext_index_invariants(&table);
        assert_eq!(
            table.find_style_with_ext(&plain_s, Default::default(), Some(&p1), true),
            Some(id_b)
        );
        assert_eq!(table.find_style_with_ext(&plain_s, Default::default(), None, true), None);

        let diag = crate::style_ext::DiagBorder {
            style: "medium".into(),
            color: [11, 22, 33],
            color_theme: None,
            up: false,
            down: true,
        };
        table.set_diag(id_b, diag.clone());
        assert_ext_index_invariants(&table);
        let mut with_diag = plain_s.clone();
        with_diag.diagonal = Some(diag.clone());
        assert_eq!(
            table.find_style_with_ext(&with_diag, Default::default(), Some(&p1), true),
            Some(id_b)
        );
        assert_eq!(
            table.find_style_with_ext(&plain_s, Default::default(), Some(&p1), true),
            None
        );

        // No-op mutators must not trigger CoW clone.
        let snap = table.clone();
        table.set_theme(id_b, crate::style_theme::XfTheme::default());
        table.set_pattern(id_b, p1);
        table.set_diag(id_b, diag);
        table.set_quote(id_b, true);
        assert!(table.ptr_eq(&snap), "no-op set_* calls must keep Arc shared");
    }

    #[test]
    fn style_table_unchanged_prefix_len_lineage_and_mutations() {
        let mut root = StyleTable::new();
        for i in 0..8u8 {
            root.intern(CellStyle {
                fill: Some([i, i.wrapping_mul(3), i.wrapping_mul(7)]),
                ..Default::default()
            });
        }
        let root_len = root.len();
        assert_eq!(root.unchanged_prefix_len(&root), root_len);

        // Append-only single-hop & multi-hop CoW forks preserve full prefix.
        let mut hop1 = root.clone();
        assert_eq!(root.unchanged_prefix_len(&hop1), root_len);
        hop1.intern(CellStyle { bold: true, ..Default::default() });
        assert!(!root.ptr_eq(&hop1));
        assert_eq!(root.unchanged_prefix_len(&hop1), root_len);
        assert_eq!(hop1.unchanged_prefix_len(&root), root_len);

        let mut hop2 = hop1.clone();
        hop2.intern(CellStyle { italic: true, ..Default::default() });
        assert_eq!(root.unchanged_prefix_len(&hop2), root_len);
        assert_eq!(hop1.unchanged_prefix_len(&hop2), hop1.len());

        // Sibling divergence at index `root_len` must NOT falsely mark `hop1` vs `sibling` equal.
        let mut sibling = root.clone();
        sibling.intern(CellStyle { underline: true, ..Default::default() });
        assert_eq!(hop1.unchanged_prefix_len(&sibling), 0);
        assert_eq!(root.unchanged_prefix_len(&sibling), root_len);

        // In-place mutation on child clamps unchanged_prefix_len to mutated_idx.
        let mut mutated_child = hop2.clone();
        mutated_child.set_quote(4, true);
        assert_eq!(root.unchanged_prefix_len(&mutated_child), 4);
        assert_eq!(hop1.unchanged_prefix_len(&mutated_child), 4);
        assert_eq!(hop2.unchanged_prefix_len(&mutated_child), 4);
        mutated_child.set_theme(
            0,
            crate::style_theme::XfTheme {
                font: Some(crate::style_theme::ThemeRef { idx: 2, tint: 0.1 }),
                fill: None,
            },
        );
        assert_eq!(root.unchanged_prefix_len(&mutated_child), 0);

        // In-place mutation on an ancestor invalidates its snapshot_id.
        let mut anc = StyleTable::new();
        let sid = anc.intern(CellStyle { bold: true, ..Default::default() });
        let mut child = anc.clone();
        child.intern(CellStyle { italic: true, ..Default::default() });
        assert_eq!(anc.unchanged_prefix_len(&child), anc.len());
        anc.set_quote(sid, true);
        assert_eq!(anc.unchanged_prefix_len(&child), 0);

        // Exceeding MAX_STYLE_ANCESTORS retains the earliest root checkpoint at index 0.
        let mut chain = root.clone();
        for k in 0..(MAX_STYLE_ANCESTORS + 10) {
            let _pin = chain.clone();
            chain.intern(CellStyle {
                format: format!("0.0\"{k}\""),
                ..Default::default()
            });
        }
        assert_eq!(root.unchanged_prefix_len(&chain), root_len);
    }

    #[test]
    fn style_table_5000_styles_intern_and_find_o1() {
        let mut table = StyleTable::new();
        let n = 5_000usize;
        let mut specs = Vec::with_capacity(n);
        let mut ids = Vec::with_capacity(n);

        let t0 = std::time::Instant::now();
        for i in 0..n {
            let s = CellStyle {
                bold: i % 2 == 0,
                italic: i % 3 == 0,
                underline: i % 5 == 0,
                fill: Some([(i & 0xFF) as u8, ((i >> 8) & 0xFF) as u8, ((i * 37) & 0xFF) as u8]),
                format: if i % 4 == 0 {
                    format!("#,##0.0\"u{}\"", i % 17)
                } else {
                    String::new()
                },
                ..Default::default()
            };
            let theme = if i % 7 == 0 {
                crate::style_theme::XfTheme {
                    font: Some(crate::style_theme::ThemeRef {
                        idx: (i % 10) as u8,
                        tint: ((i % 5) as f32) * 0.1,
                    }),
                    fill: None,
                }
            } else {
                crate::style_theme::XfTheme::default()
            };
            let pat = (i % 11 == 0).then(|| crate::style_ext::FillPattern {
                kind: "solid".into(),
                fg: s.fill,
                ..Default::default()
            });
            let quote = i % 13 == 0;
            let id = table.intern_with_ext(s.clone(), theme, pat.clone(), quote);
            ids.push(id);
            specs.push((s, theme, pat, quote));
        }
        // Re-interning all 5,000 styles must hit existing IDs with zero growth.
        let len_after_insert = table.len();
        assert_eq!(len_after_insert, n + 1);
        for (idx, (s, theme, pat, quote)) in specs.iter().enumerate() {
            assert_eq!(
                table.find_style_with_ext(s, *theme, pat.as_ref(), *quote),
                Some(ids[idx])
            );
            assert_eq!(
                table.intern_with_ext(s.clone(), *theme, pat.clone(), *quote),
                ids[idx]
            );
        }
        // 5,000 guaranteed misses must also return None in O(1).
        for i in 0..n {
            let miss = CellStyle {
                strikethrough: true,
                color: [(i & 0xFF) as u8, ((i >> 8) & 0xFF) as u8, 255],
                ..Default::default()
            };
            assert_eq!(
                table.find_style_with_ext(&miss, Default::default(), None, false),
                None
            );
        }
        let elapsed = t0.elapsed();
        assert_eq!(table.len(), len_after_insert);
        assert_ext_index_invariants(&table);
        assert!(
            elapsed.as_secs_f64() < 5.0,
            "5,000-style intern + lookup + miss took too long: {elapsed:?}"
        );
    }
}
