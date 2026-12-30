//! 稀疏工作表的旁路读取。
//!
//! calamine 的 `worksheet_range` 会按声明区域分配稠密网格：一旦有人在
//! A1048576 / XFD1048576 这种角落留了格子（很常见：整列刷格式），
//! 声明区域就是 1048576×16384，直接要 512 GiB。
//!
//! 这条通道直接流式扫 sheet XML，只处理真实存在的 `<c>`，内存与格子数成正比。

use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::path::Path;

use crate::model::{Cell, DateSystem, Value};

/// 声明区域超过这个格数就走稀疏通道
pub const DENSE_LIMIT: u64 = 2_000_000;

/// "B12" → (11, 1)
pub fn parse_ref(s: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell(s)
}

/// 直接从 zip 里读某个部件的声明区域（只读开头一小段）
pub fn declared_area_of(path: &Path, part: &str) -> u64 {
    let Ok(file) = std::fs::File::open(path) else {
        return 0;
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return 0;
    };
    let Ok(mut f) = zip.by_name(part) else {
        return 0;
    };
    let mut buf = vec![0u8; 4096];
    use std::io::Read;
    let n = f.read(&mut buf).unwrap_or(0);
    declared_area(&String::from_utf8_lossy(&buf[..n]))
}

/// 声明区域格数（拿不到维度就返回 0）
pub fn declared_area(xml_head: &str) -> u64 {
    let Some(pos) = xml_head.find("<dimension ref=\"") else {
        return 0;
    };
    let rest = &xml_head[pos + 16..];
    let Some(q) = rest.find(char::from(34)) else { return 0 };
    let r = &rest[..q];
    let (a, b) = match r.split_once(':') {
        Some((a, b)) => (a, b),
        None => (r, r),
    };
    let (Some((r1, c1)), Some((r2, c2))) = (parse_ref(a), parse_ref(b)) else {
        return 0;
    };
    let (r_lo, r_hi) = (r1.min(r2) as u64, r1.max(r2) as u64);
    let (c_lo, c_hi) = (c1.min(c2) as u64, c1.max(c2) as u64);
    (r_hi - r_lo + 1).saturating_mul(c_hi - c_lo + 1)
}

/// 读共享字符串表
pub fn shared_strings(path: &Path) -> Vec<String> {
    shared_strings_checked(path).unwrap_or_default()
}

/// 读共享字符串表；部件缺失/读失败要能区分出来（上层据此判定打开不完整），
/// 不能像 `shared_strings` 那样一律返回空表。
pub fn shared_strings_checked(path: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let part = crate::package_rels::shared_strings_part(&mut zip)?;
    let mut f = zip.by_name(&part)?;
    let xml = crate::fixups::read_zip_entry_string_limited(&mut f, crate::fixups::MAX_SHEET_PART_BYTES)?;
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut in_si = false;
    let mut cur = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == "si" {
                    in_si = true;
                    cur.clear();
                }
            }
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "si" {
                    out.push(std::mem::take(&mut cur));
                    in_si = false;
                }
            }
            Ok(Event::Text(t)) => {
                if in_si {
                    cur.push_str(t.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => anyhow::bail!("sharedStrings.xml 解析失败：{e}"),
            _ => {}
        }
    }
    Ok(out)
}

/// 读共享字符串表（直接驻留为 `Arc<str>`，供大表零拷贝加载）
pub fn shared_strings_arc(path: &Path) -> Vec<std::sync::Arc<str>> {
    shared_strings_arc_checked(path).unwrap_or_default()
}

/// 读共享字符串表并驻留为 `Arc<str>`；重复文本共享同一块堆内存。
pub fn shared_strings_arc_checked(path: &Path) -> Result<Vec<std::sync::Arc<str>>> {
    let raw = shared_strings_checked(path)?;
    let mut pool = crate::model::StringPool::with_capacity(raw.len());
    Ok(raw.into_iter().map(|s| pool.intern_owned(s)).collect())
}

/// 流式读一张表：返回 (行, 列, 单元格)
pub fn read_sheet(path: &Path, part: &str, ss: &[String]) -> Result<HashMap<(u32, u32), Cell>> {
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut f = zip.by_name(part)?;
    let xml = crate::fixups::read_zip_entry_string_limited(&mut f, crate::fixups::MAX_SHEET_PART_BYTES)?;
    let cells = parse_sheet_xml(&xml, ss)?;
    Ok(cells)
}

/// 流式读一张表（直接使用预驻留 `Arc<str>` 共享字符串表，零重复文本堆分配）
pub fn read_sheet_arc(
    path: &Path,
    part: &str,
    ss: &[std::sync::Arc<str>],
) -> Result<HashMap<(u32, u32), Cell>> {
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut f = zip.by_name(part)?;
    let xml = crate::fixups::read_zip_entry_string_limited(&mut f, crate::fixups::MAX_SHEET_PART_BYTES)?;
    parse_sheet_xml_arc(&xml, ss)
}


