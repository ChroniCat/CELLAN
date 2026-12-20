//! BIFF12 cell decoding, formatting, and geometry. Sheet parts are resolved through
//! BrtBundleSh and workbook relationships because the part number need not equal sheet order.
use crate::model::{Cell, CellText, Sheet, Value, Workbook};
use crate::style::{Border, CellStyle};
use anyhow::{Result, ensure};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek};

pub(super) const STREAM_BUF_CAP: usize = 64 * 1024;

#[inline]
fn word(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
#[inline]
fn dword(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
#[inline]
fn wide_cow<'a>(b: &'a [u8], at: usize) -> Option<(Cow<'a, str>, usize)> {
    let n = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
    let end = (at + 4).checked_add(n.checked_mul(2)?)?;
    let raw = b.get(at + 4..end)?;
    let (s, _) = encoding_rs::UTF_16LE.decode_without_bom_handling(raw);
    Some((s, end))
}
fn wide(b: &[u8], at: usize) -> Option<(String, usize)> {
    let (s, end) = wide_cow(b, at)?;
    Some((s.into_owned(), end))
}

#[inline]
fn read_byte_opt<R: BufRead>(reader: &mut R) -> std::io::Result<Option<u8>> {
    let buf = reader.fill_buf()?;
    if buf.is_empty() {
        return Ok(None);
    }
    let b = buf[0];
    reader.consume(1);
    Ok(Some(b))
}

#[inline]
fn read_byte_req<R: BufRead>(reader: &mut R) -> std::io::Result<u8> {
    read_byte_opt(reader)?.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "XLSB 记录头被截断")
    })
}

/// Stream BIFF12 records from a `BufRead` source. Records fully contained in the
/// current buffer slice are visited zero-copy; records spanning buffer boundaries
/// fall back to an incremental scratch buffer that grows only as bytes arrive.
pub(super) fn records_buf<R: BufRead>(
    mut reader: R,
    mut visit: impl FnMut(u16, &[u8]),
) -> Result<()> {
    let mut body = Vec::new();
    loop {
        enum Step {
            Eof,
            Consumed(usize),
            SlowBody { consume: usize, id: u16, len: usize },
            SlowHeader(usize),
        }
        let step = {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                Step::Eof
            } else {
                let mut pos = 0usize;
                let mut out = Step::Consumed(0);
                while pos < buf.len() {
                    let start = pos;
                    let first = buf[pos];
                    pos += 1;
                    let mut id = u16::from(first & 127);
                    if first & 128 != 0 {
                        if pos >= buf.len() {
                            out = Step::SlowHeader(start);
                            break;
                        }
                        let high = buf[pos];
                        pos += 1;
                        ensure!(high < 128, "无效的 XLSB 记录类型");
                        id |= u16::from(high) << 7;
                    }
                    let mut n = 0usize;
                    let mut len_complete = false;
                    for i in 0..4 {
                        if pos >= buf.len() {
                            break;
                        }
                        let b = buf[pos];
                        pos += 1;
                        n |= usize::from(b & 127) << (7 * i);
                        if b < 128 {
                            len_complete = true;
                            break;
                        }
                        ensure!(i < 3, "无效的 XLSB 记录长度");
                    }
                    if !len_complete {
                        out = Step::SlowHeader(start);
                        break;
                    }
                    if n <= buf.len() - pos {
                        visit(id, &buf[pos..pos + n]);
                        pos += n;
                        out = Step::Consumed(pos);
                    } else {
                        out = Step::SlowBody {
                            consume: pos,
                            id,
                            len: n,
                        };
                        break;
                    }
                }
                out
            }
        };
        match step {
            Step::Eof => break,
            Step::Consumed(consumed) => reader.consume(consumed),
            Step::SlowBody { consume, id, len } => {
                reader.consume(consume);
                // Grow only after those bytes have actually arrived from the ZIP stream.
                body.clear();
                reader.by_ref().take(len as u64).read_to_end(&mut body)?;
                ensure!(body.len() == len, "XLSB 记录被截断");
                visit(id, &body);
            }
            Step::SlowHeader(consume) => {
                reader.consume(consume);
                let Some(first) = read_byte_opt(&mut reader)? else {
                    break;
                };
                let mut id = u16::from(first & 127);
                if first & 128 != 0 {
                    let high = read_byte_req(&mut reader)?;
                    ensure!(high < 128, "无效的 XLSB 记录类型");
                    id |= u16::from(high) << 7;
                }
                let mut n = 0usize;
                for i in 0..4 {
                    let b = read_byte_req(&mut reader)?;
                    n |= usize::from(b & 127) << (7 * i);
                    if b < 128 {
                        break;
                    }
                    ensure!(i < 3, "无效的 XLSB 记录长度");
                }
                // Grow only after those bytes have actually arrived from the ZIP stream.
                body.clear();
                reader.by_ref().take(n as u64).read_to_end(&mut body)?;
                ensure!(body.len() == n, "XLSB 记录被截断");
                visit(id, &body);
            }
        }
    }
    Ok(())
}

