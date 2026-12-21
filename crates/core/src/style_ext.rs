//! C18.2：图案填充与对角线边框的「保真」模型。
//!
//! 这些属性不进 `CellStyle`（那是热路径上的紧凑结构），而是按样式号挂在
//! `StyleTable` 的平行表里：读盘时记下来，保存时按原 patternType / diagonal 写回，
//! 改别的属性不会把它们抹掉。渲染暂未建模，状态如实记为实施中。

use crate::style::StyleTable;
use std::path::Path;

/// 全部 17 种标准 OOXML / WPS / Excel 非纯色填充图案（ECMA-376 §18.18.55 `ST_PatternType`），
/// 元组格式：`(OOXML 名称, 中文名称, 英文名称, BIFF8 fls 编码)`。
pub const PATTERN_STYLES: &[(&str, &str, &str, u8)] = &[
    ("darkGray", "75% 灰色", "75% Gray", 3),
    ("mediumGray", "50% 灰色", "50% Gray", 2),
    ("lightGray", "25% 灰色", "25% Gray", 4),
    ("gray125", "12.5% 灰色", "12.5% Gray", 17),
    ("gray0625", "6.25% 灰色", "6.25% Gray", 18),
    ("darkHorizontal", "水平条纹", "Horizontal Stripe", 5),
    ("darkVertical", "垂直条纹", "Vertical Stripe", 6),
    ("darkDown", "逆对角线条纹", "Reverse Diagonal Stripe", 7),
    ("darkUp", "对角线条纹", "Diagonal Stripe", 8),
    ("darkGrid", "对角线剖面线", "Diagonal Crosshatch", 9),
    ("darkTrellis", "粗对角线剖面线", "Thick Diagonal Crosshatch", 10),
    ("lightHorizontal", "细水平条纹", "Thin Horizontal Stripe", 11),
    ("lightVertical", "细垂直条纹", "Thin Vertical Stripe", 12),
    ("lightDown", "细逆对角线条纹", "Thin Reverse Diagonal Stripe", 13),
    ("lightUp", "细对角线条纹", "Thin Diagonal Stripe", 14),
    ("lightGrid", "细水平剖面线", "Thin Horizontal Crosshatch", 15),
    ("lightTrellis", "细对角线剖面线", "Thin Diagonal Crosshatch", 16),
];

/// 用户在「设置单元格格式 → 填充/图案」中设置的紧凑图案填充（1..=17 对应 `PATTERN_STYLES`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SimpleFillPattern {
    /// 1..=17 对应 `PATTERN_STYLES[kind - 1]`；0 表示无图案。
    pub kind: u8,
    /// 图案前景色 RGB。
    pub fg: [u8; 3],
}

impl SimpleFillPattern {
    /// 供 `StyleTable::intern_derived` 识别的瞬态清除哨兵（驻留后统一归一化为 `None` 并清除外部平行图案表条目）。
    pub const CLEAR: Self = Self {
        kind: 0,
        fg: [0, 0, 0],
    };

    #[inline]
    pub fn ooxml_name(self) -> &'static str {
        self.kind
            .checked_sub(1)
            .and_then(|i| PATTERN_STYLES.get(i as usize))
            .map_or("none", |entry| entry.0)
    }

    #[inline]
    pub fn biff_fls(self) -> u8 {
        self.kind
            .checked_sub(1)
            .and_then(|i| PATTERN_STYLES.get(i as usize))
            .map_or(0, |entry| entry.3)
    }

    #[inline]
    pub fn from_ooxml_name(name: &str) -> u8 {
        PATTERN_STYLES
            .iter()
            .position(|entry| entry.0.eq_ignore_ascii_case(name))
            .map_or(0, |i| (i + 1) as u8)
    }

    #[inline]
    pub fn to_fill_pattern(self, bg: Option<[u8; 3]>) -> FillPattern {
        FillPattern {
            kind: self.ooxml_name().to_string(),
            fg: Some(self.fg),
            bg,
            fg_theme: None,
            bg_theme: None,
            fg_indexed: None,
            bg_indexed: None,
        }
    }
}

/// An edit to the independent fill controls. An absent field inherits from each
/// source style. An explicit empty background or kind zero clears that layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FillEdit {
    pub background: Option<Option<[u8; 3]>>,
    pub kind: Option<u8>,
    pub foreground: Option<[u8; 3]>,
}

impl FillEdit {
    /// Merge only touched controls into the individual cell's projected style.
    pub fn apply_to(self, style: &mut crate::style::CellStyle) {
        if let Some(bg) = self.background {
            style.fill = bg;
        }
        if let Some(kind) = self.kind {
            if kind == 0 {
                style.fill_pattern = Some(SimpleFillPattern::CLEAR);
                return;
            }
            let fg = style.fill_pattern.map_or([0; 3], |p| p.fg);
            style.fill_pattern = Some(SimpleFillPattern { kind, fg });
        }
        if let (Some(fg), Some(pattern)) = (self.foreground, style.fill_pattern.as_mut()) {
            pattern.fg = fg;
        }
    }
}