/// 把公式里的 A1 引用按 (dr, dc) 平移；$ 锁定的部分不动。
/// 共享公式的子格没有自己的文本，靠这个从主格文本推出来。
pub fn shift_refs(formula: &str, dr: i64, dc: i64) -> String {
    if dr == 0 && dc == 0 {
        return formula.to_string();
    }
    let chars: Vec<char> = formula.chars().collect();
    let mut out = String::with_capacity(formula.len() + 8);
    let mut i = 0usize;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            in_str = !in_str;
            out.push(c);
            i += 1;
            continue;
        }
        if in_str {
            out.push(c);
            i += 1;
            continue;
        }
        // 解析一个可能的引用：[$]字母{1,3}[$]数字{1,7}
        let start = i;
        let mut j = i;
        let col_abs = chars[j] == '$';
        if col_abs {
            j += 1;
        }
        let ls = j;
        while j < chars.len() && chars[j].is_ascii_alphabetic() && j - ls < 3 {
            j += 1;
        }
        if j == ls {
            out.push(c);
            i += 1;
            continue;
        }
        let letters: String = chars[ls..j].iter().collect();
        let row_abs = j < chars.len() && chars[j] == '$';
        if row_abs {
            j += 1;
        }
        let ds = j;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        let too_long = j - ds > 7;
        let is_ref = j > ds && !too_long
            && !(j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '(' || chars[j] == '_'))
            && !(start > 0 && (chars[start - 1].is_ascii_alphanumeric() || chars[start - 1] == '_' || chars[start - 1] == '$' || chars[start - 1] == '.'));
        if !is_ref {
            out.push(c);
            i += 1;
            continue;
        }
        let mut col = 0i64;
        for ch in letters.chars() {
            col = col * 26 + (ch.to_ascii_uppercase() as i64 - 'A' as i64 + 1);
        }
        col -= 1;
        let row: i64 = chars[ds..j].iter().collect::<String>().parse().unwrap_or(1) - 1;
        let nc = if col_abs { col } else { col + dc };
        let nr = if row_abs { row } else { row + dr };
        if nc < 0 || nr < 0 {
            out.extend(&chars[start..j]);
        } else {
            if col_abs {
                out.push('$');
            }
            out.push_str(&crate::col_label(nc as u32));
            if row_abs {
                out.push('$');
            }
            out.push_str(&(nr + 1).to_string());
        }
        i = j;
    }
    out
}