/// Buffered BIFF12 record reader wrapping any `Read` stream (such as a `zip::ZipFile`)
/// in a 64 KiB `BufReader` so `DeflateDecoder`/`Crc32Reader` never sees 1-byte reads.
pub(super) fn records(stream: impl Read, visit: impl FnMut(u16, &[u8])) -> Result<()> {
    records_buf(BufReader::with_capacity(STREAM_BUF_CAP, stream), visit)
}

#[inline]
pub(super) fn decode_rk(raw: u32) -> f64 {
    let d100 = (raw & 1) != 0;
    let is_int = (raw & 2) != 0;
    let v = if is_int {
        f64::from((raw as i32) >> 2)
    } else {
        f64::from_bits(u64::from(raw & !3) << 32)
    };
    if d100 { v / 100.0 } else { v }
}

#[inline]
pub(super) fn decode_biff12_error(code: u8) -> crate::formula::ErrKind {
    match code {
        0x00 => crate::formula::ErrKind::Null,
        0x07 => crate::formula::ErrKind::Div0,
        0x0F => crate::formula::ErrKind::Value,
        0x17 => crate::formula::ErrKind::Ref,
        0x1D => crate::formula::ErrKind::Name,
        0x24 => crate::formula::ErrKind::Num,
        0x2A => crate::formula::ErrKind::Na,
        _ => crate::formula::ErrKind::Value,
    }
}

/// Decode a BIFF12 worksheet cell record (`0x0002..=0x000b` and `0x003e` `BrtCellRString`)
/// into a `Value`. Returns `None` for `BrtCellBlank` (`0x0001`), unsupported/malformed
/// records, or out-of-range SST indices.
#[inline]
pub(super) fn decode_cell_value(id: u16, b: &[u8], sst: &[CellText]) -> Option<Value> {
    match id {
        0x0002 if b.len() >= 12 => Some(Value::Number(decode_rk(dword(b, 8)))),
        0x0003 | 0x000b if b.len() >= 9 => Some(Value::Error(decode_biff12_error(b[8]))),
        0x0004 | 0x000a if b.len() >= 9 => Some(Value::Bool(b[8] != 0)),
        0x0005 | 0x0009 if b.len() >= 16 => Some(Value::Number(f64::from_le_bytes(
            b[8..16].try_into().unwrap(),
        ))),
        0x0006 | 0x0008 => wide_cow(b, 8).map(|(s, _)| Value::Text(CellText::from(s.as_ref()))),
        0x003e => wide_cow(b, 9).map(|(s, _)| Value::Text(CellText::from(s.as_ref()))),
        0x0007 if b.len() >= 12 => {
            let isst = dword(b, 8) as usize;
            sst.get(isst).cloned().map(Value::Text)
        }
        _ => None,
    }
}

pub(super) struct XlsbSheetMeta {
    pub name: String,
    pub part: String,
    pub hidden: bool,
    pub very_hidden: bool,
}

pub(super) struct XlsbBookMeta {
    pub sheets: Vec<XlsbSheetMeta>,
    pub style_part: Option<String>,
    pub sst_part: Option<String>,
    pub theme_part: Option<String>,
    pub is_1904: bool,
    pub precision_as_displayed: bool,
    pub compatibility_version: u32,
}

fn color(b: &[u8], palette: &[[u8; 3]]) -> Option<[u8; 3]> {
    let index = b[1] as usize;
    let rgb = match b[0] >> 1 {
        1 => *crate::style_theme::DEFAULT_INDEXED_PALETTE.get(index)?,
        2 => [b[4], b[5], b[6]],
        3 => *palette.get(crate::style_theme::scheme_index(b[1]))?,
        _ => return None,
    };
    let tint = word(b, 2) as i16;
    Some(crate::style_theme::tint_rgb(
        rgb,
        tint as f32 / if tint < 0 { 32768. } else { 32767. },
    ))
}

