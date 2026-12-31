//! 老式 .xls（BIFF8）的单元格样式（含字体颜色、单元格填充底色、自定义调色板、边框、整行/整列样式）。
//!
//! calamine 只给值，不给 .xls 样式。这里解析 PALETTE / FONT / FORMAT / XF 四类全局记录，
//! 再把每个工作表里的 COLINFO / ROW / 单元格记录的 XF 索引接上，完整还原字体、字号、
//! 粗斜体/下划线/删除线、字体颜色、填充背景色、四边边框、对齐、换行和数字格式。

use crate::style::CellStyle;
use std::collections::HashMap;
use std::path::Path;

const BOUNDSHEET: u16 = 0x0085;
const FONT: u16 = 0x0031;
const FORMAT: u16 = 0x041E;
const XF: u16 = 0x00E0;
const PALETTE_REC: u16 = 0x0092;
const COLINFO: u16 = 0x007D;
const ROW_REC: u16 = 0x0208;

const LABELSST: u16 = 0x00FD;
const LABEL: u16 = 0x0204;
const NUMBER: u16 = 0x0203;
const RK: u16 = 0x027E;
const MULRK: u16 = 0x00BD;
const BOOLERR: u16 = 0x0205;
const BLANK: u16 = 0x0201;
const MULBLANK: u16 = 0x00BE;
const FORMULA: u16 = 0x0006;

fn u16le(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}
fn u32le(b: &[u8], at: usize) -> Option<u32> {
    let mut v = [0u8; 4];
    for i in 0..4 {
        v[i] = *b.get(at + i)?;
    }
    Some(u32::from_le_bytes(v))
}

/// BIFF8 内置数字格式（常用的一部分）
pub fn builtin_format(id: u16) -> Option<&'static str> {
    Some(match id {
        0 => "",
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        5 => "¥#,##0",
        6 => "¥#,##0;[Red]-¥#,##0",
        7 => "¥#,##0.00",
        8 => "¥#,##0.00;[Red]-¥#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "mm-dd-yy",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "yyyy-mm-dd h:mm",
        37 => "#,##0;(#,##0)",
        38 => "#,##0;[Red](#,##0)",
        39 => "#,##0.00;(#,##0.00)",
        40 => "#,##0.00;[Red](#,##0.00)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => return None,
    })
}

/// `.xls` 里只存编号、不带 FORMAT 记录的内置格式。Excel 按系统区域解释这些编号，
/// 这里取简体中文区域的写法（ECMA-376 §18.8.30 zh-cn，37–44 与中文版 Excel 一致）。
/// 文件自带同号 FORMAT 记录时以记录为准。
pub(crate) fn biff8_builtin_format(id: u16) -> Option<&'static str> {
    Some(match id {
        27 | 36 | 50 | 52 | 57 => "yyyy\"年\"m\"月\"",
        28 | 29 | 51 | 53 | 54 | 58 => "m\"月\"d\"日\"",
        30 => "m-d-yy",
        31 => "yyyy\"年\"m\"月\"d\"日\"",
        32 => "h\"时\"mm\"分\"",
        33 => "h\"时\"mm\"分\"ss\"秒\"",
        34 | 55 => "上午/下午h\"时\"mm\"分\"",
        35 | 56 => "上午/下午h\"时\"mm\"分\"ss\"秒\"",
        37 => "#,##0;-#,##0",
        38 => "#,##0;[Red]-#,##0",
        39 => "#,##0.00;-#,##0.00",
        40 => "#,##0.00;[Red]-#,##0.00",
        41 => "_-* #,##0_-;-* #,##0_-;_-* \"-\"_-;_-@_-",
        42 => "_-¥* #,##0_-;-¥* #,##0_-;_-¥* \"-\"_-;_-@_-",
        43 => "_-* #,##0.00_-;-* #,##0.00_-;_-* \"-\"??_-;_-@_-",
        44 => "_-¥* #,##0.00_-;-¥* #,##0.00_-;_-¥* \"-\"??_-;_-@_-",
        _ => return builtin_format(id),
    })
}

/// BIFF8 标准 64 项调色板（0..7 为基础 8 色，8..63 为可由 PALETTE 记录重定义的 56 色）
pub(super) const DEFAULT_PALETTE: [[u8; 3]; 64] = [
    [0, 0, 0],       [255, 255, 255], [255, 0, 0],     [0, 255, 0],
    [0, 0, 255],     [255, 255, 0],   [255, 0, 255],   [0, 255, 255],
    [0, 0, 0],       [255, 255, 255], [255, 0, 0],     [0, 255, 0],
    [0, 0, 255],     [255, 255, 0],   [255, 0, 255],   [0, 255, 255],
    [128, 0, 0],     [0, 128, 0],     [0, 0, 128],     [128, 128, 0],
    [128, 0, 128],   [0, 128, 128],   [192, 192, 192], [128, 128, 128],
    [153, 153, 255], [153, 51, 102],  [255, 255, 204], [204, 255, 255],
    [102, 0, 102],   [255, 128, 128], [0, 102, 204],   [204, 204, 255],
    [0, 0, 128],     [255, 0, 255],   [255, 255, 0],   [0, 255, 255],
    [128, 0, 128],   [128, 0, 0],     [0, 128, 128],   [0, 0, 255],
    [0, 204, 255],   [204, 255, 255], [204, 255, 204], [255, 255, 153],
    [153, 204, 255], [255, 153, 204], [204, 153, 255], [255, 204, 153],
    [51, 102, 255],  [51, 204, 204],  [153, 204, 0],   [255, 204, 0],
    [255, 153, 0],   [255, 102, 0],   [102, 102, 153], [150, 150, 150],
    [0, 51, 102],    [51, 153, 102],  [0, 51, 0],      [51, 51, 0],
    [153, 51, 0],    [153, 51, 102],  [51, 51, 153],   [51, 51, 51],
];

fn lookup_palette(palette: &[[u8; 3]; 64], idx: u16) -> [u8; 3] {
    if (idx as usize) < palette.len() {
        palette[idx as usize]
    } else {
        // 64 / 0x7FFF = 系统窗口前景色（默认黑）
        [0, 0, 0]
    }
}

// FONT family and charset emitted by the native BIFF8 writer.
pub(crate) const FONT_FAMILY: u8 = 2;
/// 一个 `.xls` 最多能带的自定义数字格式（编号 ≥ 164）。实测 Excel：第 207 种起静默变成“常规”，
/// 再多十几种则整个文件拒绝打开；Excel 自己在界面上也只允许新增 206 种。
pub(crate) const MAX_CUSTOM_FORMATS: usize = 206;
pub(crate) const FONT_CHARSET: u8 = 0x86;

#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedFont {
    pub height_twips: u16,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub double_underline: bool,
    pub accounting_underline: bool,
    pub strikethrough: bool,
    pub vert_align: u8,
    pub color: [u8; 3],
    pub name: String,
    pub norm_name: String,
    pub automatic_color: bool,
}

#[derive(Clone, Debug, Default)]
struct RawFontRec {
    unmodeled_rich: bool,
    height_twips: u16,
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    strikethrough: bool,
    vert_align: u8,
    icv: u16,
    name: String,
}

