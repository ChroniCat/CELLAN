//! 老式 .xls（BIFF8）的行列尺寸。
//!
//! calamine 能读 .xls 的单元格值和合并区，但不给列宽/行高，也不给样式。
//! 这里只做一件事：从 CFB 的 `Workbook` 流里把 COLINFO / ROW 记录抠出来，
//! 让 20 年前的表在界面上不被挤成默认宽度。
//!
//! 只解析需要的记录，遇到不认识的直接跳过——BIFF 是「类型 + 长度」的流，
//! 跳过是安全的。

use std::path::Path;

/// 一张表的尺寸
#[derive(Clone, Debug, Default)]
pub struct SheetSizes {
    pub name: String,
    pub visibility: crate::model::SheetVisibility,
    pub protection: Option<crate::protection::SheetProtection>,
    pub protected_ranges: Vec<crate::protection::ProtectedRange>,
    pub hidden_cols: Vec<(u32, u32)>,
    pub hidden_rows: Vec<u32>,
    pub col_levels: Vec<(u32, u32, u8)>,
    pub row_levels: Vec<(u32, u8)>,
    pub outline_summary: Option<(bool, bool)>,
    pub outline_symbols: Option<bool>,
    pub freeze: Option<(u32,u32)>,
    pub zoom_scale: Option<u16>,
    pub show_gridlines: Option<bool>,
    pub show_headings: Option<bool>,
    pub open_active_cell: Option<(u32, u32)>,
    pub open_top_left: Option<(u32, u32)>,
    pub is_active_sheet: bool,
    pub tab_color: Option<[u8; 3]>,
    pub page: crate::page::PageSetup,
    pub links:Vec<((u32,u32),crate::hyperlinks::Hyperlink)>,
    /// (起列, 止列, 像素宽) —— 起止都含，0-based
    pub cols: Vec<(u32, u32, f32)>,
    /// (行, 像素高)
    pub rows: Vec<(u32, f32)>,
    /// 工作表 `DEFAULTROWHEIGHT (0x0225)` 像素高（非默认 0x00FF 且非零高时）
    pub default_row_height: Option<f32>,
    pub default_col_width: Option<f32>,
    pub rows_hidden_by_default: bool,
    pub visible_rows: Vec<u32>,
    /// `fUnsynced == 0` 的非默认自适应行高行号集合
    pub auto_row_heights: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct XlsSizes {
    /// 按表顺序；没有尺寸信息的表是空结构
    pub sheets: Vec<SheetSizes>,
    /// `WINDOW1.itabCur`（或兜底 `WINDOW2` 激活标记）对应的活动工作表名
    pub active_sheet_name: Option<String>,
}

const BOF: u16 = 0x0809;
const BOUNDSHEET: u16 = 0x0085;
const WINDOW1: u16 = 0x003D;
const SELECTION: u16 = 0x001D;
const PALETTE: u16 = 0x0092;
pub(crate) const STANDARDWIDTH: u16 = 0x0099;
pub(crate) const USERSVIEWBEGIN: u16 = 0x01AA;
const USERSVIEWEND: u16 = 0x01AB;

/// 自定义视图中的打印、窗口与筛选记录独立于主视图。保留整个片段。
pub(crate) fn after_saved_view(data: &[u8], mut pos: usize) -> Option<usize> {
    while pos + 4 <= data.len() {
        let id = u16le(data, pos)?;
        pos += 4 + usize::from(u16le(data, pos + 2)?);
        if pos > data.len() || matches!(id, USERSVIEWBEGIN | BOF | 0x000A) {
            return None;
        }
        if id == USERSVIEWEND {
            return Some(pos);
        }
    }
    None
}

pub(crate) fn hidden_rows(
    by_default: bool, visible: &[u32], hidden: &[u32],
) -> crate::layout::HiddenIndices {
    use crate::layout::HiddenIndices;
    if !by_default {
        return HiddenIndices::from_intervals(hidden.iter().map(|&r| (r, r)));
    }
    let mut result = HiddenIndices::from_intervals([(0, u16::MAX as u32)]);
    for row in visible {
        result.remove(row);
    }
    result
}
const COLINFO: u16 = 0x007D;
const ROW: u16 = 0x0208;
pub(crate) const DEFAULTROWHEIGHT: u16 = 0x0225;
pub(crate) const WINDOW2: u16 = 0x023E;
pub(crate) const SCL: u16 = 0x00A0;
pub(crate) const SHEETEXT: u16 = 0x0862;
pub(crate) const SHEETPROTECTION: u16 = 0x0867;
pub(crate) const RANGEPROTECTION: u16 = 0x0868;
pub(crate) const THEME: u16 = 0x0896;
const CONTINUE: u16 = 0x003C;
const CONTINUEFRT: u16 = 0x0812;
const CONTINUEFRT12: u16 = 0x087F;
pub(crate) const HEADER: u16 = 0x0014;
pub(crate) const FOOTER: u16 = 0x0015;
pub(crate) const VERTICALPAGEBREAKS: u16 = 0x001A;
pub(crate) const HORIZONTALPAGEBREAKS: u16 = 0x001B;
pub(crate) const LEFTMARGIN: u16 = 0x0026;
pub(crate) const RIGHTMARGIN: u16 = 0x0027;
pub(crate) const TOPMARGIN: u16 = 0x0028;
pub(crate) const BOTTOMMARGIN: u16 = 0x0029;
pub(crate) const PRINTHEADERS: u16 = 0x002A;
pub(crate) const PRINTGRIDLINES: u16 = 0x002B;
pub(crate) const WSBOOL: u16 = 0x0081;
pub(crate) const GUTS: u16 = 0x0080;
pub(crate) const SHOW_OUTLINE: u16 = 0x0080; // WINDOW2.fDspGuts
pub(crate) const HCENTER: u16 = 0x0083;
pub(crate) const VCENTER: u16 = 0x0084;
pub(crate) const SETUP: u16 = 0x00A1;
pub(crate) const HEADERFOOTER: u16 = 0x089C;

// Count the formatting directives as well. Excel 16 truncates longer BIFF8
// headers/footers, and both Excel and WPS interpret SETUP.iPageStart as signed.
pub(crate) const MAX_HEADER_FOOTER_UTF16: usize = 255;

pub(crate) fn check_print_text(label: &str, text: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        text.encode_utf16().nth(MAX_HEADER_FOOTER_UTF16).is_none(),
        "{label}长度超过旧版 .xls 兼容上限（含格式共 {MAX_HEADER_FOOTER_UTF16} 个 UTF-16 码元），请缩短内容或另存为 .xlsx"
    );
    Ok(())
}

pub(crate) fn check_first_page_number(first: Option<u32>) -> anyhow::Result<()> {
    anyhow::ensure!(
        first.is_none_or(|n| n <= i16::MAX as u32),
        "起始页码超过旧版 .xls 兼容上限 32767，请调整页码或另存为 .xlsx"
    );
    Ok(())
}

pub(crate) fn valid_outline(sheet: &crate::Sheet) -> bool {
    sheet.row_levels.iter().all(|(&r, &level)| r <= u32::from(u16::MAX) && level <= 7)
        && sheet.col_levels.iter().all(|(&c, &level)| c <= u32::from(u8::MAX) && level <= 7)
}

/// MS-XLS §2.4.134 encodes a nonempty gutter as the deepest level plus one.
pub(crate) fn outline_gutters(sheet: &crate::Sheet) -> [u8; 8] {
    let count = |level: Option<u8>| level.filter(|&v| v > 0).map_or(0, |v| v.min(7) + 1);
    let rows = count(sheet.row_levels.values().copied().max());
    let cols = count(sheet.col_levels.values().copied().max());
    [0, 0, 0, 0, rows, 0, cols, 0]
}

fn u16le(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn f64le(b: &[u8], at: usize) -> Option<f64> {
    let slice = b.get(at..at + 8)?;
    Some(f64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn decode_xl_unicode_str(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return Some(String::new());
    }
    let cch = usize::from(u16le(body, 0)?);
    let flags = *body.get(2)?;
    let mut off = 3usize;
    if (flags & 0x08) != 0 {
        off += 2;
    }
    if (flags & 0x04) != 0 {
        off += 4;
    }
    let wide = (flags & 0x01) != 0;
    let byte_len = cch.checked_mul(if wide { 2 } else { 1 })?;
    let raw = body.get(off..off.checked_add(byte_len)?)?;
    if !wide {
        Some(raw.iter().map(|&b| char::from(b)).collect())
    } else {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units))
    }
}