fn styles(data: impl Read, palette: &[[u8; 3]], wb: &mut Workbook) -> Result<Vec<u16>> {
    let mut fonts = Vec::new();
    let mut fills = Vec::new();
    let mut borders = Vec::new();
    let mut formats = HashMap::new();
    let mut ids = Vec::new();
    let mut in_xfs = false;
    records(data, |id, b| match id {
        0x2b if b.len() >= 25 => {
            let underline = b[8];
            let st = CellStyle {
                size: f32::from(word(b, 0)) / 20.,
                bold: word(b, 4) >= 700,
                italic: b[2] & 2 != 0,
                strikethrough: b[2] & 8 != 0,
                underline: underline != 0,
                double_underline: matches!(underline, 2 | 0x22),
                accounting_underline: matches!(underline, 0x21 | 0x22),
                vert_align: word(b, 6).min(2) as u8,
                font: wide(b, 21)
                    .map(|(s, _)| crate::style::normalize_font(&s))
                    .unwrap_or_default(),
                color: color(&b[12..20], palette).unwrap_or_default(),
                ..Default::default()
            };
            fonts.push(st);
        }
        0x2c if b.len() >= 6 => {
            if let Some((s, _)) = wide(b, 2) {
                formats.insert(word(b, 0), s);
            }
        }
        0x2d if b.len() >= 20 => {
            fills.push(
                (dword(b, 0) == 1)
                    .then(|| color(&b[4..12], palette))
                    .flatten(),
            );
        }
        0x2e if b.len() >= 51 => {
            let side = |at: usize| Border {
                style: crate::xls_style::map_border(b[at]),
                color: color(&b[at + 2..at + 10], palette).unwrap_or_default(),
            };
            borders.push([side(21), side(31), side(1), side(11)]);
        }
        0x269 => in_xfs = true,
        0x26a => in_xfs = false,
        0x2f if in_xfs && b.len() >= 16 => {
            let mut s = fonts
                .get(usize::from(word(b, 4)))
                .cloned()
                .unwrap_or_default();
            let fmt = word(b, 2);
            s.format = formats.get(&fmt).cloned().unwrap_or_else(|| {
                crate::xls_style::builtin_format(fmt)
                    .unwrap_or_default()
                    .to_owned()
            });
            s.fill = fills.get(usize::from(word(b, 6))).copied().flatten();
            s.border = borders
                .get(usize::from(word(b, 8)))
                .copied()
                .unwrap_or_default();
            s.halign = match b[12] & 7 {
                1..=3 => b[12] & 7,
                6 => 4,
                5 | 7 => 5,
                _ => 0,
            };
            s.valign = match (b[12] >> 3) & 7 {
                0 => 1,
                1 => 2,
                2 => 3,
                _ => 0,
            };
            s.wrap = b[12] & 0x40 != 0;
            s.shrink_to_fit = b[13] & 1 != 0;
            s.locked = b[13] & 16 != 0;
            s.hidden = b[13] & 32 != 0;
            s.vertical_text = b[10] == 255;
            s.rotation = match b[10] {
                0..=90 => b[10] as i16,
                91..=180 => 90 - i16::from(b[10]),
                _ => 0,
            };
            s.indent = b[11];
            ids.push(wb.styles.intern(s));
        }
        _ => {}
    })?;
    Ok(ids)
}

/// Read theme palette directly from an already-open `ZipArchive` without reopening the file
/// or calling `zip.by_index(i)`.
#[cfg(test)]
pub(super) fn theme_palette<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Vec<[u8; 3]> {
    theme_palette_with_part(zip, None)
}

pub(super) fn theme_palette_with_part<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    theme_part: Option<&str>,
) -> Vec<[u8; 3]> {
    if let Some(xml) = crate::style_theme::read_theme_xml_from_zip(zip, theme_part) {
        let palette = crate::style_theme::parse_palette(&xml);
        if !palette.is_empty() {
            return palette;
        }
    }
    crate::style_theme::DEFAULT_THEME_PALETTE.to_vec()
}

pub(super) fn read_styles_with_palette<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    style_part: Option<&str>,
    palette: &[[u8; 3]],
    wb: &mut Workbook,
) -> Result<Vec<u16>> {
    let Some(part) = style_part else {
        return Ok(Vec::new());
    };
    styles(zip.by_name(part)?, palette, wb)
}

pub(super) fn read_shared_strings<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    sst_part: Option<&str>,
    strict_count: bool,
) -> Result<Vec<CellText>> {
    let Some(part) = sst_part else {
        return Ok(Vec::new());
    };
    let Ok(entry) = zip.by_name(part) else {
        return Ok(Vec::new());
    };
    let mut strings = Vec::new();
    let mut expected_unique: Option<usize> = None;
    let mut ext_depth = 0usize;
    let mut malformed = false;
    records(entry, |id, b| match id {
        0x0023 => ext_depth += 1,
        0x0024 => ext_depth = ext_depth.saturating_sub(1),
        0x009f if ext_depth == 0 && b.len() >= 8 => {
            let unique = dword(b, 4) as usize;
            expected_unique = Some(unique);
            strings.reserve(unique.min(1_000_000));
        }
        0x0013 if ext_depth == 0 => {
            if let Some((text, _)) = wide_cow(b, 1) {
                strings.push(CellText::from(text.as_ref()));
            } else {
                malformed = true;
            }
        }
        _ => {}
    })?;
    ensure!(!malformed, "XLSB 共享字符串记录被截断");
    if strict_count && let Some(unique) = expected_unique {
        ensure!(strings.len() == unique, "XLSB 共享字符串计数不一致");
    }
    Ok(strings)
}