/// 共享公式：calamine 交给子格的是主格原文（没按位移改），
/// 这里按 XML 里的 si 组重新推导，返回需要覆盖的 (行, 列, 公式)。
pub fn fix_shared_children(xml: &str) -> Vec<(u32, u32, String)> {
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out: Vec<(u32, u32, String)> = Vec::new();
    let mut masters: HashMap<String, (String, (u32, u32))> = HashMap::new();
    let mut cell_ref: Option<(u32, u32)> = None;
    let mut si: Option<String> = None;
    let mut body = String::new();
    let mut in_f = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "c" => {
                    cell_ref = None;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "r" {
                            cell_ref = parse_ref(a.value.as_ref());
                        }
                    }
                }
                "f" => {
                    in_f = true;
                    body.clear();
                    si = None;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "si" {
                            si = Some(a.value.as_ref().to_string());
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "f" {
                    in_f = false;
                    if let (Some(si), Some(pos)) = (si.clone(), cell_ref) {
                        let text = body.trim().to_string();
                        if !text.is_empty() {
                            masters.insert(si, (text, pos));
                        } else if let Some((mt, anchor)) = masters.get(&si) {
                            let dr = pos.0 as i64 - anchor.0 as i64;
                            let dc = pos.1 as i64 - anchor.1 as i64;
                            out.push((pos.0, pos.1, format!("={}", shift_refs(mt, dr, dc))));
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "f" {
                    let mut si2: Option<String> = None;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "si" {
                            si2 = Some(a.value.as_ref().to_string());
                        }
                    }
                    if let (Some(si), Some(pos)) = (si2, cell_ref) {
                        if let Some((mt, anchor)) = masters.get(&si) {
                            let dr = pos.0 as i64 - anchor.0 as i64;
                            let dc = pos.1 as i64 - anchor.1 as i64;
                            out.push((pos.0, pos.1, format!("={}", shift_refs(mt, dr, dc))));
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_f {
                    body.push_str(t.as_ref());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if in_f {
                    let name = String::from_utf8_lossy(r.as_ref().as_ref()).to_string();
                    let ch = match name.as_str() {
                        "gt" => Some('>'),
                        "lt" => Some('<'),
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => None,
                    };
                    if let Some(c) = ch {
                        body.push(c);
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

/// 工作表 XML → 单元格表。单拎出来是为了能直接用字符串写测试。
pub fn parse_sheet_xml(xml: &str, ss: &[String]) -> Result<HashMap<(u32, u32), Cell>> {
    parse_selected_cells(xml, ss, None)
}

#[cfg(test)]
thread_local! {
    pub(crate) static STREAM_SST_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static STREAM_ROWS_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[inline]
fn decode_xml_entity(name: &str) -> Option<char> {
    match name {
        "gt" => Some('>'),
        "lt" => Some('<'),
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = name.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                None
            }
        }
    }
}

/// Stream-parse `xl/sharedStrings.xml` directly from an already-open `ZipArchive` without loading
/// the entire XML into a giant `String`.
pub(crate) fn shared_strings_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<Vec<String>> {
    #[cfg(test)]
    STREAM_SST_LOADS.with(|c| c.set(c.get() + 1));
    let part = crate::package_rels::shared_strings_part(zip)?;
    let entry = match zip.by_name(&part) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut reader = Reader::from_reader(std::io::BufReader::with_capacity(64 * 1024, entry));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::with_capacity(8 * 1024);
    let mut out = Vec::new();
    let mut in_si = false;
    let mut in_rph = false;
    let mut in_t = false;
    let mut cur = String::new();
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "si" => {
                    in_si = true;
                    in_rph = false;
                    in_t = false;
                    cur.clear();
                }
                "rPh" if in_si => in_rph = true,
                "t" if in_si && !in_rph => in_t = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "si" => out.push(String::new()),
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "si" => {
                    out.push(std::mem::take(&mut cur));
                    in_si = false;
                    in_rph = false;
                    in_t = false;
                }
                "rPh" => in_rph = false,
                "t" => in_t = false,
                _ => {}
            },
            Ok(Event::Text(t)) if in_si && in_t && !in_rph => {
                cur.push_str(t.as_ref());
            }
            Ok(Event::CData(t)) if in_si && in_t && !in_rph => {
                cur.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(r)) if in_si && in_t && !in_rph => {
                if let Some(ch) = decode_xml_entity(r.as_ref()) {
                    cur.push(ch);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => anyhow::bail!("sharedStrings.xml 解析失败：{e}"),
            _ => {}
        }
    }
    Ok(out)
}

/// Text holding `_xHHHH_` escapes as Office shows it, `None` for the usual text without any.
fn escaped_text(s: &str) -> Option<Value> {
    s.contains("_x").then(|| Value::Text(crate::xlsx::sheets::office_cell_text(s)))
}

/// A standalone worksheet part has no workbook epoch. A workbook caller supplies its own.
pub(crate) struct LinkSheet<'a> {
    pub part: &'a str,
    pub date_system: DateSystem,
}

impl<'a> From<&'a str> for LinkSheet<'a> {
    fn from(part: &'a str) -> Self {
        Self { part, date_system: DateSystem::D1900 }
    }
}

/// Stream-scan a single worksheet part from an already-open `ZipArchive` for external link values:
/// - Never opens the ZIP again or allocates a whole-sheet XML `String`.
/// - Lazily loads `xl/sharedStrings.xml` ONLY if at least one wanted cell has `t="s"`.
/// - Stops scanning immediately once `row > max_wanted_row` (skipping trailing rows & sheet tail XML).
/// - Yields the values an open workbook has: ISO dates as serials in the source's `date_system`,
///   and `_xHHHH_` escapes decoded once.
pub(crate) fn read_link_values_from_zip<'a, R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheet: impl Into<LinkSheet<'a>>,
    include: &dyn Fn(u32, u32) -> bool,
    max_wanted_row: Option<u32>,
    shared_ss: &mut Option<Vec<String>>,
) -> Result<Vec<((u32, u32), Value)>> {
    let LinkSheet { part, date_system } = sheet.into();
    let mut out: Vec<((u32, u32), Value)> = Vec::new();
    let mut pending_sst: Vec<(u32, u32, usize)> = Vec::new();
    let mut pool = crate::model::StringPool::with_capacity(256);
    let mut stopped_early = false;
    let mut saw_worksheet_end = false;
    let mut bad_sst_parse = 0usize;

    {
        let entry = zip.by_name(part)?;
        let mut reader = Reader::from_reader(std::io::BufReader::with_capacity(64 * 1024, entry));
        reader.config_mut().trim_text(false);
        let mut buf = Vec::with_capacity(8 * 1024);

        let mut cur_row: u32 = 0;
        let mut next_col: u32 = 0;
        let mut cell_ref: Option<(u32, u32)> = None;
        let mut cell_wanted = false;
        let mut cell_type = [0u8; 16];
        let mut cell_type_len = 0usize;
        let mut in_v = false;
        let mut in_t = false;
        let mut in_is = false;
        let mut in_rph = false;
        let mut val = String::new();

        macro_rules! flush_cell {
            () => {
                if let Some((r, c)) = cell_ref.take() {
                    if cell_wanted {
                        let ty = &cell_type[..cell_type_len];
                        let text = std::mem::take(&mut val);
                        match ty {
                            b"s" => match text.trim().parse::<usize>() {
                                Ok(idx) => pending_sst.push((r, c, idx)),
                                Err(_) => bad_sst_parse += 1,
                            },
                            b"b" => {
                                let tr = text.trim();
                                let b = tr == "1" || tr.eq_ignore_ascii_case("true");
                                out.push(((r, c), Value::Bool(b)));
                            }
                            b"str" | b"inlineStr" => {
                                if !text.is_empty() {
                                    let v = match escaped_text(&text) {
                                        Some(v) => v,
                                        None => Value::text(pool.intern_owned(text)),
                                    };
                                    out.push(((r, c), v));
                                }
                            }
                            b"d" => {
                                if !text.trim().is_empty() {
                                    let v = crate::xlsx::iso_date_value(&text, date_system);
                                    out.push(((r, c), v));
                                }
                            }
                            b"e" => {
                                let tr = text.trim();
                                if !tr.is_empty() {
                                    let v = match crate::formula::ErrKind::from_text(tr) {
                                        Some(ek) => Value::Error(ek),
                                        None => Value::text(pool.intern_owned(text)),
                                    };
                                    out.push(((r, c), v));
                                }
                            }
                            _ => {
                                let trimmed = text.trim();
                                if !trimmed.is_empty() {
                                    let v = match trimmed.parse::<f64>() {
                                        Ok(n) => Value::Number(n),
                                        Err(_) => Value::text(pool.intern_owned(text)),
                                    };
                                    out.push(((r, c), v));
                                }
                            }
                        }
                    } else {
                        val.clear();
                    }
                    cell_wanted = false;
                } else {
                    val.clear();
                }
            };
        }

        loop {
            buf.clear();
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    "row" => {
                        next_col = 0;
                        let mut explicit_row = None;
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "r"
                                && let Ok(v) = a.value.as_ref().parse::<u32>()
                            {
                                explicit_row = Some(v.saturating_sub(1));
                                break;
                            }
                        }
                        if let Some(r) = explicit_row {
                            cur_row = r;
                        }
                        #[cfg(test)]
                        STREAM_ROWS_SCANNED.with(|c| c.set(c.get() + 1));
                        if max_wanted_row.is_some_and(|mr| cur_row > mr) {
                            stopped_early = true;
                            break;
                        }
                    }
                    "c" => {
                        cell_type_len = 0;
                        val.clear();
                        in_v = false;
                        in_t = false;
                        in_is = false;
                        in_rph = false;
                        let mut r_attr: Option<(u32, u32)> = None;
                        for a in e.attributes().flatten() {
                            match a.key.as_ref() {
                                "r" => {
                                    r_attr = parse_ref(a.value.as_ref());
                                }
                                "t" => {
                                    let bytes = a.value.as_ref().as_bytes();
                                    let n = bytes.len().min(cell_type.len());
                                    cell_type[..n].copy_from_slice(&bytes[..n]);
                                    cell_type_len = n;
                                }
                                _ => {}
                            }
                        }
                        let (r, c) = r_attr.unwrap_or((cur_row, next_col));
                        next_col = c.saturating_add(1);
                        if max_wanted_row.is_some_and(|mr| r > mr) {
                            stopped_early = true;
                            break;
                        }
                        cell_wanted = include(r, c);
                        cell_ref = Some((r, c));
                    }
                    "v" if cell_wanted => in_v = true,
                    "is" if cell_wanted => {
                        in_is = true;
                        in_rph = false;
                    }
                    "rPh" if in_is => in_rph = true,
                    "t" if cell_wanted && in_is && !in_rph => in_t = true,
                    _ => {}
                },
                Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                    "row" => {
                        next_col = 0;
                        let mut explicit_row = None;
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "r"
                                && let Ok(v) = a.value.as_ref().parse::<u32>()
                            {
                                explicit_row = Some(v.saturating_sub(1));
                                break;
                            }
                        }
                        if let Some(r) = explicit_row {
                            cur_row = r;
                        }
                        #[cfg(test)]
                        STREAM_ROWS_SCANNED.with(|c| c.set(c.get() + 1));
                        if max_wanted_row.is_some_and(|mr| cur_row > mr) {
                            stopped_early = true;
                            break;
                        }
                        cur_row = cur_row.saturating_add(1);
                    }
                    "c" => {
                        let mut r_attr: Option<(u32, u32)> = None;
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "r" {
                                r_attr = parse_ref(a.value.as_ref());
                                break;
                            }
                        }
                        let (r, c) = r_attr.unwrap_or((cur_row, next_col));
                        next_col = c.saturating_add(1);
                        if max_wanted_row.is_some_and(|mr| r > mr) {
                            stopped_early = true;
                            break;
                        }
                    }
                    "sheetData" if max_wanted_row.is_some() => {
                        stopped_early = true;
                        break;
                    }
                    _ => {}
                },
                Ok(Event::Text(t)) if cell_wanted && (in_v || (in_t && !in_rph)) => {
                    val.push_str(t.as_ref());
                }
                Ok(Event::CData(t)) if cell_wanted && (in_v || (in_t && !in_rph)) => {
                    val.push_str(t.as_ref());
                }
                Ok(Event::GeneralRef(r)) if cell_wanted && (in_v || (in_t && !in_rph)) => {
                    if let Some(ch) = decode_xml_entity(r.as_ref()) {
                        val.push(ch);
                    }
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "v" => in_v = false,
                    "t" => in_t = false,
                    "rPh" => in_rph = false,
                    "is" => {
                        in_is = false;
                        in_rph = false;
                    }
                    "c" => flush_cell!(),
                    "row" => {
                        cur_row = cur_row.saturating_add(1);
                    }
                    "sheetData" if max_wanted_row.is_some() => {
                        stopped_early = true;
                        break;
                    }
                    "worksheet" => {
                        saw_worksheet_end = true;
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(e) => anyhow::bail!("工作表 XML 解析失败：{e}"),
                _ => {}
            }
        }
    }

    if !stopped_early && !saw_worksheet_end {
        anyhow::bail!("工作表 XML 未正常结束（文件可能被截断）");
    }
    if bad_sst_parse > 0 {
        anyhow::bail!("{bad_sst_parse} 个单元格引用了无效的共享字符串索引");
    }
    if !pending_sst.is_empty() {
        let ss = match shared_ss {
            Some(existing) => existing.as_slice(),
            None => {
                let loaded = shared_strings_from_zip(zip)?;
                shared_ss.insert(loaded).as_slice()
            }
        };
        let mut ss_values: Vec<Option<Value>> = vec![None; ss.len()];
        let mut bad_shared = 0usize;
        for (r, c, idx) in pending_sst {
            let Some(s) = ss.get(idx) else {
                bad_shared += 1;
                continue;
            };
            if s.is_empty() {
                continue;
            }
            let v = ss_values[idx]
                .get_or_insert_with(|| escaped_text(s).unwrap_or_else(|| Value::text(pool.intern(s))));
            out.push(((r, c), v.clone()));
        }
        if bad_shared > 0 {
            anyhow::bail!("{bad_shared} 个单元格引用了不存在的共享字符串（sharedStrings 缺失或损坏）");
        }
    }
    Ok(out)
}

/// Links need only the cached values. Validate the full XML without building
/// a cell map for unreferenced coordinates or expanding shared formulas.
#[allow(dead_code)]
pub(crate) fn read_link_values(
    path: &Path,
    part: &str,
    ss: &[String],
    include: &dyn Fn(u32, u32) -> bool,
) -> Result<HashMap<(u32, u32), Cell>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut entry = zip.by_name(part)?;
    let xml = crate::fixups::read_zip_entry_string_limited(
        &mut entry, crate::fixups::MAX_SHEET_PART_BYTES,
    )?;
    parse_selected_cells(&xml, ss, Some(include))
}