#[inline]
fn opt_theme_eq(a: Option<(u8, f32)>, b: Option<(u8, f32)>) -> bool {
    match (a, b) {
        (Some((ai, at)), Some((bi, bt))) => {
            ai == bi && (at == bt || (at.is_nan() && bt.is_nan()))
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct FillPattern {
    /// `patternType` 原值：gray125、lightGrid、darkTrellis…
    pub kind: String,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub fg_theme: Option<(u8, f32)>,
    pub bg_theme: Option<(u8, f32)>,
    pub fg_indexed: Option<u8>,
    pub bg_indexed: Option<u8>,
}

impl PartialEq for FillPattern {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            kind,
            fg,
            bg,
            fg_theme,
            bg_theme,
            fg_indexed,
            bg_indexed,
        } = self;
        *kind == other.kind
            && *fg == other.fg
            && *bg == other.bg
            && opt_theme_eq(*fg_theme, other.fg_theme)
            && opt_theme_eq(*bg_theme, other.bg_theme)
            && *fg_indexed == other.fg_indexed
            && *bg_indexed == other.bg_indexed
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DiagBorder {
    /// `diagonal` 的 style 原值
    pub style: String,
    pub color: [u8; 3],
    pub color_theme: Option<(u8, f32)>,
    pub up: bool,
    pub down: bool,
}

impl PartialEq for DiagBorder {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            style,
            color,
            color_theme,
            up,
            down,
        } = self;
        *style == other.style
            && *color == other.color
            && opt_theme_eq(*color_theme, other.color_theme)
            && *up == other.up
            && *down == other.down
    }
}

#[derive(Clone, Debug, Default)]
pub struct StyleExt {
    pub patterns: Vec<Option<FillPattern>>,
    pub diags: Vec<Option<DiagBorder>>,
    /// 每个 cellXfs 的 fillId / borderId
    pub xf_fill: Vec<u16>,
    pub xf_border: Vec<u16>,
    /// 每个 cellXfs 是否带 quotePrefix
    pub xf_quote: Vec<bool>,
}

/// 解析 styles.xml 的 fills 与 borders（只取图案与对角线这两类未建模属性）
pub fn load(path: &Path) -> StyleExt {
    let Ok(file) = std::fs::File::open(path) else { return StyleExt::default() };
    let Ok(mut zip) = zip::ZipArchive::new(file) else { return StyleExt::default() };
    let Some(xml) = crate::fixups::read_zip_part_string_limited(
        &mut zip,
        "xl/styles.xml",
        crate::fixups::MAX_META_PART_BYTES,
    ) else {
        return StyleExt::default();
    };
    parse(&xml)
}

pub fn parse(xml: &str) -> StyleExt {
    let mut out = StyleExt::default();
    let fills = section(xml, "fills");
    for item in split_items(&fills, "fill") {
        out.patterns.push(pattern_of(&item));
    }
    let borders = section(xml, "borders");
    for item in split_items(&borders, "border") {
        out.diags.push(diag_of(&item));
    }
    let xfs = section(xml, "cellXfs");
    for xf in split_items(&xfs, "xf") {
        out.xf_fill.push(num(&xf, "fillId").unwrap_or(0) as u16);
        out.xf_border.push(num(&xf, "borderId").unwrap_or(0) as u16);
        let q = attr(&xf, "quotePrefix").map(|v| v == "1" || v == "true").unwrap_or(false);
        out.xf_quote.push(q);
    }
    out
}

fn pattern_of(item: &str) -> Option<FillPattern> {
    let pf = tag_start(item, "patternFill")?;
    let kind = attr(&pf, "patternType")?;
    if kind.is_empty() || kind == "none" {
        return None;
    }
    let (fg, fg_theme, fg_indexed) = color_of(item, "fgColor");
    let (bg, bg_theme, bg_indexed) = color_of(item, "bgColor");
    Some(FillPattern { kind, fg, bg, fg_theme, bg_theme, fg_indexed, bg_indexed })
}

fn diag_of(item: &str) -> Option<DiagBorder> {
    let bhead = tag_start(item, "border").unwrap_or_else(|| item.to_string());
    let up = attr(&bhead, "diagonalUp").map(|v| v == "1" || v == "true").unwrap_or(false);
    let down = attr(&bhead, "diagonalDown").map(|v| v == "1" || v == "true").unwrap_or(false);
    let diag = tag_block(item, "diagonal")?;
    let head = tag_start(item, "diagonal")?;
    let style = attr(&head, "style").unwrap_or_default();
    if style.is_empty() || style == "none" {
        return None;
    }
    let (rgb, theme, _) = color_of(&diag, "color");
    Some(DiagBorder { style, color: rgb.unwrap_or([0, 0, 0]), color_theme: theme, up, down })
}

/// 取某色标签的 RGB 与主题引用；`<diagonal>` 里的 `<color>` 用 diagonalColor 这个假名查
fn color_of(item: &str, tag: &str) -> (Option<[u8; 3]>, Option<(u8, f32)>, Option<u8>) {
    let seg = match tag_start(item, tag) {
        Some(s) => s,
        None => return (None, None, None),
    };
    let theme = num(&seg, "theme").map(|i| (i as u8, float(&seg, "tint").unwrap_or(0.0)));
    let rgb = attr(&seg, "rgb").and_then(|s| hex6(&s));
    let indexed = num(&seg, "indexed").map(|i| i.min(255) as u8);
    (rgb, theme, indexed)
}

fn hex6(s: &str) -> Option<[u8; 3]> {
    let t = s.trim();
    let t = if t.len() == 8 { &t[2..] } else { t };
    if t.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(t, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// `<tag ...>…</tag>` 整段（含子元素）
fn tag_block(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let i = xml.find(&open)?;
    let rest = &xml[i..];
    let close = format!("</{tag}>");
    let end = rest.find(&close)? + close.len();
    Some(rest[..end].to_string())
}

fn tag_start(xml: &str, tag: &str) -> Option<String> {
    let pat = format!("<{tag}");
    let i = xml.find(&pat)?;
    let rest = &xml[i..];
    let end = rest.find('>')?;
    Some(rest[..=end].to_string())
}

fn attr(head: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=\"");
    let i = head.find(&pat)? + pat.len();
    let rest = &head[i..];
    let e = rest.find('"')?;
    Some(rest[..e].to_string())
}

fn num(head: &str, key: &str) -> Option<u32> {
    attr(head, key)?.trim().parse().ok()
}

fn float(head: &str, key: &str) -> Option<f32> {
    attr(head, key)?.trim().parse().ok()
}

fn section(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let Some(i) = xml.find(&open) else { return String::new() };
    let rest = &xml[i..];
    let close = format!("</{tag}>");
    let end = rest.find(&close).map(|e| e + close.len()).unwrap_or(rest.len());
    rest[..end].to_string()
}

fn split_items(block: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut i = 0;
    while let Some(p) = block[i..].find(&open) {
        let start = i + p;
        let after = &block[start..];
        // `<fill` 也匹配 `<fills`，`<border` 也匹配 `<borders`：标签名后必须是空白/>//
        let next = after.as_bytes().get(open.len()).copied().unwrap_or(b'>');
        if !(next == b' ' || next == b'>' || next == b'/') {
            i = start + open.len();
            continue;
        }
        if let Some(gt) = after.find('>') {
            if after[..gt].ends_with('/') {
                out.push(after[..=gt].to_string());
                i = start + gt + 1;
                continue;
            }
        }
        let Some(c) = after.find(&close) else { break };
        out.push(after[..c + close.len()].to_string());
        i = start + c + close.len();
    }
    out
}

/// 把解析结果挂到样式表上
pub fn attach(styles: &mut StyleTable, ext: &StyleExt, id: u16, xf_index: u16) {
    if let Some(fill_id) = ext.xf_fill.get(xf_index as usize) {
        if let Some(p) = ext.patterns.get(*fill_id as usize).cloned().flatten() {
            styles.set_pattern(id, p);
        }
    }
    if ext.xf_quote.get(xf_index as usize).copied().unwrap_or(false) {
        styles.set_quote(id, true);
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_and_diagonal_parse() {
        let xml = r#"<styleSheet><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"><fgColor rgb="FF808080"/><bgColor rgb="FFFFFFFF"/></patternFill></fill></fills><borders count="1"><border diagonalUp="1" diagonalDown="0"><left/><diagonal style="thin"><color rgb="FF9C0006"/></diagonal></border></borders><cellXfs count="2"><xf fillId="1" borderId="0"/><xf fillId="0" borderId="0"/></cellXfs></styleSheet>"#;
        let e = parse(xml);
        assert_eq!(e.patterns.len(), 2);
        assert!(e.patterns[0].is_none());
        let p = e.patterns[1].as_ref().unwrap();
        assert_eq!(p.kind, "gray125");
        assert_eq!(p.fg, Some([0x80, 0x80, 0x80]));
        assert_eq!(p.bg, Some([0xFF, 0xFF, 0xFF]));
        let d = e.diags[0].as_ref().unwrap();
        assert_eq!(d.style, "thin");
        assert_eq!(d.color, [0x9C, 0x00, 0x06]);
        assert!(d.up && !d.down);
        assert_eq!(e.xf_fill, vec![1, 0]);
    }
}