/// Single-pass buffered sparse decoder for a BIFF12 worksheet: extracts values,
/// styles, row heights, column widths, hidden rows/cols, and merge ranges in one
/// streaming pass. Returns `true` when any formula cell record (`0x0008..=0x000b`)
/// was encountered in the worksheet.
fn nullable_wide(b: &[u8], at: usize) -> Option<(Option<String>, usize)> {
    let n = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
    if n == u32::MAX {
        return Some((None, at + 4));
    }
    let (s, end) = wide(b, at)?;
    Some((Some(s), end))
}

fn parse_brt_hlink(b: &[u8]) -> Option<crate::hyperlinks::RawLink> {
    if b.len() < 16 {
        return None;
    }
    let (r1, r2, c1, c2) = (dword(b, 0), dword(b, 4), dword(b, 8), dword(b, 12));
    if r1 > r2 || r2 >= 1_048_576 || c1 > c2 || c2 >= 16_384 {
        return None;
    }
    let (rid, at) = nullable_wide(b, 16)?;
    let (location, at) = wide(b, at)?;
    let (tooltip, _at) = wide(b, at)?;
    Some(crate::hyperlinks::RawLink {
        r: r1,
        c: c1,
        rid: rid.filter(|s| !s.is_empty()),
        location: (!location.is_empty()).then_some(location),
        tooltip: (!tooltip.is_empty()).then_some(tooltip),
        span: (r2 - r1, c2 - c1),
        attributes: Vec::new(),
    })
}

pub(super) fn load_sheet_from_stream(
    data: impl Read,
    sh: &mut Sheet,
    ids: &[u16],
    sst: &[CellText],
    palette: &[[u8; 3]],
) -> Result<(bool, Vec<crate::hyperlinks::RawLink>)> {
    let mut row = u32::MAX;
    let mut merges = Vec::new();
    let mut raw_links = Vec::new();
    let mut has_formulas = false;
    let mut default_row_twips = 300u16; // OOXML/XLSB standard 15pt default
    let mut default_row_px: Option<f32> = None;
    let mut auto_row_heights = Vec::new();
    records(data, |id, b| match id {
        0x0093 if b.len() >= 11 => {
            // BrtWsProp: 3 bytes flags followed by 8-byte BrtColor (`brtcolorTab`).
            sh.tab_color = color(&b[3..11], palette);
        }
        0x01e5 if b.len() >= 10 => {
            // BrtWsFmtInfo: miyDefRwHeight(u16 at 6), flags(u16 at 8; bit 1 = fDyZero)
            let miy_def = word(b, 6);
            let zero_height = word(b, 8) & 0x0002 != 0;
            if !zero_height && miy_def > 0 {
                default_row_twips = miy_def;
                let px = crate::layout::pt_to_px(f32::from(miy_def) / 20.);
                default_row_px = Some(px);
                if (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
                    sh.rows.set_default(px);
                }
            }
        }
        0 if b.len() >= 4 => {
            let next_row = dword(b, 0);
            if next_row < 1_048_576 {
                row = next_row;
                if b.len() >= 13 {
                    if b[11] & 0x10 != 0 {
                        sh.hidden_rows_user.insert(row);
                    }
                    let twips = word(b, 8);
                    let f_unsynced = b[11] & 0x20 != 0;
                    if twips > 0 {
                        let px = crate::layout::pt_to_px(f32::from(twips) / 20.);
                        if f_unsynced {
                            sh.rows.set(row, px);
                        } else {
                            let def_px = default_row_px.unwrap_or(crate::layout::DEFAULT_ROW_H);
                            if twips != default_row_twips && (px - def_px).abs() > 0.5 {
                                sh.rows.set(row, px);
                                auto_row_heights.push(row);
                            }
                        }
                    }
                    if b[11] & 0x40 != 0
                        && let Some(&sid) = ids.get(dword(b, 4) as usize)
                    {
                        sh.set_row_style_loaded(row, sid);
                    }
                }
            } else {
                row = u32::MAX;
            }
        }
        0x0092 => {
            row = u32::MAX;
        }
        1..=0xb | 0x3e if row < 1_048_576 && b.len() >= 8 => {
            let col = dword(b, 0);
            if col < 16_384 {
                let index = dword(b, 4) & 0xffffff;
                if index != 0
                    && let Some(&sid) = ids.get(index as usize)
                {
                    sh.set_style_loaded(row, col, sid);
                }
                if matches!(id, 0x0008..=0x000b) {
                    has_formulas = true;
                }
                if let Some(value) = decode_cell_value(id, b, sst)
                    && !value.is_empty()
                {
                    sh.set(row, col, Cell { value, formula: None });
                }
            }
        }
        0x3c if b.len() >= 18 => {
            let (first, last) = (dword(b, 0), dword(b, 4));
            if first <= last && last < 16_384 {
                let px = crate::layout::col_width_to_px(dword(b, 8) as f32 / 256.);
                sh.cols.set_many((first..=last).map(|i| (i, px)));
                if b[16] & 1 != 0 {
                    sh.hidden_cols.insert_range(first, last);
                }
                if dword(b, 12) != 0
                    && let Some(&sid) = ids.get(dword(b, 12) as usize)
                {
                    for col in first..=last {
                        sh.set_col_style_loaded(col, sid);
                    }
                }
            }
        }
        0xb0 if b.len() == 16 => {
            let (r1, r2, c1, c2) = (dword(b, 0), dword(b, 4), dword(b, 8), dword(b, 12));
            if r1 <= r2 && r2 < 1_048_576 && c1 <= c2 && c2 < 16_384 {
                merges.push((r1, c1, r2, c2));
            }
        }
        0x01ee => {
            if let Some(link) = parse_brt_hlink(b) {
                raw_links.push(link);
            }
        }
        _ => {}
    })?;
    if !auto_row_heights.is_empty() {
        sh.auto_row_heights = crate::layout::HiddenIndices::from_intervals(
            auto_row_heights.into_iter().map(|r| (r, r)),
        );
    }
    sh.merges = merges.into();
    Ok((has_formulas, raw_links))
}