fn parse_selected_cells(
    xml: &str,
    ss: &[String],
    values_only: Option<&dyn Fn(u32, u32) -> bool>,
) -> Result<HashMap<(u32, u32), Cell>> {
    let mut ss_arcs: Vec<Option<std::sync::Arc<str>>> = vec![None; ss.len()];
    parse_sheet_xml_impl(xml, ss.len(), values_only, |idx, pool| {
        let s = ss.get(idx)?;
        if s.is_empty() {
            return Some(None);
        }
        if let Some(arc) = &ss_arcs[idx] {
            return Some(Some(arc.clone()));
        }
        let arc = pool.intern(s);
        ss_arcs[idx] = Some(arc.clone());
        Some(Some(arc))
    })
}

/// 工作表 XML → 单元格表（直接复用预构建的 `&[Arc<str>]` SST，零拷贝克隆 `Arc`）。
pub fn parse_sheet_xml_arc(
    xml: &str,
    ss: &[std::sync::Arc<str>],
) -> Result<HashMap<(u32, u32), Cell>> {
    parse_sheet_xml_impl(xml, ss.len(), None, |idx, _pool| {
        let s = ss.get(idx)?;
        if s.is_empty() {
            Some(None)
        } else {
            Some(Some(s.clone()))
        }
    })
}

