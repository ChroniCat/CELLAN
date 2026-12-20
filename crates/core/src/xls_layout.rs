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
    pub hidden_cols: Vec<(u32, u32)>,
    pub hidden_rows: Vec<u32>,
    pub freeze: Option<(u32,u32)>,
    pub zoom_scale: Option<u16>,
    pub tab_color: Option<[u8; 3]>,
    pub page: crate::page::PageSetup,
    pub links:Vec<((u32,u32),crate::hyperlinks::Hyperlink)>,
    /// (起列, 止列, 像素宽) —— 起止都含，0-based
    pub cols: Vec<(u32, u32, f32)>,
    /// (行, 像素高)
    pub rows: Vec<(u32, f32)>,
}

#[derive(Clone, Debug, Default)]
pub struct XlsSizes {
    /// 按表顺序；没有尺寸信息的表是空结构
    pub sheets: Vec<SheetSizes>,
}

const BOF: u16 = 0x0809;
const BOUNDSHEET: u16 = 0x0085;
const PALETTE: u16 = 0x0092;
const COLINFO: u16 = 0x007D;
const ROW: u16 = 0x0208;
pub(crate) const WINDOW2: u16 = 0x023E;
pub(crate) const SCL: u16 = 0x00A0;
pub(crate) const SHEETEXT: u16 = 0x0862;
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
pub(crate) const HCENTER: u16 = 0x0083;
pub(crate) const VCENTER: u16 = 0x0084;
pub(crate) const SETUP: u16 = 0x00A1;
pub(crate) const HEADERFOOTER: u16 = 0x089C;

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
    // 第一遍：只在 Globals 区段读 BOUNDSHEET / PALETTE / THEME
    let mut bounds = Vec::new();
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
        if typ == PALETTE && body.len() >= 2 {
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
    };
    if bounds.is_empty() {
        return out;
    }

    // 第二遍：按当前所在表分配 COLINFO / ROW（直接从首个工作表偏移开始，忽略嵌套图表子流）
    let mut cur: Option<usize> = None;
    let mut frozen = false;
    let mut windows_seen = 0;
    let mut stream_depth = 0u32;
    let mut next_bound = 0usize;
    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            cur = Some(next_bound);
            frozen = false;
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
                WINDOW2 if body.len() >= 2 => {
                    windows_seen += 1;
                    frozen = u16le(body, 0).unwrap() & 8 != 0;
                }
                SCL if windows_seen == 1 => out.sheets[si].zoom_scale = scl_percent(body),
                SHEETEXT => {
                    out.sheets[si].tab_color =
                        decode_sheetext_tab_color(body, &palette, &theme_palette);
                }
                0x0041 if frozen && body.len()>=10 => {
                    let pos=(u32::from(u16le(body,2).unwrap()),u32::from(u16le(body,0).unwrap()));
                    if pos!=(0,0){out.sheets[si].freeze=Some(pos);}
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
                COLINFO if body.len() >= 6 => {
                    if let Some(span) = physical_columns(body)
                        && u16le(body, 8).is_some_and(|bits| bits & 1 != 0)
                    {
                        out.sheets[si].hidden_cols.push(span);
                    }
                    let chars = u16le(body, 4).unwrap() as f32 / 256.0;
                    if let Some((first, last)) = physical_columns(body).filter(|_| chars > 0.0) {
                        let px = crate::layout::col_width_to_px(chars);
                        if (px - crate::layout::DEFAULT_COL_W).abs() > 0.5 {
                            out.sheets[si].cols.push((first, last, px));
                        }
                    }
                }
                ROW if body.len() >= 8 => {
                    // ROW: rw(0) colMic(2) colMac(4) miyRw(6) ... 行高在偏移 6
                    let r = u16le(body, 0).unwrap() as u32;
                    if u16le(body, 12).is_some_and(|bits| bits & 0x20 != 0) {
                        out.sheets[si].hidden_rows.push(r);
                    }
                    let twips = u16le(body, 6).unwrap();
                    // 255 twips 是 Excel 的默认行高（12.75pt），不必记
                    if twips != 0 && twips != 0x00FF {
                        let px = crate::layout::pt_to_px(twips as f32 / 20.0);
                        if (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
                            out.sheets[si].rows.push((r, px));
                        }
                    }
                }
                _ => {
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
    out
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
}