#[derive(Clone, Debug, Default)]
struct RawXfRec {
    font: u16,
    format: u16,
    halign: u8,
    valign: u8,
    wrap: bool,
    shrink_to_fit: bool,
    rotation: u8,
    indent: u8,
    /// 四条边的 BIFF 线型码，顺序：左、右、上、下
    borders: [u8; 4],
    /// 四条边的原始调色板索引
    border_icvs: [u16; 4],
    diag_flags: u8,
    diag_kind: u8,
    diag_icv: u16,
    fill_fls: u8,
    fill_icv_fore: u16,
    fill_icv_back: u16,
    has_fill_bytes: bool,
    /// XF 保护位 bit0（true=锁定）
    locked: bool,
    hidden: bool,
    /// XF 强制文本前缀位 bit3 (`0x0008`, `f123Prefix` / `quotePrefix`)
    quote_prefix: bool,
}

#[derive(Clone, Copy, Debug)]
enum RawExtColor {
    Rgb([u8; 3], i16),
    Indexed(usize, i16),
    Theme(u8, i16),
}

impl RawExtColor {
    fn resolve(self, palette: &[[u8; 3]; 64], theme_palette: &[[u8; 3]]) -> Option<[u8; 3]> {
        let apply_tint = |rgb: [u8; 3], tint: i16| -> [u8; 3] {
            if tint == 0 {
                rgb
            } else {
                crate::style_theme::tint_rgb(
                    rgb,
                    tint as f32 / if tint < 0 { 32768.0 } else { 32767.0 },
                )
            }
        };
        match self {
            Self::Rgb(rgb, tint) => Some(apply_tint(rgb, tint)),
            Self::Indexed(idx, tint) => palette.get(idx).map(|&base| apply_tint(base, tint)),
            Self::Theme(idx, tint) => {
                let pal = if theme_palette.is_empty() {
                    &crate::style_theme::DEFAULT_THEME_PALETTE[..]
                } else {
                    theme_palette
                };
                pal.get(crate::style_theme::scheme_index(idx))
                    .map(|&base| apply_tint(base, tint))
            }
        }
    }
}

/// 单遍 Workbook Globals 样式构建器：在 Globals 扫描过程中同步收集
/// `PALETTE` / `THEME` / `FONT` / `FORMAT` / `XF` / `XFExt`，结束时再统一解析调色板与主题色，
/// 无论 `PALETTE` / `THEME` 出现在 `FONT`/`XF`/`XFExt` 之前还是之后都只需扫描 Globals 一次。
pub(crate) struct BiffStyleBuilder {
    palette: [[u8; 3]; 64],
    theme_palette: Vec<[u8; 3]>,
    fonts: Vec<RawFontRec>,
    formats: HashMap<u16, String>,
    xfs: Vec<RawXfRec>,
    ext_colors: HashMap<usize, Vec<(u16, RawExtColor)>>,
}

impl Default for BiffStyleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl BiffStyleBuilder {
    pub(crate) fn new() -> Self {
        Self {
            palette: DEFAULT_PALETTE,
            theme_palette: Vec::new(),
            fonts: Vec::new(),
            formats: HashMap::new(),
            xfs: Vec::new(),
            ext_colors: HashMap::new(),
        }
    }

    pub(crate) fn set_theme_palette(&mut self, palette: Vec<[u8; 3]>) {
        self.theme_palette = palette;
    }