fn parse_sheet_xml_impl(
    xml: &str,
    ss_len: usize,
    values_only: Option<&dyn Fn(u32, u32) -> bool>,
    mut get_shared: impl FnMut(usize, &mut crate::model::StringPool) -> Option<Option<std::sync::Arc<str>>>,
) -> Result<HashMap<(u32, u32), Cell>> {
    let mut out: HashMap<(u32, u32), Cell> = HashMap::new();
    let mut pool = crate::model::StringPool::with_capacity(ss_len.min(4096));
    // 共享字符串索引取不到时不能静默变空值：要么整份 SST 没读出来，要么文件本身坏了
    let mut bad_shared = 0usize;
    let mut xml_err: Option<String> = None;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut row: u32 = 0;
    let mut cell_ref: Option<(u32, u32)> = None;
    let mut cell_type = String::new();
    let mut in_v = false;
    let mut in_t = false;
    let mut in_is = false;
    let mut val = String::new();
    let mut formula: Option<String> = None;
    // 共享公式：主格存文本，子格只有 si，需要按位移推出来
    let mut masters: HashMap<String, (String, (u32, u32))> = HashMap::new();
    let mut f_si: Option<String> = None;

    macro_rules! flush {
        () => {
            if let Some((r, c)) = cell_ref.take() {
                if values_only.is_some_and(|include| !include(r, c)) {
                    if cell_type == "s" && val.trim().parse::<usize>().map_or(true, |i| i >= ss_len) {
                        bad_shared += 1;
                    }
                    val.clear();
                    formula = None;
                    continue;
                }
                let text = std::mem::take(&mut val);
                let value = match cell_type.as_str() {
                    "s" => {
                        let idx: usize = text.trim().parse().unwrap_or(usize::MAX);
                        match get_shared(idx, &mut pool) {
                            Some(Some(s)) => Value::text(s),
                            Some(None) => Value::Empty,
                            None => {
                                bad_shared += 1;
                                Value::Empty
                            }
                        }
                    }
                    "b" => Value::Bool(text.trim() == "1" || text.trim().eq_ignore_ascii_case("true")),
                    "str" | "inlineStr" | "e" => {
                        if text.is_empty() {
                            Value::Empty
                        } else {
                            Value::text(pool.intern_owned(text))
                        }
                    }
                    _ => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            Value::Empty
                        } else {
                            match trimmed.parse::<f64>() {
                                Ok(n) => Value::Number(n),
                                Err(_) => Value::text(pool.intern_owned(text)),
                            }
                        }
                    }
                };
                let f = formula.take();
                if !matches!(value, Value::Empty) || f.is_some() {
                    out.insert((r, c), Cell { value, formula: f.map(|s| pool.intern_owned(s)) });
                }
            } else {
                val.clear();
                formula = None;
            }
        };
    }

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "row" => {
                    if let Some(a) = e.attributes().flatten().find(|a| a.key.as_ref() == "r") {
                        row = a.value.as_ref()
                            .parse::<u32>()
                            .map(|v| v.saturating_sub(1))
                            .unwrap_or(row);
                    }
                }
                "c" => {
                    cell_type.clear();
                    val.clear();
                    formula = None;
                    let mut r_attr: Option<(u32, u32)> = None;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "r" => {
                                r_attr = parse_ref(a.value.as_ref());
                            }
                            "t" => cell_type = a.value.as_ref().to_string(),
                            _ => {}
                        }
                    }
                    cell_ref = r_attr.or(Some((row, 0)));
                }
                "v" => in_v = true,
                "f" if values_only.is_none() => {
                    in_t = false;
                    f_si = None;
                    let mut is_shared = false;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "t" => is_shared = a.value.as_ref() == "shared",
                            "si" => f_si = Some(a.value.as_ref().to_string()),
                            _ => {}
                        }
                    }
                    if !is_shared {
                        f_si = None;
                    }
                    // 公式文本在紧随的 Text 事件里
                    formula = Some(String::new());
                }
                "is" => in_is = true,
                "t" if in_is => in_t = true,
                _ => {}
            },
            // quick_xml 把 &gt; 这类实体单独发成 GeneralRef 事件；
            // 不处理就会把比较运算符整个丢掉（"A1&gt;5" 变成 "A15"）
            Ok(Event::GeneralRef(r)) => {
                let name = String::from_utf8_lossy(r.as_ref().as_ref()).to_string();
                let ch = match name.as_str() {
                    "gt" => Some('>'),
                    "lt" => Some('<'),
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => None,
                };
                if let Some(c) = ch {
                    if in_v || in_t {
                        val.push(c);
                    } else if let Some(f) = formula.as_mut() {
                        f.push(c);
                    }
                }
            }
            Ok(Event::Text(t)) => {
                let s = t.as_ref();
                if in_v {
                    val.push_str(s);
                } else if in_t {
                    val.push_str(s);
                } else if formula.is_some() {
                    if let Some(f) = formula.as_mut() {
                        f.push_str(s);
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if values_only.is_none() && e.local_name().as_ref() == "f" {
                    let mut shared = false;
                    let mut si = String::new();
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "t" => shared = a.value.as_ref() == "shared",
                            "si" => si = a.value.as_ref().to_string(),
                            _ => {}
                        }
                    }
                    if shared && !si.is_empty() {
                        if let Some((r, c)) = cell_ref {
                            if let Some((text, anchor)) = masters.get(&si) {
                                let dr = r as i64 - anchor.0 as i64;
                                let dc = c as i64 - anchor.1 as i64;
                                formula = Some(crate::formula_from_ooxml(&format!("={}", shift_refs(text, dr, dc))));
                            }
                        }
                    }
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "v" => in_v = false,
                "t" => in_t = false,
                "is" => in_is = false,
                "f" if values_only.is_none() => {
                    let here = cell_ref;
                    if let Some(si) = f_si.take() {
                        let body = formula
                        .as_ref()
                        .map(|x| crate::xml_text::unescape(x.trim()))
                        .unwrap_or_default();
                        if !body.is_empty() {
                            if let Some(pos) = here {
                                masters.insert(si.clone(), (body.clone(), pos));
                            }
                            if let Some(f) = formula.as_mut() {
                                *f = crate::formula_from_ooxml(&format!("={body}"));
                            }
                        } else {
                            let derived = here
                                .and_then(|pos| masters.get(&si).map(|(t, a)| {
                                    let dr = pos.0 as i64 - a.0 as i64;
                                    let dc = pos.1 as i64 - a.1 as i64;
                                    crate::formula_from_ooxml(&format!("={}", shift_refs(t, dr, dc)))
                                }))
                                .unwrap_or_default();
                            formula = Some(derived);
                        }
                    } else if let Some(f) = formula.as_mut() {
                        let t = crate::xml_text::unescape(f.trim());
                        if !t.is_empty() {
                            *f = crate::formula_from_ooxml(&format!("={t}"));
                        }
                    }
                }
                "c" => flush!(),
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => { xml_err = Some(format!("{e}")); break; }
            _ => {}
        }
    }
    if let Some(e) = xml_err {
        anyhow::bail!("工作表 XML 解析失败：{e}");
    }
    // 文档必须以 </worksheet> 收尾：calamine/quick-xml 对"截断但在标签边界"的文件
    // 都可能安静地返回半张表，这里补一道结构检查。
    let closed = {
        let t = xml.trim_end();
        match t.rfind("</") {
            Some(i) => {
                let tail = &t[i + 2..];
                let name = tail.trim_end_matches('>').trim();
                name.rsplit(':').next().unwrap_or(name) == "worksheet"
            }
            None => false,
        }
    };
    if !closed {
        anyhow::bail!("工作表 XML 未正常结束（文件可能被截断）");
    }
    if bad_shared > 0 {
        anyhow::bail!("{bad_shared} 个单元格引用了不存在的共享字符串（sharedStrings 缺失或损坏）");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_values_filter_preserves_cached_results_and_validates_the_whole_sheet() {
        let xml = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f t="shared" si="4">A1+1</f><v>12</v></c></row><row r="2"><c r="B2"><f t="shared" si="4"/><v>13</v></c><c r="C2" t="inlineStr"><is><t>x&amp;y</t></is></c></row></sheetData></worksheet>"#;
        let ss = vec!["first".to_string()];
        let full = parse_sheet_xml(xml, &ss).unwrap();
        let include = |r, c| r == 1 || c == 0;
        let filtered = parse_selected_cells(xml, &ss, Some(&include)).unwrap();
        assert_eq!(filtered.len(), 3);
        for (&key, cell) in &filtered {
            assert!(include(key.0, key.1));
            assert_eq!(cell.value, full[&key].value);
            assert!(cell.formula.is_none());
        }
        assert!(parse_selected_cells(xml.trim_end_matches("</worksheet>"), &ss, Some(&include)).is_err());
        assert!(parse_selected_cells(xml, &[], Some(&|_, _| false)).is_err());
    }

    #[test]
    fn parses_cell_refs() {
        assert_eq!(parse_ref("A1"), Some((0, 0)));
        assert_eq!(parse_ref("B12"), Some((11, 1)));
        assert_eq!(parse_ref("XFD1048576"), Some((1048575, 16383)));
        assert_eq!(parse_ref("12"), None);
    }


    #[test]
    fn shift_moves_relative_refs_only() {
        assert_eq!(shift_refs("SUM(A1:B2)", 1, 0), "SUM(A2:B3)");
        assert_eq!(shift_refs("$A$1+A1", 2, 3), "$A$1+D3");
        assert_eq!(shift_refs("$A1+A$1", 1, 1), "$A2+B$1");
        assert_eq!(shift_refs("'参数与字典'!$B$7", 0, 0), "'参数与字典'!$B$7");
        assert_eq!(shift_refs("'参数 表'!B7", 1, 0), "'参数 表'!B8");
        assert_eq!(shift_refs("LOG10(A1)", 1, 0), "LOG10(A2)", "函数名不能被当成引用");
        assert_eq!(shift_refs("\"A1\"&A1", 1, 0), "\"A1\"&A2", "字符串里的不动");
    }


    #[test]
    fn formula_entities_are_unescaped() {
        // Excel 把 > < 写成实体；不还原的话比较运算会整条丢掉
        let xml = r#"<worksheet><sheetData>
            <row r="1"><c r="B1"><f>IF(A1&gt;5,1,0)</f><v>1</v></c></row>
            <row r="2"><c r="B2"><f>IF(A2&lt;=3,"小","大")</f><v>2</v></c></row>
            <row r="3"><c r="B3"><f>IF(AND(A3&gt;=1,A3&lt;9),"中","外")</f><v>3</v></c></row>
        </sheetData></worksheet>"#;
        let cells = parse_sheet_xml(xml, &[]).expect("应能解析");
        let f = |r: u32| {
            cells
                .get(&(r, 1))
                .and_then(|c| c.formula.as_ref().map(|x| x.to_string()))
                .unwrap_or_default()
        };
        assert_eq!(f(0), "=IF(A1>5,1,0)");
        assert_eq!(f(1), "=IF(A2<=3,\"小\",\"大\")");
        assert_eq!(f(2), "=IF(AND(A3>=1,A3<9),\"中\",\"外\")");
    }

    #[test]
    fn shared_formula_children_are_derived() {
        // G6 是主格，G7 是带结束标签的空 f，G8 是自闭合 f
        let xml = r#"<worksheet><sheetData>
            <row r="6"><c r="G6"><f t="shared" ref="G6:G8" si="0">IF(ISNUMBER(E6),D6*2,0)</f><v>1</v></c></row>
            <row r="7"><c r="G7"><f t="shared" si="0"></f><v>2</v></c></row>
            <row r="8"><c r="G8"><f t="shared" si="0"/><v>3</v></c></row>
        </sheetData></worksheet>"#;
        let cells = parse_sheet_xml(xml, &[]).expect("应能解析");
        let f = |r: u32| {
            cells
                .get(&(r, 6))
                .and_then(|c| c.formula.as_ref().map(|x| x.to_string()))
                .unwrap_or_default()
        };
        assert_eq!(f(5), "=IF(ISNUMBER(E6),D6*2,0)");
        assert_eq!(f(6), "=IF(ISNUMBER(E7),D7*2,0)", "第 7 行要按 +1 平移");
        assert_eq!(f(7), "=IF(ISNUMBER(E8),D8*2,0)", "自闭合子格也要平移");
    }

    #[test]
    fn computes_declared_area() {
        let head = r#"<worksheet><dimension ref="A1:XFD1048576"/><sheetData>"#;
        assert_eq!(declared_area(head), 1048576 * 16384);
        let small = r#"<worksheet><dimension ref="A1:H20001"/>"#;
        assert_eq!(declared_area(small), 20001 * 8);
        assert_eq!(declared_area("<worksheet>"), 0);
    }

    #[test]
    fn pf_track2_stream_sst_and_sheet_preserve_empty_si_row_and_c_elements() {
        use std::io::{Cursor, Write};
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("xl/sharedStrings.xml", opts).unwrap();
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="4" uniqueCount="4">
  <si><t>zero</t></si>
  <si/>
  <si><t>two &amp; ok</t></si>
  <si><r><t>three</t></r><rPh sb="0" eb="1"><t>rub</t></rPh></si>
</sst>"#,
            )
            .unwrap();
            zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // Self-closing `<row/>` advances implicit row from 0 -> 1; self-closing `<c/>`
            // advances implicit col from 0 -> 1 before an implicit-coord `t="s"` cell at (1, 1)!
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row/>
    <row>
      <c/>
      <c t="s"><v>2</v></c>
      <c t="s"><v>1</v></c>
      <c t="s"><v>3</v></c>
    </row>
  </sheetData>
</worksheet>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        buf.set_position(0);
        let mut zip = zip::ZipArchive::new(buf).unwrap();
        let mut ss_cache: Option<Vec<String>> = None;
        let out = read_link_values_from_zip(
            &mut zip,
            "xl/worksheets/sheet1.xml",
            &|_, _| true,
            Some(5),
            &mut ss_cache,
        )
        .unwrap();
        let ss = ss_cache.expect("sst must have been lazily loaded");
        assert_eq!(ss, vec!["zero", "", "two & ok", "three"]);
        let map: HashMap<(u32, u32), Value> = out.into_iter().collect();
        // Row 1, Col 1 -> SST[2] = "two & ok" (NOT shifted to SST[3]!)
        assert_eq!(map.get(&(1, 1)), Some(&Value::Text("two & ok".into())));
        // Row 1, Col 2 -> SST[1] = "" (empty string omitted from sparse cache)
        assert_eq!(map.get(&(1, 2)), None);
        // Row 1, Col 3 -> SST[3] = "three" (skipping <rPh>)
        assert_eq!(map.get(&(1, 3)), Some(&Value::Text("three".into())));
    }
}

/// 工作簿里是否有单元格真的引用了共享字符串（`t="s"`）。
/// 没有 SST 部件且没人引用时不算问题；有人引用才是数据丢失。
pub fn any_sheet_uses_shared_strings(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else { return false };
    let Ok(mut zip) = zip::ZipArchive::new(file) else { return false };
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.name_for_index(i)?.ok().map(|s| s.into_owned()))
        .filter(|n| n.starts_with("xl/worksheets/") && n.ends_with(".xml"))
        .collect();
    for n in names {
        let Some(xml) = crate::fixups::read_zip_part_string_limited(
            &mut zip,
            &n,
            crate::fixups::MAX_SHEET_PART_BYTES,
        ) else {
            continue;
        };
        if xml.contains("t=\"s\"") || xml.contains("t='s'") {
            return true;
        }
    }
    false
}