fn decode_xl_unicode_str_with_len(body: &[u8]) -> Option<(String, usize)> {
    if body.len() < 3 {
        return None;
    }
    let cch = usize::from(u16le(body, 0)?);
    let flags = *body.get(2)?;
    let mut off = 3usize;
    let c_run = if (flags & 0x08) != 0 {
        let n = usize::from(u16le(body, off)?);
        off += 2;
        n
    } else {
        0
    };
    let cb_ext = if (flags & 0x04) != 0 {
        let n = u32le(body, off)? as usize;
        off += 4;
        n
    } else {
        0
    };
    let wide = (flags & 0x01) != 0;
    let byte_len = cch.checked_mul(if wide { 2 } else { 1 })?;
    let chars_end = off.checked_add(byte_len)?;
    let raw = body.get(off..chars_end)?;
    let text = if !wide {
        raw.iter().map(|&b| char::from(b)).collect()
    } else {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    let tail = c_run.checked_mul(4)?.checked_add(cb_ext)?;
    let total = chars_end.checked_add(tail)?;
    if total > body.len() {
        return None;
    }
    Some((text, total))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BiffSheetProtection {
    /// Non-protection `FeatHdr` (e.g., `ISFFEC2 = 3` ignored formula errors, `ISFFACTOID = 4`).
    IgnoredOtherFeature,
    Modeled(crate::protection::ProtPerms),
    Unmodeled,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BiffRangeProtection {
    /// Non-protection `Feat` (e.g., `ISFFEC2 = 3` ignored formula errors).
    IgnoredOtherFeature,
    Modeled(crate::protection::ProtectedRange),
    /// Malformed or contains unmodeled binary Windows security descriptor (`fSD != 0`).
    Unmodeled(Option<crate::protection::ProtectedRange>),
}

/// MS-XLS §2.4.111 `FeatHdr (0x0867)` + §2.5.107 `EnhancedProtection` (`isf == 0x0002`).
pub(crate) fn parse_sheet_protection(body: &[u8]) -> BiffSheetProtection {
    let Some(isf) = u16le(body, 12) else {
        return BiffSheetProtection::Unmodeled;
    };
    if isf != 0x0002 {
        return BiffSheetProtection::IgnoredOtherFeature;
    }
    if body.len() != 23 || u16le(body, 0) != Some(SHEETPROTECTION) {
        return BiffSheetProtection::Unmodeled;
    }
    let cb_hdr_data = u32le(body, 15).unwrap_or(0);
    if cb_hdr_data != 0xFFFF_FFFF && cb_hdr_data != 4 {
        return BiffSheetProtection::Unmodeled;
    }
    let bits = u32le(body, 19).unwrap_or(0);
    if (bits & !0x7FFF) != 0 {
        return BiffSheetProtection::Unmodeled;
    }
    BiffSheetProtection::Modeled(crate::protection::ProtPerms {
        edit_objects: bits & 0x0001 != 0,
        edit_scenarios: bits & 0x0002 != 0,
        format_cells: bits & 0x0004 != 0,
        format_columns: bits & 0x0008 != 0,
        format_rows: bits & 0x0010 != 0,
        insert_columns: bits & 0x0020 != 0,
        insert_rows: bits & 0x0040 != 0,
        insert_links: bits & 0x0080 != 0,
        delete_columns: bits & 0x0100 != 0,
        delete_rows: bits & 0x0200 != 0,
        select_locked: bits & 0x0400 != 0,
        sort: bits & 0x0800 != 0,
        auto_filter: bits & 0x1000 != 0,
        pivot_tables: bits & 0x2000 != 0,
        select_unlocked: bits & 0x4000 != 0,
    })
}

/// Encode MS-XLS §2.4.111 `FeatHdr (0x0867)` (`ISFPROTECTION`) with §2.5.107 `EnhancedProtection`.
pub(crate) fn encode_sheet_protection(perms: &crate::protection::ProtPerms) -> [u8; 23] {
    let mut out = [0u8; 23];
    out[0..2].copy_from_slice(&SHEETPROTECTION.to_le_bytes());
    out[12..14].copy_from_slice(&0x0002u16.to_le_bytes()); // ISFPROTECTION
    out[14] = 1; // MS-XLS §2.4.111 `reserved`: must be 1, otherwise Excel refuses the whole file.
    out[15..19].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let mut bits = 0u32;
    if perms.edit_objects { bits |= 0x0001; }
    if perms.edit_scenarios { bits |= 0x0002; }
    if perms.format_cells { bits |= 0x0004; }
    if perms.format_columns { bits |= 0x0008; }
    if perms.format_rows { bits |= 0x0010; }
    if perms.insert_columns { bits |= 0x0020; }
    if perms.insert_rows { bits |= 0x0040; }
    if perms.insert_links { bits |= 0x0080; }
    if perms.delete_columns { bits |= 0x0100; }
    if perms.delete_rows { bits |= 0x0200; }
    if perms.select_locked { bits |= 0x0400; }
    if perms.sort { bits |= 0x0800; }
    if perms.auto_filter { bits |= 0x1000; }
    if perms.pivot_tables { bits |= 0x2000; }
    if perms.select_unlocked { bits |= 0x4000; }
    out[19..23].copy_from_slice(&bits.to_le_bytes());
    out
}

/// MS-XLS §2.4.110 `Feat (0x0868)` + §2.5.118 `FeatProtection` (`isf == 0x0002`).
pub(crate) fn parse_range_protection(body: &[u8]) -> BiffRangeProtection {
    let Some(isf) = u16le(body, 12) else {
        return BiffRangeProtection::Unmodeled(None);
    };
    if isf != 0x0002 {
        return BiffRangeProtection::IgnoredOtherFeature;
    }
    if body.len() < 27 || u16le(body, 0) != Some(RANGEPROTECTION) {
        return BiffRangeProtection::Unmodeled(None);
    }
    let cref = usize::from(u16le(body, 19).unwrap_or(0));
    let Some(refs_end) = cref.checked_mul(8).and_then(|n| 27usize.checked_add(n)) else {
        return BiffRangeProtection::Unmodeled(None);
    };
    if refs_end + 8 > body.len() {
        return BiffRangeProtection::Unmodeled(None);
    }
    let mut sqref = Vec::with_capacity(cref);
    let mut valid_refs = cref > 0;
    for k in 0..cref {
        let at = 27 + k * 8;
        let r1 = u16le(body, at).unwrap();
        let r2 = u16le(body, at + 2).unwrap();
        let c1 = u16le(body, at + 4).unwrap();
        let c2 = u16le(body, at + 6).unwrap();
        if r1 > r2 || c1 > c2 || c2 > 255 {
            valid_refs = false;
        } else {
            sqref.push((u32::from(r1), u32::from(c1), u32::from(r2), u32::from(c2)));
        }
    }
    let f_sd = u32le(body, refs_end).unwrap();
    let w_password = u32le(body, refs_end + 4).unwrap();
    let Some((title, title_len)) = decode_xl_unicode_str_with_len(&body[refs_end + 8..]) else {
        return BiffRangeProtection::Unmodeled(None);
    };
    let title_end = refs_end + 8 + title_len;
    let legacy = (w_password != 0 && w_password <= u32::from(u16::MAX)).then_some(w_password as u16);
    let range = crate::protection::ProtectedRange {
        title,
        security_descriptor: String::new(),
        sqref,
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy,
    };
    let modeled = valid_refs
        && f_sd == 0
        && w_password <= u32::from(u16::MAX)
        && title_end == body.len();
    if modeled {
        BiffRangeProtection::Modeled(range)
    } else {
        BiffRangeProtection::Unmodeled((!range.sqref.is_empty()).then_some(range))
    }
}

/// Encode a modeled `ProtectedRange` into MS-XLS §2.4.110 `Feat (0x0868)` + §2.5.118 `FeatProtection`.
/// Returns `None` if the range uses SHA-512 password hashing, a Windows security descriptor,
/// empty/overflowing coordinates, or exceeds the 8224-byte BIFF8 record body cap.
pub(crate) fn encode_range_protection(range: &crate::protection::ProtectedRange) -> Option<Vec<u8>> {
    if !range.security_descriptor.is_empty()
        || !range.algorithm.is_empty()
        || !range.hash.is_empty()
        || !range.salt.is_empty()
        || range.sqref.is_empty()
        || range.sqref.len() > u16::MAX as usize
    {
        return None;
    }
    for &(r1, c1, r2, c2) in &range.sqref {
        if r1 > r2 || c1 > c2 || r2 > u32::from(u16::MAX) || c2 > u32::from(u8::MAX) {
            return None;
        }
    }
    let units: Vec<u16> = range.title.encode_utf16().collect();
    let cch = u16::try_from(units.len()).ok()?;
    let wide = !range.title.is_ascii();
    let title_bytes = 3 + if wide { units.len() * 2 } else { range.title.len() };
    let total = 27 + range.sqref.len() * 8 + 8 + title_bytes;
    if total > 8224 {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&RANGEPROTECTION.to_le_bytes());
    out.extend_from_slice(&[0u8; 10]); // grbitFrt(2) + reserved(8)
    out.extend_from_slice(&0x0002u16.to_le_bytes()); // ISFPROTECTION
    out.push(0); // reserved1
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    out.extend_from_slice(&(range.sqref.len() as u16).to_le_bytes()); // cref
    out.extend_from_slice(&0u32.to_le_bytes()); // cbFeatData = 0 per MS-XLS §2.4.110
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved3
    for &(r1, c1, r2, c2) in &range.sqref {
        out.extend_from_slice(&(r1 as u16).to_le_bytes());
        out.extend_from_slice(&(r2 as u16).to_le_bytes());
        out.extend_from_slice(&(c1 as u16).to_le_bytes());
        out.extend_from_slice(&(c2 as u16).to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // fSD = 0
    out.extend_from_slice(&range.legacy.map(u32::from).unwrap_or(0).to_le_bytes()); // wPassword
    out.extend_from_slice(&cch.to_le_bytes());
    if wide {
        out.push(1);
        for u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
    } else {
        out.push(0);
        out.extend_from_slice(range.title.as_bytes());
    }
    Some(out)
}

/// Nearest BIFF8 standard palette index (`8..=63`) for an RGB color, used for legacy
/// `SheetExt.icvPlain` fallback alongside the exact 24-bit `CFColor` RGB value.
pub(crate) fn nearest_default_palette_icv(rgb: [u8; 3]) -> u16 {
    let mut best_idx = 8usize;
    let mut best_dist = u32::MAX;
    for (i, &[r, g, b]) in crate::xls_style::DEFAULT_PALETTE.iter().enumerate().skip(8) {
        let dr = i32::from(rgb[0]) - i32::from(r);
        let dg = i32::from(rgb[1]) - i32::from(g);
        let db = i32::from(rgb[2]) - i32::from(b);
        let d = (dr * dr + dg * dg + db * db) as u32;
        if d < best_dist {
            best_dist = d;
            best_idx = i;
            if d == 0 {
                break;
            }
        }
    }
    best_idx as u16
}

/// Encode MS-XLS §2.4.259 `SheetExt (0x0862)` 40-byte record carrying both nearest legacy
/// `icvPlain` and exact 24-bit `CFColor` RGB (`xclrType = 2`).
pub(crate) fn encode_sheetext_tab_color(rgb: [u8; 3]) -> [u8; 40] {
    let icv = u32::from(nearest_default_palette_icv(rgb) & 0x007F);
    let mut out = [0u8; 40];
    out[0..2].copy_from_slice(&SHEETEXT.to_le_bytes());
    out[12..16].copy_from_slice(&40u32.to_le_bytes()); // cb
    out[16..20].copy_from_slice(&icv.to_le_bytes()); // icvPlain
    out[20..24].copy_from_slice(&icv.to_le_bytes()); // icvPlain12
    out[24..28].copy_from_slice(&2u32.to_le_bytes()); // XCLRRGB
    out[28..32].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 0xFF]);
    // bytes 32..40 = 0.0f64 numTint
    out
}

/// MS-XLS §2.4.140 HeaderFooter (0x089C): Excel 2007+ always writes a 38-byte
/// default record with `fHFDiffOddEven=0`, `fHFDiffFirst=0`, and zero lengths.
/// Only return true when distinct first/even header/footer content or flags exist.
pub(crate) fn has_unmodeled_header_footer(body: &[u8]) -> bool {
    let Some(grbit) = u16le(body, 28) else {
        return true;
    };
    if (grbit & 0x0003) != 0 {
        return true;
    }
    [30usize, 32, 34, 36]
        .into_iter()
        .any(|off| u16le(body, off).is_none_or(|cch| cch != 0))
}

/// Parse a single worksheet-level BIFF8 page setup / print / break record into `PageSetup`.
pub(crate) fn apply_page_record(page: &mut crate::page::PageSetup, typ: u16, body: &[u8]) -> bool {
    match typ {
        HEADER => {
            if let Some(text) = decode_xl_unicode_str(body) {
                page.header = text;
            }
            true
        }
        FOOTER => {
            if let Some(text) = decode_xl_unicode_str(body) {
                page.footer = text;
            }
            true
        }
        LEFTMARGIN | RIGHTMARGIN | TOPMARGIN | BOTTOMMARGIN => {
            if let Some(v) = f64le(body, 0)
                && v.is_finite()
                && (0.0..=50.0).contains(&v)
            {
                let idx = usize::from(typ - LEFTMARGIN);
                page.margins[idx] = v as f32;
            }
            true
        }
        PRINTHEADERS => {
            if let Some(v) = u16le(body, 0) {
                page.headings = v != 0;
            }
            true
        }
        PRINTGRIDLINES => {
            if let Some(v) = u16le(body, 0) {
                page.gridlines = v != 0;
            }
            true
        }
        HCENTER => {
            if let Some(v) = u16le(body, 0) {
                page.center_h = v != 0;
            }
            true
        }
        VCENTER => {
            if let Some(v) = u16le(body, 0) {
                page.center_v = v != 0;
            }
            true
        }
        WSBOOL => {
            if let Some(grbit) = u16le(body, 0) {
                page.fit_to_page = (grbit & 0x0100) != 0;
            }
            true
        }
        SETUP => {
            if body.len() >= 34 {
                let paper = u16le(body, 0).unwrap();
                let scale = u16le(body, 2).unwrap();
                let page_start = u16le(body, 4).unwrap();
                let fit_w = u16le(body, 6).unwrap();
                let fit_h = u16le(body, 8).unwrap();
                let grbit = u16le(body, 10).unwrap();
                let no_pls = (grbit & 0x0004) != 0;
                let no_orient = (grbit & 0x0040) != 0;
                if !no_pls {
                    if paper > 0 {
                        page.paper = paper;
                    }
                    if (10..=400).contains(&scale) {
                        page.scale = scale;
                    }
                    if !no_orient {
                        // MS-XLS §2.4.254: bit 1 (`fLandscape`) = 1 for Portrait, 0 for Landscape.
                        page.landscape = (grbit & 0x0002) == 0;
                    }
                }
                page.fit_width = fit_w;
                page.fit_height = fit_h;
                page.page_order_over_then_down = (grbit & 0x0001) != 0;
                page.black_and_white = (grbit & 0x0008) != 0;
                page.draft = (grbit & 0x0010) != 0;
                page.print_comments = if (grbit & 0x0020) == 0 {
                    0
                } else if (grbit & 0x0200) != 0 {
                    1
                } else {
                    2
                };
                page.first_page_number = ((grbit & 0x0080) != 0).then_some(u32::from(page_start));
                page.print_errors = ((grbit >> 10) & 0x03) as u8;
                if let Some(hdr) = f64le(body, 16)
                    && hdr.is_finite()
                    && (0.0..=50.0).contains(&hdr)
                {
                    page.margins[4] = hdr as f32;
                }
                if let Some(ftr) = f64le(body, 24)
                    && ftr.is_finite()
                    && (0.0..=50.0).contains(&ftr)
                {
                    page.margins[5] = ftr as f32;
                }
            }
            true
        }
        HORIZONTALPAGEBREAKS | VERTICALPAGEBREAKS => {
            if let Some(count) = u16le(body, 0) {
                let target = if typ == HORIZONTALPAGEBREAKS {
                    &mut page.row_breaks
                } else {
                    &mut page.col_breaks
                };
                for k in 0..usize::from(count) {
                    let Some(idx) = u16le(body, 2 + k * 6) else {
                        break;
                    };
                    if idx > 0 {
                        target.push(u32::from(idx));
                    }
                }
                target.sort_unstable();
                target.dedup();
            }
            true
        }
        _ => false,
    }
}

/// MS-XLS Scl stores a ratio of positive signed integers, from 1/10 to 4.
pub(crate) fn scl_percent(body: &[u8]) -> Option<u16> {
    let numerator = i32::from(u16le(body, 0)? as i16);
    let denominator = i32::from(u16le(body, 2)? as i16);
    if denominator <= 0 || numerator * 10 < denominator || numerator > 4 * denominator {
        return None;
    }
    Some(((numerator * 100 + denominator / 2) / denominator) as u16)
}

const IV: u32 = u8::MAX as u32;

/// Retained only for an XLS with layout at IV. Axis spans, merged ranges and
/// style pages share storage. No inputs, filter values or workbook snapshots.
#[derive(Debug)]
pub(crate) struct ColumnOrigins {
    digest: [u8; 32],
    sheets: std::collections::HashMap<u64, EndColumns>,
    committed: crate::model::CommittedShifts,
}

#[derive(Debug)]
struct EndColumns {
    widths: crate::layout::Axis,
    hidden: crate::layout::HiddenIndices,
    styles: crate::layout::AxisStyles,
    cells: Option<crate::store::CellStyles>,
    merges: crate::merges::Merges,
    filter: Option<crate::merges::MergeRect>,
    print_area: Option<crate::merges::MergeRect>,
}

impl ColumnOrigins {
    fn source_digest(wb: &crate::model::Workbook) -> Option<[u8; 32]> {
        wb.biff8_source
            .or_else(|| wb.office_source.as_ref().filter(|s| s.simple_biff_source).map(|s| s.original_digest))
            .or_else(|| wb.package_digest_for_current_path())
    }

    pub(crate) fn loaded(wb: &crate::model::Workbook) -> Option<std::sync::Arc<Self>> {
        let digest = Self::source_digest(wb)?;
        if wb.sheets.iter().any(|s| layout_exceeds_iv(s) || range_exceeds_iv(s)) { return None; }
        Self::capture(wb, digest, false)
    }

    pub(crate) fn capture(
        wb: &crate::model::Workbook,
        digest: [u8; 32],
        retained_journal: bool,
    ) -> Option<std::sync::Arc<Self>> {
        let sheets: std::collections::HashMap<_, _> = wb.sheets.iter().filter_map(|sh| {
            let styled = sh.styles.has_any_in_col_range(0, u16::MAX as u32, IV);
            let filter = sh.filter.as_ref().map(|f| f.range);
            let print_area = sh.page.print_area;
            if !styled && sh.cols.custom_size_at(IV).is_none()
                && !sh.hidden_cols.contains(&IV) && !sh.col_styles.contains_key(&IV)
                && filter.is_none_or(|r| r.3 < IV) && print_area.is_none_or(|r| r.3 < IV)
                && sh.merges.max_col().is_none_or(|c| c < IV)
            {
                return None;
            }
            Some((sh.identity, EndColumns {
                widths: sh.cols.clone(),
                hidden: sh.hidden_cols.clone(),
                styles: sh.col_styles.clone(),
                cells: styled.then(|| sh.styles.clone()),
                merges: sh.merges.clone(),
                filter,
                print_area,
            }))
        }).collect();
        (!sheets.is_empty()).then(|| std::sync::Arc::new(Self {
            digest,
            sheets,
            // The native writer drains its committed prefix at adoption, but
            // the simple writer retains it on the live document.
            committed: if retained_journal {
                crate::model::CommittedShifts::capture(wb)
            } else {
                Default::default()
            },
        }))
    }

    fn project(&self, wb: &mut crate::model::Workbook) {
        if Self::source_digest(wb) != Some(self.digest) { return; }
        let mut moves = wb.pivot_shifts.clone();
        crate::model::rebase_pivot_shifts(&mut moves, &self.committed.under_live_names(wb));
        for sh in &mut wb.sheets {
            let Some(source) = self.sheets.get(&sh.identity) else { continue };
            if !layout_exceeds_iv(sh) && !range_exceeds_iv(sh) { continue; }
            // The same shift journal covers ordinary sheets without pivot tables.
            // A newly inserted column has no source, nor does an unshifted IW.
            let inverse = |axis| moves.iter().rev()
                .filter(|(name, kind, ..)| *name == sh.name && *kind == axis)
                .map(|(_, _, at, n, delete)| crate::transform::CoordTransform::AxisShift {
                    sheet_idx: 0,
                    axis: if axis == 1 { crate::refs::Axis::Col } else { crate::refs::Axis::Row },
                    at: *at,
                    n: *n,
                    delete: !*delete,
                    band: None,
                }).collect::<Vec<_>>();
            let (cols, rows) = (inverse(1), inverse(0));
            source.trim_ranges(sh, &cols, &rows);
            source.trim_copies(sh, &cols, rows.is_empty());
        }
    }
}

impl EndColumns {
    fn trim_ranges(
        &self,
        sh: &mut crate::model::Sheet,
        cols: &[crate::transform::CoordTransform],
        rows: &[crate::transform::CoordTransform],
    ) {
        // Match the whole rectangle, including the header row. A user extending
        // a range beyond IV must never look like an insertion in an old range.
        let old_col = |c| cols.iter().try_fold(c, |v, shift| shift.map_index(v));
        let old_row = |r| rows.iter().try_fold(r, |v, shift| shift.map_index(v));
        let original = |(r, c, end_r, end_c): crate::merges::MergeRect| {
            if c > IV || end_c <= IV || end_c >= crate::sync::MAX_COLS {
                return None;
            }
            let old_end = old_col(end_c)?;
            // Later receipts retain the live, untrimmed rectangle.
            (old_end >= IV).then_some((old_row(r)?, old_col(c)?, old_row(end_r)?, old_end))
        };
        if let Some(filter) = &mut sh.filter
            && let Some(old) = original(filter.range)
            && self.filter == Some(old)
            && (!filter.has_any_active() || !(IV + 1..=filter.range.3).any(|c| filter.has_active_on(c)))
        {
            filter.range.3 = IV;
        }
        if let Some(area) = &mut sh.page.print_area
            && let Some(old) = original(*area)
            && self.print_area == Some(old)
        {
            area.3 = IV;
        }
        if sh.merges.max_col().is_some_and(|c| c > IV) {
            sh.merges = sh.merges.iter().map(|&rect| {
                if let Some(old) = original(rect)
                    && self.merges.at(old.0, old.1) == Some(old)
                    && (rect.1 < IV || rect.0 != rect.2)
                {
                    (rect.0, rect.1, rect.2, IV)
                } else {
                    rect
                }
            }).collect();
        }
    }

    fn trim_copies(&self, sh: &mut crate::model::Sheet, inverse: &[crate::transform::CoordTransform], same_rows: bool) {
        let last_style = sh.styles.max_coords().map_or(0, |(_, c)| c);
        let last = last_style
            .max(sh.cols.spans().last().map_or(0, |span| span.end))
            .max(sh.col_styles.max_index().unwrap_or_default())
            .max(sh.hidden_cols.intervals().last().map_or(0, |i| i.1));
        if last <= IV || last >= crate::sync::MAX_COLS { return; }
        let old: Vec<_> = (IV..=last).map(|c| {
            inverse.iter().try_fold(c, |col, shift| shift.map_index(col))
        }).collect();
        let original = |c: u32| old[(c - IV) as usize];
        // Accept a uniform run only up to the last column that still agrees
        // with the corresponding source. Both writers reject anything left.
        if let Some(width) = sh.cols.custom_size_at(IV) {
            let end = (IV..=last).take_while(|&c| {
                sh.cols.custom_size_at(c) == Some(width)
                    && original(c).and_then(|p| self.widths.custom_size_at(p)) == Some(width)
            }).last().unwrap_or(IV);
            if end > IV {
                let default = sh.cols.default_size();
                sh.cols.set_many((IV + 1..=end).map(|c| (c, default)));
            }
        }
        if let Some(&style) = sh.col_styles.get(&IV) {
            let end = (IV..=last).take_while(|&c| {
                sh.col_styles.get(&c) == Some(&style)
                    && original(c).and_then(|p| self.styles.get(&p)) == Some(&style)
            }).last().unwrap_or(IV);
            if end > IV { sh.col_styles.clear_range(IV + 1, end); }
        }
        let end = (IV..=last).take_while(|&c| {
            sh.hidden_cols.contains(&c) && original(c).is_some_and(|p| self.hidden.contains(&p))
        }).last().unwrap_or(IV);
        if end > IV { sh.hidden_cols.remove_range(IV + 1, end); }
        if let Some(old_styles) = &self.cells && last_style > IV && same_rows {
            // Without a row map we cannot project styles that moved vertically.
            let rows: Vec<_> = sh.styles.iter_rect((0, IV, u16::MAX as u32, IV))
                .filter_map(|(at, id)| {
                    let end = (IV..=last_style).take_while(|&c| {
                        let key = |col| crate::model::CellRef::new(at.row, col);
                        sh.styles.get(&key(c)) == Some(&id)
                            && original(c).and_then(|p| old_styles.get(&key(p))) == Some(&id)
                    }).last()?;
                    (end > IV).then_some((at.row, end))
                }).collect();
            for (row, end) in rows {
                sh.styles.remove_rect(row, IV + 1, row, end);
            }
        }
    }
}

pub(crate) fn layout_exceeds_iv(sh: &crate::model::Sheet) -> bool {
    sh.col_styles.max_index().is_some_and(|c| c >= 256)
        || sh.hidden_cols.intervals().last().is_some_and(|i| i.1 >= 256)
        || sh.styles.max_coords().is_some_and(|(_, c)| c >= 256)
        || sh.cols.spans().last().is_some_and(|s| s.end >= 256)
}

fn range_exceeds_iv(sh: &crate::model::Sheet) -> bool {
    sh.merges.max_col().is_some_and(|c| c > IV)
        || sh.filter.as_ref().is_some_and(|f| f.range.3 > IV)
        || sh.page.print_area.is_some_and(|a| a.3 > IV)
}

/// Project only the parts of an old XLS proved to be shifted layouts.
pub(crate) fn within_xls_columns(wb: &crate::model::Workbook) -> anyhow::Result<Option<crate::model::Workbook>> {
    if !wb.sheets.iter().any(|s| layout_exceeds_iv(s) || range_exceeds_iv(s)) {
        return Ok(None);
    }
    let projected = wb.package_revision.xls_columns.as_ref().map(|proof| {
        let mut copy = wb.clone();
        proof.project(&mut copy);
        copy
    });
    anyhow::ensure!(
        !projected.as_ref().unwrap_or(wb).sheets.iter().any(range_exceeds_iv),
        "合并单元格、筛选或打印区域超出旧版 .xls 的最后一列（IV），请另存为 .xlsx"
    );
    Ok(projected)
}

/// The width Excel stores for a column of default width which needs a COLINFO for its format.
pub(crate) const DEFAULT_COLDX: u16 = 9 * 256;
/// `fUserSet`: somebody chose the width of the column.
pub(crate) const COL_USER_SET: u16 = 0x0002;

pub(crate) fn standard_width(body: &[u8]) -> Option<f32> {
    let chars = u16le(body, 0)? as f32 / 256.;
    (chars > 0.).then(|| crate::layout::col_width_to_px(chars))
}

/// Whether a COLINFO only repeats the default width.
pub(crate) fn has_default_width(body: &[u8]) -> bool {
    u16le(body, 4) == Some(DEFAULT_COLDX) && u16le(body, 8).is_some_and(|bits| bits & COL_USER_SET == 0)
}

/// COLINFO uses 0x0100 for the default formatting of future columns.
pub(crate) fn physical_columns(body: &[u8]) -> Option<(u32, u32)> {
    let first = u16le(body, 0)?;
    let last = u16le(body, 2)?;
    (first <= last && first < 256 && last <= 256)
        .then_some((u32::from(first), u32::from(last.min(255))))
}

fn u32le(b: &[u8], at: usize) -> Option<u32> {
    let mut v = [0u8; 4];
    for i in 0..4 {
        v[i] = *b.get(at + i)?;
    }
    Some(u32::from_le_bytes(v))
}

/// Parse BIFF8 `THEME` (`0x0896`) record (+ any immediately following `ContinueFrt` /
/// `ContinueFrt12` / `Continue` chunks) and extract the 12-slot `clrScheme` palette from the
/// embedded OOXML theme ZIP package.
pub(crate) fn parse_biff_theme_palette(
    stream: &[u8],
    body_start: usize,
    body_len: usize,
) -> Option<Vec<[u8; 3]>> {
    if body_len <= 16 {
        return None;
    }
    let body_end = body_start.checked_add(body_len)?.min(stream.len());
    let first = stream.get(body_start + 16..body_end)?;
    if first.len() < 2 || &first[..2] != b"PK" {
        return None;
    }
    let mut zip_bytes = Vec::with_capacity(first.len());
    zip_bytes.extend_from_slice(first);
    let mut pos = body_end;
    while pos + 4 <= stream.len() {
        let typ = u16le(stream, pos)?;
        let len = u16le(stream, pos + 2)? as usize;
        let next_end = pos.checked_add(4)?.checked_add(len)?;
        if next_end > stream.len() {
            break;
        }
        let header_skip = match typ {
            CONTINUE => 0usize,
            CONTINUEFRT => 4usize,
            CONTINUEFRT12 => 12usize,
            _ => break,
        };
        if len > header_skip {
            let chunk = &stream[pos + 4 + header_skip..next_end];
            if zip_bytes.len().saturating_add(chunk.len()) as u64
                > crate::fixups::MAX_META_PART_BYTES
            {
                return None;
            }
            zip_bytes.extend_from_slice(chunk);
        }
        pos = next_end;
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).ok()?;
    let xml = crate::style_theme::read_theme_xml_from_zip(&mut zip, None)?;
    let pal = crate::style_theme::parse_palette(&xml);
    (!pal.is_empty()).then_some(pal)
}

fn decode_cf_color(
    cf: &[u8],
    palette: &[[u8; 3]; 64],
    theme_palette: &[[u8; 3]],
) -> Option<[u8; 3]> {
    if cf.len() < 16 {
        return None;
    }
    let xclr_type = u32le(cf, 0)?;
    let tint_f64 = f64le(cf, 8).unwrap_or(0.0);
    let tint = if tint_f64.is_finite() {
        (tint_f64 as f32).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let pal = if theme_palette.is_empty() {
        &crate::style_theme::DEFAULT_THEME_PALETTE[..]
    } else {
        theme_palette
    };
    match xclr_type {
        // XCLRINDEXED
        1 => {
            let idx = u32le(cf, 4)? as usize;
            palette
                .get(idx)
                .map(|&base| crate::style_theme::tint_rgb(base, tint))
        }
        // XCLRRGB (LongRGBA: R, G, B, A)
        2 => Some(crate::style_theme::tint_rgb([cf[4], cf[5], cf[6]], tint)),
        // XCLRTHEMED
        3 => {
            let idx = u32le(cf, 4)?;
            let idx_u8 = u8::try_from(idx).ok()?;
            pal.get(crate::style_theme::scheme_index(idx_u8))
                .map(|&base| crate::style_theme::tint_rgb(base, tint))
        }
        _ => None,
    }
}

/// Decode sheet tab color from MS-XLS §2.4.259 `SheetExt` (`0x0862`), supporting both the
/// legacy 20-byte `icvPlain` record and the 40-byte `SheetExtOptional` (`icvPlain12` + `CFColor`).
pub(crate) fn decode_sheetext_tab_color(
    body: &[u8],
    palette: &[[u8; 3]; 64],
    theme_palette: &[[u8; 3]],
) -> Option<[u8; 3]> {
    if body.len() < 20 {
        return None;
    }
    let icv_plain = (u16le(body, 16)? & 0x007F) as usize;
    let legacy = (icv_plain != 0x7F)
        .then(|| palette.get(icv_plain).copied())
        .flatten();
    if body.len() >= 40 {
        let icv_plain12 = (u16le(body, 20)? & 0x007F) as usize;
        if icv_plain == icv_plain12 {
            if let Some(rgb) = decode_cf_color(&body[24..40], palette, theme_palette) {
                return Some(rgb);
            }
        }
    }
    legacy
}

/// Returns true when a BIFF8 `SheetExt` (`0x0862`) record assigns a non-automatic tab color.
pub(crate) fn sheetext_has_tab_color(body: &[u8]) -> bool {
    if body.len() < 20 {
        return false;
    }
    let icv_plain = u16le(body, 16).unwrap_or(0x7F) & 0x007F;
    if icv_plain != 0x7F {
        return true;
    }
    body.len() >= 40
        && decode_cf_color(
            &body[24..40],
            &crate::xls_style::DEFAULT_PALETTE,
            &crate::style_theme::DEFAULT_THEME_PALETTE,
        )
        .is_some()
}

/// 解析 `Workbook` 流。公开出来是为了能用内存里的字节做测试。
pub fn parse(stream: &[u8]) -> XlsSizes {
    // 第一遍：只在 Globals 区段读 BOUNDSHEET / WINDOW1 / PALETTE / THEME
    let mut bounds = Vec::new();
    let mut bof_names: Vec<Option<String>> = Vec::new();
    let mut window1_itab_cur: Option<usize> = None;
    let mut palette = crate::xls_style::DEFAULT_PALETTE;
    let mut theme_palette: Vec<[u8; 3]> = crate::style_theme::DEFAULT_THEME_PALETTE.to_vec();
    let mut min_bound = usize::MAX;
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        if i >= min_bound {
            break;
        }
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        if typ == 0x000A {
            break;
        }
        let body_end = (i + 4 + len).min(stream.len());
        let body = &stream[i + 4..body_end];
        if typ == WINDOW1 && body.len() >= 12 && window1_itab_cur.is_none() {
            window1_itab_cur = u16le(body, 10).map(usize::from);
        } else if typ == PALETTE && body.len() >= 2 {
            let ccv = u16le(body, 0).unwrap_or(0) as usize;
            for k in 0..ccv {
                let off = 2 + k * 4;
                if off + 3 <= body.len() && 8 + k < palette.len() {
                    palette[8 + k] = [body[off], body[off + 1], body[off + 2]];
                }
            }
        } else if typ == THEME {
            if let Some(pal) = parse_biff_theme_palette(stream, i + 4, len) {
                theme_palette = pal;
            }
        } else if typ == BOUNDSHEET && body.len() >= 8 {
            let pos = u32le(body, 0).unwrap_or(0);
            if (pos as usize) > i {
                min_bound = min_bound.min(pos as usize);
            }
            let cch = body[6] as usize;
            let flags = body[7];
            let raw = &body[8..(8 + if flags & 1 == 0 { cch } else { cch * 2 }).min(body.len())];
            let name = if flags & 1 == 0 {
                raw.iter().map(|&ch| char::from(ch)).collect()
            } else {
                let units: Vec<u16> = raw
                    .chunks(2)
                    .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                    .collect();
                String::from_utf16_lossy(&units)
            };
            let visibility = match body[4] & 3 {
                1 => crate::model::SheetVisibility::Hidden,
                2 => crate::model::SheetVisibility::VeryHidden,
                _ => crate::model::SheetVisibility::Visible,
            };
            let is_ws = body[5] == 0;
            bof_names.push(is_ws.then(|| name.clone()));
            bounds.push((pos, name, visibility));
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
    bounds.sort_by_key(|(p, _, _)| *p);

    let mut out = XlsSizes {
        sheets: bounds.iter().map(|(_, name, visibility)| SheetSizes {
            name: name.clone(),
            visibility: *visibility,
            ..Default::default()
        }).collect(),
        active_sheet_name: window1_itab_cur
            .and_then(|idx| bof_names.get(idx).and_then(|n| n.clone())),
    };
    if bounds.is_empty() {
        return out;
    }

    // 第二遍：按当前所在表分配 COLINFO / ROW（直接从首个工作表偏移开始，忽略嵌套图表子流）
    let mut cur: Option<usize> = None;
    let mut frozen = false;
    let mut active_pane: Option<u8> = None;
    let mut matched_sel = false;
    let mut windows_seen = 0;
    let mut stream_depth = 0u32;
    let mut next_bound = 0usize;
    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            cur = Some(next_bound);
            frozen = false;
            active_pane = None;
            matched_sel = false;
            windows_seen = 0;
            stream_depth = 0;
            next_bound += 1;
        }
        let (typ, len) = (u16le(stream, i).unwrap(), u16le(stream, i + 2).unwrap() as usize);
        let body_end = (i + 4 + len).min(stream.len());
        let body = &stream[i + 4..body_end];
        if let Some(si) = cur {
            match typ {
                BOF => stream_depth += 1,
                0x000A if stream_depth > 1 => stream_depth -= 1,
                _ if stream_depth > 1 => {}
                USERSVIEWBEGIN => {
                    let Some(next) = after_saved_view(stream, body_end) else { break };
                    i = next;
                    continue;
                }
                0x0012 | 0x0013 | 0x0063 | 0x00dd if body.len()>=2 => {
                    let n = u16le(body,0).unwrap();
                    let p=out.sheets[si].protection.get_or_insert_with(||crate::protection::SheetProtection {
                        sheet:false, objects:false, scenarios:false, ..Default::default()
                    });
                    match typ {
                        0x0012 => p.sheet = n!=0,
                        0x0013 => p.legacy = (n!=0).then_some(n),
                        0x0063 => { p.objects=n!=0; p.perms.edit_objects=n==0; }
                        _ => { p.scenarios=n!=0; p.perms.edit_scenarios=n==0; }
                    }
                }
                SHEETPROTECTION => {
                    if let BiffSheetProtection::Modeled(perms) = parse_sheet_protection(body) {
                        let p = out.sheets[si].protection.get_or_insert_with(|| {
                            crate::protection::SheetProtection {
                                sheet: false,
                                objects: false,
                                scenarios: false,
                                ..Default::default()
                            }
                        });
                        p.perms = perms;
                    }
                }
                RANGEPROTECTION => match parse_range_protection(body) {
                    BiffRangeProtection::Modeled(r) | BiffRangeProtection::Unmodeled(Some(r)) => {
                        out.sheets[si].protected_ranges.push(r);
                    }
                    _ => {}
                },
                WINDOW2 if body.len() >= 2 => {
                    windows_seen += 1;
                    let flags = u16le(body, 0).unwrap();
                    frozen = flags & 8 != 0;
                    if windows_seen == 1 {
                        out.sheets[si].show_gridlines = Some((flags & 0x0002) != 0);
                        out.sheets[si].show_headings = Some((flags & 0x0004) != 0);
                        out.sheets[si].outline_symbols = Some(flags & SHOW_OUTLINE != 0);
                        out.sheets[si].is_active_sheet = (flags & 0x0400) != 0;
                        if body.len() >= 6 {
                            let rw_top = u32::from(u16le(body, 2).unwrap());
                            let col_left = u32::from(u16le(body, 4).unwrap());
                            if rw_top < crate::sync::MAX_ROWS && col_left < crate::sync::MAX_COLS {
                                out.sheets[si].open_top_left = Some((rw_top, col_left));
                            }
                        }
                    }
                }
                SCL if windows_seen == 1 => out.sheets[si].zoom_scale = scl_percent(body),
                SHEETEXT => {
                    out.sheets[si].tab_color =
                        decode_sheetext_tab_color(body, &palette, &theme_palette);
                }
                0x0041 if windows_seen == 1 && body.len() >= 10 => {
                    let pnn = u16le(body, 8).unwrap_or(3) as u8;
                    active_pane = Some(pnn);
                    if frozen {
                        let pos = (u32::from(u16le(body, 2).unwrap()), u32::from(u16le(body, 0).unwrap()));
                        if pos != (0, 0) {
                            out.sheets[si].freeze = Some(pos);
                        }
                        let rw_top = u32::from(u16le(body, 4).unwrap());
                        let col_left = u32::from(u16le(body, 6).unwrap());
                        if rw_top < crate::sync::MAX_ROWS && col_left < crate::sync::MAX_COLS {
                            out.sheets[si].open_top_left = Some((rw_top, col_left));
                        }
                    }
                }
                SELECTION if windows_seen == 1 && body.len() >= 6 => {
                    let pnn = body[0];
                    let rw_act = u32::from(u16le(body, 1).unwrap());
                    let col_act = u32::from(u16le(body, 3).unwrap());
                    if rw_act < crate::sync::MAX_ROWS && col_act < crate::sync::MAX_COLS {
                        if active_pane == Some(pnn) {
                            out.sheets[si].open_active_cell = Some((rw_act, col_act));
                            matched_sel = true;
                        } else if !matched_sel && out.sheets[si].open_active_cell.is_none() {
                            out.sheets[si].open_active_cell = Some((rw_act, col_act));
                        }
                    }
                }
                0x01b8 => {
                    if let Some(link)=crate::xls_hyperlink::decode(body){out.sheets[si].links.push(link);}
                }
                0x0800 => {
                    if let Some((addr, tip)) = crate::xls_hyperlink::decode_tooltip(body)
                        && let Some((_, link)) = out.sheets[si].links.iter_mut().rev().find(|(p, _)| *p == addr)
                    {
                        link.tooltip = tip;
                    }
                }
                STANDARDWIDTH => out.sheets[si].default_col_width = standard_width(body),
                COLINFO if body.len() >= 6 => {
                    if let Some((start, end)) = physical_columns(body) {
                        let flags = u16le(body, 8).unwrap_or(0);
                        if flags & 1 != 0 {
                            out.sheets[si].hidden_cols.push((start, end));
                        }
                        let level = ((flags >> 8) & 7) as u8;
                        if level != 0 {
                            out.sheets[si].col_levels.push((start, end, level));
                        }
                    }
                    let chars = u16le(body, 4).unwrap() as f32 / 256.0;
                    if let Some((first, last)) = physical_columns(body)
                        && chars > 0.0 && !has_default_width(body)
                    {
                        let px = crate::layout::col_width_to_px(chars);
                        if (px - out.sheets[si].default_col_width.unwrap_or(crate::layout::DEFAULT_COL_W)).abs() > 0.5 {
                            out.sheets[si].cols.push((first, last, px));
                        }
                    }
                }
                DEFAULTROWHEIGHT if body.len() >= 4 => {
                    out.sheets[si].default_row_height = decode_default_row_height_px(body);
                    out.sheets[si].rows_hidden_by_default = body[0] & 2 != 0;
                }
                ROW if body.len() >= 8 => {
                    // ROW: rw(0) colMic(2) colMac(4) miyRw(6) ... grbit(12)
                    let r = u16le(body, 0).unwrap() as u32;
                    let grbit = u16le(body, 12).unwrap_or(0);
                    if grbit & 7 != 0 {
                        out.sheets[si].row_levels.push((r, (grbit & 7) as u8));
                    }
                    if grbit & 0x20 != 0 {
                        out.sheets[si].hidden_rows.push(r);
                    } else if out.sheets[si].rows_hidden_by_default {
                        out.sheets[si].visible_rows.push(r);
                    }
                    let raw_miy_rw = u16le(body, 6).unwrap();
                    if let Some((px, is_auto)) = decode_biff_row_height(
                        raw_miy_rw,
                        grbit,
                        out.sheets[si].default_row_height,
                    ) {
                        out.sheets[si].rows.push((r, px));
                        if is_auto {
                            out.sheets[si].auto_row_heights.push(r);
                        }
                    }
                }
                _ => {
                    if typ == WSBOOL && let Some(flags) = u16le(body, 0) {
                        out.sheets[si].outline_summary = Some((flags & 0x40 != 0, flags & 0x80 != 0));
                    }
                    apply_page_record(&mut out.sheets[si].page, typ, body);
                }
            }
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
    if out.active_sheet_name.is_none() {
        out.active_sheet_name = out
            .sheets
            .iter()
            .find(|s| s.is_active_sheet && s.visibility == crate::model::SheetVisibility::Visible)
            .map(|s| s.name.clone());
    }
    out
}

/// Decode BIFF8 `DEFAULTROWHEIGHT (0x0225)` default height in pixels when non-zero
/// and not Excel's legacy `0x00FF` (12.75pt) fallback sentinel.
pub(crate) fn decode_default_row_height_px(body: &[u8]) -> Option<f32> {
    let grbit = u16le(body, 0)?;
    if (grbit & 0x0002) != 0 {
        return None; // fDyZero: default rows hidden
    }
    let twips = u16le(body, 2)? & 0x7FFF;
    if twips == 0 || twips == 0x00FF {
        return None;
    }
    Some(crate::layout::pt_to_px(twips as f32 / 20.0))
}

/// Decode BIFF8 `ROW (0x0208)` height (`miyRw` + `grbit`) relative to the worksheet's
/// `DEFAULTROWHEIGHT`.
///
/// Returns `Some((px, is_auto))` where `is_auto == true` when `ROW.grbit & 0x0040 == 0`
/// (`fUnsynced == 0`: Excel auto-computed height, recorded in `Sheet::auto_row_heights`)
/// and `is_auto == false` when `fUnsynced == 1` (explicit manual height).
/// Returns `None` when `miyRw` has bit 15 (`0x8000` `fDefault`) set, `twips == 0`,
/// or the row matches default height.
pub(crate) fn decode_biff_row_height(
    raw_miy_rw: u16,
    grbit: u16,
    default_row_px: Option<f32>,
) -> Option<(f32, bool)> {
    // MS-XLS §2.4.218: bit 15 (`0x8000`) is `fDefault` — row uses sheet default height.
    if (raw_miy_rw & 0x8000) != 0 {
        return None;
    }
    let twips = raw_miy_rw & 0x7FFF;
    if twips == 0 {
        return None;
    }
    let f_unsynced = (grbit & 0x0040) != 0;
    let px = crate::layout::pt_to_px(twips as f32 / 20.0);
    let def_px = default_row_px.unwrap_or(crate::layout::DEFAULT_ROW_H);
    if f_unsynced {
        if (px - def_px).abs() > 0.5 || (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
            Some((px, false))
        } else {
            None
        }
    } else {
        // `fUnsynced == 0`: 0x00FF (255 twips = 12.75pt) is Excel's standard BIFF8 default
        // when the sheet does not specify a custom DEFAULTROWHEIGHT.
        if twips == 0x00FF && default_row_px.is_none() {
            return None;
        }
        if (px - def_px).abs() > 0.5 {
            Some((px, true))
        } else {
            None
        }
    }
}

/// 读一个 .xls 文件的行列尺寸；不是 CFB（也就是新格式）就返回 None
pub fn read(path: &Path) -> Option<XlsSizes> {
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
    fn xls_zoom_uses_primary_sheet_view_and_valid_ratios() {
        assert_eq!(scl_percent(&[2, 0, 3, 0]), Some(67));
        assert_eq!(scl_percent(&[1, 0, 10, 0]), Some(10));
        assert_eq!(scl_percent(&[4, 0, 1, 0]), Some(400));
        for invalid in [
            &[1, 0][..],
            &[1, 0, 0, 0],
            &[1, 0, 11, 0],
            &[5, 0, 1, 0],
            &[255, 255, 100, 0],
            &[255, 255, 255, 255],
        ] {
            assert_eq!(scl_percent(invalid), None);
        }

        let mut stream = boundsheet(40, "Sheet");
        stream.extend(rec(0x000A, &[]));
        stream.resize(40, 0);
        stream.extend(rec(BOF, &[0; 4]));
        stream.extend(rec(WINDOW2, &[0; 18]));
        stream.extend(rec(SCL, &[2, 0, 3, 0]));
        // An embedded chart and a second workbook window each have a separate zoom.
        stream.extend(rec(BOF, &[0; 4]));
        stream.extend(rec(SCL, &[2, 0, 1, 0]));
        stream.extend(rec(0x000A, &[]));
        stream.extend(rec(WINDOW2, &[0; 18]));
        stream.extend(rec(SCL, &[3, 0, 1, 0]));
        stream.extend(rec(0x000A, &[]));
        assert_eq!(parse(&stream).sheets[0].zoom_scale, Some(67));
    }

    #[test]
    fn reads_colinfo_and_row_per_sheet() {
        let mut stream = Vec::new();
        // globals
        stream.extend(rec(BOF, &[0u8; 4]));
        stream.extend(boundsheet(200, "预算"));
        stream.extend(boundsheet(400, "汇总"));
        stream.extend(rec(0x000A, &[]));
        // 表 1：偏移 200
        while stream.len() < 200 {
            stream.push(0);
        }
        stream.extend(rec(BOF, &[0u8; 4]));
        let mut ci = Vec::new();
        ci.extend_from_slice(&0u16.to_le_bytes());
        ci.extend_from_slice(&2u16.to_le_bytes());
        ci.extend_from_slice(&(16u16 * 256).to_le_bytes()); // 16 字符宽
        ci.extend_from_slice(&[0u8; 6]);
        stream.extend(rec(COLINFO, &ci));
        let mut row = Vec::new();
        row.extend_from_slice(&1u16.to_le_bytes()); // rw
        row.extend_from_slice(&0u16.to_le_bytes()); // colMic
        row.extend_from_slice(&0u16.to_le_bytes()); // colMac
        row.extend_from_slice(&600u16.to_le_bytes()); // miyRw = 30pt
        row.extend_from_slice(&[0u8; 10]);
        stream.extend(rec(ROW, &row));
        stream.extend(rec(0x000A, &[]));
        // 表 2：偏移 400
        while stream.len() < 400 {
            stream.push(0);
        }
        stream.extend(rec(BOF, &[0u8; 4]));
        stream.extend(rec(0x000A, &[]));

        let out = parse(&stream);
        assert_eq!(out.sheets.len(), 2);
        assert_eq!(out.sheets[0].cols.len(), 1);
        assert_eq!(out.sheets[0].cols[0].0, 0);
        assert_eq!(out.sheets[0].cols[0].1, 2);
        assert!((out.sheets[0].cols[0].2 - 133.0).abs() < 2.0); // 16 字符 × 8 + 5
        assert_eq!(out.sheets[0].rows.len(), 1);
        assert!((out.sheets[0].rows[0].1 - 40.0).abs() < 1.5);
        assert!(out.sheets[1].cols.is_empty());
    }

    #[test]
    fn decodes_biff8_sheetext_and_theme_tab_colors() {
        use std::io::Write;
        fn bof_rec(dt: u16) -> Vec<u8> {
            let mut b = [0u8; 16];
            b[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
            b[2..4].copy_from_slice(&dt.to_le_bytes());
            rec(BOF, &b)
        }
        fn sheetext_legacy(icv: u8) -> Vec<u8> {
            let mut b = vec![0u8; 20];
            b[0..2].copy_from_slice(&SHEETEXT.to_le_bytes());
            b[12..16].copy_from_slice(&20u32.to_le_bytes());
            b[16] = icv;
            rec(SHEETEXT, &b)
        }
        fn sheetext_opt(icv: u8, icv12: u8, xclr_type: u32, xclr_val: [u8; 4], tint: f64) -> Vec<u8> {
            let mut b = vec![0u8; 40];
            b[0..2].copy_from_slice(&SHEETEXT.to_le_bytes());
            b[12..16].copy_from_slice(&40u32.to_le_bytes());
            b[16] = icv;
            b[20] = icv12;
            b[24..28].copy_from_slice(&xclr_type.to_le_bytes());
            b[28..32].copy_from_slice(&xclr_val);
            b[32..40].copy_from_slice(&tint.to_le_bytes());
            rec(SHEETEXT, &b)
        }

        // Build an embedded theme ZIP split across THEME (0x0896) + ContinueFrt (0x0812)
        let mut zip_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("theme/theme/theme1.xml", opts).unwrap();
            zw.write_all(br#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:themeElements><a:clrScheme name="WPS"><a:dk1><a:srgbClr val="000000"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1><a:dk2><a:srgbClr val="44546A"/></a:dk2><a:lt2><a:srgbClr val="E7E6E6"/></a:lt2><a:accent1><a:srgbClr val="4472C4"/></a:accent1><a:accent2><a:srgbClr val="ED7D31"/></a:accent2><a:accent3><a:srgbClr val="A5A5A5"/></a:accent3><a:accent4><a:srgbClr val="1090E0"/></a:accent4><a:accent5><a:srgbClr val="5B9BD5"/></a:accent5><a:accent6><a:srgbClr val="70AD47"/></a:accent6><a:hlink><a:srgbClr val="0563C1"/></a:hlink><a:folHlink><a:srgbClr val="954F72"/></a:folHlink></a:clrScheme></a:themeElements></a:theme>"#).unwrap();
            zw.finish().unwrap();
        }
        let split = zip_buf.len() / 2;
        let mut theme_body = vec![0u8; 16];
        theme_body[0..2].copy_from_slice(&THEME.to_le_bytes());
        theme_body[12..16].copy_from_slice(&166925u32.to_le_bytes());
        theme_body.extend_from_slice(&zip_buf[..split]);
        let mut cont_body = vec![0u8; 4];
        cont_body[0..2].copy_from_slice(&CONTINUEFRT.to_le_bytes());
        cont_body.extend_from_slice(&zip_buf[split..]);

        // Custom PALETTE overriding slot 10 (k = 2 -> palette[8+2]) to [0xAA, 0x11, 0x22]
        let mut pal_body = Vec::new();
        pal_body.extend_from_slice(&3u16.to_le_bytes());
        pal_body.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0, 0xAA, 0x11, 0x22, 0]);

        let sheet_defs: [(&str, Vec<u8>); 6] = [
            ("LegacyPal", sheetext_legacy(10)),
            ("OptRgb", sheetext_opt(0x32, 0x32, 2, [0x92, 0xD0, 0x50, 0xFF], 0.0)),
            ("OptTheme", sheetext_opt(0x2F, 0x2F, 3, 7u32.to_le_bytes(), 0.4)),
            ("AutoNone", sheetext_opt(0x7F, 0x7F, 0, [0; 4], 0.0)),
            ("LegacyOverride", sheetext_opt(10, 0x32, 2, [0x92, 0xD0, 0x50, 0xFF], 0.0)),
            ("AutoIcvWithRgb", sheetext_opt(0x7F, 0x7F, 2, [0x22, 0x44, 0x66, 0xFF], 0.0)),
        ];

        // Build stream with patched BOUNDSHEET offsets
        let mut globals = Vec::new();
        globals.extend(bof_rec(0x0005));
        globals.extend(rec(PALETTE, &pal_body));
        globals.extend(rec(THEME, &theme_body));
        globals.extend(rec(CONTINUEFRT, &cont_body));
        let mut bs_patch_offsets = Vec::new();
        for (name, _) in &sheet_defs {
            bs_patch_offsets.push(globals.len() + 4);
            globals.extend(boundsheet(0, name));
        }
        globals.extend(rec(0x000A, &[]));

        let mut stream = globals;
        for (idx, (_, ext_rec)) in sheet_defs.iter().enumerate() {
            let off = stream.len() as u32;
            let p = bs_patch_offsets[idx];
            stream[p..p + 4].copy_from_slice(&off.to_le_bytes());
            stream.extend(bof_rec(0x0010));
            stream.extend(ext_rec);
            stream.extend(rec(0x000A, &[]));
        }

        let expected = [
            Some([0xAA, 0x11, 0x22]),
            Some([0x92, 0xD0, 0x50]),
            Some(crate::style_theme::tint_rgb([0x10, 0x90, 0xE0], 0.4)),
            None,
            Some([0xAA, 0x11, 0x22]),
            Some([0x22, 0x44, 0x66]),
        ];

        let parsed = parse(&stream);
        assert_eq!(parsed.sheets.len(), expected.len());
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(parsed.sheets[i].tab_color, *want, "xls_layout sheet {i}");
        }

        let biff = crate::xls_read::try_load_biff8(Path::new("tab.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(biff.workbook.sheets[i].tab_color, *want, "xls_read sheet {i}");
            assert!(!biff.workbook.sheets[i].tab_color_dirty);
        }

        assert!(sheetext_has_tab_color(&sheet_defs[0].1[4..]));
        assert!(sheetext_has_tab_color(&sheet_defs[1].1[4..]));
        assert!(!sheetext_has_tab_color(&sheet_defs[3].1[4..]));
        assert!(sheetext_has_tab_color(&sheet_defs[5].1[4..]));
    }

    #[test]
    fn biff8_row_height_respects_fdefault_defaultrowheight_and_funsynced() {
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        let mut globals = Vec::new();
        globals.extend(rec(BOF, &bof_g));
        let bs_patch = globals.len() + 4;
        globals.extend(boundsheet(0, "Rows"));
        globals.extend(rec(0x000A, &[]));

        let mut stream = globals;
        let off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        stream.extend(rec(BOF, &bof_s));

        // DEFAULTROWHEIGHT (0x0225): grbit = 0x0001 (fUnsynced), miyRw = 285 twips = 14.25pt = 19.0px
        let mut drh = [0u8; 4];
        drh[0..2].copy_from_slice(&0x0001u16.to_le_bytes());
        drh[2..4].copy_from_slice(&285u16.to_le_bytes());
        stream.extend(rec(DEFAULTROWHEIGHT, &drh));

        let make_row = |rw: u16, miy_rw: u16, grbit: u16| -> Vec<u8> {
            let mut b = [0u8; 16];
            b[0..2].copy_from_slice(&rw.to_le_bytes());
            b[6..8].copy_from_slice(&miy_rw.to_le_bytes());
            b[12..14].copy_from_slice(&grbit.to_le_bytes());
            rec(ROW, &b)
        };
        // Row 0: bit 15 fDefault=1 with low bits set -> must NOT read as ~2200px; uses sheet default.
        stream.extend(make_row(0, 0x8000 | 600, 0x0000));
        // Row 1: non-default height 600 twips (30pt = 40px), fUnsynced=0 -> auto row height.
        stream.extend(make_row(1, 600, 0x0000));
        // Row 2: non-default height 720 twips (36pt = 48px), fUnsynced=1 -> manual row height.
        stream.extend(make_row(2, 720, 0x0040));
        // Row 3: matches sheet DEFAULTROWHEIGHT (285 twips = 19px), fUnsynced=0 -> omitted.
        stream.extend(make_row(3, 285, 0x0000));
        // Row 4: fDefault=1 hidden row -> hidden, default height (not custom/auto, not ~2200px).
        stream.extend(make_row(4, 0x8000 | 285, 0x0020));
        stream.extend(rec(0x000A, &[]));

        let parsed = parse(&stream);
        let s0 = &parsed.sheets[0];
        assert!(
            (s0.default_row_height.expect("DEFAULTROWHEIGHT") - 19.0).abs() < 0.2,
            "default_row_height={:?}",
            s0.default_row_height
        );
        assert_eq!(s0.rows.len(), 2, "only rows 1 and 2 have non-default heights: {:?}", s0.rows);
        assert_eq!(s0.rows[0].0, 1);
        assert!((s0.rows[0].1 - 40.0).abs() < 0.5);
        assert_eq!(s0.rows[1].0, 2);
        assert!((s0.rows[1].1 - 48.0).abs() < 0.5);
        assert_eq!(s0.auto_row_heights, vec![1], "fUnsynced=0 non-default row must be auto");
        assert_eq!(s0.hidden_rows, vec![4]);

        let biff = crate::xls_read::try_load_biff8(Path::new("rows.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        let sh = &biff.workbook.sheets[0];
        assert!((sh.rows.default_size() - 19.0).abs() < 0.2, "sheet default={}", sh.rows.default_size());
        assert!((sh.rows.size(0) - 19.0).abs() < 0.2, "fDefault row 0 must not decode bit 15");
        assert!((sh.rows.size(1) - 40.0).abs() < 0.5);
        assert!((sh.rows.size(2) - 48.0).abs() < 0.5);
        assert!((sh.rows.size(3) - 19.0).abs() < 0.2);
        assert!((sh.rows.size(4) - 19.0).abs() < 0.2);
        assert!(sh.auto_row_heights.contains(&1), "row 1 must be auto_row_heights");
        assert!(!sh.auto_row_heights.contains(&2), "row 2 (fUnsynced=1) must stay manual");
        assert!(!sh.auto_row_heights.contains(&0));
        assert!(!sh.auto_row_heights.contains(&3));
        assert!(sh.hidden_rows_user.contains(&4));
    }

    #[test]
    fn biff8_window1_window2_pane_and_selection_extract_open_position() {
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        let mut globals = Vec::new();
        globals.extend(rec(BOF, &bof_g));
        // WINDOW1 (0x003D): itabCur at bytes 10..12 = 1 ("2026年")
        let mut w1 = [0u8; 18];
        w1[10..12].copy_from_slice(&1u16.to_le_bytes());
        globals.extend(rec(WINDOW1, &w1));
        let bs0_patch = globals.len() + 4;
        globals.extend(boundsheet(0, "Y2025"));
        let bs1_patch = globals.len() + 4;
        globals.extend(boundsheet(0, "Y2026"));
        globals.extend(rec(0x000A, &[]));

        let mut stream = globals;
        // Sheet 0 ("2025年")
        let off0 = stream.len() as u32;
        stream[bs0_patch..bs0_patch + 4].copy_from_slice(&off0.to_le_bytes());
        stream.extend(rec(BOF, &bof_s));
        let mut w2_0 = [0u8; 18];
        w2_0[0..2].copy_from_slice(&0x00B6u16.to_le_bytes()); // normal visible, not active
        w2_0[2..4].copy_from_slice(&5u16.to_le_bytes()); // rwTop = 5
        w2_0[4..6].copy_from_slice(&1u16.to_le_bytes()); // colLeft = 1
        stream.extend(rec(WINDOW2, &w2_0));
        stream.extend(rec(0x000A, &[]));

        // Sheet 1 ("2026年"): frozen (2 rows, 1 col) + PANE unfrozen scroll (49, 2) + SELECTION active pane 0 at (54, 3)
        let off1 = stream.len() as u32;
        stream[bs1_patch..bs1_patch + 4].copy_from_slice(&off1.to_le_bytes());
        stream.extend(rec(BOF, &bof_s));
        let mut w2_1 = [0u8; 18];
        w2_1[0..2].copy_from_slice(&(0x00B6u16 | 0x0008 | 0x0400 | 0x0200).to_le_bytes()); // frozen + active
        stream.extend(rec(WINDOW2, &w2_1));
        let mut pane = [0u8; 10];
        pane[0..2].copy_from_slice(&1u16.to_le_bytes()); // xSplit = 1 col
        pane[2..4].copy_from_slice(&2u16.to_le_bytes()); // ySplit = 2 rows
        pane[4..6].copy_from_slice(&49u16.to_le_bytes()); // rwTop = 49
        pane[6..8].copy_from_slice(&2u16.to_le_bytes()); // colLeft = 2
        pane[8..10].copy_from_slice(&0u16.to_le_bytes()); // pnnAct = 0 (bottom-right)
        stream.extend(rec(0x0041, &pane));
        let mut sel_tl = [0u8; 15];
        sel_tl[0] = 3; // top-left pane
        stream.extend(rec(SELECTION, &sel_tl));
        let mut sel_br = [0u8; 15];
        sel_br[0] = 0; // bottom-right active pane
        sel_br[1..3].copy_from_slice(&54u16.to_le_bytes());
        sel_br[3..5].copy_from_slice(&3u16.to_le_bytes());
        stream.extend(rec(SELECTION, &sel_br));
        stream.extend(rec(0x000A, &[]));

        let parsed = parse(&stream);
        assert_eq!(parsed.active_sheet_name.as_deref(), Some("Y2026"));
        assert_eq!(parsed.sheets[0].open_top_left, Some((5, 1)));
        assert_eq!(parsed.sheets[1].freeze, Some((2, 1)));
        assert_eq!(parsed.sheets[1].open_top_left, Some((49, 2)));
        assert_eq!(parsed.sheets[1].open_active_cell, Some((54, 3)));

        let loaded = crate::xls_read::try_load_biff8(Path::new("ledger.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        assert_eq!(loaded.workbook.active_sheet, Some(1));
        assert_eq!(loaded.workbook.sheets[0].open_top_left, Some((5, 1)));
        assert_eq!(loaded.workbook.sheets[1].open_top_left, Some((49, 2)));
        assert_eq!(loaded.workbook.sheets[1].open_active_cell, Some((54, 3)));

        // Roundtrip fresh .xls write preserves Workbook::active_sheet via WINDOW1.itabCur.
        let dir = tempfile::tempdir().unwrap();
        let xls_path = dir.path().join("roundtrip_active.xls");
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].name = "2025年".into();
        wb.sheets.push(crate::Sheet::new("2026年"));
        wb.sheets[1].set(0, 0, crate::Cell { value: crate::Value::Number(7.0), formula: None });
        wb.active_sheet = Some(1);
        crate::xls_write::write_atomic_payload(&xls_path, &wb).unwrap();
        let reopened = crate::xlsx::load(&xls_path).unwrap();
        assert_eq!(reopened.active_sheet, Some(1));
        assert_eq!(reopened.effective_active_sheet(), 1);
    }
}