    pub(crate) fn feed_record(&mut self, typ: u16, body: &[u8]) {
        match typ {
            PALETTE_REC if body.len() >= 2 => {
                let ccv = u16le(body, 0).unwrap_or(0) as usize;
                for k in 0..ccv {
                    let off = 2 + k * 4;
                    if off + 3 <= body.len() && 8 + k < self.palette.len() {
                        self.palette[8 + k] = [body[off], body[off + 1], body[off + 2]];
                    }
                }
            }
            FONT => {
                if let Some(f) = parse_raw_font(body) {
                    self.fonts.push(f);
                }
            }
            FORMAT if body.len() >= 5 => {
                let id = u16le(body, 0).unwrap();
                let cch = u16le(body, 2).unwrap() as usize;
                let flags = body[4];
                let raw = &body[5..(5 + if flags & 1 == 0 { cch } else { cch * 2 }).min(body.len())];
                let s = if flags & 1 == 0 {
                    raw.iter().map(|&b| char::from(b)).collect()
                } else {
                    let units: Vec<u16> = raw
                        .chunks(2)
                        .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                        .collect();
                    String::from_utf16_lossy(&units)
                };
                self.formats.insert(id, s);
            }
            0x087D if body.len() >= 20 => {
                // XFExt FullColorExt supplies exact RGB, indexed+tint, and theme+tint colors.
                let index = usize::from(u16le(body, 14).unwrap());
                let mut at = 20;
                for _ in 0..u16le(body, 18).unwrap() {
                    let (Some(kind), Some(size)) = (u16le(body, at), u16le(body, at + 2)) else {
                        break;
                    };
                    let end = at + usize::from(size);
                    if size < 4 || end > body.len() {
                        break;
                    }
                    if size == 20 {
                        let xclr_type = u16le(body, at + 4).unwrap_or(0);
                        let tint = u16le(body, at + 6).unwrap_or(0) as i16;
                        let raw_color = match xclr_type {
                            1 => u32le(body, at + 8)
                                .map(|v| v as usize)
                                .filter(|&idx| idx < 64)
                                .map(|idx| RawExtColor::Indexed(idx, tint)),
                            2 => Some(RawExtColor::Rgb(
                                [body[at + 8], body[at + 9], body[at + 10]],
                                tint,
                            )),
                            3 => u32le(body, at + 8)
                                .and_then(|v| u8::try_from(v).ok())
                                .map(|idx| RawExtColor::Theme(idx, tint)),
                            _ => None,
                        };
                        if let Some(c) = raw_color {
                            self.ext_colors.entry(index).or_default().push((kind, c));
                        }
                    }
                    at = end;
                }
            }
            XF => {
                if let Some(x) = parse_raw_xf(body) {
                    self.xfs.push(x);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish(self) -> (Vec<Option<CellStyle>>, Vec<bool>, Vec<ResolvedFont>) {
        let palette = self.palette;
        let xf_quotes: Vec<bool> = self.xfs.iter().map(|xf| xf.quote_prefix).collect();
        let mut fonts: Vec<ResolvedFont> = self
            .fonts
            .into_iter()
            .map(|f| {
                let norm_name = crate::style::normalize_font(&f.name);
                ResolvedFont {
                    height_twips: f.height_twips,
                    bold: f.bold,
                    italic: f.italic,
                    underline: f.underline,
                    double_underline: f.double_underline,
                    accounting_underline: f.accounting_underline,
                    strikethrough: f.strikethrough,
                    vert_align: f.vert_align,
                    color: lookup_palette(&palette, f.icv),
                    automatic_color: matches!(f.icv, 0x40 | 0x7fff),
                    name: f.name,
                    norm_name,
                }
            })
            .collect();

        // BIFF8 规范（MS-XLS 2.4.122）：工作簿流中前 4 条 FONT 对应索引 0..=3，
        // 索引 4 被保留跳过，第 5 条起对应索引 5..N。仅在少于 4 条 FONT 且存在明确 1-based 依据时插在槽 0。
        let mut implicit = None;
        if fonts.len() >= 4 {
            let base = fonts[0].clone();
            implicit = Some((base.norm_name.clone(), base.height_twips));
            fonts.insert(4, base);
        } else if !fonts.is_empty() {
            let font_meta: Vec<(u16, bool, bool)> = fonts
                .iter()
                .map(|f| (f.height_twips, f.bold, f.italic))
                .collect();
            let xf_fonts: Vec<u16> = self.xfs.iter().map(|xf| xf.font).collect();
            if short_font_table_uses_one_based_slot_zero(&font_meta, &xf_fonts) {
                let mut def = fonts[0].clone();
                def.bold = false;
                def.italic = false;
                let mid = fonts
                    .iter()
                    .position(|f| (f.height_twips as f32 - 220.0).abs() < 1.0 && !f.bold && !f.italic)
                    .unwrap_or(0);
                let base = &fonts[mid];
                def.height_twips = base.height_twips;
                def.name = base.name.clone();
                def.norm_name = base.norm_name.clone();
                implicit = Some((def.norm_name.clone(), def.height_twips));
                fonts.insert(0, def);
            } else {
                let base = &fonts[0];
                implicit = Some((base.norm_name.clone(), base.height_twips));
            }
        }

        let default_font = ResolvedFont {
            norm_name: crate::style::normalize_font(""),
            ..Default::default()
        };
        let xf_styles: Vec<Option<CellStyle>> = self
            .xfs
            .iter()
            .enumerate()
            .map(|(index, xf)| {
                let fi = xf.font as usize;
                let f = fonts.get(fi).unwrap_or(&default_font);
                let fill_pattern = crate::style_ext::PATTERN_STYLES
                    .iter()
                    .position(|p| p.3 == xf.fill_fls)
                    .map(|i| crate::style_ext::SimpleFillPattern {
                        kind: (i + 1) as u8,
                        fg: lookup_palette(&palette, xf.fill_icv_fore),
                    });
                let fill = if fill_pattern.is_some() {
                    // For a patterned XF, icvFore is the ink and icvBack the background.
                    // 0x41 denotes the system window background, not an explicit white fill.
                    match xf.fill_icv_back {
                        0..=64 => Some(lookup_palette(&palette, xf.fill_icv_back)),
                        _ => None,
                    }
                } else if xf.has_fill_bytes {
                    if xf.fill_fls == 0 {
                        None
                    } else if xf.fill_fls == 1 {
                        if (xf.fill_icv_fore as usize) < palette.len() {
                            Some(palette[xf.fill_icv_fore as usize])
                        } else if xf.fill_icv_fore == 64 {
                            Some([0, 0, 0])
                        } else {
                            None
                        }
                    } else if (xf.fill_icv_fore as usize) < palette.len() {
                        Some(palette[xf.fill_icv_fore as usize])
                    } else if (xf.fill_icv_back as usize) < palette.len() {
                        Some(palette[xf.fill_icv_back as usize])
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut st = CellStyle {
                    bold: f.bold,
                    italic: f.italic,
                    underline: f.underline,
                    double_underline: f.double_underline,
                    accounting_underline: f.accounting_underline,
                    strikethrough: f.strikethrough,
                    vert_align: f.vert_align,
                    color: f.color,
                    fill,
                    fill_pattern,
                    font: f.norm_name.clone(),
                    size: if f.height_twips > 0 {
                        (f.height_twips as f32 / 20.0 * 4.0).round() / 4.0
                    } else {
                        11.0
                    },
                    halign: xf.halign,
                    valign: xf.valign,
                    wrap: xf.wrap,
                    shrink_to_fit: xf.shrink_to_fit,
                    indent: xf.indent,
                    locked: xf.locked,
                    hidden: xf.hidden,
                    vertical_text: xf.rotation == 255,
                    rotation: match xf.rotation {
                        0..=90 => i16::from(xf.rotation),
                        91..=180 => 90 - i16::from(xf.rotation),
                        _ => 0,
                    },
                    ..Default::default()
                };
                st.diagonal = (xf.diag_kind != 0 && xf.diag_flags != 0).then(|| {
                    crate::style_ext::DiagBorder {
                        up: xf.diag_flags & 2 != 0,
                        down: xf.diag_flags & 1 != 0,
                        style: crate::style::Border::ooxml_name(map_border(xf.diag_kind)).into(),
                        color: lookup_palette(&palette, xf.diag_icv),
                        color_theme: None,
                    }
                });
                for (idx, code) in xf.borders.iter().enumerate() {
                    st.border[idx].style = *code;
                    if *code != 0 {
                        st.border[idx].color = lookup_palette(&palette, xf.border_icvs[idx]);
                    }
                }
                st.format = self
                    .formats
                    .get(&xf.format)
                    .cloned()
                    .or_else(|| biff8_builtin_format(xf.format).map(|s| s.to_string()))
                    .unwrap_or_default();
                if let Some(colors) = self.ext_colors.get(&index) {
                    for &(kind, raw_color) in colors {
                        let Some(rgb) = raw_color.resolve(&palette, &self.theme_palette) else {
                            continue;
                        };
                        match kind {
                            4 => {
                                if let Some(pattern) = &mut st.fill_pattern {
                                    pattern.fg = rgb;
                                } else {
                                    st.fill = Some(rgb);
                                }
                            }
                            5 if st.fill_pattern.is_some() => st.fill = Some(rgb),
                            7 => st.border[2].color = rgb,
                            8 => st.border[3].color = rgb,
                            9 => st.border[0].color = rgb,
                            10 => st.border[1].color = rgb,
                            11 => {
                                if let Some(d) = &mut st.diagonal {
                                    d.color = rgb;
                                }
                            }
                            13 => st.color = rgb,
                            _ => {}
                        }
                    }
                }
                if st == CellStyle::default() {
                    return None;
                }
                if let Some((norm_name, tw)) = &implicit {
                    let same = &st.font == norm_name
                        && (st.size - (*tw as f32 / 20.0)).abs() < 0.01
                        && !st.bold
                        && !st.italic
                        && !st.underline
                        && !st.double_underline
                        && !st.strikethrough
                        && st.vert_align == 0
                        && !st.vertical_text && st.rotation == 0 && !st.hidden
                        && st.color == [0, 0, 0]
                        && st.halign == 0
                        && st.valign == 0
                        && !st.wrap
                        && !st.shrink_to_fit
                        && st.indent == 0
                        && st.format.is_empty()
                        && st.locked
                        && st.fill.is_none()
                        && st.fill_pattern.is_none()
                        && st.diagonal.is_none()
                        && st.border.iter().all(|b| b.style == 0);
                    if same {
                        return None;
                    }
                }
                Some(st)
            })
            .collect();
        (xf_styles, xf_quotes, fonts)
    }

    pub(crate) fn finish_interned(
        self,
        styles: &mut crate::style::StyleTable,
    ) -> (Vec<u16>, Vec<ResolvedFont>) {
        let (xf_styles, xf_quotes, fonts) = self.finish();
        let xf_ids = xf_styles
            .into_iter()
            .zip(xf_quotes)
            .map(|(opt, quote)| match (opt, quote) {
                (None, false) => 0,
                (None, true) => styles.intern_with_quote(CellStyle::default_dark(), true),
                (Some(st), quote) => styles.intern_with_quote(st, quote),
            })
            .collect();
        (xf_ids, fonts)
    }
}

/// Determine whether a short BIFF8 font table (`1..=3` decodable FONT records)
/// uses legacy 1-based XF font indexing and therefore needs a synthetic slot 0.
///
/// Standard BIFF8 streams (including 2- and 3-font tables) are 0-based; only insert
/// slot 0 when explicit 1-based evidence is present (an XF references `ifnt == font_count`,
/// or `FONT[0]` is bold/italic while a later font is a normal 11pt default).
pub(crate) fn short_font_table_uses_one_based_slot_zero(
    fonts: &[(u16, bool, bool)],
    xf_fonts: &[u16],
) -> bool {
    if fonts.is_empty() || fonts.len() >= 4 {
        return false;
    }
    if xf_fonts.iter().any(|&ifnt| usize::from(ifnt) == fonts.len()) {
        return true;
    }
    let (_, f0_bold, f0_italic) = fonts[0];
    let has_later_default = fonts[1..]
        .iter()
        .any(|&(h, bold, italic)| (h as f32 - 220.0).abs() < 1.0 && !bold && !italic);
    (f0_bold || f0_italic) && has_later_default
}

/// BIFF 线型 → 我们的 0 无 / 1 细 / 2 中 / 3 粗 / 4 双线 / 5 虚线 / 6 点线
pub(crate) fn map_border(code: u8) -> u8 {
    match code {
        0 => 0,
        1 => 1,
        2 => 2,
        5 => 3,
        6 => 4,
        3 => 5,
        8 => 10,
        9 => 8,
        10 => 11,
        11 => 9,
        12 | 13 => code,
        4 => 6,
        7 => 7,
        _ => 1,
    }
}

#[derive(Clone, Debug, Default)]
pub struct SheetStyles {
    /// (行, 列, 样式)
    pub cells: Vec<(u32, u32, CellStyle)>,
    /// 整行样式 (行, 样式)
    pub rows: Vec<(u32, CellStyle)>,
    /// 整列样式 (列, 样式)
    pub cols: Vec<(u32, CellStyle)>,
}

#[derive(Clone, Debug, Default)]
pub struct XlsStyles {
    pub sheets: Vec<SheetStyles>,
}

/// Each bound holds the substream offset, the worksheet index (`None` for charts and macros)
/// and the tab index over all sheet kinds.
#[allow(clippy::type_complexity)]
fn parse_global_xf_styles(
    stream: &[u8],
) -> (
    Vec<(u32, Option<usize>, usize)>,
    usize,
    Vec<Option<CellStyle>>,
    Vec<bool>,
) {
    let mut bounds: Vec<(u32, Option<usize>, usize)> = Vec::new();
    let mut ws_count = 0usize;
    let mut builder = BiffStyleBuilder::new();
    let mut min_bound = usize::MAX;
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        if i >= min_bound {
            break;
        }
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];
        if typ == 0x000A {
            break;
        }
        if typ == BOUNDSHEET {
            let off = u32le(body, 0).unwrap_or(0);
            let logical_ws = if body.get(5) == Some(&0) {
                let idx = ws_count;
                ws_count += 1;
                Some(idx)
            } else {
                None
            };
            bounds.push((off, logical_ws, bounds.len()));
            if (off as usize) > i {
                min_bound = min_bound.min(off as usize);
            }
            if std::env::var("SC_XLS_DEBUG").is_ok() && body.len() >= 8 {
                let cch = body[6] as usize;
                let flags = body[7];
                let raw = &body[8..(8 + if flags & 1 == 0 { cch } else { cch * 2 }).min(body.len())];
                let name = if flags & 1 == 0 {
                    raw.iter().map(|&b| char::from(b)).collect()
                } else {
                    let u: Vec<u16> = raw
                        .chunks(2)
                        .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                        .collect();
                    String::from_utf16_lossy(&u)
                };
                eprintln!("[sheet] off={off} {name:?}");
            }
        } else {
            if typ == crate::xls_layout::THEME
                && let Some(pal) =
                    crate::xls_layout::parse_biff_theme_palette(stream, i + 4, len)
            {
                builder.set_theme_palette(pal);
            }
            builder.feed_record(typ, body);
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
    bounds.sort_unstable_by_key(|&(off, ..)| off);
    let (xf_styles, xf_quotes, _) = builder.finish();
    (bounds, ws_count, xf_styles, xf_quotes)
}

/// 解析 `Workbook` 流（公开出来便于用内存字节做测试）
pub fn parse(stream: &[u8]) -> XlsStyles {
    let (bounds, ws_count, xf_styles, _xf_quotes) = parse_global_xf_styles(stream);
    let build_cell_style = |ixfe: u16| -> Option<CellStyle> {
        xf_styles.get(ixfe as usize).and_then(Option::clone)
    };

    let mut out = XlsStyles {
        sheets: vec![SheetStyles::default(); ws_count],
    };
    if bounds.is_empty() || ws_count == 0 {
        return out;
    }

    // 逐表扫 COLINFO / ROW / 单元格记录，解析 XF 索引（直接从首个子流偏移开始，跳过 Globals）
    let mut cur: Option<usize> = None;
    let mut next_bound = 0usize;
    let mut stream_depth = 0u32;
    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            cur = bounds[next_bound].1;
            stream_depth = 0;
            next_bound += 1;
        }
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];
        if let Some(si) = cur {
            match typ {
                0x0809 => stream_depth += 1,
                0x000A if stream_depth > 1 => stream_depth -= 1,
                _ if stream_depth > 1 => {}
                COLINFO if body.len() >= 8 => {
                    let ixfe = u16le(body, 6).unwrap_or(15);
                    if let Some((c1, c2)) = crate::xls_layout::physical_columns(body).filter(|_| ixfe != 0 && ixfe != 15) {
                        if let Some(st) = build_cell_style(ixfe) {
                            for col in c1..=c2 {
                                out.sheets[si].cols.push((col, st.clone()));
                            }
                        }
                    }
                }
                ROW_REC if body.len() >= 16 => {
                    let r = u16le(body, 0).unwrap_or(0) as u32;
                    let grbit = u16le(body, 12).unwrap_or(0);
                    if grbit & 0x0080 != 0 {
                        let ixfe = u16le(body, 14).unwrap_or(15) & 0x0FFF;
                        if let Some(st) = build_cell_style(ixfe) {
                            out.sheets[si].rows.push((r, st));
                        }
                    }
                }
                LABELSST | LABEL | NUMBER | RK | BOOLERR | BLANK | FORMULA if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let ixfe = u16le(body, 4).unwrap();
                    if let Some(st) = build_cell_style(ixfe) {
                        out.sheets[si].cells.push((r, c, st));
                    }
                }
                MULRK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c1 = u16le(body, 2).unwrap() as u32;
                    let n = (body.len().saturating_sub(6)) / 6;
                    for k in 0..n {
                        let ixfe = u16le(body, 4 + k * 6).unwrap();
                        if let Some(st) = build_cell_style(ixfe) {
                            out.sheets[si].cells.push((r, c1 + k as u32, st));
                        }
                    }
                }
                MULBLANK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c1 = u16le(body, 2).unwrap() as u32;
                    let n = (body.len().saturating_sub(6)) / 2;
                    for k in 0..n {
                        let ixfe = u16le(body, 4 + k * 2).unwrap();
                        if let Some(st) = build_cell_style(ixfe) {
                            out.sheets[si].cells.push((r, c1 + k as u32, st));
                        }
                    }
                }
                _ => {}
            }
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
    out
}

pub(crate) fn unmodeled_text_font(body: &[u8]) -> Option<bool> {
    let font = parse_raw_font(body)?;
    // Ordinary RichRun export normalizes family names and reassigns fixed
    // colors to palette entries. Preserve the original FONT in these cases.
    Some(font.unmodeled_rich || font.name != crate::style::normalize_font(&font.name)
        || !matches!(font.icv, 8..=63 | 0x7fff))
}

fn parse_raw_font(b: &[u8]) -> Option<RawFontRec> {
    if b.len() < 16 {
        return None;
    }
    let height = u16le(b, 0)?;
    let grbit = u16le(b, 2)?;
    let icv = u16le(b, 4)?;
    let weight = u16le(b, 6)?;
    let uls = b[10];
    // BIFF8 FONT：... uls(10) family(11) bCharSet(12) reserved(13) cch(14) flags(15) name(16..)
    let cch = b[14] as usize;
    let flags = b[15];
    let raw = &b[(16).min(b.len())..(16 + if flags & 1 == 0 { cch } else { cch * 2 }).min(b.len())];
    let name = if flags & 1 == 0 {
        raw.iter().map(|&ch| char::from(ch)).collect()
    } else {
        let units: Vec<u16> = raw
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    Some(RawFontRec {
        // A RichRun models a single underline, normal/bold weight and an RGB color.
        // Keep foreign charset, font family and other character formatting in the source.
        unmodeled_rich: grbit & 0xf0 != 0
            || !(20..=8191).contains(&height)
            || !matches!(weight, 400 | 700)
            || !matches!(uls, 0 | 1)
            || u16le(b, 8)? > 2
            || !matches!(icv, 0..=64 | 0x7fff)
            || b[11] != FONT_FAMILY
            || b[12] != FONT_CHARSET,
        height_twips: height,
        bold: weight >= 700,
        italic: grbit & 2 != 0,
        strikethrough: grbit & 8 != 0,
        vert_align: match u16le(b, 8) { Some(v @ 1..=2) => v as u8, _ => 0 },
        underline: uls != 0,
        double_underline: uls == 2 || uls == 0x22,
        accounting_underline: matches!(uls, 0x21 | 0x22),
        icv,
        name,
    })
}

fn parse_raw_xf(b: &[u8]) -> Option<RawXfRec> {
    if b.len() < 16 {
        return None;
    }
    let ifnt = u16le(b, 0)?;
    let ifmt = u16le(b, 2)?;
    let alc = b[6] & 0x07;
    // 0 常规 1 左 2 中 3 右 4 填充 5 两端 6 跨列居中 7 分散
    let halign = match alc {
        1 => 1,
        2 => 2,
        3 => 3,
        6 => 4,
        7 => 5,
        _ => 0,
    };
    let valign = if b[9] & 0x10 != 0 {
        match (b[6] >> 4) & 0x07 {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 0,
        }
    } else {
        0
    };
    let wrap = b[6] & 0x08 != 0;
    let indent = b[8] & 0x0F;
    let shrink_to_fit = b[8] & 0x10 != 0;

    // 线型与颜色：MS-XLS 2.4.353 标准字段 + 兼容本引擎写出布局
    let b_u32_10 = u32le(b, 10).unwrap_or(0);
    let b_u32_14 = if b.len() >= 18 { u32le(b, 14).unwrap_or(0) } else { 0 };
    // MS-XLS 标准位：bits 0..3=左, 4..7=右, 8..11=上, 12..15=下；
    let borders = [
        map_border((b_u32_10 & 0x0F) as u8),
        map_border(((b_u32_10 >> 4) & 0x0F) as u8),
        map_border(((b_u32_10 >> 8) & 0x0F) as u8),
        map_border(((b_u32_10 >> 12) & 0x0F) as u8),
    ];
    let border_icvs = [
        ((b_u32_10 >> 16) & 0x7F) as u16,
        ((b_u32_10 >> 23) & 0x7F) as u16,
        (b_u32_14 & 0x7F) as u16,
        ((b_u32_14 >> 7) & 0x7F) as u16,
    ];
    let has_fill_bytes = b.len() >= 20;
    let (fill_fls, fill_icv_fore, fill_icv_back) = if has_fill_bytes {
        let fls = b[17] >> 2;
        let fill_word = u16le(b, 18).unwrap_or(0);
        (fls, fill_word & 0x007F, (fill_word >> 7) & 0x007F)
    } else {
        (0, 0, 0)
    };
    let prot_flags = u16le(b, 4).unwrap_or(1);
    let locked = prot_flags & 0x0001 != 0;
    let hidden = prot_flags & 0x0002 != 0;
    let quote_prefix = prot_flags & 0x0008 != 0;
    Some(RawXfRec {
        font: ifnt,
        format: ifmt,
        halign,
        valign,
        wrap,
        shrink_to_fit,
        rotation: b[7],
        indent,
        borders,
        border_icvs,
        diag_flags: (b_u32_10 >> 30) as u8,
        diag_kind: ((b_u32_14 >> 21) & 15) as u8,
        diag_icv: ((b_u32_14 >> 14) & 127) as u16,
        fill_fls,
        fill_icv_fore,
        fill_icv_back,
        has_fill_bytes,
        locked,
        hidden,
        quote_prefix,
    })
}

/// 调试用：打印 FONT / XF 表（SC_XLS_DUMP=1 时由例题调用）
pub fn debug_tables(stream: &[u8]) {
    let palette = DEFAULT_PALETTE;
    let mut i = 0usize;
    let mut fi = 0usize;
    let mut xi = 0usize;
    while i + 4 <= stream.len() {
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];
        if typ == FONT {
            match parse_raw_font(body) {
                Some(f) => {
                    eprintln!(
                        "FONT[{fi}] len={} {:?} {}pt bold={} color={:?}",
                        body.len(),
                        f.name,
                        f.height_twips as f32 / 20.0,
                        f.bold,
                        lookup_palette(&palette, f.icv)
                    );
                    fi += 1;
                }
                None => eprintln!("FONT[?] len={} 解析失败 {:02x?}", body.len(), &body[..body.len().min(16)]),
            }
        } else if typ == XF {
            if let Some(x) = parse_raw_xf(body) {
                eprintln!(
                    "XF[{xi}] font={} fmt={} align={} wrap={} fls={}",
                    x.font, x.format, x.halign, x.wrap, x.fill_fls
                );
                xi += 1;
            }
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
}

/// 直接按预去重的 XF -> u16 映射表单遍写入 Workbook 样式，
/// 消除 50 万单元格逐格克隆 `CellStyle` 与重复 `StyleTable::intern` 的开销。
pub fn apply_stream_to_workbook(stream: &[u8], wb: &mut crate::model::Workbook) {
    let (bounds, ws_count, xf_styles, xf_quotes) = parse_global_xf_styles(stream);
    if bounds.is_empty() || ws_count == 0 {
        return;
    }
    let xf_ids: Vec<u16> = xf_styles
        .into_iter()
        .zip(xf_quotes)
        .map(|(opt, quote)| match (opt, quote) {
            (None, false) => 0,
            (None, true) => wb.styles.intern_with_quote(CellStyle::default_dark(), true),
            (Some(st), quote) => wb.styles.intern_with_quote(st, quote),
        })
        .collect();
    let style_id = |ixfe: u16| -> u16 { xf_ids.get(ixfe as usize).copied().unwrap_or(0) };

    // The general reader keeps chart and macro tabs as sheets, the native one drops them.
    let keeps_all_tabs = wb.sheets.len() == bounds.len();
    let mut cur: Option<usize> = None;
    let mut next_bound = 0usize;
    let mut stream_depth = 0u32;
    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            let (_, worksheet, tab) = bounds[next_bound];
            cur = worksheet.map(|index| if keeps_all_tabs { tab } else { index });
            stream_depth = 0;
            next_bound += 1;
        }
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];
        if let Some(si) = cur {
            if let Some(sh) = wb.sheets.get_mut(si) {
                match typ {
                    0x0809 => stream_depth += 1,
                    0x000A if stream_depth > 1 => stream_depth -= 1,
                    _ if stream_depth > 1 => {}
                    COLINFO if body.len() >= 8 => {
                        let ixfe = u16le(body, 6).unwrap_or(15);
                        if let Some((c1, c2)) =
                            crate::xls_layout::physical_columns(body).filter(|_| ixfe != 0 && ixfe != 15)
                        {
                            let id = style_id(ixfe);
                            if id != 0 {
                                for col in c1..=c2 {
                                    sh.set_col_style_loaded(col, id);
                                }
                            }
                        }
                    }
                    ROW_REC if body.len() >= 16 => {
                        let r = u16le(body, 0).unwrap_or(0) as u32;
                        let grbit = u16le(body, 12).unwrap_or(0);
                        if grbit & 0x0080 != 0 {
                            let ixfe = u16le(body, 14).unwrap_or(15) & 0x0FFF;
                            let id = style_id(ixfe);
                            if id != 0 {
                                sh.set_row_style_loaded(r, id);
                            }
                        }
                    }
                    LABELSST | LABEL | NUMBER | RK | BOOLERR | BLANK | FORMULA if body.len() >= 6 => {
                        let r = u16le(body, 0).unwrap() as u32;
                        let c = u16le(body, 2).unwrap() as u32;
                        let id = style_id(u16le(body, 4).unwrap());
                        if id != 0 {
                            sh.styles.insert(crate::model::CellRef::new(r, c), id);
                        }
                    }
                    MULRK if body.len() >= 6 => {
                        let r = u16le(body, 0).unwrap() as u32;
                        let c1 = u16le(body, 2).unwrap() as u32;
                        let n = (body.len().saturating_sub(6)) / 6;
                        for k in 0..n {
                            let id = style_id(u16le(body, 4 + k * 6).unwrap());
                            if id != 0 {
                                sh.styles.insert(crate::model::CellRef::new(r, c1 + k as u32), id);
                            }
                        }
                    }
                    MULBLANK if body.len() >= 6 => {
                        let r = u16le(body, 0).unwrap() as u32;
                        let c1 = u16le(body, 2).unwrap() as u32;
                        let n = (body.len().saturating_sub(6)) / 2;
                        for k in 0..n {
                            let id = style_id(u16le(body, 4 + k * 2).unwrap());
                            if id != 0 {
                                sh.styles.insert(crate::model::CellRef::new(r, c1 + k as u32), id);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
}

pub fn read(path: &Path) -> Option<XlsStyles> {
    let stream = crate::cfb::read_workbook_stream_file(path)?;
    Some(parse(&stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(typ: u16, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&typ.to_le_bytes());
        v.extend_from_slice(&(body.len() as u16).to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    fn font_with_color(height: u16, grbit: u16, icv: u16, weight: u16, name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&height.to_le_bytes());
        b.extend_from_slice(&grbit.to_le_bytes());
        b.extend_from_slice(&icv.to_le_bytes());
        b.extend_from_slice(&weight.to_le_bytes());
        b.extend_from_slice(&[0u8; 6]); // sss uls family charset reserved
        b.push(name.encode_utf16().count() as u8);
        b.push(1); // UTF-16
        for u in name.encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        rec(FONT, &b)
    }

    fn font(height: u16, grbit: u16, weight: u16, name: &str) -> Vec<u8> {
        font_with_color(height, grbit, 0x7FFF, weight, name)
    }

    #[test]
    fn font_weight_ignores_unused_bit_and_zero_height_keeps_the_source() {
        let mut record = font(220, 1, 400, "Arial");
        let body = &mut record[4..];
        body[11] = FONT_FAMILY;
        body[12] = FONT_CHARSET;
        let normal = parse_raw_font(body).unwrap();
        assert!(!normal.bold);
        assert!(!normal.unmodeled_rich);
        body[..2].copy_from_slice(&0u16.to_le_bytes());
        assert!(parse_raw_font(body).unwrap().unmodeled_rich);
    }

    fn boundsheet(offset: u32, name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&offset.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.push(name.len() as u8);
        b.push(0); // 8-bit 名字
        b.extend_from_slice(name.as_bytes());
        rec(BOUNDSHEET, &b)
    }

    #[test]
    fn reads_font_xf_and_cell_style() {
        let mut s = Vec::new();
        s.extend(rec(0x0809, &[0u8; 4]));
        s.extend(font(440, 1, 700, "宋体")); // 22pt 粗体
        s.extend(font(220, 0, 400, "宋体")); // 11pt 常规
        let mut f = Vec::new();
        f.extend_from_slice(&176u16.to_le_bytes());
        f.extend_from_slice(&("yyyy-mm-dd".encode_utf16().count() as u16).to_le_bytes());
        f.push(1);
        for u in "yyyy-mm-dd".encode_utf16() {
            f.extend_from_slice(&u.to_le_bytes());
        }
        s.extend(rec(0x041E, &f));
        s.extend(rec(0x00E0, &[0u8; 20]));
        let mut xf = vec![0u8; 20];
        xf[0] = 1;
        xf[2] = 176;
        xf[6] = 2;
        s.extend(rec(0x00E0, &xf));
        let mut bs = boundsheet(0, "A1");
        let off = (s.len() + bs.len()) as u32;
        bs[4..8].copy_from_slice(&off.to_le_bytes());
        s.extend(bs);
        assert_eq!(s.len(), off as usize);
        s.extend(rec(0x000A, &[]));
        s.extend(rec(0x0809, &[0u8; 4]));
        let mut c = Vec::new();
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&1u16.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        let mut ci = [0u8; 12];
        ci[..2].copy_from_slice(&254u16.to_le_bytes());
        ci[2..4].copy_from_slice(&256u16.to_le_bytes());
        ci[4..6].copy_from_slice(&(16u16 * 256).to_le_bytes());
        ci[6..8].copy_from_slice(&1u16.to_le_bytes());
        s.extend(rec(COLINFO, &ci));
        ci[..2].copy_from_slice(&256u16.to_le_bytes());
        s.extend(rec(COLINFO, &ci));
        s.extend(rec(0x00FD, &c));
        s.extend(rec(0x000A, &[]));

        let out = parse(&s);
        assert_eq!(out.sheets.len(), 1);
        assert_eq!(out.sheets[0].cells.len(), 1, "应解析出一个带样式的格子");
        let cols = &out.sheets[0].cols;
        assert_eq!(cols.iter().map(|(c, _)| *c).collect::<Vec<_>>(), [254, 255]);
        let layout = crate::xls_layout::parse(&s);
        assert_eq!(layout.sheets[0].cols.iter().map(|&(a,b,_)| (a,b)).collect::<Vec<_>>(), [(254,255)]);
        let (r, c, st) = &out.sheets[0].cells[0];
        assert_eq!((*r, *c), (0, 0));
        assert!(st.bold, "22pt 的那个字体是粗体");
        assert!((st.size - 22.0).abs() < 0.1, "字号 {}", st.size);
        assert_eq!(st.font, "宋体");
        assert_eq!(st.format, "yyyy-mm-dd");
        assert_eq!(st.halign, 2);
        assert_eq!(st.border[0].style, 0, "测试里的 XF 没设边框");
    }

    #[test]
    fn reads_biff8_font_color_fill_color_and_custom_palette() {
        let mut s = Vec::new();
        s.extend(rec(0x0809, &[0u8; 4]));
        // 4 条默认 FONT（0..=3），外加第 5 条自定义红色字体（BIFF8 索引 5）
        for _ in 0..4 {
            s.extend(font(220, 0, 400, "宋体"));
        }
        s.extend(font_with_color(220, 0, 8, 400, "宋体")); // icv=8（自定义调色板首项）
        // 自定义 PALETTE(0x0092)：把槽 8 设为珊瑚橙 [240, 90, 40]，槽 9 设为浅绿底 [210, 245, 220]
        let mut pal = Vec::new();
        pal.extend_from_slice(&2u16.to_le_bytes());
        pal.extend_from_slice(&[240, 90, 40, 0]);
        pal.extend_from_slice(&[210, 245, 220, 0]);
        s.extend(rec(PALETTE_REC, &pal));

        s.extend(rec(0x00E0, &[0u8; 20])); // XF 0
        let mut xf = vec![0u8; 20];
        xf[0] = 5; // 指向 BIFF8 字体索引 5
        xf[17] = 1 << 2; // fls = 1 (solid)
        xf[18] = 9; // icvFore = 9
        s.extend(rec(0x00E0, &xf)); // XF 1

        let mut bs = boundsheet(0, "Sheet1");
        let off = (s.len() + bs.len()) as u32;
        bs[4..8].copy_from_slice(&off.to_le_bytes());
        s.extend(bs);
        s.extend(rec(0x000A, &[]));

        s.extend(rec(0x0809, &[0u8; 4]));
        let mut cell = Vec::new();
        cell.extend_from_slice(&2u16.to_le_bytes()); // row 2
        cell.extend_from_slice(&3u16.to_le_bytes()); // col 3
        cell.extend_from_slice(&1u16.to_le_bytes()); // ixfe 1
        s.extend(rec(BLANK, &cell));
        s.extend(rec(0x000A, &[]));

        let out = parse(&s);
        assert_eq!(out.sheets[0].cells.len(), 1);
        let (r, c, st) = &out.sheets[0].cells[0];
        assert_eq!((*r, *c), (2, 3));
        assert_eq!(st.color, [240, 90, 40]);
        assert_eq!(st.fill, Some([210, 245, 220]));
    }

    #[test]
    fn biff8_xfext_resolves_theme_tint_after_xfext_and_indexed_tint() {
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        // Helper for a 20-byte XFExt FullColorExt property: kind(2) size=20(2) xclrType(2) tint(2) value(4) reserved(8)
        let make_xfext = |ixfe: u16, props: &[(u16, u16, i16, u32)]| -> Vec<u8> {
            let mut b = vec![0u8; 20];
            b[0..2].copy_from_slice(&0x087Du16.to_le_bytes());
            b[14..16].copy_from_slice(&ixfe.to_le_bytes());
            b[18..20].copy_from_slice(&(props.len() as u16).to_le_bytes());
            for &(kind, xclr_type, tint, val) in props {
                b.extend_from_slice(&kind.to_le_bytes());
                b.extend_from_slice(&20u16.to_le_bytes());
                b.extend_from_slice(&xclr_type.to_le_bytes());
                b.extend_from_slice(&tint.to_le_bytes());
                b.extend_from_slice(&val.to_le_bytes());
                b.extend_from_slice(&[0u8; 8]);
            }
            rec(0x087D, &b)
        };

        // Custom THEME (0x0896) zip with distinct accent1=#112233, accent2=#AABBCC
        let theme_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:themeElements><a:clrScheme name="Custom">
  <a:dk1><a:srgbClr val="000000"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
  <a:dk2><a:srgbClr val="1F2937"/></a:dk2><a:lt2><a:srgbClr val="F3F4F6"/></a:lt2>
  <a:accent1><a:srgbClr val="112233"/></a:accent1><a:accent2><a:srgbClr val="AABBCC"/></a:accent2>
  <a:accent3><a:srgbClr val="334455"/></a:accent3><a:accent4><a:srgbClr val="445566"/></a:accent4>
  <a:accent5><a:srgbClr val="556677"/></a:accent5><a:accent6><a:srgbClr val="667788"/></a:accent6>
  <a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink>
</a:clrScheme></a:themeElements></a:theme>"#;
        let mut zip_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zw.start_file("theme/theme/theme1.xml", opts).unwrap();
            std::io::Write::write_all(&mut zw, theme_xml.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        let mut theme_body = vec![0u8; 16];
        theme_body[0..2].copy_from_slice(&0x0896u16.to_le_bytes());
        theme_body[12..16].copy_from_slice(&166925u32.to_le_bytes());
        theme_body.extend_from_slice(&zip_buf);

        let mut s = Vec::new();
        s.extend(rec(0x0809, &bof_g));
        s.extend(font(220, 0, 400, "Calibri"));
        // XF 0 (default), XF 1 (solid fill + font), XF 2 (solid fill)
        s.extend(rec(0x00E0, &[0u8; 20]));
        let mut xf_solid = vec![0u8; 20];
        xf_solid[17] = 1 << 2; // fls = 1 (solid)
        xf_solid[18] = 64;
        s.extend(rec(0x00E0, &xf_solid)); // XF 1
        s.extend(rec(0x00E0, &xf_solid)); // XF 2

        // Place XFExt BEFORE THEME to prove deferred finish() resolves THEME regardless of order.
        let tint_pos40: i16 = 13107; // +0.4
        let tint_neg25: i16 = -8192; // -0.25
        let tint_pos50: i16 = 16384; // +0.5
        // XF 1: kind 4 (fill fg) = theme 4 (accent1) +0.4; kind 13 (font) = theme 5 (accent2) -0.25
        s.extend(make_xfext(1, &[(4, 3, tint_pos40, 4), (13, 3, tint_neg25, 5)]));
        // XF 2: kind 4 (fill fg) = indexed icv 10 (Red [255,0,0]) +0.5
        s.extend(make_xfext(2, &[(4, 1, tint_pos50, 10)]));
        // THEME record comes AFTER XFExt
        s.extend(rec(0x0896, &theme_body));

        let bs_patch = s.len() + 4;
        s.extend(boundsheet(0, "ThemeXF"));
        s.extend(rec(0x000A, &[]));

        let off = s.len() as u32;
        s[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        s.extend(rec(0x0809, &bof_s));
        for (c, ixfe) in [(0u16, 1u16), (1u16, 2u16)] {
            let mut cell = Vec::new();
            cell.extend_from_slice(&0u16.to_le_bytes());
            cell.extend_from_slice(&c.to_le_bytes());
            cell.extend_from_slice(&ixfe.to_le_bytes());
            s.extend(rec(BLANK, &cell));
        }
        s.extend(rec(0x000A, &[]));

        let want_fill1 = crate::style_theme::tint_rgb([0x11, 0x22, 0x33], f32::from(tint_pos40) / 32767.0);
        let want_font1 = crate::style_theme::tint_rgb([0xAA, 0xBB, 0xCC], f32::from(tint_neg25) / 32767.0);
        let want_fill2 = crate::style_theme::tint_rgb([255, 0, 0], f32::from(tint_pos50) / 32767.0);

        let parsed = parse(&s);
        assert_eq!(parsed.sheets[0].cells.len(), 2);
        assert_eq!(parsed.sheets[0].cells[0].2.fill, Some(want_fill1));
        assert_eq!(parsed.sheets[0].cells[0].2.color, want_font1);
        assert_eq!(parsed.sheets[0].cells[1].2.fill, Some(want_fill2));

        let biff = crate::xls_read::try_load_biff8(std::path::Path::new("theme_xf.xls"), &s, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        let sh = &biff.workbook.sheets[0];
        let st1 = biff.workbook.styles.get(sh.style_of(0, 0));
        let st2 = biff.workbook.styles.get(sh.style_of(0, 1));
        assert_eq!(st1.fill, Some(want_fill1), "xls_read XFExt theme+tint fill");
        assert_eq!(st1.color, want_font1, "xls_read XFExt theme+tint font");
        assert_eq!(st2.fill, Some(want_fill2), "xls_read XFExt indexed+tint fill");
    }

    #[test]
    fn m11_handles_chart_boundsheet_and_out_of_order_physical_substreams() {
        let mut s = Vec::new();
        s.extend(rec(0x0809, &[0u8; 4]));
        for _ in 0..4 {
            s.extend(font(220, 0, 400, "宋体"));
        }
        // Font 5: red (icv 10), Font 6: blue (icv 12)
        s.extend(font_with_color(220, 0, 10, 400, "宋体"));
        s.extend(font_with_color(220, 0, 12, 400, "宋体"));
        s.extend(rec(0x00E0, &[0u8; 20])); // XF 0
        let mut xf_red = vec![0u8; 20];
        xf_red[0] = 5;
        s.extend(rec(0x00E0, &xf_red)); // XF 1
        let mut xf_blue = vec![0u8; 20];
        xf_blue[0] = 6;
        s.extend(rec(0x00E0, &xf_blue)); // XF 2

        let bs_with_dt = |offset: u32, dt: u8, name: &str| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&offset.to_le_bytes());
            b.push(0); // visibility
            b.push(dt);
            b.push(name.len() as u8);
            b.push(0);
            b.extend_from_slice(name.as_bytes());
            rec(BOUNDSHEET, &b)
        };

        // Logical order: Tab0 (ws 0), Chart1 (dt=2, ignored), Tab1 (ws 1).
        // Physical stream order: Tab1 FIRST, Chart1 MIDDLE, Tab0 LAST!
        let bs0_pos = s.len() + 4;
        s.extend(bs_with_dt(0, 0, "Tab0"));
        let bs_chart_pos = s.len() + 4;
        s.extend(bs_with_dt(0, 2, "Chart1"));
        let bs1_pos = s.len() + 4;
        s.extend(bs_with_dt(0, 0, "Tab1"));
        s.extend(rec(0x000A, &[]));

        let blank_cell = |r: u16, c: u16, ixfe: u16| {
            let mut b = Vec::new();
            b.extend_from_slice(&r.to_le_bytes());
            b.extend_from_slice(&c.to_le_bytes());
            b.extend_from_slice(&ixfe.to_le_bytes());
            rec(BLANK, &b)
        };

        // Physical substream #1: Tab1 (logical ws 1) with blue XF 2 at (0, 0)
        let off_tab1 = s.len() as u32;
        s.extend(rec(0x0809, &[0u8; 4]));
        s.extend(blank_cell(0, 0, 2));
        s.extend(rec(0x000A, &[]));

        // Physical substream #2: Chart1 (dt = 2) with bogus BLANK record that must be ignored
        let off_chart = s.len() as u32;
        s.extend(rec(0x0809, &[0u8; 4]));
        s.extend(blank_cell(1, 1, 1));
        s.extend(rec(0x000A, &[]));

        // Physical substream #3: Tab0 (logical ws 0) with red XF 1 at (0, 0)
        let off_tab0 = s.len() as u32;
        s.extend(rec(0x0809, &[0u8; 4]));
        s.extend(blank_cell(0, 0, 1));
        s.extend(rec(0x000A, &[]));

        s[bs0_pos..bs0_pos + 4].copy_from_slice(&off_tab0.to_le_bytes());
        s[bs_chart_pos..bs_chart_pos + 4].copy_from_slice(&off_chart.to_le_bytes());
        s[bs1_pos..bs1_pos + 4].copy_from_slice(&off_tab1.to_le_bytes());

        let parsed = parse(&s);
        assert_eq!(parsed.sheets.len(), 2, "chart BOUNDSHEET must not create a worksheet slot");
        assert_eq!(parsed.sheets[0].cells.len(), 1);
        assert_eq!(parsed.sheets[0].cells[0].2.color, [255, 0, 0], "logical ws 0 (Tab0) must get red");
        assert_eq!(parsed.sheets[1].cells.len(), 1);
        assert_eq!(parsed.sheets[1].cells[0].2.color, [0, 0, 255], "logical ws 1 (Tab1) must get blue");

        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Tab0".into();
        wb.sheets.push(crate::model::Sheet::new("Tab1"));
        apply_stream_to_workbook(&s, &mut wb);
        assert_eq!(wb.styles.get(wb.sheets[0].style_of(0, 0)).color, [255, 0, 0]);
        assert_eq!(wb.styles.get(wb.sheets[1].style_of(0, 0)).color, [0, 0, 255]);
        assert_eq!(wb.sheets[0].style_of(1, 1), 0, "chart substream records must not bleed into Tab0");
        assert_eq!(wb.sheets[1].style_of(1, 1), 0, "chart substream records must not bleed into Tab1");

        // The general reader keeps the chart tab, so Tab1 is its third sheet.
        let mut all = crate::model::Workbook::new_blank();
        all.sheets[0].name = "Tab0".into();
        all.sheets.push(crate::model::Sheet::new("Chart1"));
        all.sheets.push(crate::model::Sheet::new("Tab1"));
        apply_stream_to_workbook(&s, &mut all);
        assert_eq!(all.styles.get(all.sheets[0].style_of(0, 0)).color, [255, 0, 0]);
        assert_eq!(all.sheets[1].style_of(0, 0), 0, "a chart tab has no cell styles");
        assert_eq!(all.styles.get(all.sheets[2].style_of(0, 0)).color, [0, 0, 255]);
    }

    #[test]
    fn m12_xfext_kind_11_applies_diagonal_border_rgb_color() {
        let mut s = Vec::new();
        s.extend(rec(0x0809, &[0u8; 4]));
        s.extend(font(220, 0, 400, "宋体"));
        s.extend(rec(0x00E0, &[0u8; 20])); // XF 0
        let mut xf = vec![0u8; 20];
        // diag_flags = 1 (down, bits 30..31 of u32@10), diag_kind = 1 (thin, bits 21..24 of u32@14), diag_icv = 64
        let edges: u32 = 1u32 << 30;
        let border_fill: u32 = (64u32 << 14) | (1u32 << 21);
        xf[10..14].copy_from_slice(&edges.to_le_bytes());
        xf[14..18].copy_from_slice(&border_fill.to_le_bytes());
        s.extend(rec(0x00E0, &xf)); // XF 1

        // XFExt for ixfe=1: kind=11 (diagonalBorderColor), xclrType=2 (RGB), rgb=[0x12, 0x9A, 0xBC]
        let mut xfext = vec![0u8; 40];
        xfext[0..2].copy_from_slice(&0x087Du16.to_le_bytes());
        xfext[14..16].copy_from_slice(&1u16.to_le_bytes());
        xfext[18..20].copy_from_slice(&1u16.to_le_bytes());
        xfext[20..22].copy_from_slice(&11u16.to_le_bytes()); // extType = 11 (diagonalBorderColor)
        xfext[22..24].copy_from_slice(&20u16.to_le_bytes()); // cb = 20
        xfext[24..26].copy_from_slice(&2u16.to_le_bytes()); // xclrType = RGB
        xfext[28..32].copy_from_slice(&[0x12, 0x9A, 0xBC, 0xFF]);
        s.extend(rec(0x087D, &xfext));

        let bs_patch = s.len() + 4;
        s.extend(boundsheet(0, "Diag"));
        s.extend(rec(0x000A, &[]));
        let off = s.len() as u32;
        s[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        s.extend(rec(0x0809, &[0u8; 4]));
        let mut cell = Vec::new();
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&1u16.to_le_bytes());
        s.extend(rec(BLANK, &cell));
        s.extend(rec(0x000A, &[]));

        let out = parse(&s);
        let diag = out.sheets[0].cells[0]
            .2
            .diagonal
            .as_ref()
            .expect("diagonal border must be decoded");
        assert!(diag.down && !diag.up);
        assert_eq!(diag.color, [0x12, 0x9A, 0xBC]);
    }
}