fn read_rels<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<(HashMap<String, String>, Option<String>, Option<String>, Option<String>)> {
    let rels = crate::fixups::read_zip_entry_string_limited(
        &mut zip.by_name("xl/_rels/workbook.bin.rels")?,
        crate::fixups::MAX_META_PART_BYTES,
    )?;
    let doc = roxmltree::Document::parse(&rels)?;
    let mut targets = HashMap::new();
    let mut style_part = None;
    let mut sst_part = None;
    let mut theme_part = None;
    for n in doc.root_element().children().filter(|n| {
        n.is_element()
            && n.tag_name().name() == "Relationship"
            && n.attribute("TargetMode") != Some("External")
    }) {
        let (Some(rid), Some(target), Some(typ)) = (
            n.attribute("Id"),
            n.attribute("Target"),
            n.attribute("Type"),
        ) else {
            continue;
        };
        let part = crate::fixups::resolve_target("xl/_rels/workbook.bin.rels", target);
        if typ.ends_with("/styles") {
            style_part = Some(part);
        } else if typ.ends_with("/sharedStrings") {
            sst_part = Some(part);
        } else if typ.ends_with("/theme") {
            theme_part = Some(part);
        } else if typ.ends_with("/worksheet") {
            targets.insert(rid.to_owned(), part);
        }
    }
    if sst_part.is_none() && zip.index_for_name("xl/sharedStrings.bin").is_some() {
        sst_part = Some("xl/sharedStrings.bin".to_owned());
    }
    Ok((targets, style_part, sst_part, theme_part))
}

fn parse_book_records<R: BufRead>(
    reader: R,
    targets: &HashMap<String, String>,
    style_part: Option<String>,
    sst_part: Option<String>,
    theme_part: Option<String>,
) -> Result<XlsbBookMeta> {
    let mut sheets = Vec::new();
    let mut is_1904 = false;
    let mut precision_as_displayed = false;
    let mut compatibility_version = 1;
    records_buf(reader, |id, b| {
        if id == 0x0099 && !b.is_empty() {
            // BrtWbProp.f1904 is bit 0 of the first byte.
            is_1904 = (b[0] & 1) != 0;
        } else if id == 5135 && b.len() >= 12 {
            // BrtWorkbookCompatibilityVersion contains FRTHeader, dwWarnBelowVersion, dwSetVersion.
            compatibility_version = dword(b, 8);
        } else if id == 0x9d && b.len() >= 26 {
            // BrtCalcProp.fFullPrec is bit 3 of the flags word after cConcurrentCalc.
            precision_as_displayed = word(b, 24) & 0x0008 == 0;
        } else if id == 0x9c
            && b.len() >= 12
            && dword(b, 8) != 0xFFFF_FFFF
            && let Some((rid, at)) = wide(b, 8)
            && let Some((name, _)) = wide(b, at)
            && let Some(part) = targets.get(&rid)
        {
            let state = dword(b, 0);
            sheets.push(XlsbSheetMeta {
                name,
                part: part.clone(),
                hidden: state != 0,
                very_hidden: state == 2,
            });
        }
    })?;
    Ok(XlsbBookMeta {
        sheets,
        style_part,
        sst_part,
        theme_part,
        is_1904,
        precision_as_displayed,
        compatibility_version,
    })
}

pub(super) fn read_book_meta<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<XlsbBookMeta> {
    let (targets, style_part, sst_part, theme_part) = read_rels(zip)?;
    let reader = BufReader::with_capacity(STREAM_BUF_CAP, zip.by_name("xl/workbook.bin")?);
    parse_book_records(reader, &targets, style_part, sst_part, theme_part)
}

/// Resolve worksheet name -> ZIP part map reusing an already-decompressed `xl/workbook.bin` buffer.
pub(super) fn sheet_parts_from_book<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    book_bytes: &[u8],
) -> Result<HashMap<String, String>> {
    let (targets, style_part, sst_part, theme_part) = read_rels(zip)?;
    let meta = parse_book_records(book_bytes, &targets, style_part, sst_part, theme_part)?;
    Ok(meta.sheets.into_iter().map(|s| (s.name, s.part)).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn workbook_compatibility_version_from_biff12_record() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("compatibility.xlsb");
        std::fs::copy(&fixture, &path).unwrap();
        let mut body = crate::fixups::read_part_file(&path, "xl/workbook.bin").unwrap();
        assert!(body.ends_with(&[0x84, 0x01, 0])); // BrtEndBook
        let record = [0x8f, 0x28, 12, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];
        body.splice(body.len()-3..body.len()-3, record);
        crate::patch::append_entry(&path, "xl/workbook.bin", &body).unwrap();
        let (wb, _) = super::super::load_xlsb(&path, false, None).unwrap();
        assert_eq!(wb.compatibility_version, 2);
        assert_eq!(crate::formula::eval_formula(&wb, 0, "=LEN(\"😀\")"), crate::formula::FValue::Number(1.0));
    }

    #[test]
    fn native_xlsb_import_reads_brt_calc_prop_full_precision() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("precision.xlsb");
        let mut body = crate::fixups::read_part_file(&fixture, "xl/workbook.bin").unwrap();
        let mut matches = body.windows(3).enumerate().filter(|(_, b)| *b == [0x9d, 0x01, 26]);
        let flags = matches.next().unwrap().0 + 3 + 24;
        assert!(matches.next().is_none());
        for (bit, displayed) in [(0, true), (8, false)] {
            std::fs::copy(&fixture, &path).unwrap();
            body[flags] = (body[flags] & !8) | bit;
            crate::patch::append_entry(&path, "xl/workbook.bin", &body).unwrap();
            let (workbook, _) = super::super::load_xlsb(&path, false, None).unwrap();
            assert_eq!(workbook.precision_as_displayed, displayed);
        }
    }

    #[test]
    fn xlsb_format_buffered_records_avoid_one_byte_reads_and_preserve_boundary_parity() {
        use std::io::Read;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingReader<R> {
            inner: R,
            calls: Arc<AtomicUsize>,
            min_buf: Arc<AtomicUsize>,
        }
        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.min_buf.fetch_min(buf.len(), Ordering::Relaxed);
                self.inner.read(buf)
            }
        }

        fn encode_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) {
            if id < 128 {
                out.push(id as u8);
            } else {
                out.push((id as u8 & 127) | 128);
                out.push((id >> 7) as u8);
            }
            let mut n = body.len();
            loop {
                let low = (n & 127) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(low);
                    break;
                }
                out.push(low | 128);
            }
            out.extend_from_slice(body);
        }

        // Build >150 KiB of records straddling multiple 64 KiB STREAM_BUF_CAP boundaries,
        // including a 2-byte header split across byte 65535..65536 and a >128-byte payload.
        let mut expected: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut raw = Vec::new();
        // Fill up to exactly STREAM_BUF_CAP - 1 so the next 2-byte record ID straddles the boundary.
        while raw.len() + 16 < super::STREAM_BUF_CAP - 1 {
            let payload = vec![(expected.len() & 0xff) as u8; 12];
            encode_rec(&mut raw, 0x0002, &payload);
            expected.push((0x0002, payload));
        }
        let pad = (super::STREAM_BUF_CAP - 1) - raw.len() - 2;
        let pad_body = vec![0xaa; pad];
        encode_rec(&mut raw, 0x0001, &pad_body);
        expected.push((0x0001, pad_body));
        assert_eq!(raw.len(), super::STREAM_BUF_CAP - 1);

        // Header-straddling 2-byte ID (0x019c) with 2-byte varint length (200 bytes).
        let long_body: Vec<u8> = (0u8..200u8).collect();
        encode_rec(&mut raw, 0x019c, &long_body);
        expected.push((0x019c, long_body));

        // Additional records crossing a second 64 KiB boundary with body-straddling payload.
        for i in 0..6000u32 {
            let id = if i % 7 == 0 { 0x0269 } else { 0x0005 };
            let body = vec![(i & 0xff) as u8; if i % 11 == 0 { 19 } else { 16 }];
            encode_rec(&mut raw, id, &body);
            expected.push((id, body));
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let min_buf = Arc::new(AtomicUsize::new(usize::MAX));
        let reader = CountingReader {
            inner: std::io::Cursor::new(&raw),
            calls: Arc::clone(&calls),
            min_buf: Arc::clone(&min_buf),
        };
        let mut seen = Vec::with_capacity(expected.len());
        super::records(reader, |id, b| seen.push((id, b.to_vec()))).unwrap();

        assert_eq!(seen, expected);
        assert!(
            min_buf.load(Ordering::Relaxed) >= super::STREAM_BUF_CAP,
            "underlying reader must only receive full 64 KiB buffered reads, got min {}",
            min_buf.load(Ordering::Relaxed)
        );
        assert!(
            calls.load(Ordering::Relaxed) <= (raw.len() / super::STREAM_BUF_CAP) + 3,
            "expected coarse buffered read count, got {} for {} bytes",
            calls.load(Ordering::Relaxed),
            raw.len()
        );

        // Theme palette reuse via open ZipArchive must match style_theme::load(path, &[]).
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&fixture).unwrap()).unwrap();
        assert_eq!(
            super::theme_palette(&mut zip),
            crate::style_theme::load(&fixture, &[]).palette
        );
    }

    #[test]
    fn parse_brt_hlink_decodes_external_and_internal_records() {
        fn push_xl_wide(out: &mut Vec<u8>, s: &str) {
            let units: Vec<u16> = s.encode_utf16().collect();
            out.extend((units.len() as u32).to_le_bytes());
            for u in units {
                out.extend(u.to_le_bytes());
            }
        }
        let mut ext = Vec::new();
        for n in [40u32, 41, 1, 1] {
            ext.extend(n.to_le_bytes());
        }
        push_xl_wide(&mut ext, "rId1");
        push_xl_wide(&mut ext, "/alerts");
        push_xl_wide(&mut ext, "货柜滞港预警");
        push_xl_wide(&mut ext, "https://designer-manage.hollantex.net");
        let parsed = super::parse_brt_hlink(&ext).expect("must decode external BrtHLink");
        assert_eq!((parsed.r, parsed.c), (40, 1));
        assert_eq!(parsed.span, (1, 0));
        assert_eq!(parsed.rid.as_deref(), Some("rId1"));
        assert_eq!(parsed.location.as_deref(), Some("/alerts"));
        assert_eq!(parsed.tooltip.as_deref(), Some("货柜滞港预警"));

        let mut internal = Vec::new();
        for n in [2u32, 2, 0, 0] {
            internal.extend(n.to_le_bytes());
        }
        internal.extend(u32::MAX.to_le_bytes()); // null relId
        push_xl_wide(&mut internal, "Sheet2!C5");
        push_xl_wide(&mut internal, "");
        push_xl_wide(&mut internal, "明细");
        let parsed_int = super::parse_brt_hlink(&internal).expect("must decode internal BrtHLink");
        assert_eq!((parsed_int.r, parsed_int.c), (2, 0));
        assert_eq!(parsed_int.rid, None);
        assert_eq!(parsed_int.location.as_deref(), Some("Sheet2!C5"));
    }

    #[test]
    fn xlsb_load_decodes_brt_ws_prop_tab_color_rgb_theme_indexed_and_auto() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("tab_color.xlsb");
        let base_sheet = crate::fixups::read_part_file(&fixture, "xl/worksheets/sheet1.bin").unwrap();

        let mut zip = zip::ZipArchive::new(std::fs::File::open(&fixture).unwrap()).unwrap();
        let palette = super::theme_palette(&mut zip);

        // Locate BrtWsProp (0x0093 -> varint bytes [0x93, 0x01]) inside sheet1.bin
        let mut pos = 0usize;
        let mut wsprop_color_off = None;
        while pos < base_sheet.len() {
            let first = base_sheet[pos];
            pos += 1;
            let mut id = u16::from(first & 127);
            if first & 128 != 0 {
                id |= u16::from(base_sheet[pos] & 127) << 7;
                pos += 1;
            }
            let mut len = 0usize;
            for i in 0..4 {
                let b = base_sheet[pos];
                pos += 1;
                len |= usize::from(b & 127) << (7 * i);
                if b < 128 {
                    break;
                }
            }
            if id == 0x0093 {
                assert!(len >= 11);
                wsprop_color_off = Some(pos + 3);
                break;
            }
            pos += len;
        }
        let color_off = wsprop_color_off.expect("real.xlsb sheet1.bin must contain BrtWsProp");

        // 1) Original auto color -> None
        let (orig_wb, _) = super::super::load_xlsb(&fixture, false, None).unwrap();
        assert_eq!(orig_wb.sheets[0].tab_color, None);

        let tint_i16: i16 = 13107;
        let tint_bytes = tint_i16.to_le_bytes();
        let expected_theme = crate::style_theme::tint_rgb(
            palette[crate::style_theme::scheme_index(4)],
            tint_i16 as f32 / 32767.0,
        );

        let cases: [([u8; 8], Option<[u8; 3]>); 4] = [
            // Auto
            ([0x00, 64, 0, 0, 0, 0, 0, 0], None),
            // RGB #92D050
            ([0x05, 0, 0, 0, 0x92, 0xD0, 0x50, 0xFF], Some([0x92, 0xD0, 0x50])),
            // Theme 4 + tint
            ([0x06, 4, tint_bytes[0], tint_bytes[1], 0, 0, 0, 0], Some(expected_theme)),
            // Indexed 10 (Red)
            ([0x02, 10, 0, 0, 0, 0, 0, 0], Some([255, 0, 0])),
        ];

        for (brt_color, want) in cases {
            std::fs::copy(&fixture, &path).unwrap();
            let mut sheet_bin = base_sheet.clone();
            sheet_bin[color_off..color_off + 8].copy_from_slice(&brt_color);
            crate::patch::append_entry(&path, "xl/worksheets/sheet1.bin", &sheet_bin).unwrap();
            let (wb, _) = super::super::load_xlsb(&path, false, None).unwrap();
            assert_eq!(wb.sheets[0].tab_color, want, "BrtColor={brt_color:02X?}");
            assert!(!wb.sheets[0].tab_color_dirty);
        }
    }

    #[test]
    fn xlsb_brt_row_hdr_reads_funsynced_zero_non_default_height_as_auto_row_height() {
        fn push_biff12_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) {
            if id < 128 {
                out.push(id as u8);
            } else {
                out.push(((id & 127) as u8) | 0x80);
                out.push((id >> 7) as u8);
            }
            let mut len = body.len();
            loop {
                let mut byte = (len & 127) as u8;
                len >>= 7;
                if len != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if len == 0 {
                    break;
                }
            }
            out.extend_from_slice(body);
        }

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("auto_rows.xlsb");
        std::fs::copy(&fixture, &path).unwrap();
        let base_sheet = crate::fixups::read_part_file(&fixture, "xl/worksheets/sheet1.bin").unwrap();

        // Rebuild sheet1.bin: replace/inject BrtWsFmtInfo (0x01E5, default=300 twips=20px)
        // and append three BrtRowHdr (0) records right before BrtEndSheetData (0x0092).
        let mut rebuilt = Vec::with_capacity(base_sheet.len() + 128);
        let mut injected_fmt = false;
        let mut injected_rows = false;
        let make_row_hdr = |r: u32, miy_rw: u16, flags: u8| -> Vec<u8> {
            let mut b = vec![0u8; 17];
            b[0..4].copy_from_slice(&r.to_le_bytes());
            b[8..10].copy_from_slice(&miy_rw.to_le_bytes());
            b[11] = flags;
            b
        };
        let mut ws_fmt = vec![0u8; 12];
        ws_fmt[6..8].copy_from_slice(&300u16.to_le_bytes()); // 15pt = 20px
        ws_fmt[8..10].copy_from_slice(&0u16.to_le_bytes());

        super::records(std::io::Cursor::new(&base_sheet), |id, b| {
            if id == 0x01E5 {
                push_biff12_rec(&mut rebuilt, 0x01E5, &ws_fmt);
                injected_fmt = true;
                return;
            }
            if id == 0x0091 && !injected_fmt {
                push_biff12_rec(&mut rebuilt, 0x01E5, &ws_fmt);
                injected_fmt = true;
            }
            if id == 0x0092 && !injected_rows {
                // Row 100: 900 twips = 45pt = 60px, fUnsynced=0 -> auto row height (not clipped to 18px!)
                push_biff12_rec(&mut rebuilt, 0, &make_row_hdr(100, 900, 0x00));
                // Row 101: 750 twips = 37.5pt = 50px, fUnsynced=1 (0x20) -> manual row height
                push_biff12_rec(&mut rebuilt, 0, &make_row_hdr(101, 750, 0x20));
                // Row 102: 300 twips = 15pt = 20px (matches default), fUnsynced=0 -> default, not auto
                push_biff12_rec(&mut rebuilt, 0, &make_row_hdr(102, 300, 0x00));
                injected_rows = true;
            }
            push_biff12_rec(&mut rebuilt, id, b);
        })
        .unwrap();
        assert!(injected_fmt && injected_rows, "real.xlsb sheet1.bin must contain sheetData");

        crate::patch::append_entry(&path, "xl/worksheets/sheet1.bin", &rebuilt).unwrap();
        let (wb, _) = super::super::load_xlsb(&path, false, None).unwrap();
        let sh = &wb.sheets[0];
        assert!((sh.rows.default_size() - 20.0).abs() < 0.2, "BrtWsFmtInfo default={}", sh.rows.default_size());
        assert!((sh.rows.size(100) - 60.0).abs() < 0.5, "row 100 auto height={}", sh.rows.size(100));
        assert!(
            sh.auto_row_heights.contains(&100),
            "row 100 (fUnsynced=0 non-default) must be marked in auto_row_heights"
        );
        assert!((sh.rows.size(101) - 50.0).abs() < 0.5, "row 101 manual height={}", sh.rows.size(101));
        assert!(
            !sh.auto_row_heights.contains(&101),
            "row 101 (fUnsynced=1) must remain manual"
        );
        assert!((sh.rows.size(102) - 20.0).abs() < 0.2);
        assert!(!sh.auto_row_heights.contains(&102));
    }
}
