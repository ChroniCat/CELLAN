//! 写老式 .xls（BIFF8）。
//!
//! 写值、格式和 BIFF 可表达的公式（数字、文本、布尔、字体/字号/加粗/颜色、
//! 数字格式、对齐、换行、四边边框、底色、合并区、列宽、行高），以及传统批注的作者和正文。
//! 公式必须编译成 BIFF 的 RPN 记号流；`@` 隐式交集、动态数组 `#` 等
//! `.xls` 不能表达的语法会在写盘前报“兼容提示”，原文件和模型里的公式、
//! 缓存值保持不变，调用方应引导用户另存为 `.xlsx`。
//!
//! 短且唯一的纯文本用 LABEL 内联。重复、较长或带分段字体的文本存入 SST，按 BIFF8 记录上限续写。

pub(crate) mod notes;
mod office_resources;
mod office_stream;
mod text_resources;
pub(crate) use office_resources::restore_provider_characters;
use text_resources::{FontRecords, StringFormat};

use crate::model::{Sheet, Value, Workbook};
use crate::style::CellStyle;
use crate::sync::CalcSettings;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::Path;

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517cc1b727220a95;
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for ch in chunks.by_ref() {
            let v = u64::from_ne_bytes(ch.try_into().unwrap());
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
        }
        let rem = chunks.remainder();
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

const BOF: u16 = 0x0809;
/// BIFF8 工作表保护：PROTECT(0x0012) + 旧式 16 位口令哈希 PASSWORD(0x0013)
const PROTECT: u16 = 0x0012;
const PASSWORD: u16 = 0x0013;
const EOF: u16 = 0x000A;
const CALCMODE: u16 = 0x000D;
const CALCCOUNT: u16 = 0x000C;
const CALCITER: u16 = 0x0011;
const CALCDELTA: u16 = 0x0010;
const FONT: u16 = 0x0031;
const FORMAT: u16 = 0x041E;
const XF: u16 = 0x00E0;
const BOUNDSHEET: u16 = 0x0085;
const DIMENSIONS: u16 = 0x0200;
const COLINFO: u16 = 0x007D;
const ROW: u16 = 0x0208;
const SST: u16 = 0x00FC;
const LABELSST: u16 = 0x00FD;
const CONTINUE: u16 = 0x003C;
const LABEL: u16 = 0x0204;
const NUMBER: u16 = 0x0203;
const RK: u16 = 0x027E;
const MULRK: u16 = 0x00BD;
const BLANK: u16 = 0x0201;
const BOOLERR: u16 = 0x0205;
const MERGEDCELLS: u16 = 0x00E5;
const FORMULA: u16 = 0x0006;
const ARRAY_REC: u16 = 0x0221;
const STRING: u16 = 0x0207;
const SUPBOOK: u16 = 0x01AE;
const EXTERNSHEET: u16 = 0x0017;
const EXTERNNAME: u16 = 0x0023;
const XCT: u16 = 0x0059;
const CRN: u16 = 0x005A;
const NAME: u16 = 0x0018;
const RECALCID: u16 = 0x01C1;

/// 合法骨架：Excel 生成的空工作簿里的 全局流前缀 / 字体+XF 块 / STYLE 记录
pub(crate) const TPL_PREFIX: &[u8] = include_bytes!("xls_tpl/prefix.bin");
const TPL_FONTS_XFS: &[u8] = include_bytes!("xls_tpl/fonts_xfs.bin");
const TPL_STYLE: &[u8] = include_bytes!("xls_tpl/style.bin");

/// 骨架里已有的字体数 / XF 数：我们的表和单元格引用都从这之后开始编号
/// 把全局流里的 DATEMODE(0x0022) 改成指定值；没有就在 BOF 之后插一条。
fn set_datemode(buf: &mut Vec<u8>, is_1904: bool) {
    let want = if is_1904 { 1u16 } else { 0u16 };
    let mut i = 0usize;
    while i + 4 <= buf.len() {
        let t = u16::from_le_bytes([buf[i], buf[i + 1]]);
        let l = u16::from_le_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if t == 0x0022 && i + 6 <= buf.len() {
            buf[i + 4] = (want & 0xFF) as u8;
            buf[i + 5] = (want >> 8) as u8;
            return;
        }
        let n = (i + 4 + l).min(buf.len());
        if n <= i {
            break;
        }
        i = n;
    }
    // 没找到：插在第一条记录（BOF）之后
    if buf.len() >= 4 {
        let l0 = u16::from_le_bytes([buf[2], buf[3]]) as usize;
        let at = (4 + l0).min(buf.len());
        let rec_bytes = [0x22u8, 0x00, 0x02, 0x00, (want & 0xFF) as u8, (want >> 8) as u8];
        buf.splice(at..at, rec_bytes);
    }
}

/// CALCMODE(0x000D) 的兼容写入位置：Excel/WPS 只认工作表流 BOF 之后的记录；
/// 具体写入由 sheet_stream 负责，本文件不再修改全局流里的记录。

fn tpl_counts() -> (u16, u16) {
    let mut fonts = 0u16;
    let mut xfs = 0u16;
    let mut i = 0usize;
    while i + 4 <= TPL_FONTS_XFS.len() {
        let t = u16::from_le_bytes([TPL_FONTS_XFS[i], TPL_FONTS_XFS[i + 1]]);
        let l = u16::from_le_bytes([TPL_FONTS_XFS[i + 2], TPL_FONTS_XFS[i + 3]]) as usize;
        match t {
            0x0031 => fonts += 1,
            0x00E0 => xfs += 1,
            _ => {}
        }
        let n = (i + 4 + l).min(TPL_FONTS_XFS.len());
        if n <= i {
            break;
        }
        i = n;
    }
    (fonts, xfs)
}

#[derive(Clone)]
struct Palette {
    colors: [[u8; 3]; 64],
    used: [bool; 64],
    approximated: bool,
}

impl Palette {
    fn new() -> Self {
        let mut palette = Self {
            colors: crate::xls_style::DEFAULT_PALETTE,
            used: [false; 64],
            approximated: false,
        };
        // Retain palette entries referenced by the embedded Excel font and XF templates.
        let mut records = TPL_FONTS_XFS;
        while records.len() >= 4 {
            let kind = u16::from_le_bytes([records[0], records[1]]);
            let n = usize::from(u16::from_le_bytes([records[2], records[3]]));
            let (data, rest) = records[4..].split_at(n);
            let mut reserve = |index: u32| {
                if let Some(slot) = palette.used.get_mut(index as usize) {
                    *slot = true;
                }
            };
            if kind == FONT && n >= 6 {
                reserve(u32::from(u16::from_le_bytes([data[4], data[5]])));
            } else if kind == XF && n == 20 {
                let a = u32::from_le_bytes(data[10..14].try_into().unwrap());
                let b = u32::from_le_bytes(data[14..18].try_into().unwrap());
                for (edge, index) in [a >> 16, a >> 23, b, b >> 7].into_iter().enumerate() {
                    if (a >> (edge * 4)) & 15 != 0 {
                        reserve(index & 127);
                    }
                }
                if (b >> 21) & 15 != 0 {
                    reserve((b >> 14) & 127);
                }
                if b >> 26 != 0 {
                    let fill = u32::from(u16::from_le_bytes([data[18], data[19]]));
                    reserve(fill & 127);
                    reserve((fill >> 7) & 127);
                }
            }
            records = rest;
        }
        palette
    }

    fn index(&mut self, rgb: [u8; 3]) -> u8 {
        let slot = (8..64)
            .find(|&i| self.colors[i] == rgb)
            .or_else(|| (8..64).rev().find(|&i| !self.used[i]))
            .unwrap_or_else(|| {
                (8..64)
                    .min_by_key(|&i| {
                        self.colors[i]
                            .iter()
                            .zip(rgb)
                            .map(|(&a, b)| (i32::from(a) - i32::from(b)).pow(2))
                            .sum::<i32>()
                    })
                    .unwrap()
            });
        if !self.used[slot] {
            self.colors[slot] = rgb;
        }
        self.approximated |= self.colors[slot] != rgb;
        self.used[slot] = true;
        slot as u8
    }
}

fn rec(out: &mut Vec<u8>, typ: u16, body: &[u8]) {
    out.extend_from_slice(&typ.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn rec_continued(out: &mut Vec<u8>, typ: u16, body: &[u8]) {
    const MAX_REC: usize = 8224;
    if body.len() <= MAX_REC {
        rec(out, typ, body);
        return;
    }
    rec(out, typ, &body[..MAX_REC]);
    let mut off = MAX_REC;
    while off < body.len() {
        let end = (off + MAX_REC).min(body.len());
        rec(out, CONTINUE, &body[off..end]);
        off = end;
    }
}

fn biff_serar_err_code(e: crate::formula::ErrKind) -> u8 {
    use crate::formula::ErrKind::*;
    match e {
        Null => 0x00,
        Div0 => 0x07,
        Value => 0x0F,
        Ref => 0x17,
        Name => 0x1D,
        Num => 0x24,
        Na => 0x2A,
        Circular | Spill | Calc | Field => 0x0F,
    }
}

const MAX_CRN_TEXT: usize = 255;
const CRN_TOO_LONG: &str = "外链缓存文本超过旧版 .xls 上限（255 个 UTF-16 码元），请另存为 .xlsx";

fn crn_fits(value: &Value) -> bool {
    !matches!(value, Value::Text(s) if s.len() > MAX_CRN_TEXT && s.encode_utf16().nth(MAX_CRN_TEXT).is_some())
}

// 提前提示只针对确实引用的缓存。最终仍以编码器选出的 SUPBOOK、工作表与坐标为准。
fn long_crn_warning(wb: &Workbook) -> bool {
    let mut filters = None;
    wb.links.iter().enumerate().any(|(index, link)| {
        let mut resolved = None;
        link.cache.iter().any(|(&(sid, r, c), val)| {
            if sid >= link.sheets.len() || r > u32::from(u16::MAX) || c > u32::from(u8::MAX) || crn_fits(val) {
                return false;
            }
            resolved.get_or_insert_with(|| {
                let filters = filters.get_or_insert_with(|| crate::xlinks::build_book_filters(wb));
                filters[index].resolve(&link.sheets, &link.defined_names)
            }).includes_cell(sid, r, c)
        })
    })
}

fn encode_crn_serar(out: &mut Vec<u8>, val: &Value) {
    match val {
        Value::Empty => {
            out.push(0x00);
            out.extend_from_slice(&[0u8; 8]);
        }
        Value::Number(n) if n.is_finite() => {
            out.push(0x01);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Number(_) => {
            out.push(0x10);
            out.extend_from_slice(&[biff_serar_err_code(crate::formula::ErrKind::Num), 0, 0, 0, 0, 0, 0, 0]);
        }
        Value::Text(s) => {
            out.push(0x02);
            // Excel refuses the whole file when a cached external text is longer than this.
            let mut units = 0;
            let end = s
                .char_indices()
                .find(|(_, ch)| {
                    units += ch.len_utf16();
                    units > MAX_CRN_TEXT
                })
                .map_or(s.len(), |(at, _)| at);
            push_unicode_str_capped(out, &s[..end], MAX_CRN_TEXT);
        }
        Value::Bool(b) => {
            out.push(0x04);
            out.extend_from_slice(&[u8::from(*b), 0, 0, 0, 0, 0, 0, 0]);
        }
        Value::Error(e) => {
            out.push(0x10);
            out.extend_from_slice(&[biff_serar_err_code(*e), 0, 0, 0, 0, 0, 0, 0]);
        }
    }
}

fn emit_external_supbook_cache(
    g: &mut Vec<u8>,
    link: &crate::xlinks::ExternalBook,
    sheet_count: usize,
    resolved: Option<&crate::xlinks::ResolvedFilter>,
) -> Result<()> {
    // 1. EXTERNNAME (0x0023) records for external defined names (MS-XLS §2.4.105).
    for (name, scope, _refers) in &link.defined_names {
        if name.is_empty() {
            continue;
        }
        let mut en = Vec::with_capacity(12 + name.len() * 2);
        en.extend_from_slice(&w16(0)); // flags = 0 (external defined name)
        let itab = scope
            .and_then(|s| s.checked_add(1))
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(0);
        en.extend_from_slice(&w16(itab));
        en.extend_from_slice(&w16(0)); // reserved
        if name.is_ascii() {
            let len = name.len().min(255);
            en.push(len as u8);
            en.push(0); // compressed 8-bit
            en.extend_from_slice(&name.as_bytes()[..len]);
        } else {
            let units: Vec<u16> = name.encode_utf16().take(255).collect();
            en.push(units.len() as u8);
            en.push(1); // UTF-16LE
            for u in units {
                en.extend_from_slice(&u.to_le_bytes());
            }
        }
        // The definition is not known here, so store it as `#REF!` like other writers do.
        en.extend_from_slice(&w16(2));
        en.extend_from_slice(&[0x1C, 0x17]);
        rec(g, EXTERNNAME, &en);
    }

    if link.cache.is_empty() || sheet_count == 0 {
        return Ok(());
    }

    // 2. XCT (0x0059) + CRN (0x005A) cached cell runs filtered by referenced ranges.
    // BTreeMap key order is already sorted by (sheet_slot, row, col).
    const MAX_CRN_BYTES: usize = 8224;
    const MAX_XCT_CCRN: usize = i16::MAX as usize;
    let mut by_sheet: std::collections::BTreeMap<usize, Vec<Vec<u8>>> =
        std::collections::BTreeMap::new();
    let mut cur_sheet: Option<usize> = None;
    let mut cur_row: u16 = 0;
    let mut cur_col_last: u8 = 0;
    let mut cur_crn: Vec<u8> = Vec::new();
    let mut val_buf: Vec<u8> = Vec::with_capacity(64);

    let flush_crn = |by_sheet: &mut std::collections::BTreeMap<usize, Vec<Vec<u8>>>,
                     cur_sheet: &mut Option<usize>,
                     cur_col_last: u8,
                     cur_crn: &mut Vec<u8>| {
        if let Some(sid) = cur_sheet.take()
            && cur_crn.len() >= 4
        {
            cur_crn[0] = cur_col_last;
            by_sheet
                .entry(sid)
                .or_default()
                .push(std::mem::take(cur_crn));
        } else {
            cur_crn.clear();
        }
    };

    for (&(sid, row, col), val) in link.cache.iter() {
        if sid >= sheet_count || row > u32::from(u16::MAX) || col > u32::from(u8::MAX) {
            continue;
        }
        if let Some(rf) = resolved
            && !rf.includes_cell(sid, row, col)
        {
            continue;
        }
        let rw = row as u16;
        let c = col as u8;
        val_buf.clear();
        if !crn_fits(val) {
            bail!(CRN_TOO_LONG);
        }
        encode_crn_serar(&mut val_buf, val);

        let can_extend = cur_sheet == Some(sid)
            && cur_row == rw
            && cur_col_last < u8::MAX
            && c == cur_col_last + 1
            && cur_crn.len() + val_buf.len() <= MAX_CRN_BYTES;
        if can_extend {
            cur_crn.extend_from_slice(&val_buf);
            cur_col_last = c;
        } else {
            flush_crn(&mut by_sheet, &mut cur_sheet, cur_col_last, &mut cur_crn);
            cur_crn.reserve(4 + val_buf.len());
            cur_crn.push(c); // colLast placeholder
            cur_crn.push(c); // colFirst
            cur_crn.extend_from_slice(&rw.to_le_bytes());
            cur_crn.extend_from_slice(&val_buf);
            cur_sheet = Some(sid);
            cur_row = rw;
            cur_col_last = c;
        }
    }
    flush_crn(&mut by_sheet, &mut cur_sheet, cur_col_last, &mut cur_crn);

    for (sid, crns) in by_sheet {
        let Ok(itab) = u16::try_from(sid) else {
            continue;
        };
        for chunk in crns.chunks(MAX_XCT_CCRN) {
            let mut xct = Vec::with_capacity(4);
            xct.extend_from_slice(&w16(chunk.len() as u16));
            xct.extend_from_slice(&w16(itab));
            rec(g, XCT, &xct);
            for body in chunk {
                rec_continued(g, CRN, body);
            }
        }
    }
    Ok(())
}

#[inline]
fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn begin_rec(out: &mut Vec<u8>, typ: u16) -> usize {
    out.extend_from_slice(&typ.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.len()
}

#[inline]
fn end_rec(out: &mut Vec<u8>, body_start: usize) {
    let body_len = (out.len() - body_start) as u16;
    out[body_start - 2..body_start].copy_from_slice(&body_len.to_le_bytes());
}

fn w16(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}
fn w32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

/// XLUnicodeString（BIFF8）：cch(2) + flags(1) + 字符数据（纯 ASCII 走 8-bit 压缩 flags=0，其余走 UTF-16LE flags=1）
fn push_unicode_str(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        let len = s.len().min(u16::MAX as usize);
        push_u16(out, len as u16);
        out.push(0);
        out.extend_from_slice(&s.as_bytes()[..len]);
    } else {
        let count_pos = out.len();
        push_u16(out, 0);
        out.push(1);
        let mut cch = 0u16;
        for u in s.encode_utf16() {
            if cch == u16::MAX {
                break;
            }
            push_u16(out, u);
            cch += 1;
        }
        out[count_pos..count_pos + 2].copy_from_slice(&cch.to_le_bytes());
    }
}

fn push_unicode_str_capped(out: &mut Vec<u8>, s: &str, max_units: usize) {
    if s.is_ascii() {
        let len = s.len().min(max_units).min(u16::MAX as usize);
        push_u16(out, len as u16);
        out.push(0);
        out.extend_from_slice(&s.as_bytes()[..len]);
    } else {
        let count_pos = out.len();
        push_u16(out, 0);
        out.push(1);
        let limit = max_units.min(u16::MAX as usize);
        let mut cch = 0usize;
        for u in s.encode_utf16() {
            if cch >= limit {
                break;
            }
            push_u16(out, u);
            cch += 1;
        }
        out[count_pos..count_pos + 2].copy_from_slice(&(cch as u16).to_le_bytes());
    }
}

fn unicode_str(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + s.len() * 2);
    push_unicode_str(&mut out, s);
    out
}

/// Truncate `s` on a Unicode scalar boundary so its UTF-16 encoding uses at most `max_units`
/// code units (never splitting a surrogate pair).
fn truncate_utf16_boundary(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let end = s
        .char_indices()
        .find(|&(_, ch)| {
            let w = ch.len_utf16();
            if units + w > max_units {
                true
            } else {
                units += w;
                false
            }
        })
        .map_or(s.len(), |(at, _)| at);
    &s[..end]
}

/// Encode an `XLUnicodeString` (`cch: u16`, `flags: u8`, char data) and enforce that the encoded
/// bytes fit within `max_bytes` without silent truncation or `u16` length wrap.
fn encode_xl_unicode_str_checked(s: &str, max_bytes: usize, err_msg: &str) -> Result<Vec<u8>> {
    if s.is_ascii() {
        let len = s.len();
        anyhow::ensure!(len <= u16::MAX as usize && 3 + len <= max_bytes, "{err_msg}");
        let mut out = Vec::with_capacity(3 + len);
        push_u16(&mut out, len as u16);
        out.push(0);
        out.extend_from_slice(s.as_bytes());
        Ok(out)
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        let byte_len = units.len().checked_mul(2).and_then(|n| n.checked_add(3));
        anyhow::ensure!(
            units.len() <= u16::MAX as usize && byte_len.is_some_and(|n| n <= max_bytes),
            "{err_msg}"
        );
        let mut out = Vec::with_capacity(3 + units.len() * 2);
        push_u16(&mut out, units.len() as u16);
        out.push(1);
        for u in units {
            push_u16(&mut out, u);
        }
        Ok(out)
    }
}

/// Emit an external `SUPBOOK (0x01AE)` record, splitting cleanly across `CONTINUE (0x003C)`
/// records on `XLUnicodeString` boundaries (MS-XLS §2.4.271) when > 8224 bytes.
pub(crate) fn emit_external_supbook(g: &mut Vec<u8>, b: &crate::xls_formula::BookSheets) -> Result<()> {
    let ctab = u16::try_from(b.sheets.len()).with_context(|| {
        format!(
            "外部工作簿「{}」包含 {} 张工作表，超出 .xls SUPBOOK 上限 65535",
            b.file,
            b.sheets.len()
        )
    })?;
    let file_err = format!(
        "外部工作簿文件名「{}」过长，超出 BIFF8 SUPBOOK 记录 8224 字节上限",
        b.file
    );
    let file_bytes = encode_xl_unicode_str_checked(&b.file, MAX_BIFF_BODY - 2, &file_err)?;
    let mut cur = Vec::with_capacity(2 + file_bytes.len());
    cur.extend_from_slice(&w16(ctab));
    cur.extend_from_slice(&file_bytes);
    let mut is_first = true;
    for s in &b.sheets {
        let sheet_err = format!(
            "外部工作簿「{}」的工作表名「{s}」过长，超出 BIFF8 SUPBOOK 记录 8224 字节上限",
            b.file
        );
        let sheet_bytes = encode_xl_unicode_str_checked(s, MAX_BIFF_BODY, &sheet_err)?;
        if cur.len() + sheet_bytes.len() > MAX_BIFF_BODY {
            rec(g, if is_first { SUPBOOK } else { CONTINUE }, &cur);
            is_first = false;
            cur.clear();
        }
        cur.extend_from_slice(&sheet_bytes);
    }
    rec(g, if is_first { SUPBOOK } else { CONTINUE }, &cur);
    Ok(())
}

/// Emit `EXTERNSHEET (0x0017)` + `CONTINUE (0x003C)` chunks on 6-byte `XTI` boundaries
/// (at most 1370 XTIs per record), rejecting counts that exceed `u16::MAX`.
fn emit_externsheet(g: &mut Vec<u8>, externs: &crate::xls_formula::Externs) -> Result<()> {
    const MAX_XTIS_PER_REC: usize = (MAX_BIFF_BODY - 2) / 6; // 1370
    anyhow::ensure!(
        externs.books.len() <= (u16::MAX as usize) - 3,
        "外部工作簿数量超出 .xls SUPBOOK 上限，请另存为 .xlsx"
    );
    let xti_count = u16::try_from(externs.entries.len()).context(
        "工作簿跨表引用组合超出 .xls 的 EXTERNSHEET 上限（65535），请另存为 .xlsx",
    )?;
    let first_take = externs.entries.len().min(MAX_XTIS_PER_REC);
    let mut es = Vec::with_capacity(2 + first_take * 6);
    es.extend_from_slice(&w16(xti_count));
    for &(sup, first, last) in &externs.entries[..first_take] {
        es.extend_from_slice(&w16(externs.resolved_supbook(sup)));
        es.extend_from_slice(&w16(first));
        es.extend_from_slice(&w16(last));
    }
    rec(g, EXTERNSHEET, &es);
    for chunk in externs.entries[first_take..].chunks(MAX_XTIS_PER_REC) {
        let mut ces = Vec::with_capacity(chunk.len() * 6);
        for &(sup, first, last) in chunk {
            ces.extend_from_slice(&w16(externs.resolved_supbook(sup)));
            ces.extend_from_slice(&w16(first));
            ces.extend_from_slice(&w16(last));
        }
        rec(g, CONTINUE, &ces);
    }
    Ok(())
}

/// 无损尝试把 IEEE-754 f64 编码为 4 字节 BIFF8 RK 值（仅当解码结果按位 100% 相等时命中）。
#[inline]
fn encode_rk(n: f64) -> Option<u32> {
    if !n.is_finite() || (n == 0.0 && n.is_sign_negative()) {
        return None;
    }
    let want = n.to_bits();
    // 1) 30 位有符号整数（int=1, cents=0）
    if (-536_870_912.0..=536_870_911.0).contains(&n) && n.fract() == 0.0 {
        let iv = n as i32;
        let rk = ((iv as u32) << 2) | 0x02;
        if (((rk as i32) >> 2) as f64).to_bits() == want {
            return Some(rk);
        }
    }
    // 2) 高 30 位精确匹配的 IEEE-754 浮点数（低 34 位全 0：如 0.5, 42.5, 0.25 等）
    if (want & 0x0000_0003_FFFF_FFFF) == 0 {
        let rk = (want >> 32) as u32;
        if f64::from_bits(((rk as u64) & 0xFFFF_FFFC) << 32).to_bits() == want {
            return Some(rk);
        }
    }
    // 3) 乘 100 后精确等于 30 位整数且除回 100 无损的定点数（int=1, cents=1）
    let scaled = (n * 100.0).round();
    if (-536_870_912.0..=536_870_911.0).contains(&scaled) {
        let iv = scaled as i32;
        let rk = ((iv as u32) << 2) | 0x03;
        if ((((rk as i32) >> 2) as f64) / 100.0).to_bits() == want {
            return Some(rk);
        }
    }
    None
}

/// BIFF8 共享字符串表：
/// - 收录富文本、重复纯文本，以及超过 LABEL 255 字符上限的纯文本；
/// - 严格遵守每条 `SST`/`CONTINUE` 记录体 <= 8224 字节，支持跨 `CONTINUE` 续接超长字符串（首字节携带续接 grbit）。
#[derive(Default)]
struct XlsSst<'a> {
    map: FxHashMap<&'a str, u32>,
    ptr_map: FxHashMap<(usize, usize), u32>,
    entries: Vec<&'a str>,
    // Keep the common plain-string entry pointer-sized. Only rich entries
    // carry formatting and only their cells need a position-specific SST ID.
    formats: FxHashMap<u32, StringFormat>,
    rich_cells: FxHashMap<(usize, u32, u32), u32>,
    total_refs: u32,
}

impl<'a> XlsSst<'a> {
    fn char_len(s: &str) -> usize {
        if s.is_ascii() {
            s.len()
        } else {
            s.encode_utf16().count()
        }
    }

    fn from_workbook(wb: &'a Workbook, tables: &mut Tables) -> Result<Self> {
        let mut rich_ids = FxHashMap::default();
        let mut source_ids = FxHashMap::default();
        let mut counts: FxHashMap<&'a str, u32> = FxHashMap::default();
        let mut str_order: Vec<&'a str> = Vec::new();
        let mut ptr_counts: FxHashMap<(usize, usize), (&'a str, u32)> = FxHashMap::default();
        let mut sst = Self::default();
        // 单遍扫描所有非公式文本单元格：O(1) 跳过 ColSlab::Numbers；
        // 短字符串（<= 32B）直接哈希聚合免 2x ptr_counts/ptr_map 膨胀，长字符串按指针去重。
        for (si, sh) in wb.sheets.iter().enumerate() {
            let mut rich_count = 0usize;
            let has_rich_map = !sh.rich.is_empty();
            let mut process_text = |row: u32, col: u32, cell_text: &'a crate::model::CellText, formula_cache: bool| -> Result<()> {
                let s: &'a str = cell_text.as_ref();
                // Both SST text and the STRING following a FORMULA have the
                // same 32,767 UTF-16 unit limit. Check before writing either.
                if s.len() > 32_767 && s.encode_utf16().nth(32_767).is_some() {
                    bail!("{}!{} 的文本超过 .xls 的 32767 个 UTF-16 码元上限",
                        sh.name, crate::model::cell_name(row, col));
                }
                if formula_cache {
                    return Ok(());
                }
                let runs = if has_rich_map { sh.rich.get(&(row, col)).map(Vec::as_slice) } else { None };
                rich_count += usize::from(runs.is_some());
                let source = cell_text.biff_text();
                if runs.is_some() || source.is_some() {
                    let unchanged = source.filter(|f| runs.unwrap_or_default() == f.projection);
                    let source_key = unchanged.map(|f| (std::ptr::from_ref(f), std::ptr::from_ref(s)));
                    let existing = source_key.and_then(|key| source_ids.get(&key).copied());
                    let id = if let Some(id) = existing {
                        Some(id)
                    } else {
                        let normal = wb.styles.get(0);
                        let formatting = match source {
                            Some(f) => StringFormat::from_source(tables, s, f, runs, normal),
                            None => tables.rich_formats(s, runs.unwrap_or_default(), normal, &[])
                                .map(StringFormat::from_runs),
                        }.with_context(|| format!("{}!{} 的富文本无法写入 .xls",
                            sh.name, crate::model::cell_name(row, col)))?;
                        if formatting.runs.is_empty() && formatting.phonetics.is_none() {
                            None
                        } else {
                            let id = *rich_ids.entry((s, formatting.clone())).or_insert_with(|| {
                                let id = sst.entries.len() as u32;
                                sst.entries.push(s);
                                sst.formats.insert(id, formatting);
                                id
                            });
                            if let Some(key) = source_key { source_ids.insert(key, id); }
                            Some(id)
                        }
                    };
                    if let Some(id) = id {
                        sst.rich_cells.insert((si, row, col), id);
                        sst.total_refs = sst.total_refs.checked_add(1).context("共享字符串引用过多")?;
                        return Ok(());
                    }
                }
                if s.len() > 32 {
                    let pkey = (s.as_ptr() as usize, s.len());
                    match ptr_counts.entry(pkey) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            e.get_mut().1 =
                                e.get().1.checked_add(1).context("共享字符串引用过多")?;
                            return Ok(());
                        }
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert((s, 0));
                        }
                    }
                }
                match counts.entry(s) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        *e.get_mut() = e.get().checked_add(1).context("共享字符串引用过多")?;
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(1);
                        str_order.push(s);
                    }
                }
                Ok(())
            };

            for (pi, page) in sh.cells().iter_pages() {
                let base = pi * crate::store::PAGE_ROWS;
                for (col, slab) in page.cols.iter_entries() {
                    match slab.as_ref() {
                        crate::store::ColSlab::Numbers(_) => continue,
                        crate::store::ColSlab::Values(vs) => {
                            vs.try_for_each_view_in(0, vs.len(), |r_off, view| {
                                if let crate::store::CellView::Value(Value::Text(t)) = view {
                                    process_text(base + r_off as u32, col, t, false)?;
                                }
                                Ok::<(), anyhow::Error>(())
                            })?;
                        }
                        crate::store::ColSlab::Mixed(cs) => {
                            cs.try_for_each_view_in(0, cs.len(), |r_off, view| {
                                match view {
                                    crate::store::CellView::Value(Value::Text(t)) => {
                                        process_text(base + r_off as u32, col, t, false)?;
                                    }
                                    crate::store::CellView::Cell(cell) => {
                                        if let Value::Text(t) = &cell.value {
                                            process_text(base + r_off as u32, col, t, cell.formula.is_some())?;
                                        }
                                    }
                                    crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Value(Value::Text(t)),
                                        ..
                                    } => {
                                        process_text(base + r_off as u32, col, t, true)?;
                                    }
                                    _ => {}
                                }
                                Ok::<(), anyhow::Error>(())
                            })?;
                        }
                    }
                }
            }
            anyhow::ensure!(rich_count == sh.rich.len(), "{} 的富文本只支持现有的纯文本单元格", sh.name);
        }

        // Fold repeat long-string pointer hits into counts while preserving exact first-seen order.
        for &(s, extra) in ptr_counts.values() {
            if extra > 0 {
                let entry = counts.get_mut(s).expect("first sight already recorded");
                *entry = entry.checked_add(extra).context("共享字符串引用过多")?;
            }
        }
        for s in str_order {
            let cnt = counts[s];
            if cnt >= 2 || (s.len() > 255 && Self::char_len(s) > 255) {
                let idx = sst.entries.len() as u32;
                sst.map.insert(s, idx);
                sst.entries.push(s);
                sst.total_refs = sst.total_refs.checked_add(cnt).context("共享字符串引用过多")?;
            }
        }
        if !ptr_counts.is_empty() {
            for (&pkey, &(s, extra)) in &ptr_counts {
                if extra > 0
                    && let Some(&idx) = sst.map.get(s)
                {
                    sst.ptr_map.insert(pkey, idx);
                }
            }
        }
        Ok(sst)
    }

    #[inline]
    fn get(&self, sheet: usize, row: u32, col: u32, s: &str) -> Option<u32> {
        if !self.rich_cells.is_empty() && let Some(&index) = self.rich_cells.get(&(sheet, row, col)) {
            return Some(index);
        }
        if !self.ptr_map.is_empty() {
            let pkey = (s.as_ptr() as usize, s.len());
            if let Some(&idx) = self.ptr_map.get(&pkey) {
                return Some(idx);
            }
        }
        self.map.get(s).copied()
    }

    fn write_records(&self, out: &mut Vec<u8>) {
        self.write_indexed(out, |_, _| {});
    }

    fn write_indexed(&self, out: &mut Vec<u8>, mut entry_at: impl FnMut(usize, usize)) {
        if self.entries.is_empty() {
            return;
        }
        let mut encoded = Vec::new();
        let mut rec_start = begin_rec(out, SST);
        push_u32(out, self.total_refs);
        push_u32(out, self.entries.len() as u32);
        for (index, &s) in self.entries.iter().enumerate() {
            let formatting = self.formats.get(&(index as u32));
            let formats = formatting.map(|f| f.runs.as_ref()).unwrap_or_default();
            let phonetics = formatting.and_then(|f| f.phonetics.as_ref());
            let header_len = 3 + 2 * usize::from(!formats.is_empty()) + 4 * usize::from(phonetics.is_some());
            let wide = !s.is_ascii();
            let bytes = if wide {
                encoded.clear();
                encoded.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
                encoded.as_slice()
            } else {
                s.as_bytes()
            };
            let unit_bytes = if wide { 2 } else { 1 };
            // Keep normal strings in one record. For a long string, keep its
            // header and at least the first complete character together.
            let min_space = if header_len + bytes.len() <= MAX_BIFF_BODY {
                header_len + bytes.len()
            } else {
                header_len + if wide { 4 } else { 1 }
            };
            if out.len() - rec_start + min_space > MAX_BIFF_BODY {
                end_rec(out, rec_start);
                rec_start = begin_rec(out, CONTINUE);
            }
            entry_at(out.len(), rec_start - 4);
            push_u16(out, (bytes.len() / unit_bytes) as u16);
            out.push(u8::from(wide) | (u8::from(!formats.is_empty()) << 3) | (u8::from(phonetics.is_some()) << 2));
            if !formats.is_empty() {
                push_u16(out, formats.len() as u16);
            }
            if let Some(extension) = phonetics {
                push_u32(out, extension.len());
            }
            write_continued_chars(out, &mut rec_start, bytes, wide);
            // FormatRun is four bytes. Only a continuation within character
            // data gets a compression flag, never one inside the run array.
            for &(offset, font) in formats {
                if out.len() - rec_start + 4 > MAX_BIFF_BODY {
                    end_rec(out, rec_start);
                    rec_start = begin_rec(out, CONTINUE);
                }
                push_u16(out, offset);
                push_u16(out, font);
            }
            if let Some(extension) = phonetics {
                extension.write(out, &mut rec_start);
            }
        }
        end_rec(out, rec_start);
    }
}

const MAX_BIFF_BODY: usize = 8224;
/// MS-XLS §2.4.353 hard XF count ceiling (ROW.ixfe wraps at 4096; Excel caps at 4050).
const MAX_BIFF8_XFS: usize = 4050;

/// Some spreadsheet readers decode each CONTINUE separately. Keep both UTF-16
/// units of each supplementary character together in records that we emit.
fn write_continued_chars(out: &mut Vec<u8>, start: &mut usize, mut bytes: &[u8], wide: bool) {
    while !bytes.is_empty() {
        let capacity = MAX_BIFF_BODY - (out.len() - *start);
        let mut take = bytes.len().min(capacity);
        if wide {
            take -= take % 2;
            if take >= 2 && take < bytes.len() && (0xd8..=0xdb).contains(&bytes[take - 1]) {
                take -= 2;
            }
        }
        out.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if !bytes.is_empty() {
            end_rec(out, *start);
            *start = begin_rec(out, CONTINUE);
            out.push(u8::from(wide));
        }
    }
}

fn write_biff_string_rec(out: &mut Vec<u8>, sr: &[u8]) {
    if sr.len() <= MAX_BIFF_BODY {
        rec(out, STRING, sr);
        return;
    }
    let mut start = begin_rec(out, STRING);
    out.extend_from_slice(&sr[..3]);
    write_continued_chars(out, &mut start, &sr[3..], sr[2] & 1 != 0);
    end_rec(out, start);
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FontKey {
    name: String,
    size: u16,
    bold: bool,
    italic: bool,
    underline: u8,
    strikethrough: bool,
    vert_align: u8,
    color: u8,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct XfKey {
    font: u16,
    format: u16,
    halign: u8,
    valign: u8,
    rotation: u8,
    indent: u8,
    shrink_to_fit: bool,
    wrap: bool,
    borders: [u8; 4],
    border_colors: [u8; 4],
    // Down/up flags, BIFF8 line style and palette index.
    diagonal: (u8, u8, u8),
    // BIFF8 pattern code, foreground palette index, background palette index.
    fill: (u8, u8, u8),
    /// UI-15.2：XF 的保护位 bit0=locked（受保护表里未锁定的格子要能编辑）
    locked: bool,
    hidden: bool,
    /// MS-XLS §2.4.353 bit3 (`0x0008`, `f123Prefix` / `quotePrefix`)
    quote_prefix: bool,
}

fn push_formula_rec(
    out: &mut Vec<u8>,
    (row, col, xf): (u16, u16, u16),
    cached: &[u8; 8],
    rgce: &[u8],
    rgcb: &[u8],
) -> Result<()> {
    let head_len = 22usize
        .checked_add(rgce.len())
        .context("公式记号流长度溢出")?;
    anyhow::ensure!(
        head_len <= MAX_BIFF_BODY,
        "公式记号流长度（{} 字节）超出旧版 .xls 单条 FORMULA 记录上限 {} 字节，请简化公式或另存为 .xlsx",
        head_len,
        MAX_BIFF_BODY
    );
    let first_rgcb = rgcb.len().min(MAX_BIFF_BODY - head_len);
    let s = begin_rec(out, FORMULA);
    push_u16(out, row);
    push_u16(out, col);
    push_u16(out, xf);
    out.extend_from_slice(cached);
    push_u16(out, 0); // grbit
    push_u32(out, 0); // chn
    push_u16(out, rgce.len() as u16);
    out.extend_from_slice(rgce);
    out.extend_from_slice(&rgcb[..first_rgcb]);
    end_rec(out, s);
    for chunk in rgcb[first_rgcb..].chunks(MAX_BIFF_BODY) {
        rec(out, CONTINUE, chunk);
    }
    Ok(())
}

/// FORMULA 记录里的 8 字节缓存值（MS-XLS Xnum）；文本还要跟一条 STRING 记录。
///
/// 布局：非数值结果把 **num[6..8] 写成 0xFFFF**，num[0] = 类型（0 串/1 布尔/2 错误/3 空），
/// num[2] = 取值。不能把标号放在 num[0..2]：那样普通数值只要低 16 位是 0xFFFF
/// （1.0000000000145517 就是）就会被当成特殊值读坏。
fn cached_value(v: &Value) -> ([u8; 8], Option<Vec<u8>>) {
    let mut b = [0u8; 8];
    match v {
        Value::Number(n) => b.copy_from_slice(&n.to_le_bytes()),
        Value::Text(t) => {
            b[0] = 0; // 字符串：值在随后的 STRING 记录里
            b[6] = 0xFF;
            b[7] = 0xFF;
            let mut sb = Vec::new();
            sb.extend_from_slice(&unicode_str(t));
            return (b, Some(sb));
        }
        Value::Bool(x) => {
            b[0] = 1;
            b[2] = if *x { 1 } else { 0 };
            b[6] = 0xFF;
            b[7] = 0xFF;
        }
        Value::Error(e) => {
            b[0] = 2;
            b[2] = biff_error_code(*e);
            b[6] = 0xFF;
            b[7] = 0xFF;
        }
        Value::Empty => {
            b[0] = 3;
            b[6] = 0xFF;
            b[7] = 0xFF;
        }
    }
    (b, None)
}

/// BIFF8 的单元格错误码（与 OOXML 的 `t="e"` 文本一一对应）
fn biff_error_code(e: crate::formula::ErrKind) -> u8 {
    use crate::formula::ErrKind as K;
    match e {
        K::Null => 0x00,
        K::Div0 => 0x07,
        K::Value => 0x0F,
        K::Ref | K::Circular => 0x17,
        K::Name => 0x1D,
        K::Num => 0x24,
        K::Na => 0x2A,
        K::Spill | K::Calc | K::Field => 0x0F, // BIFF8 没有新错误类型，用 #VALUE! 兜底
    }
}

fn builtin_id(code: &str) -> Option<u16> {
    Some(match code {
        "" => 0,
        "0" => 1,
        "0.00" => 2,
        "#,##0" => 3,
        "#,##0.00" => 4,
        "0%" => 9,
        "0.00%" => 10,
        "0.00E+00" => 11,
        "mm-dd-yy" => 14,
        "d-mmm-yy" => 15,
        "h:mm" => 20,
        "h:mm:ss" => 21,
        "@" => 49,
        _ => return None,
    })
}

fn biff_border(style: u8) -> u8 {
    // 我们的 1 细 / 2 中 / 3 粗 / 4 双线 / 5 虚线 / 6 点线 → BIFF 码
    match style {
        1 => 1,
        2 => 2,
        3 => 5,
        4 => 6,
        5 => 3,
        6 => 4,
        7 | 12 | 13 => style,
        8 => 9,
        9 => 11,
        10 => 8,
        11 => 10,
        _ => 0,
    }
}

struct Tables {
    base_fonts: u16,
    base_xfs: u16,
    palette: Palette,
    fonts: FontRecords,
    font_ids: HashMap<FontKey, u16>,
    formats: Vec<(u16, String)>,
    format_ids: HashMap<String, u16>,
    xf_ids: HashMap<XfKey, u16>,
    xfs: Vec<XfKey>,
}

impl Tables {
    fn new() -> Self {
        let (base_fonts, base_xfs) = tpl_counts();
        Self {
            base_fonts,
            base_xfs,
            palette: Palette::new(),
            fonts: FontRecords::default(),
            font_ids: HashMap::new(),
            formats: Vec::new(),
            format_ids: HashMap::new(),
            xf_ids: HashMap::new(),
            xfs: Vec::new(),
        }
    }

    fn font(&mut self, st: &CellStyle, automatic_color: bool) -> u16 {
        let raw_name = if st.font.is_empty() { "宋体" } else { st.font.as_str() };
        let key = FontKey {
            name: truncate_utf16_boundary(raw_name, 31).to_string(),
            size: if st.size > 0.0 {
                (st.size * 20.0).round().clamp(20.0, 8191.0) as u16
            } else {
                220
            },
            bold: st.bold,
            italic: st.italic,
            strikethrough: st.strikethrough,
            vert_align: st.vert_align,
            underline: if st.underline {
                (if st.double_underline { 2 } else { 1 }) | (if st.accounting_underline { 0x20 } else { 0 })
            } else { 0 },
            color: if automatic_color { 0 } else { self.palette.index(st.color) },
        };
        if let Some(id) = self.font_ids.get(&key) {
            return *id;
        }
        let id = self.fonts.add(self.base_fonts, font_body(&key));
        self.font_ids.insert(key, id);
        id
    }

    fn rich_formats(
        &mut self,
        text: &str,
        runs: &[crate::richtext::RichRun],
        normal: &CellStyle,
        preserved: &[(u16,u16)],
    ) -> Result<Vec<(u16, u16)>> {
        let mut formats = Vec::new();
        let mut remaining = text;
        let mut preserved = preserved.iter().copied().peekable();
        let mut offset = 0u16;
        for run in runs.iter().filter(|r| !r.text.is_empty()) {
            remaining = remaining
                .strip_prefix(run.text.as_str())
                .context("富文本内容与单元格文本不一致")?;
            // Excel gives all leading, unformatted runs the cell XF. After the
            // first explicit format, omitted properties use the ordinary cell font.
            let plain = run.is_plain();
            let start = offset;
            offset += run.text.encode_utf16().count() as u16;
            if let Some(saved) = preserved.next_if(|(at,_)| *at == start) {
                formats.push(saved);
                continue;
            }
            if plain && formats.is_empty() {
                continue;
            }
            let mut style = normal.clone();
            if !plain {
                style.bold = run.bold;
                style.italic = run.italic;
                style.underline = run.underline;
                style.double_underline = false;
                style.accounting_underline = false;
                style.strikethrough = run.strikethrough;
                style.vert_align = run.vert_align;
                if let Some(rgb) = run.color {
                    style.color = rgb;
                }
                if let Some(size) = run.size {
                    style.size = size;
                }
                if let Some(name) = &run.font {
                    anyhow::ensure!(!name.is_empty(), "显式富文本字体名称不能为空");
                    style.font.clone_from(name);
                }
            }
            anyhow::ensure!(style.vert_align <= 2, "不支持的富文本上下标");
            anyhow::ensure!(style.font.encode_utf16().count() <= 31 && !style.font.contains(char::from(0)),
                "字体名称不能包含空字符或超过 31 个 UTF-16 码元");
            let size = if style.size == 0.0 && run.size.is_none() { 11.0 } else { style.size };
            let twips = (size * 20.0).round();
            anyhow::ensure!((20.0..=8191.0).contains(&twips) && twips / 20.0 == size,
                "富文本字号无法用 .xls 的 1/20 磅单位表示");
            // An explicit run without a color uses automatic (icv=0x7fff).
            let font = self.font(&style, !plain && run.color.is_none());
            anyhow::ensure!(font <= 1022, "工作簿超出 .xls 的字体索引上限 1022");
            formats.push((start, font));
        }
        anyhow::ensure!(remaining.is_empty(), "富文本内容与单元格文本不一致");
        anyhow::ensure!(preserved.next().is_none(), "源分段字体无法对应到当前文本");
        Ok(formats)
    }

    fn format(&mut self, code: &str) -> u16 {
        if let Some(id) = builtin_id(code) {
            return id;
        }
        if let Some(&id) = self.format_ids.get(code) {
            return id;
        }
        let id = 164 + self.formats.len() as u16;
        let owned = code.to_string();
        self.formats.push((id, owned.clone()));
        self.format_ids.insert(owned, id);
        id
    }

    fn xf_for_id(&mut self, styles: &crate::style::StyleTable, sid: u16) -> u16 {
        let st = styles.get(sid);
        let quote_prefix = styles.quote_of(sid);
        // Imported OOXML fills retain theme/index metadata in a parallel table.
        if styles.pattern_of(sid).is_some()
            && let Some(pattern) = styles.display_pattern_of(sid)
        {
            let kind = crate::style_ext::SimpleFillPattern::from_ooxml_name(&pattern.kind);
            if kind != 0 {
                return self.xf(
                    &CellStyle {
                        fill: pattern.bg,
                        fill_pattern: Some(crate::style_ext::SimpleFillPattern {
                            kind,
                            fg: pattern.fg.unwrap_or([0, 0, 0]),
                        }),
                        ..st.clone()
                    },
                    quote_prefix,
                );
            }
        }
        self.xf(st, quote_prefix)
    }

    fn xf(&mut self, st: &CellStyle, quote_prefix: bool) -> u16 {
        let font = self.font(st, false);
        let format = self.format(&st.format);
        let key = XfKey {
            font,
            format,
            halign: match st.halign { 4 => 6, 5 => 7, other => other },
            valign: st.valign,
            rotation: if st.vertical_text { 255 } else if st.rotation < 0 {
                (90 - st.rotation.clamp(-90, 0)) as u8
            } else { st.rotation.min(90) as u8 },
            indent: st.indent.min(15),
            shrink_to_fit: st.shrink_to_fit,
            wrap: st.wrap,
            borders: [
                biff_border(st.border[0].style),
                biff_border(st.border[1].style),
                biff_border(st.border[2].style),
                biff_border(st.border[3].style),
            ],
            border_colors: st.border.map(|edge| {
                if edge.style == 0 {
                    0x40
                } else {
                    self.palette.index(edge.color)
                }
            }),
            diagonal: st.diagonal.as_ref().map_or((0, 0, 0), |d| {
                (
                    u8::from(d.down) | (u8::from(d.up) << 1),
                    biff_border(crate::style::Border::from_ooxml_name(&d.style)),
                    self.palette.index(d.color),
                )
            }),
            fill: if let Some(fp) = st.fill_pattern.filter(|p| p.biff_fls() != 0) {
                (
                    fp.biff_fls(),
                    self.palette.index(fp.fg),
                    st.fill.map_or(0x41, |rgb| self.palette.index(rgb)),
                )
            } else if let Some(rgb) = st.fill {
                (1, self.palette.index(rgb), 0x41)
            } else {
                (0, 0x40, 0x41)
            },
            locked: st.locked,
            hidden: st.hidden,
            quote_prefix,
        };
        if let Some(id) = self.xf_ids.get(&key) {
            return *id;
        }
        let next = usize::from(self.base_xfs) + self.xfs.len();
        let id = u16::try_from(next).unwrap_or(u16::MAX);
        self.xfs.push(key.clone());
        self.xf_ids.insert(key, id);
        id
    }

}

fn font_body(f: &FontKey) -> Vec<u8> {
    const MAX_FONT_NAME_UTF16: usize = 31;
    let mut b = Vec::new();
    let height = f.size.clamp(20, 8191);
    b.extend_from_slice(&height.to_le_bytes());
    let flags = u16::from(f.bold) | (u16::from(f.italic) << 1)
        | (u16::from(f.underline != 0) << 2) | (u16::from(f.strikethrough) << 3);
    b.extend_from_slice(&w16(flags));
    b.extend_from_slice(&w16(if f.color == 0 { 0x7FFF } else { f.color as u16 })); // icv
    b.extend_from_slice(&w16(if f.bold { 700 } else { 400 }));
    b.extend_from_slice(&w16(u16::from(f.vert_align))); // sss
    b.push(f.underline); // uls
    b.push(crate::xls_style::FONT_FAMILY);
    b.push(crate::xls_style::FONT_CHARSET);
    b.push(0); // reserved
    let name = truncate_utf16_boundary(&f.name, MAX_FONT_NAME_UTF16);
    let units: Vec<u16> = name.encode_utf16().collect();
    b.push(units.len() as u8);
    b.push(1); // UTF-16
    for u in units {
        b.extend_from_slice(&u.to_le_bytes());
    }
    b
}

fn rec_body(typ: u16, body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    rec(&mut out, typ, &body);
    out
}

fn xf_record_abs(x: &XfKey, _base: u16) -> Vec<u8> {
    xf_record(x)
}

fn xf_record(x: &XfKey) -> Vec<u8> {
    let mut b = vec![0u8; 20];
    b[0..2].copy_from_slice(&x.font.to_le_bytes());
    b[2..4].copy_from_slice(&x.format.to_le_bytes());
    let prot = u16::from(x.locked)
        | (u16::from(x.hidden) << 1)
        | (u16::from(x.quote_prefix) << 3);
    b[4..6].copy_from_slice(&w16(prot));
    let vertical = match x.valign { 1 => 0, 2 => 1, _ => 2 };
    b[6] = (x.halign & 7) | (u8::from(x.wrap) << 3) | (vertical << 4);
    b[7] = x.rotation;
    b[8] = x.indent | (u8::from(x.shrink_to_fit) << 4);
    let (fls, fore, back) = x.fill;
    let has_align = x.halign != 0
        || x.valign != 0
        || x.wrap
        || x.rotation != 0
        || x.indent != 0
        || x.shrink_to_fit;
    let has_border = x.borders.iter().any(|&s| s != 0) || (x.diagonal.0 != 0 && x.diagonal.1 != 0);
    b[9] = 0x04
        | 0x08
        | (u8::from(has_align) << 4)
        | (u8::from(has_border) << 5)
        | (u8::from(fls != 0) << 6)
        | (u8::from(!x.locked || x.hidden || x.quote_prefix) << 7);
    let [left, right, top, bottom] = x.borders.map(u32::from);
    let [lc, rc, tc, bc] = x.border_colors.map(u32::from);
    let (flags, diag, dc) = x.diagonal;
    let edges = left
        | (right << 4)
        | (top << 8)
        | (bottom << 12)
        | (lc << 16)
        | (rc << 23)
        | (u32::from(flags) << 30);
    let border_fill = tc
        | (bc << 7)
        | (u32::from(dc) << 14)
        | (u32::from(diag) << 21)
        | (u32::from(fls) << 26);
    b[10..14].copy_from_slice(&edges.to_le_bytes());
    b[14..18].copy_from_slice(&border_fill.to_le_bytes());
    let fill_colors = u16::from(fore) | (u16::from(back) << 7);
    b[18..20].copy_from_slice(&fill_colors.to_le_bytes());
    rec_body(XF, b)
}

struct ColFormulaTemplate {
    base_text: String,
    base_rgce: Vec<u8>,
    rel_rows: Vec<crate::xls_formula::RelRowSlot>,
}

/// BIFF8 uses a signed 16-bit iteration limit and a finite, nonnegative delta.
#[derive(Clone, Copy)]
struct BiffCalculation {
    manual: bool,
    iterate: bool,
    count: u16,
    delta: f64,
}

impl From<&CalcSettings> for BiffCalculation {
    fn from(calc: &CalcSettings) -> Self {
        Self {
            manual: calc.calc_manual,
            iterate: calc.calc_iterate,
            count: calc.calc_max_iterations.clamp(1, 32_767) as u16,
            delta: if calc.calc_max_change.is_finite() { calc.calc_max_change.max(0.0) } else { 0.001 },
        }
    }
}

// A mode alone describes the default, non-iterating sheet.
impl From<bool> for BiffCalculation {
    fn from(manual: bool) -> Self {
        Self { manual, iterate: false, count: 100, delta: 0.001 }
    }
}

fn sheet_stream(
    sheet: &Sheet,
    sheet_index: usize,
    is_active_sheet: bool,
    all_sheets: &[String],
    externs: &mut crate::xls_formula::Externs,
    names: &mut crate::xls_formula::NameSpace,
    books: &[crate::xls_formula::BookSheets],
    style_table: &crate::style::StyleTable,
    tables: &mut Tables,
    styles_cache: &mut Vec<u16>,
    sst: &XlsSst<'_>,
    note_drawings: &notes::NoteDrawings,
    calc: impl Into<BiffCalculation>,
    next_table_id: &mut u32,
    seen_table_names: &mut std::collections::HashSet<String>,
    array_cells: &HashMap<(u32, u32), crate::xls_array::ArrayCell>,
) -> Result<Vec<u8>> {
    let mut cf_tail = Vec::new();
    if !sheet.cf.blocks.is_empty() {
        let mut compiler = crate::xls_formula::Compiler {
            sheets: all_sheets,
            cur_sheet: sheet_index,
            externs,
            names,
            books,
            extra: Vec::new(),
        };
        let mut palette_idx = |rgb: [u8; 3]| tables.palette.index(rgb);
        crate::xls_cf::encode_sheet_cf_supported(
            sheet,
            &mut compiler,
            &mut palette_idx,
            &mut |id, body| {
                rec(&mut cf_tail, id, body);
            },
        )?;
    }
    let table_tail = if !sheet.tables.is_empty() {
        crate::xls_table::encode_sheet_tables_supported(sheet, next_table_id, seen_table_names)?
    } else {
        Vec::new()
    };
    let can_parallel_bands = !sheet.has_formulas() && (sheet.len() + sheet.styles.len()) >= 16_384;
    if can_parallel_bands {
        let mut ensure_sid = |sid: u16| {
            let index = usize::from(sid);
            if index >= styles_cache.len() {
                styles_cache.resize(index + 1, u16::MAX);
            }
            if styles_cache[index] == u16::MAX {
                styles_cache[index] = tables.xf_for_id(style_table, sid);
            }
        };
        ensure_sid(0);
        for sid in sheet.col_styles.span_style_ids() {
            ensure_sid(sid);
        }
        for sid in sheet.row_styles.span_style_ids() {
            ensure_sid(sid);
        }
        sheet
            .styles
            .visit_column_style_runs(|_, _, _, sid| ensure_sid(sid));
        let ro_cache: &[u16] = styles_cache.as_slice();
        let mut cell_xf = |sid: u16| -> u16 {
            ro_cache
                .get(usize::from(sid))
                .copied()
                .filter(|&v| v != u16::MAX)
                .unwrap_or(0x0F)
        };
        return sheet_stream_with_xf(
            sheet,
            sheet_index,
            is_active_sheet,
            all_sheets,
            Some((externs, names)),
            books,
            &mut cell_xf,
            Some(ro_cache),
            sst,
            note_drawings,
            calc,
            &cf_tail,
            &table_tail,
            array_cells,
        );
    }

    let mut cell_xf = |sid: u16| {
        let index = usize::from(sid);
        if index >= styles_cache.len() {
            styles_cache.resize(index + 1, u16::MAX);
        }
        if styles_cache[index] == u16::MAX {
            styles_cache[index] = tables.xf_for_id(style_table, sid);
        }
        styles_cache[index]
    };
    sheet_stream_with_xf(
        sheet,
        sheet_index,
        is_active_sheet,
        all_sheets,
        Some((externs, names)),
        books,
        &mut cell_xf,
        None,
        sst,
        note_drawings,
        calc,
        &cf_tail,
        &table_tail,
        array_cells,
    )
}

#[inline]
fn style_column_get(sc: &crate::store::StyleColumn, ro: u32) -> Option<u16> {
    match sc {
        crate::store::StyleColumn::Uniform(id) => Some(*id),
        crate::store::StyleColumn::Sparse { rows, ids } => {
            let word = (ro / 64) as usize;
            let bit = 1u64 << (ro % 64);
            if (rows[word] & bit) == 0 {
                return None;
            }
            let rank = rows[..word].iter().map(|w| w.count_ones()).sum::<u32>()
                + (rows[word] & (bit - 1)).count_ones();
            ids.get(rank as usize).copied()
        }
    }
}

/// Give the incremental BIFF8 writer the same BOF, calculation and page records
/// as a fresh workbook. The row-block writer fills INDEX and DIMENSIONS.
pub(crate) fn added_worksheet_shell(sheet: &Sheet, calc: &CalcSettings) -> Result<Vec<u8>> {
    let mut out = sheet_header(sheet, calc.into(), 512, true)?;
    write_default_row_height(&mut out, sheet, false);
    rec(&mut out, DIMENSIONS, &[0; 14]);
    write_window2(&mut out, false, false, sheet);
    for (&(r, c), link) in sheet.hyperlinks.iter() {
        let (body, tip_opt) = crate::xls_hyperlink::encode_biff8_pair(r, c, link)
            .context("新增工作表的超链接无法写入 .xls，请另存为 .xlsx")?;
        rec(&mut out, 0x01b8, &body);
        if let Some(tip) = tip_opt {
            rec(&mut out, 0x0800, &tip);
        }
    }
    rec(&mut out, EOF, &[]);
    Ok(out)
}

fn write_default_row_height(out: &mut Vec<u8>, sheet: &Sheet, default_hidden: bool) {
    if default_hidden || (sheet.rows.default_size() - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
        let def_twips = (sheet.rows.default_size() * 15.0).round().clamp(20.0, 8190.0) as u16;
        let mut drh = [0u8; 4];
        drh[0] = 1 | (u8::from(default_hidden) << 1); // fUnsynced, fDyZero
        drh[2..4].copy_from_slice(&def_twips.to_le_bytes());
        rec(out, crate::xls_layout::DEFAULTROWHEIGHT, &drh);
    }
}

fn write_window2(
    out: &mut Vec<u8>,
    selected: bool,
    frozen: bool,
    sheet: &Sheet,
) {
    let mut flags = 0x0030u16;
    if sheet.outline_symbols {
        flags |= crate::xls_layout::SHOW_OUTLINE;
    }
    if sheet.show_gridlines {
        flags |= 0x0002;
    }
    if sheet.show_headings {
        flags |= 0x0004;
    }
    if frozen {
        flags |= 0x0108;
    }
    if selected {
        flags |= 0x0600;
    }
    let mut window = [0u8; 18];
    window[..2].copy_from_slice(&flags.to_le_bytes());
    window[6] = 0x40;
    rec(out, crate::xls_layout::WINDOW2, &window);
}

fn sheet_header(sheet: &Sheet, calc: BiffCalculation, capacity: usize, indexed: bool) -> Result<Vec<u8>> {
    crate::xls_layout::check_print_text("页眉", &sheet.page.header)?;
    crate::xls_layout::check_print_text("页脚", &sheet.page.footer)?;
    crate::xls_layout::check_first_page_number(sheet.page.first_page_number)?;
    let mut out = Vec::with_capacity(capacity);
    {
        let s = begin_rec(&mut out, BOF);
        push_u16(&mut out, 0x0600);
        push_u16(&mut out, 0x0010); // 工作表
        push_u16(&mut out, 0x0DBB);
        push_u16(&mut out, 0x07CC);
        push_u32(&mut out, 0);
        // BOF.verLowestBiff = BIFF8. Excel rejects a sheet containing SxView
        // if the minimum reader version is left at zero.
        push_u32(&mut out, 6);
        end_rec(&mut out, s);
    }
    if indexed {
        rec(&mut out, crate::biff8_reloc::INDEX, &[0; 16]);
    }
    // Excel 16 的实际行为：CALCMODE 放在工作表 BOF 之后才生效；放在全局流里
    // Excel/WPS 都按自动计算打开（缓存值虽在，模式提示错误）。0=手动，1=自动。
    // 迭代次数、开关和最大误差同样只认这里的记录。
    rec(&mut out, CALCMODE, &w16(u16::from(!calc.manual)));
    rec(&mut out, CALCCOUNT, &w16(calc.count));
    rec(&mut out, CALCITER, &w16(u16::from(calc.iterate)));
    rec(&mut out, CALCDELTA, &calc.delta.to_le_bytes());

    // 页面设置与打印选项（MS-XLS 标准工作表记录顺序，位于 CALCMODE 之后、DIMENSIONS 之前）
    {
        let page = &sheet.page;
        rec(&mut out, crate::xls_layout::PRINTHEADERS, &w16(u16::from(page.headings)));
        rec(&mut out, crate::xls_layout::PRINTGRIDLINES, &w16(u16::from(page.gridlines)));
        if !sheet.row_levels.is_empty() || !sheet.col_levels.is_empty() {
            rec(&mut out, crate::xls_layout::GUTS, &crate::xls_layout::outline_gutters(sheet));
        }
        let wsbool: u16 = 0x0401
            | (u16::from(sheet.outline_summary_below) << 6)
            | (u16::from(sheet.outline_summary_right) << 7)
            | (u16::from(page.fit_to_page) << 8);
        rec(&mut out, crate::xls_layout::WSBOOL, &w16(wsbool));

        let mut row_breaks: Vec<u16> = page
            .row_breaks
            .iter()
            .copied()
            .filter(|&r| (1..=65535).contains(&r))
            .map(|r| r as u16)
            .collect();
        row_breaks.sort_unstable();
        row_breaks.dedup();
        for chunk in row_breaks.chunks(1023) {
            let s = begin_rec(&mut out, crate::xls_layout::HORIZONTALPAGEBREAKS);
            push_u16(&mut out, chunk.len() as u16);
            for &row in chunk {
                push_u16(&mut out, row);
                push_u16(&mut out, 0);
                push_u16(&mut out, 255);
            }
            end_rec(&mut out, s);
        }

        let mut col_breaks: Vec<u16> = page
            .col_breaks
            .iter()
            .copied()
            .filter(|&c| (1..=255).contains(&c))
            .map(|c| c as u16)
            .collect();
        col_breaks.sort_unstable();
        col_breaks.dedup();
        for chunk in col_breaks.chunks(1023) {
            let s = begin_rec(&mut out, crate::xls_layout::VERTICALPAGEBREAKS);
            push_u16(&mut out, chunk.len() as u16);
            for &col in chunk {
                push_u16(&mut out, col);
                push_u16(&mut out, 0);
                push_u16(&mut out, 65535);
            }
            end_rec(&mut out, s);
        }

        if !page.header.is_empty() {
            let mut body = Vec::new();
            push_unicode_str_capped(&mut body, &page.header, crate::xls_layout::MAX_HEADER_FOOTER_UTF16);
            rec(&mut out, crate::xls_layout::HEADER, &body);
        }
        if !page.footer.is_empty() {
            let mut body = Vec::new();
            push_unicode_str_capped(&mut body, &page.footer, crate::xls_layout::MAX_HEADER_FOOTER_UTF16);
            rec(&mut out, crate::xls_layout::FOOTER, &body);
        }
        rec(&mut out, crate::xls_layout::HCENTER, &w16(u16::from(page.center_h)));
        rec(&mut out, crate::xls_layout::VCENTER, &w16(u16::from(page.center_v)));
        rec(&mut out, crate::xls_layout::LEFTMARGIN, &f64::from(page.margins[0]).to_le_bytes());
        rec(&mut out, crate::xls_layout::RIGHTMARGIN, &f64::from(page.margins[1]).to_le_bytes());
        rec(&mut out, crate::xls_layout::TOPMARGIN, &f64::from(page.margins[2]).to_le_bytes());
        rec(&mut out, crate::xls_layout::BOTTOMMARGIN, &f64::from(page.margins[3]).to_le_bytes());
        {
            let s = begin_rec(&mut out, crate::xls_layout::SETUP);
            let mut grbit = 0u16;
            if page.page_order_over_then_down {
                grbit |= 0x0001;
            }
            // MS-XLS §2.4.254: bit 1 (`fLandscape`) = 1 表示纵向，0 表示横向。
            if !page.landscape {
                grbit |= 0x0002;
            }
            if page.black_and_white {
                grbit |= 0x0008;
            }
            if page.draft {
                grbit |= 0x0010;
            }
            match page.print_comments {
                1 => grbit |= 0x0020 | 0x0200,
                2 => grbit |= 0x0020,
                _ => {}
            }
            let page_start = match page.first_page_number {
                Some(n) => {
                    grbit |= 0x0080;
                    u16::try_from(n).context("起始页码超出 BIFF8 范围，请另存为 .xlsx")?
                }
                None => 1,
            };
            grbit |= u16::from(page.print_errors & 0x03) << 10;
            push_u16(&mut out, page.paper);
            push_u16(&mut out, page.scale.clamp(10, 400));
            push_u16(&mut out, page_start);
            push_u16(&mut out, page.fit_width);
            push_u16(&mut out, page.fit_height);
            push_u16(&mut out, grbit);
            push_u16(&mut out, 600); // iRes
            push_u16(&mut out, 600); // iVRes
            out.extend_from_slice(&f64::from(page.margins[4]).to_le_bytes());
            out.extend_from_slice(&f64::from(page.margins[5]).to_le_bytes());
            push_u16(&mut out, 1); // iCopies
            end_rec(&mut out, s);
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn sheet_stream_with_xf(
    sheet: &Sheet,
    sheet_index: usize,
    is_active_sheet: bool,
    all_sheets: &[String],
    mut formula_env: Option<(&mut crate::xls_formula::Externs, &mut crate::xls_formula::NameSpace)>,
    books: &[crate::xls_formula::BookSheets],
    cell_xf: &mut dyn FnMut(u16) -> u16,
    ro_xf_table: Option<&[u16]>,
    sst: &XlsSst<'_>,
    note_drawings: &notes::NoteDrawings,
    calc: impl Into<BiffCalculation>,
    cf_tail: &[u8],
    table_tail: &[u8],
    array_cells: &HashMap<(u32, u32), crate::xls_array::ArrayCell>,
) -> Result<Vec<u8>> {
    let use_parallel_bands = !sheet.has_formulas()
        && ro_xf_table.is_some()
        && (sheet.len() + sheet.styles.len()) >= 16_384;
    // Avoid pre-allocating a full-size `out` buffer before parallel band chunks exist (cuts peak 2× RAM).
    let capacity = if use_parallel_bands {
        4096
    } else {
        256 + sheet.len().saturating_mul(14)
    };
    let mut out = sheet_header(sheet, calc.into(), capacity, false)?;
    // AutoFilter (FILTERMODE / AUTOFILTERINFO / AUTOFILTER) placed before DIMENSIONS.
    crate::xls_autofilter::encode_sheet_autofilter(sheet, &mut |id, body| rec(&mut out, id, body));

    let (mut rmax, mut cmax) = sheet
        .used_bounds()
        .map(|(_, _, r2, c2)| (r2, c2))
        .unwrap_or((0, 0));
    if let Some((row, col)) = sheet.styles.max_coords() {
        rmax = rmax.max(row);
        cmax = cmax.max(col);
    }
    for (row, _) in sheet.rows.custom_pairs() {
        rmax = rmax.max(row);
    }
    for &row in sheet.row_styles.keys() {
        rmax = rmax.max(row);
    }
    rmax = rmax.max(sheet.row_levels.keys().copied().max().unwrap_or(0));
    cmax = cmax.max(sheet.col_levels.keys().copied().max().unwrap_or(0));
    if let Some(&(_, r)) = sheet.hidden_rows_user.intervals().last() {
        rmax = rmax.max(r);
    }
    if let Some(&(_, r)) = sheet.hidden_rows.intervals().last() {
        rmax = rmax.max(r);
    }
    for &(_, _, r2, c2) in &sheet.merges {
        rmax = rmax.max(r2);
        cmax = cmax.max(c2);
    }
    for pos in sheet.notes.keys() {
        rmax = rmax.max(pos.row);
        cmax = cmax.max(pos.col);
    }
    for &(r, c) in sheet.hyperlinks.keys() {
        if r <= u16::MAX as u32 && c <= u8::MAX as u32 {
            rmax = rmax.max(r);
            cmax = cmax.max(c);
        }
    }
    for table in &sheet.tables {
        if table.range.2 <= u16::MAX as u32 && table.range.3 <= u8::MAX as u32 {
            rmax = rmax.max(table.range.2);
            cmax = cmax.max(table.range.3);
        }
    }
    rmax = rmax.min(u16::MAX as u32);
    cmax = cmax.min(u8::MAX as u32);
    if (sheet.cols.default_size() - crate::layout::DEFAULT_COL_W).abs() > 0.5 {
        let chars = ((sheet.cols.default_size() - 5.0) / 8.0).max(0.0);
        let width = (chars * 256.0).round().clamp(1., 65535.) as u16;
        rec(&mut out, crate::xls_layout::STANDARDWIDTH, &width.to_le_bytes());
    }
    let default_hidden = sheet.hidden_rows_user.len() > 32_768;
    write_default_row_height(&mut out, sheet, default_hidden);
    {
        let s = begin_rec(&mut out, DIMENSIONS);
        push_u32(&mut out, 0);
        push_u32(&mut out, rmax + 1);
        push_u16(&mut out, 0);
        push_u16(&mut out, (cmax + 1) as u16);
        push_u16(&mut out, 0);
        end_rec(&mut out, s);
    }

    // 列宽
    let mut widths: BTreeMap<_, _> = sheet.cols.custom_pairs().into_iter().collect();
    for &col in sheet.hidden_cols.iter().chain(sheet.col_styles.keys()).chain(sheet.col_levels.keys()) {
        widths.entry(col).or_insert_with(|| sheet.cols.size(col));
    }
    for (c, w) in widths {
        let s = begin_rec(&mut out, COLINFO);
        push_u16(&mut out, c as u16);
        push_u16(&mut out, c as u16);
        // 像素 → 字符数（内部 px 含 5px 内边距：BIFF 只存字符数）
        let chars = ((w - 5.0) / 8.0).max(0.0);
        let custom = sheet.cols.custom_size_at(c).is_some() || w != crate::layout::DEFAULT_COL_W;
        push_u16(&mut out, if custom {
            (chars * 256.0).round().min(65535.0) as u16
        } else {
            crate::xls_layout::DEFAULT_COLDX
        });
        push_u16(&mut out, sheet.col_styles.get(&c).copied().map(&mut *cell_xf).unwrap_or(0x0F));
        let user_set = if custom { crate::xls_layout::COL_USER_SET } else { 0 };
        let level = u16::from(sheet.col_levels.get(&c).copied().unwrap_or(0));
        push_u16(&mut out, u16::from(sheet.hidden_cols.contains(&c)) | user_set | (level << 8));
        push_u16(&mut out, 0);
        end_rec(&mut out, s);
    }

    // 行高
    let mut heights: BTreeMap<_, _> = sheet.rows.custom_pairs().into_iter().collect();
    // 默认隐藏时仅列举可见例外，避免生成整表 65536 条 ROW。
    let visible;
    let exceptions = if default_hidden {
        let mut rows = crate::layout::HiddenIndices::from_intervals([(0, u16::MAX as u32)]);
        for &(lo, hi) in sheet.hidden_rows_user.intervals() {
            rows.remove_range(lo, hi);
        }
        visible = rows;
        &visible
    } else {
        &sheet.hidden_rows_user
    };
    for &row in exceptions.iter().chain(sheet.hidden_rows.iter())
        .chain(sheet.row_styles.keys()).chain(sheet.row_levels.keys())
    {
        heights.entry(row).or_insert_with(|| sheet.rows.size(row));
    }
    for (r, h) in heights {
        let s = begin_rec(&mut out, ROW);
        push_u16(&mut out, r as u16);
        push_u16(&mut out, 0);
        push_u16(&mut out, (cmax + 1) as u16);
        let is_custom = sheet.rows.custom_size_at(r).is_some();
        let is_auto = sheet.auto_row_heights.contains(&r);
        let f_unsynced = is_custom && !is_auto;
        let mut twips = (h * 15.0).round().clamp(0.0, 32767.0) as u16; // px → twips (px*15 = pt*20)
        if is_custom && is_auto && twips == 0x00FF {
            twips = 0x0100;
        }
        let miy_rw = if is_custom { twips } else { 0x8000 | (twips & 0x7FFF) };
        push_u16(&mut out, miy_rw);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        let hidden = sheet.hidden_rows_user.contains(&r) || sheet.hidden_rows.contains(&r);
        let style = sheet.row_styles.get(&r).copied();
        push_u16(
            &mut out,
            0x0100
                | u16::from(sheet.row_levels.get(&r).copied().unwrap_or(0))
                | (u16::from(f_unsynced) << 6)
                | (u16::from(hidden) << 5)
                | (u16::from(style.is_some()) << 7),
        );
        push_u16(&mut out, style.map(&mut *cell_xf).unwrap_or(0x0F));
        end_rec(&mut out, s);
    }

    // 直接流式遍历 Store（严格按 (row, col) 升序并附带显式样式，零 600k Vec 分配/排序，
    // 同行连续 RK 自动合并为 MULRK，同列行偏移公式零 AST 解析复用已编译 RPN）
    let mut tokens_buf: Vec<u8> = Vec::with_capacity(64);
    let mut extra_buf: Vec<u8> = Vec::new();
    let mut col_formula_cache: Vec<Option<ColFormulaTemplate>> = Vec::new();
    let mut mulrk_run: Vec<(u16, u32)> = Vec::with_capacity(64);
    let mut mulrk_row = 0u32;
    let mut mulrk_start_col = 0u32;
    let mut mulrk_next_col = 0u32;
    let has_axis_styles = !sheet.row_styles.is_empty() || !sheet.col_styles.is_empty();

    let flush_mulrk = |out: &mut Vec<u8>,
                       run: &mut Vec<(u16, u32)>,
                       row: u32,
                       start_col: u32| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            let (xf, rk) = run[0];
            let s = begin_rec(out, RK);
            push_u16(out, row as u16);
            push_u16(out, start_col as u16);
            push_u16(out, xf);
            push_u32(out, rk);
            end_rec(out, s);
        } else {
            let last_col = start_col + (run.len() as u32) - 1;
            let s = begin_rec(out, MULRK);
            push_u16(out, row as u16);
            push_u16(out, start_col as u16);
            for &(xf, rk) in run.iter() {
                push_u16(out, xf);
                push_u32(out, rk);
            }
            push_u16(out, last_col as u16);
            end_rec(out, s);
        }
        run.clear();
    };

    if use_parallel_bands && let Some(xf_table) = ro_xf_table {
        let ro_xf = |sid: u16| -> u16 {
            xf_table
                .get(usize::from(sid))
                .copied()
                .filter(|&v| v != u16::MAX)
                .unwrap_or(0x0F)
        };
        let default_xf = ro_xf(0);
        let emit_cell_view = |local: &mut Vec<u8>,
                              run: &mut Vec<(u16, u32)>,
                              run_row: &mut u32,
                              run_start_col: &mut u32,
                              run_next_col: &mut u32,
                              r: u32,
                              c: u32,
                              xf: u16,
                              view: crate::store::CellView<'_>| {
            match view {
                crate::store::CellView::Number(n)
                | crate::store::CellView::Shared {
                    value: crate::store::SharedCellValue::Number(n),
                    ..
                } => {
                    if let Some(rk) = encode_rk(n) {
                        if !run.is_empty() && (r != *run_row || c != *run_next_col) {
                            flush_mulrk(local, run, *run_row, *run_start_col);
                        }
                        if run.is_empty() {
                            *run_row = r;
                            *run_start_col = c;
                        }
                        run.push((xf, rk));
                        *run_next_col = c + 1;
                    } else {
                        flush_mulrk(local, run, *run_row, *run_start_col);
                        let s = begin_rec(local, NUMBER);
                        push_u16(local, r as u16);
                        push_u16(local, c as u16);
                        push_u16(local, xf);
                        local.extend_from_slice(&n.to_le_bytes());
                        end_rec(local, s);
                    }
                }
                crate::store::CellView::Shared {
                    value: crate::store::SharedCellValue::Empty,
                    ..
                } => {}
                crate::store::CellView::Value(val)
                | crate::store::CellView::Cell(crate::Cell { value: val, .. })
                | crate::store::CellView::Shared {
                    value: crate::store::SharedCellValue::Value(val),
                    ..
                } => match val {
                    Value::Number(n) => {
                        if let Some(rk) = encode_rk(*n) {
                            if !run.is_empty() && (r != *run_row || c != *run_next_col) {
                                flush_mulrk(local, run, *run_row, *run_start_col);
                            }
                            if run.is_empty() {
                                *run_row = r;
                                *run_start_col = c;
                            }
                            run.push((xf, rk));
                            *run_next_col = c + 1;
                        } else {
                            flush_mulrk(local, run, *run_row, *run_start_col);
                            let s = begin_rec(local, NUMBER);
                            push_u16(local, r as u16);
                            push_u16(local, c as u16);
                            push_u16(local, xf);
                            local.extend_from_slice(&n.to_le_bytes());
                            end_rec(local, s);
                        }
                    }
                    Value::Text(t) => {
                        flush_mulrk(local, run, *run_row, *run_start_col);
                        if let Some(sst_idx) = sst.get(sheet_index, r, c, t) {
                            let s = begin_rec(local, LABELSST);
                            push_u16(local, r as u16);
                            push_u16(local, c as u16);
                            push_u16(local, xf);
                            push_u32(local, sst_idx);
                            end_rec(local, s);
                        } else {
                            let s = begin_rec(local, LABEL);
                            push_u16(local, r as u16);
                            push_u16(local, c as u16);
                            push_u16(local, xf);
                            push_unicode_str(local, t);
                            end_rec(local, s);
                        }
                    }
                    Value::Bool(v) => {
                        flush_mulrk(local, run, *run_row, *run_start_col);
                        let s = begin_rec(local, BOOLERR);
                        push_u16(local, r as u16);
                        push_u16(local, c as u16);
                        push_u16(local, xf);
                        local.push(if *v { 1 } else { 0 });
                        local.push(0);
                        end_rec(local, s);
                    }
                    Value::Error(e) => {
                        flush_mulrk(local, run, *run_row, *run_start_col);
                        let s = begin_rec(local, BOOLERR);
                        push_u16(local, r as u16);
                        push_u16(local, c as u16);
                        push_u16(local, xf);
                        local.push(biff_error_code(*e));
                        local.push(1);
                        end_rec(local, s);
                    }
                    Value::Empty => {}
                },
            }
        };

        let workers = crate::formula::pool::max_workers().min(8).max(1);
        if sheet.styles.is_empty() && !has_axis_styles {
            let pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> =
                sheet.cells().iter_pages().collect();
            let band_pages = (pages.len() / workers).max(8);
            let bands: Vec<&[(u32, &std::sync::Arc<crate::store::Page>)]> =
                pages.chunks(band_pages).collect();
            let emit_unstyled_band =
                |band: &[(u32, &std::sync::Arc<crate::store::Page>)], local: &mut Vec<u8>| {
                    let mut run: Vec<(u16, u32)> = Vec::with_capacity(64);
                    let mut run_row = 0u32;
                    let mut run_start_col = 0u32;
                    let mut run_next_col = 0u32;
                    let mut cols: Vec<(u32, &crate::store::ColSlab)> = Vec::new();
                    for &(pi, page) in band {
                        let base_row = pi * crate::store::PAGE_ROWS;
                        cols.clear();
                        for (c, slab) in page.cols.iter_entries() {
                            cols.push((c, slab.as_ref()));
                        }
                        if cols.is_empty() {
                            continue;
                        }
                        for (w_idx, &word_mask) in page.row_mask.iter().enumerate() {
                            let mut bits = word_mask;
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w_idx as u32) * 64 + tz;
                                let r = base_row + ro;
                                for &(c, slab) in &cols {
                                    let Some(view) = slab.get_view(ro) else {
                                        continue;
                                    };
                                    emit_cell_view(
                                        local,
                                        &mut run,
                                        &mut run_row,
                                        &mut run_start_col,
                                        &mut run_next_col,
                                        r,
                                        c,
                                        default_xf,
                                        view,
                                    );
                                }
                            }
                        }
                    }
                    flush_mulrk(local, &mut run, run_row, run_start_col);
                };
            if bands.len() >= 2 {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let slots: Vec<std::sync::Mutex<Option<Vec<u8>>>> = (0..bands.len())
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                crate::formula::pool::run_parallel(bands.len().min(workers), |_| loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= bands.len() {
                        break;
                    }
                    let mut buf = Vec::with_capacity(bands[idx].len().saturating_mul(2048));
                    emit_unstyled_band(bands[idx], &mut buf);
                    *slots[idx].lock().unwrap() = Some(buf);
                });
                let chunks: Vec<Vec<u8>> = slots
                    .into_iter()
                    .map(|s| s.into_inner().unwrap().unwrap_or_default())
                    .collect();
                let total: usize = chunks.iter().map(Vec::len).sum();
                out.reserve_exact(total + 512);
                for chunk in chunks {
                    out.extend_from_slice(&chunk);
                }
            } else if let Some(&band) = bands.first() {
                out.reserve_exact(sheet.len().saturating_mul(14));
                emit_unstyled_band(band, &mut out);
            }
        } else {
            // Parallel banding for styled sheets (explicit cell styles, row_styles, col_styles, and styled BLANKs).
            let mut all_pages: Vec<u32> = sheet
                .cells()
                .iter_pages()
                .map(|(p, _)| p)
                .chain(sheet.styles.iter_pages().map(|(p, _)| p))
                .collect();
            all_pages.sort_unstable();
            all_pages.dedup();
            let band_pages = (all_pages.len() / workers).max(8);
            let bands: Vec<&[u32]> = all_pages.chunks(band_pages).collect();
            let has_row_styles = !sheet.row_styles.is_empty();
            let has_col_styles = !sheet.col_styles.is_empty();

            let emit_styled_band = |band: &[u32], local: &mut Vec<u8>| {
                let mut run: Vec<(u16, u32)> = Vec::with_capacity(64);
                let mut run_row = 0u32;
                let mut run_start_col = 0u32;
                let mut run_next_col = 0u32;
                let mut merged_cols: Vec<u32> = Vec::new();
                let mut col_views: Vec<(
                    u32,
                    Option<&crate::store::ColSlab>,
                    Option<&crate::store::StyleColumn>,
                    Option<u16>,
                )> = Vec::new();
                for &pi in band {
                    let base_row = pi * crate::store::PAGE_ROWS;
                    let page = sheet.cells().page(pi);
                    let style_page = sheet.styles.page(pi);
                    merged_cols.clear();
                    if let Some(p) = page {
                        merged_cols.extend(p.iter_nonempty_cols(0, u32::MAX));
                    }
                    if let Some(sp) = style_page {
                        merged_cols.extend(sp.iter_nonempty_cols(0, u32::MAX));
                    }
                    if merged_cols.is_empty() {
                        continue;
                    }
                    merged_cols.sort_unstable();
                    merged_cols.dedup();
                    let mut row_words = page.map_or([0u64; 4], |p| p.row_mask);
                    col_views.clear();
                    for &c in &merged_cols {
                        let slab = page.and_then(|p| p.cols.get(c)).map(std::sync::Arc::as_ref);
                        let sc = style_page
                            .and_then(|sp| sp.get_col(c))
                            .map(std::sync::Arc::as_ref);
                        if let Some(sc) = sc {
                            match sc {
                                crate::store::StyleColumn::Uniform(_) => row_words = [u64::MAX; 4],
                                crate::store::StyleColumn::Sparse { rows, .. } => {
                                    for w in 0..4 {
                                        row_words[w] |= rows[w];
                                    }
                                }
                            }
                        }
                        let col_xf = if has_col_styles {
                            sheet.col_styles.get(&c).copied().map(ro_xf)
                        } else {
                            None
                        };
                        col_views.push((c, slab, sc, col_xf));
                    }
                    for (w_idx, &word_mask) in row_words.iter().enumerate() {
                        let mut bits = word_mask;
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w_idx as u32) * 64 + tz;
                            let r = base_row + ro;
                            let row_xf = if has_row_styles {
                                sheet.row_styles.get(&r).copied().map(ro_xf)
                            } else {
                                None
                            };
                            for &(c, slab_opt, sc_opt, col_xf) in &col_views {
                                let cell_view = slab_opt.and_then(|slab| slab.get_view(ro));
                                let explicit_sid = sc_opt.and_then(|sc| style_column_get(sc, ro));
                                if cell_view.is_none() && explicit_sid.is_none() {
                                    continue;
                                }
                                let xf = match explicit_sid {
                                    Some(sid) => ro_xf(sid),
                                    None => row_xf.or(col_xf).unwrap_or(default_xf),
                                };
                                match cell_view {
                                    None => {
                                        flush_mulrk(local, &mut run, run_row, run_start_col);
                                        let s = begin_rec(local, BLANK);
                                        push_u16(local, r as u16);
                                        push_u16(local, c as u16);
                                        push_u16(local, xf);
                                        end_rec(local, s);
                                    }
                                    Some(view) => {
                                        emit_cell_view(
                                            local,
                                            &mut run,
                                            &mut run_row,
                                            &mut run_start_col,
                                            &mut run_next_col,
                                            r,
                                            c,
                                            xf,
                                            view,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                flush_mulrk(local, &mut run, run_row, run_start_col);
            };

            if bands.len() >= 2 {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let slots: Vec<std::sync::Mutex<Option<Vec<u8>>>> = (0..bands.len())
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                crate::formula::pool::run_parallel(bands.len().min(workers), |_| loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= bands.len() {
                        break;
                    }
                    let mut buf = Vec::with_capacity(bands[idx].len().saturating_mul(2048));
                    emit_styled_band(bands[idx], &mut buf);
                    *slots[idx].lock().unwrap() = Some(buf);
                });
                let chunks: Vec<Vec<u8>> = slots
                    .into_iter()
                    .map(|s| s.into_inner().unwrap().unwrap_or_default())
                    .collect();
                let total: usize = chunks.iter().map(Vec::len).sum();
                out.reserve_exact(total + 512);
                for chunk in chunks {
                    out.extend_from_slice(&chunk);
                }
            } else if let Some(&band) = bands.first() {
                out.reserve_exact((sheet.len() + sheet.styles.len()).saturating_mul(14));
                emit_styled_band(band, &mut out);
            }
        }
    } else {
    for (cref, cell, explicit_sid) in sheet.iter_with_styles() {
        let r = cref.row;
        let c = cref.col;
        let sid = match explicit_sid {
            Some(s) => s,
            None if !has_axis_styles => 0,
            None => sheet.style_of(r, c),
        };
        let xf = cell_xf(sid);
        let Some(cell) = cell else {
            flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
            let s = begin_rec(&mut out, BLANK);
            push_u16(&mut out, r as u16);
            push_u16(&mut out, c as u16);
            push_u16(&mut out, xf);
            end_rec(&mut out, s);
            continue;
        };
        let array_cell = if array_cells.is_empty() { None } else { array_cells.get(&(r, c)) };
        if let Some(&crate::xls_array::ArrayCell::Member(anchor_row, anchor_col)) = array_cell {
            flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
            let (cached, follow) = cached_value(cell.value().as_ref());
            let token = crate::xls_array::exp_token(anchor_row as u16, anchor_col as u16);
            push_formula_rec(&mut out, (r as u16, c as u16, xf), &cached, &token, &[])?;
            if let Some(sr) = follow {
                write_biff_string_rec(&mut out, &sr);
            }
            continue;
        }
        if let Some(text) = cell.formula() {
            flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
            extra_buf.clear();
            let array_rect = match array_cell {
                Some(&crate::xls_array::ArrayCell::Anchor(rect)) => Some(rect),
                _ => None,
            };
            let cidx = c as usize;
            let cache_hit = array_rect.is_none() && col_formula_cache
                .get(cidx)
                .and_then(|slot| slot.as_ref())
                .is_some_and(|tmpl| {
                    crate::xls_formula::try_shift_formula_rpn(
                        &tmpl.base_text,
                        text,
                        &tmpl.base_rgce,
                        &tmpl.rel_rows,
                        &mut tokens_buf,
                    )
                });
            if !cache_hit {
                let (externs, names) = formula_env
                    .as_mut()
                    .context("并行工作表写入意外遇到公式")?;
                let node = crate::formula::parse(text.trim_start_matches('='))
                    .map_err(|e| anyhow::anyhow!(
                        "{}!{} 的公式 {text} 解析失败（{e:?}），无法写入 .xls",
                        sheet.name,
                        crate::model::cell_name(r, c)
                    ))?;
                let mut comp = crate::xls_formula::Compiler {
                    sheets: all_sheets,
                    cur_sheet: sheet_index,
                    externs: *externs,
                    names: *names,
                    books,
                    extra: std::mem::take(&mut extra_buf),
                };
                let compiled = if array_rect.is_some() {
                    tokens_buf.clear();
                    comp.compile_array_into(&node, &mut tokens_buf)
                } else {
                    comp.compile_into(&node, &mut tokens_buf)
                };
                compiled.map_err(|e| {
                    anyhow::anyhow!(
                        "{}!{} 的公式 {text} 写不进 .xls：{e}",
                        sheet.name,
                        crate::model::cell_name(r, c)
                    )
                })?;
                extra_buf = comp.extra;
                if array_rect.is_none() && extra_buf.is_empty() && cidx < 256 {
                    if let Some(rel_rows) = crate::xls_formula::extract_rel_row_slots(&tokens_buf) {
                        if col_formula_cache.len() <= cidx {
                            col_formula_cache.resize_with(cidx + 1, || None);
                        }
                        col_formula_cache[cidx] = Some(ColFormulaTemplate {
                            base_text: text.to_owned(),
                            base_rgce: tokens_buf.clone(),
                            rel_rows,
                        });
                    }
                }
            }
            let val = cell.value();
            let (cached, follow) = cached_value(val.as_ref());
            let at = (r as u16, c as u16, xf);
            if let Some((r1, c1, r2, c2)) = array_rect {
                let token = crate::xls_array::exp_token(r as u16, c as u16);
                push_formula_rec(&mut out, at, &cached, &token, &[])?;
                let rect = (r1 as u16, c1 as u8, r2 as u16, c2 as u8);
                let body = crate::xls_array::array_record(rect, &tokens_buf, &extra_buf)?;
                rec(&mut out, ARRAY_REC, &body);
            } else {
                // 数组常量的值跟在记号流后面（rgcb）
                push_formula_rec(&mut out, at, &cached, &tokens_buf, &extra_buf)?;
            }
            if let Some(sr) = follow {
                write_biff_string_rec(&mut out, &sr);
            }
            continue;
        }
        let val = cell.value();
        match val.as_ref() {
            Value::Number(n) => {
                if let Some(rk) = encode_rk(*n) {
                    if !mulrk_run.is_empty() && (r != mulrk_row || c != mulrk_next_col) {
                        flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
                    }
                    if mulrk_run.is_empty() {
                        mulrk_row = r;
                        mulrk_start_col = c;
                    }
                    mulrk_run.push((xf, rk));
                    mulrk_next_col = c + 1;
                } else {
                    flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
                    let s = begin_rec(&mut out, NUMBER);
                    push_u16(&mut out, r as u16);
                    push_u16(&mut out, c as u16);
                    push_u16(&mut out, xf);
                    out.extend_from_slice(&n.to_le_bytes());
                    end_rec(&mut out, s);
                }
            }
            Value::Text(t) => {
                flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
                if let Some(sst_idx) = sst.get(sheet_index, r, c, t) {
                    let s = begin_rec(&mut out, LABELSST);
                    push_u16(&mut out, r as u16);
                    push_u16(&mut out, c as u16);
                    push_u16(&mut out, xf);
                    push_u32(&mut out, sst_idx);
                    end_rec(&mut out, s);
                } else {
                    let s = begin_rec(&mut out, LABEL);
                    push_u16(&mut out, r as u16);
                    push_u16(&mut out, c as u16);
                    push_u16(&mut out, xf);
                    push_unicode_str(&mut out, t);
                    end_rec(&mut out, s);
                }
            }
            Value::Bool(v) => {
                flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
                let s = begin_rec(&mut out, BOOLERR);
                push_u16(&mut out, r as u16);
                push_u16(&mut out, c as u16);
                push_u16(&mut out, xf);
                out.push(if *v { 1 } else { 0 });
                out.push(0);
                end_rec(&mut out, s);
            }
            Value::Error(e) => {
                flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
                // BOOLERR 的字节序是 (bBoolErr, fError)：错误时第 1 字节放错误码、
                // 第 2 字节置 1。写反了读端就会把 1 当错误码，整格丢掉。
                let s = begin_rec(&mut out, BOOLERR);
                push_u16(&mut out, r as u16);
                push_u16(&mut out, c as u16);
                push_u16(&mut out, xf);
                out.push(biff_error_code(*e));
                out.push(1);
                end_rec(&mut out, s);
            }
            Value::Empty => {}
        }
    }
    flush_mulrk(&mut out, &mut mulrk_run, mulrk_row, mulrk_start_col);
    }

    note_drawings.write_sheet(&mut out, sheet_index, sheet)?;

    // 合并区
    for merges in sheet.merges.chunks(1027) {
        let s = begin_rec(&mut out, MERGEDCELLS);
        push_u16(&mut out, merges.len() as u16);
        for (r1, c1, r2, c2) in merges {
            push_u16(&mut out, *r1 as u16);
            push_u16(&mut out, *r2 as u16);
            push_u16(&mut out, *c1 as u16);
            push_u16(&mut out, *c2 as u16);
        }
        end_rec(&mut out, s);
    }

    let freeze = sheet.freeze.filter(|&(r, c)| r != 0 || c != 0);
    let zoom = sheet.zoom_scale.clamp(10, 400);
    write_window2(
        &mut out,
        is_active_sheet && !sheet.is_hidden(),
        freeze.is_some(),
        sheet,
    );
    if zoom != 100 {
        let record = begin_rec(&mut out, crate::xls_layout::SCL);
        push_u16(&mut out, zoom);
        push_u16(&mut out, 100);
        end_rec(&mut out, record);
    }
    if let Some((r, c)) = freeze {
        anyhow::ensure!(r<=65535 && c<=255,"冻结窗格超出 XLS 范围");
        let pane=if r==0 {1} else if c==0 {2}else{0};
        let mut data=Vec::new();
        for v in [c as u16,r as u16,r as u16,c as u16,pane]{push_u16(&mut data,v);}
        rec(&mut out,0x0041,&data);
    }
    for (&(r,c),link) in sheet.hyperlinks.iter() {
        if let Some(data)=crate::xls_hyperlink::encode(r,c,link){rec(&mut out,0x01b8,&data);}
    }
    if !cf_tail.is_empty() {
        out.extend_from_slice(cf_tail);
    }
    if !sheet.dv.is_empty() {
        let (externs, names) = formula_env
            .as_mut()
            .context("并行工作表写入意外遇到数据验证")?;
        let mut compiler = crate::xls_formula::Compiler {
            sheets: all_sheets, cur_sheet: sheet_index, externs: *externs, names: *names, books, extra: Vec::new(),
        };
        crate::xls_validation::write(&sheet.dv, &mut compiler, |id, body| rec(&mut out, id, body))?;
    }
    if !table_tail.is_empty() {
        out.extend_from_slice(table_tail);
    }
    if let Some(rgb) = sheet.tab_color {
        rec(&mut out, crate::xls_layout::SHEETEXT, &crate::xls_layout::encode_sheetext_tab_color(rgb));
    }
    // Excel 自己把 PROTECT/PASSWORD 放在工作表流末尾（EOF 之前）；放前面会被判损坏。
    if let Some(p) = sheet.protection.as_ref().filter(|p| p.sheet) {
        // BIFF8 与 Excel 实测都只写 fLocked=1；对象/方案保护是另外的记录，
        // 细粒度保护权限写入 SHEETPROTECTION (0x0867)。
        let grbit = 0x0001u16;
        rec(&mut out, PROTECT, &w16(grbit));
        rec(&mut out,0x0063,&w16(p.objects as u16));
        rec(&mut out,0x00dd,&w16(p.scenarios as u16));
        if let Some(h) = p.legacy {
            rec(&mut out, PASSWORD, &w16(h));
        }
        rec(
            &mut out,
            crate::xls_layout::SHEETPROTECTION,
            &crate::xls_layout::encode_sheet_protection(&p.perms),
        );
    }
    for pr in &sheet.protected_ranges {
        if let Some(body) = crate::xls_layout::encode_range_protection(pr) {
            rec(&mut out, crate::xls_layout::RANGEPROTECTION, &body);
        }
    }

    rec(&mut out, EOF, &[]);
    Ok(out)
}

fn degraded_defined_names(wb: &Workbook) -> Vec<String> {
    if wb.names.is_empty() {
        return Vec::new();
    }
    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let books: Vec<crate::xls_formula::BookSheets> = wb
        .links
        .iter()
        .map(|l| crate::xls_formula::BookSheets {
            file: l.file_name(),
            sheets: l.sheets.clone(),
        })
        .collect();
    let mut externs = crate::xls_formula::Externs::default();
    let mut names = crate::xls_formula::NameSpace::default();
    for (name, scope, _) in &wb.names {
        names.push_user(name.clone(), *scope);
    }
    let mut bad = Vec::new();
    for (name, scope, text) in &wb.names {
        let label = match *scope {
            Some(si) => sheet_names
                .get(si)
                .map(|sh| format!("{sh}!{name}"))
                .unwrap_or_else(|| name.clone()),
            None => name.clone(),
        };
        if name.is_empty()
            || name.encode_utf16().count() > 255
            || text.trim_start_matches('=').trim().is_empty()
        {
            bad.push(label);
            continue;
        }
        if scope.is_some_and(|si| si >= sheet_names.len()) {
            bad.push(label);
            continue;
        }
        let Ok(node) = crate::formula::parse(text.trim_start_matches('=')) else {
            bad.push(label);
            continue;
        };
        let mut c = crate::xls_formula::Compiler {
            sheets: &sheet_names,
            cur_sheet: scope.unwrap_or(0),
            externs: &mut externs,
            names: &mut names,
            books: &books,
            extra: Vec::new(),
        };
        match c.compile_name_scoped(&node, *scope) {
            Ok(rgce) => {
                let itab = scope.map(|s| s + 1);
                let body_len =
                    crate::xls_formula::name_record(name, itab, &rgce, false).len()
                        + c.extra.len();
                if body_len > 8224 {
                    bad.push(label);
                }
            }
            Err(_) => bad.push(label),
        }
    }
    bad
}

fn feed_style_palette(pal: &mut Palette, styles: &crate::style::StyleTable, sid: u16) {
    let st = styles.get(sid);
    pal.index(st.color);
    for edge in st.border {
        if edge.style != 0 {
            pal.index(edge.color);
        }
    }
    if let Some(d) = &st.diagonal {
        pal.index(d.color);
    }
    if styles.pattern_of(sid).is_some()
        && let Some(pattern) = styles.display_pattern_of(sid)
        && crate::style_ext::SimpleFillPattern::from_ooxml_name(&pattern.kind) != 0
    {
        pal.index(pattern.fg.unwrap_or([0, 0, 0]));
        if let Some(rgb) = pattern.bg {
            pal.index(rgb);
        }
    } else if let Some(fp) = st.fill_pattern.filter(|p| p.biff_fls() != 0) {
        pal.index(fp.fg);
        if let Some(rgb) = st.fill {
            pal.index(rgb);
        }
    } else if let Some(rgb) = st.fill {
        pal.index(rgb);
    }
}

/// Detect whether the workbook's actually used styles exceed the BIFF8 XF ceiling (4050)
/// or overflow the 56-slot custom BIFF8 `PALETTE`. Fast O(|styles|) upper-bound skips cell
/// scanning for normal workbooks; only scans used style IDs when the upper bound triggers.
fn check_style_and_palette_limits(wb: &Workbook) -> (bool, bool) {
    let (_, base_xfs) = tpl_counts();
    let maybe_over_xfs = usize::from(base_xfs) + wb.styles.len() > MAX_BIFF8_XFS;
    // 条件格式在单元格样式之前占用同一调色板，按写出规则跳过不可编码的块。
    let mut cf_palette = Palette::new();
    crate::xls_cf::visit_palette(wb, &mut |rgb| cf_palette.index(rgb));
    let mut quick_pal = cf_palette.clone();
    for sid in 0..wb.styles.len() {
        feed_style_palette(&mut quick_pal, &wb.styles, sid as u16);
    }
    for sh in &wb.sheets {
        for runs in sh.rich.values() {
            for run in runs {
                if let Some(rgb) = run.color {
                    quick_pal.index(rgb);
                }
            }
        }
    }
    let maybe_over_palette = quick_pal.approximated;
    if !maybe_over_xfs && !maybe_over_palette {
        return (false, false);
    }
    let mut used_sids: std::collections::BTreeSet<u16> = std::collections::BTreeSet::new();
    used_sids.insert(0);
    for sh in &wb.sheets {
        for sid in sh.col_styles.span_style_ids() {
            used_sids.insert(sid);
        }
        for sid in sh.row_styles.span_style_ids() {
            used_sids.insert(sid);
        }
        sh.styles.visit_column_style_runs(|_, _, _, sid| {
            used_sids.insert(sid);
        });
    }
    let mut tables = Tables::new();
    tables.palette = cf_palette;
    for sid in used_sids {
        tables.xf_for_id(&wb.styles, sid);
    }
    for sh in &wb.sheets {
        for runs in sh.rich.values() {
            for run in runs {
                if let Some(rgb) = run.color {
                    tables.palette.index(rgb);
                }
            }
        }
    }
    let over_xfs = usize::from(tables.base_xfs) + tables.xfs.len() > MAX_BIFF8_XFS;
    (over_xfs, tables.palette.approximated)
}

/// 检查工作簿另存为旧版 `.xls`（BIFF8）时的兼容性降级风险，返回面向用户的中文提醒列表。
pub(crate) fn lossy_features(wb: &Workbook) -> Vec<String> {
    compatibility_issues(wb, true)
}

/// Report and discussion objects are checked separately by the SX/NOTE encoder.
pub(crate) fn unsupported_grid_features(wb: &Workbook) -> Vec<String> {
    compatibility_issues(wb, false)
}

/// Colours are approximated on save. This is worth a warning but must not block Ctrl+S.
pub(crate) const PALETTE_WARNING: &str =
    "自定义颜色数量超出旧版 .xls 调色板上限（56 色），部分颜色会近似映射，如需精确保留请另存为 .xlsx";

fn compatibility_issues(wb: &Workbook, include_reports: bool) -> Vec<String> {
    let mut warns = Vec::new();
    let mut has_sparks = false;
    let mut has_charts = false;
    let mut has_pics = false;
    let mut has_tbs = false;
    let mut has_threads = false;
    let mut has_spills = false;
    let mut has_unstorable_arrays = false;
    let mut has_scenarios = false;
    let mut has_diff_hf = false;
    let mut has_watermark = false;
    let mut has_over_breaks = false;
    let mut over_bounds = false;
    let mut bad_sheet_name = false;
    for sh in &wb.sheets {
        if !(1..=31).contains(&sh.name.encode_utf16().count()) {
            bad_sheet_name = true;
        }
        if !crate::xls_layout::valid_outline(sh) {
            warns.push(format!("工作表「{}」的行列分组超出旧版 .xls 的行列范围或 7 级大纲限制", sh.name));
        }
        if sh
            .used_bounds()
            .is_some_and(|(_, _, r2, c2)| r2 > u16::MAX as u32 || c2 > u8::MAX as u32)
            || sh
                .freeze
                .is_some_and(|(r, c)| r > u16::MAX as u32 || c > u8::MAX as u32)
            || sh
                .merges
                .iter()
                .any(|&(_, _, r2, c2)| r2 > u16::MAX as u32 || c2 > u8::MAX as u32)
            || sh
                .notes
                .keys()
                .any(|pos| pos.row > u16::MAX as u32 || pos.col > u8::MAX as u32)
        {
            over_bounds = true;
        }
        has_sparks |= !sh.sparklines.is_empty();
        has_charts |= !sh.charts.is_empty();
        has_pics |= !sh.pictures.is_empty();
        has_tbs |= !sh.textboxes.is_empty();
        has_threads |= !sh.threads.is_empty();
        has_spills |= crate::xls_array::has_dynamic_spill(sh);
        has_unstorable_arrays |= !crate::xls_array::arrays_storable(sh);
        has_scenarios |= !sh.scenarios.is_empty();
        has_diff_hf |= sh.page.different_first_page
            || sh.page.different_odd_even
            || !sh.page.first_header.is_empty()
            || !sh.page.first_footer.is_empty()
            || !sh.page.even_header.is_empty()
            || !sh.page.even_footer.is_empty();
        has_watermark |= sh.page.watermark.is_active();
        has_over_breaks |= sh.page.row_breaks.iter().any(|&r| r > u16::MAX as u32)
            || sh.page.col_breaks.iter().any(|&c| c > u8::MAX as u32);
    }
    if bad_sheet_name {
        warns.push("存在为空或超过 31 个 UTF-16 码元的工作表名称，将无法保存为 .xls，请缩短表名或另存为 .xlsx".into());
    }
    if over_bounds {
        warns.push("存在超出 .xls 上限（65536 行 / 256 列）的数据，将无法保存为 .xls".into());
    }
    if (include_reports && !wb.pivots.is_empty()) || !wb.external_pivots.is_empty() {
        warns.push(PIVOT_WARNING.into());
    }
    if !wb.cell_images.is_empty() {
        warns.push("嵌入式单元格图片（DISPIMG）在旧版 .xls 中不会被保留".into());
    }
    if !crate::xls_autofilter::can_write(wb) {
        warns.push("部分高级筛选条件（按颜色筛选、高于平均值等动态筛选，或勾选超过 10000 项）无法写入旧版 .xls，隐藏的行仍保留".into());
    }
    if wb.sheets.iter().any(|s|s.hyperlinks.iter().any(|(&(r,c),h)|crate::xls_hyperlink::encode(r,c,h).is_none())) {
        warns.push("部分超链接及其提示文本无法写入旧版 .xls".into());
    }
    let cf_degraded = crate::xls_cf::degraded_sheets(wb);
    if !cf_degraded.is_empty() {
        warns.push(format!(
            "部分条件格式规则（色阶/数据条/图标集等，涉及工作表：{}）在旧版 .xls 中无法完整保存，其余经典条件格式仍会保留",
            cf_degraded.join("、")
        ));
    }
    if !crate::xls_validation::can_write(wb) {
        warns.push("部分数据验证规则无法由原生 .xls 写入器完整保存".into());
    }
    let table_degraded = crate::xls_table::degraded_info(wb);
    if !table_degraded.is_empty() {
        let mut details = Vec::new();
        if !table_degraded.objects.is_empty() {
            details.push(format!("涉及对象：{}", table_degraded.objects.join("、")));
        }
        if table_degraded.has_structured_refs {
            details.push("含结构化引用公式".into());
        }
        let suffix = if details.is_empty() {
            String::new()
        } else {
            format!("（{}）", details.join("；"))
        };
        warns.push(format!(
            "部分超级表（含计算列、结构化引用、表筛选或超限区域）无法完整写入旧版 .xls{suffix}，其余受支持超级表仍会保留"
        ));
    }
    if has_sparks {
        warns.push("迷你图（Sparklines）在旧版 .xls 中不支持，将被丢弃".into());
    }
    if has_spills {
        warns.push("动态数组溢出在 .xls 中会改存为固定区域的数组公式，以后不会随结果自动增减行列".into());
    }
    if has_unstorable_arrays {
        warns.push("模拟运算表和无法改写的数组区域在 .xls 中仅保留当前计算结果".into());
    }
    if has_scenarios {
        warns.push("方案管理器（Scenarios）在旧版 .xls 写入器中不会被保留".into());
    }
    if has_charts || has_pics || has_tbs {
        warns.push("图表、图片与形状/文本框在旧版 .xls 写入器中不会被保留".into());
    }
    if include_reports && has_threads {
        warns.push(THREAD_WARNING.into());
    }
    if has_diff_hf {
        warns.push("首页不同或奇偶页不同的页眉页脚在原生 .xls 写入器中不会被保留".into());
    }
    if has_watermark {
        warns.push("页面水印在旧版 .xls 中不支持，将被丢弃".into());
    }
    if wb.sheets.iter().any(|s| s.page.print_areas().len() > 1) {
        warns.push("旧版 .xls 写入器只保留首段打印区域。请另存为 .xlsx 以保留多段区域。".into());
    }
    if !crate::xls_print_names::can_write(wb) {
        warns.push("超出 .xls 行列范围（65536 行 / 256 列）的打印区域或覆盖整轴的重复标题行/列在原生 .xls 写入器中无法无损保存，请缩小范围或另存为 .xlsx".into());
    }
    let bad_names = degraded_defined_names(wb);
    if !bad_names.is_empty() {
        warns.push(format!(
            "部分定义名称（{}）无法在旧版 .xls 中完整保存，请另存为 .xlsx",
            bad_names.join("、")
        ));
    }
    if has_over_breaks {
        warns.push("超出 .xls 行列范围（65536 行 / 256 列）的手动分页符将被省略".into());
    }
    if wb.sheets.iter().any(|sh| {
        sh.protected_ranges
            .iter()
            .any(|pr| crate::xls_layout::encode_range_protection(pr).is_none())
    }) {
        warns.push("部分含 SHA-512 密码、Windows 权限描述符或超限坐标的受保护区域无法写入旧版 .xls".into());
    }
    if wb.audit.log.is_some() {
        warns.push("不可篡改审计记录无法写入旧版 .xls，另存后将丢失审计链（如需保留请另存为 .xlsx）".into());
    }
    let (over_xfs, over_palette) = check_style_and_palette_limits(wb);
    if over_xfs {
        warns.push(format!(
            "单元格样式组合超出旧版 .xls 上限（{MAX_BIFF8_XFS} 种），无法保存为 .xls，请合并样式或另存为 .xlsx"
        ));
    }
    if over_palette {
        warns.push(PALETTE_WARNING.into());
    }
    warns
}

pub(crate) fn legacy_encryption_upgrade(wb:&Workbook)->Option<&'static str> {
    if wb.office_source.as_ref().is_some_and(|s|s.simple_biff_source) && lossy_features(wb).is_empty(){return None;}
    matches!(wb.office_source.as_ref().and_then(|s|s.password_mode),
        Some(crate::crypto::biff::PasswordMode::Xor | crate::crypto::biff::PasswordMode::Standard))
        .then_some("保存此富对象 XLS 时，本机 Excel 可将旧密码算法升级为 128 位 RC4，打开密码保持有效。")
}
/// Pure-Rust list of workbook features that `xls_write` cannot represent losslessly in BIFF8
/// (never consults Office COM availability, suitable for background recovery/vault/restore gates).
pub fn native_lossy_features(wb: &Workbook) -> Vec<String> {
    lossy_features(wb)
}

/// True when `wb` carries modern SHA-512 workbook/sheet/file-sharing protection or
/// unencodable protected ranges that `xls_write` rejects for legacy BIFF8 `.xls`.
pub fn has_modern_protection_for_xls(wb: &Workbook) -> bool {
    wb.protection
        .as_ref()
        .is_some_and(|p| !p.hash.is_empty() || !p.algorithm.is_empty())
        || wb.file_sharing.as_ref().is_some_and(|p| {
            !p.verifier.algorithm.is_empty() || !p.verifier.hash.is_empty()
        })
        || wb.sheets.iter().any(|s| {
            s.protected_ranges
                .iter()
                .any(|pr| crate::xls_layout::encode_range_protection(pr).is_none())
                || s.protection
                    .as_ref()
                    .is_some_and(|p| !p.hash.is_empty() || !p.algorithm.is_empty())
        })
}

pub fn compatibility_warnings(wb: &Workbook) -> Vec<String> {
    let mut warns = if crate::xlsx::will_use_native_xls(wb) {
        let mut warnings = Vec::new();
        if !wb.pivots.is_empty() || !wb.external_pivots.is_empty() {
            warnings.push(PIVOT_WARNING.to_owned());
        }
        if wb.sheets.iter().any(|sheet| !sheet.threads.is_empty()) {
            warnings.push(THREAD_WARNING.to_owned());
        }
        warnings
    } else {
        let mut warnings = lossy_features(wb);
        if long_crn_warning(wb) {
            warnings.push(CRN_TOO_LONG.into());
        }
        warnings
    };
    if let Some(message)=legacy_encryption_upgrade(wb){warns.push(message.into());}
    if wb.date_system.is_1904() {
        warns.push("工作簿采用 1904 日期体系，请确认目标环境兼容".into());
    }
    warns
}

const PIVOT_WARNING: &str = "旧版 .xls 的原生数据透视表仅支持部分布局。复杂布局建议另存为 .xlsx。";
const THREAD_WARNING: &str = "对话批注在 .xls 中显示为传统批注摘要。只有 CELLAN 会保留完整回复和解决状态，用其他软件另存时这些信息可能丢失。";

pub fn write(path: &Path, wb: &Workbook) -> Result<()> {
    if wb.path.as_deref().is_some_and(|p| crate::xlsx::same_file(p, path)) {
        return crate::xlsx::save_atomic(path, wb);
    }
    if wb.encryption.is_some() { bail!("请通过原子保存入口写入带打开密码的 XLS 文件"); }
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls")) {
        return crate::xlsx::save_atomic(path, wb);
    }
    let target = crate::xlsx::SaveTarget::for_workbook(wb, path)?;
    if path.is_file() {
        match crate::document_sign::signature_status(path)? {
            crate::document_sign::SignatureStatus::Signed => bail!("目标文件带有整簿签名"),
            crate::document_sign::SignatureStatus::EncryptedUninspectable => {
                crate::document_sign::ensure_encrypted_target_replaceable(
                    path,
                    [wb.source_encryption.as_ref(), wb.encryption.as_ref()],
                )?;
            }
            crate::document_sign::SignatureStatus::Unsigned => {}
        }
    }
    target.write_export(|staged| write_payload_for(staged, path, wb))
}

pub(crate) fn write_atomic_payload(path:&Path,wb:&Workbook)->Result<()> {
    write_payload_for(path, path, wb)
}

/// Write to `path` the file that will later stand at `target`. Links depend on its folder.
pub(crate) fn write_payload_for(path:&Path,target:&Path,wb:&Workbook)->Result<()> {
    let folder = crate::xlinks::abs_parent_dir(target);
    crate::ole_write::write(path, &workbook_stream_in(wb, folder.as_deref())?)
        .with_context(|| format!("写 {} 失败", path.display()))
}

/// The same container as [`write_atomic_payload`], for callers which still
/// have to add records before anything may reach the disk.
pub(crate) fn payload_bytes(wb:&Workbook)->Result<Vec<u8>> {
    crate::ole_write::to_bytes(&workbook_stream(wb)?)
}

// A source in another folder keeps that folder as a VirtualPath (MS-XLS 2.5.277).
// Without it the reopened file looks for a workbook of that name beside itself.
fn biff_link_names(wb: &Workbook, folder: Option<&Path>) -> (Vec<crate::xls_formula::BookSheets>, HashMap<String,Option<usize>>) {
    let folder = folder.unwrap_or(Path::new(""));
    let virtual_path = |link: &crate::xlinks::ExternalBook| -> Option<String> {
        let path = crate::xlinks::target_to_path(&link.target, Some(Path::new("")))?;
        path.to_str()?.contains(['/', '\\']).then(|| crate::xls_formula::encode_virtual_path(&path, folder))?
            .filter(|p| p.encode_utf16().count() <= 255)
    };
    let mut owners = HashMap::new();
    let books = wb.links.iter().enumerate().map(|(i,link)| {
        let leaf = link.file_name();
        let file = virtual_path(link).unwrap_or(leaf);
        owners.entry(file.to_lowercase()).and_modify(|v| *v=None).or_insert(Some(i));
        crate::xls_formula::BookSheets { file, sheets:link.sheets.clone() }
    }).collect();
    (books,owners)
}

fn workbook_stream(wb:&Workbook)->Result<Vec<u8>> {
    workbook_stream_in(wb, None)
}

fn workbook_stream_in(wb:&Workbook,folder:Option<&Path>)->Result<Vec<u8>> {
    let trimmed=crate::xls_layout::within_xls_columns(wb)?;
    let wb=trimmed.as_ref().unwrap_or(wb);
    let cipher=crate::crypto::biff::WriteCipher::for_workbook(wb)?;
    if has_modern_protection_for_xls(wb) {
        bail!("旧版 XLS 无法保留此工作簿的现代密码或允许编辑的区域，请另存为 XLSX");
    }
    if wb.has_vba {
        bail!("当前 .xls 写入器无法保留 VBA 工程。请用 Excel 将原文件另存为 .xlsm，再用 CELLAN 编辑");
    }
    if wb.sheets.len() > 255 {
        bail!(".xls 最多 255 张工作表");
    }
    for sheet in &wb.sheets {
        if !crate::xls_layout::valid_outline(sheet) {
            bail!("工作表「{}」的行列分组超出 .xls 的 65536 行、256 列或 7 级大纲限制，请另存为 .xlsx", sheet.name);
        }
        let name_u16_len = sheet.name.encode_utf16().count();
        if !(1..=31).contains(&name_u16_len) {
            bail!(
                "工作表名称「{}」长度为 {} 个 UTF-16 码元，超出 .xls 限制（1–31），请缩短表名或另存为 .xlsx",
                sheet.name,
                name_u16_len
            );
        }
        let cells_over = sheet
            .used_bounds()
            .is_some_and(|(_, _, max_r, max_c)| max_r > u16::MAX as u32 || max_c > u8::MAX as u32);
        let styles_over = sheet
            .styles
            .max_coords()
            .is_some_and(|(max_r, max_c)| max_r > u16::MAX as u32 || max_c > u8::MAX as u32);
        if cells_over || styles_over {
            let coordinates = sheet
                .iter()
                .map(|(pos, _)| (pos.row, pos.col))
                .chain(sheet.styles.keys().map(|pos| (pos.row, pos.col)));
            for (r, c) in coordinates {
                if r > u16::MAX as u32 || c > u8::MAX as u32 {
                    bail!(
                        "工作表 {} 的第 {} 行、第 {} 列超出 .xls 的 65536 行、256 列范围，请另存为 .xlsx",
                        sheet.name,
                        u64::from(r) + 1,
                        u64::from(c) + 1
                    );
                }
            }
        }
        if sheet.hidden_cols.intervals().last().is_some_and(|&(_, c)| c > 255)
            || [&sheet.hidden_rows_user, &sheet.hidden_rows].iter()
                .any(|rows| rows.intervals().last().is_some_and(|&(_, r)| r > 65535))
        {
            bail!("工作表 {} 的隐藏行列超出 .xls 范围，请另存为 .xlsx", sheet.name);
        }
        if let Some((r, c)) = sheet.freeze
            && (r > u16::MAX as u32 || c > u8::MAX as u32)
        {
            bail!("工作表 {} 的冻结窗格超出 .xls 范围，请另存为 .xlsx", sheet.name);
        }
        let first_oob_axis_row = sheet
            .rows
            .spans()
            .last()
            .filter(|s| s.end > u16::MAX as u32)
            .and_then(|_| {
                sheet
                    .rows
                    .spans()
                    .iter()
                    .find(|s| s.end > u16::MAX as u32)
                    .map(|s| (s.start.max(u16::MAX as u32 + 1), 0))
            });
        let first_oob_axis_col = sheet
            .cols
            .spans()
            .last()
            .filter(|s| s.end > u8::MAX as u32)
            .and_then(|_| {
                sheet
                    .cols
                    .spans()
                    .iter()
                    .find(|s| s.end > u8::MAX as u32)
                    .map(|s| (0, s.start.max(u8::MAX as u32 + 1)))
            });
        let first_oob_row_style = sheet
            .row_styles
            .spans()
            .last()
            .filter(|s| s.end > u16::MAX as u32)
            .and_then(|_| {
                sheet
                    .row_styles
                    .spans()
                    .iter()
                    .find(|s| s.end > u16::MAX as u32)
                    .map(|s| (s.start.max(u16::MAX as u32 + 1), 0))
            });
        let first_oob_col_style = sheet
            .col_styles
            .spans()
            .last()
            .filter(|s| s.end > u8::MAX as u32)
            .and_then(|_| {
                sheet
                    .col_styles
                    .spans()
                    .iter()
                    .find(|s| s.end > u8::MAX as u32)
                    .map(|s| (0, s.start.max(u8::MAX as u32 + 1)))
            });
        let meta_coords = sheet
            .notes
            .keys()
            .copied()
            .map(|pos| (pos.row, pos.col))
            .chain(first_oob_axis_row)
            .chain(first_oob_axis_col)
            .chain(first_oob_row_style)
            .chain(first_oob_col_style)
            .chain(
                sheet
                    .merges
                    .iter()
                    .flat_map(|&(r1, c1, r2, c2)| [(r1, c1), (r2, c2)]),
            );
        for (r, c) in meta_coords {
            if r > u16::MAX as u32 || c > u8::MAX as u32 {
                bail!(
                    "工作表 {} 的第 {} 行、第 {} 列超出 .xls 的 65536 行、256 列范围，请另存为 .xlsx",
                    sheet.name,
                    u64::from(r) + 1,
                    u64::from(c) + 1
                );
            }
        }
    }

    let mut tables = Tables::new();
    // XF 0 必须是"常规"样式
    let _ = tables.xf(&CellStyle::default(), false);

    let mut cache: Vec<u16> = vec![u16::MAX; 64];
    let mut sheets: Vec<Vec<u8>> = Vec::new();
    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let active_sheet = wb.effective_active_sheet();
    let mut externs = crate::xls_formula::Externs::default();

    // 外部簿的表清单：跨簿引用要靠它写 SUPBOOK 和表号
    let (books,book_owners) = biff_link_names(wb,folder);

    let calc = BiffCalculation::from(&CalcSettings::capture(wb));
    // 定义名称：先把索引排好（1 起），再按各自作用域编译定义
    // （工作表级 Some(i) 绑定第 i 张表为 3D 引用；工作簿级 None 的未限定引用经同表 SUPBOOK 解析）
    let mut names = crate::xls_formula::NameSpace::default();
    let mut order: Vec<(u16, String, Option<usize>, String)> = Vec::new();
    for (name, scope, text) in &wb.names {
        let idx = names
            .push_user(name.clone(), *scope)
            .ok_or_else(crate::xls_formula::name_records_full)?;
        order.push((idx, name.clone(), *scope, text.clone()));
    }
    for (idx, name, scope, text) in order {
        let node = match crate::formula::parse(text.trim_start_matches('=')) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("[xls] 名称定义 {name} = {text} 解析失败（{e:?}），跳过");
                continue;
            }
        };
        let (rgce, rgcb) = {
            let mut c = crate::xls_formula::Compiler {
                sheets: &sheet_names,
                cur_sheet: scope.unwrap_or(0),
                externs: &mut externs,
                names: &mut names,
                books: &books,
                extra: Vec::new(),
            };
            let rgce = c
                .compile_name_scoped(&node, scope)
                .with_context(|| format!("定义名称「{name}」= {text} 无法写入 .xls"))?;
            (rgce, c.extra)
        };
        names.set_rgce(idx, rgce);
        names.set_rgcb(idx, rgcb);
    }

    let note_drawings = notes::NoteDrawings::new(wb)?;
    let sst = XlsSst::from_workbook(wb, &mut tables)?;
    let range_names = crate::xls_array::RangeNames::new(wb);
    let mut next_table_id = 1u32;
    let mut seen_table_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let parallel_indices: Vec<usize> = wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            !s.has_formulas()
                && s.dv.is_empty()
                && s.filter.is_none()
                && s.cf.blocks.is_empty()
                && s.tables.is_empty()
        })
        .map(|(i, _)| i)
        .collect();
    let parallel_cells: usize = parallel_indices.iter().map(|&i| wb.sheets[i].len()).sum();
    if parallel_indices.len() >= 2 && parallel_cells >= 16_384 {
        // Pre-populate exact XF mappings only for style IDs actually used by parallel sheets.
        let mut ensure_sid = |sid: u16| {
            let idx = usize::from(sid);
            if idx >= cache.len() {
                cache.resize(idx + 1, u16::MAX);
            }
            if cache[idx] == u16::MAX {
                cache[idx] = tables.xf_for_id(&wb.styles, sid);
            }
        };
        ensure_sid(0);
        for &si in &parallel_indices {
            let sh = &wb.sheets[si];
            for sid in sh.col_styles.span_style_ids() {
                ensure_sid(sid);
            }
            for sid in sh.row_styles.span_style_ids() {
                ensure_sid(sid);
            }
            sh.styles.visit_column_style_runs(|_, _, _, sid| ensure_sid(sid));
        }

        let mut results: Vec<Option<Vec<u8>>> = (0..wb.sheets.len()).map(|_| None).collect();
        let workers = crate::formula::pool::max_workers()
            .min(12)
            .min(parallel_indices.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let par_out: Vec<std::sync::Mutex<Option<Result<Vec<u8>>>>> = (0..parallel_indices.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        let cache_ro = &cache;
        let parallel_indices_ref = &parallel_indices;
        let sheet_names_ref = &sheet_names;
        let books_ref = &books;
        let sst_ref = &sst;
        let note_drawings_ref = &note_drawings;
        crate::formula::pool::run_parallel(workers, |_| loop {
            let pos = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if pos >= parallel_indices_ref.len() {
                break;
            }
            let si = parallel_indices_ref[pos];
            let sh = &wb.sheets[si];
            let mut ro_xf = |sid: u16| -> u16 {
                cache_ro
                    .get(usize::from(sid))
                    .copied()
                    .filter(|&v| v != u16::MAX)
                    .unwrap_or(0x0F)
            };
            let res = sheet_stream_with_xf(
                sh,
                si,
                si == active_sheet,
                sheet_names_ref,
                None,
                books_ref,
                &mut ro_xf,
                Some(cache_ro.as_slice()),
                sst_ref,
                note_drawings_ref,
                calc,
                &[],
                &[],
                &HashMap::new(),
            );
            *par_out[pos].lock().unwrap() = Some(res);
        });
        for (pos, &si) in parallel_indices.iter().enumerate() {
            let s = &wb.sheets[si];
            let stream = par_out[pos]
                .lock()
                .unwrap()
                .take()
                .expect("parallel sheet stream missing")
                .with_context(|| {
                    format!(
                        "兼容提示：.xls 不能完整保存该公式/引用组合（工作表 {}）；\
                         原文件和单元格里的公式、缓存值都保留，请另存为 .xlsx 或修改公式后重试",
                        s.name
                    )
                })?;
            results[si] = Some(stream);
        }
        // Run any remaining sheets (with formulas or DV) sequentially on main thread.
        for (i, s) in wb.sheets.iter().enumerate() {
            if results[i].is_some() {
                continue;
            }
            let stream = sheet_stream(
                s,
                i,
                i == active_sheet,
                &sheet_names,
                &mut externs,
                &mut names,
                &books,
                &wb.styles,
                &mut tables,
                &mut cache,
                &sst,
                &note_drawings,
                calc,
                &mut next_table_id,
                &mut seen_table_names,
                &crate::xls_array::plan(wb, &range_names, i),
            )
            .with_context(|| {
                format!(
                    "兼容提示：.xls 不能完整保存该公式/引用组合（工作表 {}）；\
                     原文件和单元格里的公式、缓存值都保留，请另存为 .xlsx 或修改公式后重试",
                    s.name
                )
            })?;
            results[i] = Some(stream);
        }
        sheets = results.into_iter().flatten().collect();
    } else {
        for (i, s) in wb.sheets.iter().enumerate() {
            let stream = sheet_stream(
                s,
                i,
                i == active_sheet,
                &sheet_names,
                &mut externs,
                &mut names,
                &books,
                &wb.styles,
                &mut tables,
                &mut cache,
                &sst,
                &note_drawings,
                calc,
                &mut next_table_id,
                &mut seen_table_names,
                &crate::xls_array::plan(wb, &range_names, i),
            )
            .with_context(|| {
                format!(
                    "兼容提示：.xls 不能完整保存该公式/引用组合（工作表 {}）；\
                     原文件和单元格里的公式、缓存值都保留，请另存为 .xlsx 或修改公式后重试",
                    s.name
                )
            })?;
            sheets.push(stream);
        }
    }

    // 全局流：前缀、标准字体/XF 块都来自内嵌的合法骨架（Excel 生成），
    // 我们只在后面追加自己的格式/字体/XF 和 BOUNDSHEET。
    let mut g: Vec<u8> = Vec::new();
    // DATEMODE：骨架前缀里本来就有（Excel 生成的空簿写的是 0），改值而不是追加，
    // 否则读端先撞上骨架里的 0。
    let mut prefix = TPL_PREFIX.to_vec();
    set_datemode(&mut prefix, wb.date_system.is_1904());
    let mut globals = 0;
    while globals+4<=prefix.len() {
        let typ=u16::from_le_bytes([prefix[globals],prefix[globals+1]]);
        let len=usize::from(u16::from_le_bytes([prefix[globals+2],prefix[globals+3]]));
        if typ == 0x000e && len == 2 {
            prefix[globals+4..globals+6].copy_from_slice(&w16(u16::from(!wb.precision_as_displayed)));
        }
        if typ == 0x003d && len >= 16 && active_sheet != 0 {
            let tab = active_sheet as u16;
            prefix[globals + 4 + 10..globals + 4 + 12].copy_from_slice(&w16(tab));
            prefix[globals + 4 + 12..globals + 4 + 14].copy_from_slice(&w16(tab));
        }
        if typ==0x0042 && let Some(f)=&wb.file_sharing {
            const MAX_FILESHARING_USER_UTF16: usize = 54;
            let user_name = truncate_utf16_boundary(&f.user_name, MAX_FILESHARING_USER_UTF16);
            let encoded_user = encode_xl_unicode_str_checked(
                user_name,
                MAX_BIFF_BODY - 4,
                "文件共享用户名过长，超出 BIFF8 FILESHARING 记录 8224 字节上限",
            )?;
            let mut body = Vec::with_capacity(4 + encoded_user.len());
            body.extend_from_slice(&w16(f.read_only_recommended as u16));
            body.extend_from_slice(&w16(f.verifier.legacy.unwrap_or(0)));
            body.extend_from_slice(&encoded_user);
            anyhow::ensure!(
                body.len() <= MAX_BIFF_BODY,
                "文件共享记录超出 BIFF8 8224 字节上限"
            );
            rec(&mut g,0x005b,&body);
        }
        if let Some(p)=&wb.protection {
            let value=match typ {0x0012=>Some(p.lock_structure as u16), 0x0019=>Some(p.lock_windows as u16), 0x0013=>Some(p.legacy.unwrap_or(0)), _=>None};
            if let Some(value)=value && len==2 {prefix[globals+4..globals+6].copy_from_slice(&w16(value));}
        }
        // The template contains only one TabId. Keep tab identities aligned
        // with the BoundSheet directory for subsequent insertions and moves.
        if typ == 0x013d {
            let body: Vec<_> = (1..=wb.sheets.len() as u16).flat_map(u16::to_le_bytes).collect();
            rec(&mut g, typ, &body);
        } else {
            g.extend_from_slice(&prefix[globals..globals+4+len]);
        }
        if typ==0x0809 && let Some(cipher)=&cipher {rec(&mut g,0x002f,&cipher.header);}
        globals+=4+len;
    }
    if !wb.needs_full_calc_on_load() && !wb.calc_manual {
        // MS-XLS §2.4.215 RecalcId: 仅当缓存已知最新时写出非零 engine ID，支持复开零全算复用缓存。
        let mut rc = [0u8; 8];
        rc[0..2].copy_from_slice(&RECALCID.to_le_bytes());
        rc[4..8].copy_from_slice(&191029u32.to_le_bytes());
        rec(&mut g, RECALCID, &rc);
    }
    anyhow::ensure!(usize::from(tables.base_fonts) + tables.fonts.added.len() <= 1022,
        "工作簿超出 .xls 的字体索引上限 1022");
    anyhow::ensure!(sst.rich_cells.is_empty() || !tables.palette.approximated,
        "调色板不足以精确保存此 .xls 工作簿的所有颜色");
    if tables.palette.colors != crate::xls_style::DEFAULT_PALETTE {
        let mut colors = 56u16.to_le_bytes().to_vec();
        for rgb in &tables.palette.colors[8..] {
            colors.extend_from_slice(rgb);
            colors.push(0);
        }
        rec(&mut g, 0x0092, &colors);
    }
    g.extend_from_slice(TPL_FONTS_XFS);

    let base_xfs = tables.base_xfs;
    let total_xfs = usize::from(base_xfs) + tables.xfs.len();
    anyhow::ensure!(
        total_xfs <= MAX_BIFF8_XFS,
        "工作簿单元格样式组合达到 {} 种，超出 .xls 的上限 {} 种，请合并样式或另存为 .xlsx",
        total_xfs,
        MAX_BIFF8_XFS
    );
    anyhow::ensure!(
        tables.formats.len() <= crate::xls_style::MAX_CUSTOM_FORMATS,
        "工作簿用了 {} 种自定义数字格式，.xls 最多保存 {} 种，超出后 Excel 会丢失格式或打不开文件。请合并相近的格式，或另存为 .xlsx",
        tables.formats.len(),
        crate::xls_style::MAX_CUSTOM_FORMATS
    );
    for (id, code) in &tables.formats {
        let encoded = encode_xl_unicode_str_checked(
            code,
            MAX_BIFF_BODY - 2,
            "自定义数字格式过长，超出 BIFF8 FORMAT 记录 8224 字节上限",
        )?;
        let mut b = Vec::with_capacity(2 + encoded.len());
        b.extend_from_slice(&w16(*id));
        b.extend_from_slice(&encoded);
        anyhow::ensure!(
            b.len() <= MAX_BIFF_BODY,
            "自定义数字格式过长，超出 BIFF8 FORMAT 记录 8224 字节上限"
        );
        rec(&mut g, FORMAT, &b);
    }
    for body in &tables.fonts.added {
        rec(&mut g, FONT, body);
    }
    for x in &tables.xfs {
        g.extend_from_slice(&xf_record_abs(x, base_xfs));
    }
    g.extend_from_slice(TPL_STYLE);

    let mut patch_at: Vec<usize> = Vec::new();
    for s in &wb.sheets {
        let mut b = Vec::new();
        b.extend_from_slice(&w32(0)); // 占位
        b.extend_from_slice(&w16(match s.visibility() {
            crate::SheetVisibility::Visible => 0,
            crate::SheetVisibility::Hidden => 1,
            crate::SheetVisibility::VeryHidden => 2,
        }));
        let units: Vec<u16> = s.name.encode_utf16().collect();
        debug_assert!((1..=31).contains(&units.len()));
        b.push(units.len() as u8);
        b.push(1);
        for u in units {
            b.extend_from_slice(&u.to_le_bytes());
        }
        patch_at.push(g.len() + 4);
        rec(&mut g, BOUNDSHEET, &b);
    }
    // Prepare built-in Print_Area / Print_Titles / _FilterDatabase NAME records BEFORE
    // emitting SUPBOOK/EXTERNSHEET so their self-workbook extern entries are registered,
    // and emit them AFTER user-defined and _xlfn.* NAMEs so 1-based PtgName indices stay intact.
    let mut builtin_names = crate::xls_print_names::encode_builtin_print_names(wb, &mut externs);
    builtin_names.extend(crate::xls_autofilter::encode_filter_database_names(wb, &mut externs));
    if names.user.len() + names.future.len() + builtin_names.len() > crate::xls_formula::MAX_NAME_RECORDS {
        return Err(crate::xls_formula::name_records_full());
    }

    // 跨表引用要先有 SUPBOOK（本簿自引用）和 EXTERNSHEET 条目表
    if !externs.is_empty() {
        // 0 = 本簿自引用
        let mut sb = Vec::new();
        sb.extend_from_slice(&w16(wb.sheets.len().min(65535) as u16));
        sb.extend_from_slice(&w16(0x0401)); // 自引用标记
        rec(&mut g, SUPBOOK, &sb);

        // 1.. 外部簿：ctab + 文件名 + 各表名 + EXTERNNAME + XCT/CRN 缓存
        let book_filters = (!externs.books.is_empty()).then(|| crate::xlinks::build_book_filters(wb));
        for b in &externs.books {
            emit_external_supbook(&mut g, b)?;
            let Some(&Some(link_idx)) = book_owners.get(&b.file.to_lowercase()) else {
                bail!("无法区分同名外部工作簿的来源，未生成 XLS。请核对来源后另存为 XLSX");
            };
            {
                let link = &wb.links[link_idx];
                let resolved = book_filters
                    .as_ref()
                    .and_then(|fs| fs.get(link_idx))
                    .map(|bf| bf.resolve(&link.sheets, &link.defined_names));
                emit_external_supbook_cache(&mut g, link, b.sheets.len(), resolved.as_ref())?;
            }
        }
        // 外部簿后是 add-in（2007+ 的 _xlfn 函数名靠它挂）
        if externs.addin {
            let mut sb = Vec::new();
            sb.extend_from_slice(&w16(1));
            // 加插件 SUPBOOK 的标记字节是 0x3A01（实测，不是 0x013A）
            sb.extend_from_slice(&w16(0x3A01));
            rec(&mut g, SUPBOOK, &sb);
        }

        if externs.uses_same_sheet() {
            // ctab=0, cch=1, compressed U+0000 (MS-XLS §2.4.271).
            rec(&mut g, SUPBOOK, &[0, 0, 1, 0, 0, 0]);
        }

        emit_externsheet(&mut g, &externs)?;
    }

    // 定义名称 + _xlfn 名（索引必须与 ptgName 一致：先用户名称，再未来函数）
    // MS-XLS Lbl.itab: 0 = 全局，1..=N = 1-based 工作表索引；wb.names 的 scope 为 0-based。
    for (i, (name, scope, rgce)) in names.user.iter().enumerate() {
        let itab = scope.map(|s| s + 1);
        let mut body = crate::xls_formula::name_record(name, itab, rgce, false);
        if wb.is_name_hidden(name, *scope) {
            body[0] |= 1;
        }
        body.extend_from_slice(names.user_rgcb(i));
        anyhow::ensure!(
            body.len() <= 8224,
            "定义名称「{name}」编译后的 BIFF8 NAME 记录超过 8224 字节上限"
        );
        rec(&mut g, NAME, &body);
    }
    for f in names.future.iter() {
        let body = crate::xls_formula::name_record(f, None, &crate::xls_formula::future_rgce(), true);
        rec(&mut g, NAME, &body);
    }
    for body in &builtin_names {
        rec(&mut g, NAME, body);
    }
    note_drawings.write_globals(&mut g);
    sst.write_records(&mut g);
    rec(&mut g, EOF, &[]);

    // 回填每张表的 BOF 偏移
    let offset_error = ".xls 的 Workbook 流超过 32 位工作表偏移上限";
    let mut base = u32::try_from(g.len()).context(offset_error)?;
    for (i, s) in sheets.iter().enumerate() {
        g[patch_at[i]..patch_at[i] + 4].copy_from_slice(&base.to_le_bytes());
        let size = u32::try_from(s.len()).context(offset_error)?;
        base = base.checked_add(size).context(offset_error)?;
    }

    let mut stream = g;
    let target_cap = (base as usize).max(4096);
    if target_cap > stream.capacity() {
        stream.reserve_exact(target_cap - stream.len());
    }
    for s in sheets {
        stream.extend_from_slice(&s);
    }
    // 小于 4096 字节的流会落进 CFB 的 mini-stream，部分读取器（calamine/旧版 Excel）
    // 处理得不好；补零到 4096 之后，EOF 后面的字节会被忽略。
    if stream.len()<4096 {
        // Keep the padding an integral number of empty BIFF records for
        // readers which walk every header while decrypting the stream.
        let padding=(4096-stream.len()).div_ceil(4)*4;
        stream.resize(stream.len()+padding,0);
    }

    if let Some(cipher)=cipher {cipher.encrypt(&mut stream)?;}
    Ok(stream)
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Sheet, Value};

    fn sample() -> Workbook {
        let mut wb = Workbook::new_blank();
        let mut sh = Sheet::new("发票");
        sh.set(0, 0, crate::model::Cell {
            value: Value::Text("标题".into()),
            formula: None,
        });
        let st = CellStyle {
            bold: true,
            size: 22.0,
            ..Default::default()
        };
        let id = wb.styles.intern(st);
        sh.set_style(0, 0, id);
        sh.set(1, 0, crate::model::Cell {
            value: Value::Number(42.5),
            formula: None,
        });
        sh.merges.push((0, 0, 0, 1));
        sh.cols.set(0, 140.0);
        wb.sheets = vec![sh];
        wb
    }

    #[test]
    fn round_trips_values_and_style_through_xls() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let p = dir.join("t.xls");
        write(&p, &sample()).unwrap();
        let back = crate::xlsx::load(&p).unwrap();
        let sh = &back.sheets[0];
        assert_eq!(sh.name, "发票");
        match &sh.get(0, 0).unwrap().value {
            Value::Text(t) => assert_eq!(t.as_ref(), "标题"),
            v => panic!("A1 应为文本，得到 {v:?}"),
        }
        let st = back.styles.get(sh.style_of(0, 0));
        assert!(st.bold, "粗体应保留");
        assert!((st.size - 22.0).abs() < 0.1, "字号 {}", st.size);
        match &sh.get(1, 0).unwrap().value {
            Value::Number(n) => assert!((n - 42.5).abs() < 1e-9),
            v => panic!("A2 应为数字，得到 {v:?}"),
        }
        assert_eq!(sh.merges, vec![(0, 0, 0, 1)], "合并区应保留");
        assert!((sh.cols.size(0) - 140.0).abs() < 1.5, "列宽 {}", sh.cols.size(0));
    }

    #[test]
    fn fresh_xls_has_matching_tab_ids_and_one_window_per_sheet() {
        let mut wb = sample();
        wb.sheets.push(Sheet::new("默认"));
        let mut frozen = Sheet::new("冻结");
        frozen.freeze = Some((1, 2));
        wb.sheets.push(frozen);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("views.xls");
        write_atomic_payload(&path, &wb).unwrap();
        let cf = crate::cfb::Compound::open(std::fs::read(&path).unwrap()).unwrap();
        let data = cf.stream_by_path("Workbook").unwrap();
        let layout = crate::biff8_reloc::WorkbookLayout::parse(&data).unwrap();
        let mut tab_ids = Vec::new();
        let mut windows = Vec::new();
        let mut off = 0;
        while off < layout.trailing_start {
            let tag = u16::from_le_bytes(data[off..off + 2].try_into().unwrap());
            let len = u16::from_le_bytes(data[off + 2..off + 4].try_into().unwrap()) as usize;
            let body = &data[off + 4..off + 4 + len];
            if tag == 0x013d {
                tab_ids.extend_from_slice(body);
            } else if tag == crate::xls_layout::WINDOW2 {
                assert_eq!(body.len(), 18);
                windows.push(u16::from_le_bytes([body[0], body[1]]));
            }
            off += 4 + len;
        }
        assert_eq!(tab_ids, [1, 0, 2, 0, 3, 0]);
        assert_eq!(windows, [0x06b6, 0x00b6, 0x01be]);
    }

    #[test]
    fn xls_zoom_round_trips_per_sheet_with_and_without_frozen_panes() {
        let mut wb = sample();
        wb.sheets[0].zoom_scale = 65;
        let mut details = Sheet::new("Details");
        details.zoom_scale = 125;
        details.freeze = Some((3, 1));
        wb.sheets.push(details);
        wb.sheets.push(Sheet::new("Default"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zoom.xls");
        write(&path, &wb).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        let views: Vec<_> = back.sheets.iter().map(|s| (s.zoom_scale, s.freeze)).collect();
        assert_eq!(views, [(65, None), (125, Some((3, 1))), (100, None)]);

        let meta = crate::xls_layout::read(&path).unwrap();
        let fallback: Vec<_> = meta.sheets.iter().map(|s| s.zoom_scale).collect();
        assert_eq!(fallback, [Some(65), Some(125), None]);
    }

    #[test]
    fn preserves_asymmetric_colored_borders_and_both_diagonals_in_xls() {
        use crate::style::Border;
        use crate::style_ext::DiagBorder;

        let mut wb = sample();
        wb.sheets[0].merges.clear();
        let edges = [
            Border {
                style: 1,
                color: [33, 55, 77],
            },
            Border {
                style: 4,
                color: [12, 82, 151],
            },
            Border {
                style: 8,
                color: [113, 22, 50],
            },
            Border {
                style: 6,
                color: [151, 81, 3],
            },
        ];
        let diagonal = DiagBorder {
            style: "dashed".into(),
            color: [46, 109, 85],
            color_theme: None,
            up: true,
            down: true,
        };
        let id = wb.styles.intern(CellStyle {
            border: edges,
            diagonal: Some(diagonal.clone()),
            ..Default::default()
        });
        wb.sheets[0].set_style(0, 0, id);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("colored_borders.xls");
        write(&path, &wb).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        let style = back.styles.get(back.sheets[0].style_of(0, 0));
        assert_eq!(style.border, edges);
        assert_eq!(style.diagonal.as_ref(), Some(&diagonal));
    }

    #[test]
    fn xls_distinguishes_builtin_short_dates_from_explicit_date_formats() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dates.xls");
        let mut wb = Workbook::new_blank();
        let formats = ["mm-dd-yy", "yyyy-mm-dd", "yyyy/m/d"];
        let serial = Value::Number(46342.0);
        for (col, format) in formats.iter().enumerate() {
            let id = wb.styles.intern(CellStyle { format: (*format).into(), ..Default::default() });
            wb.sheets[0].set(0, col as u32, crate::model::Cell { value: serial.clone(), formula: None });
            wb.sheets[0].set_style(0, col as u32, id);
        }
        assert_eq!(builtin_id(formats[0]), Some(14));
        assert_eq!(builtin_id(formats[1]), None);
        write(&path, &wb).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        for (col, format) in formats.iter().enumerate() {
            let col = col as u32;
            assert_eq!(back.styles.get(back.sheets[0].style_of(0, col)).format, *format);
            assert_eq!(back.sheets[0].value(0, col), serial);
        }
        assert_eq!(back.display_cell(0, 0, 0), crate::style::format_value(&serial, "mm-dd-yy"));
        assert_eq!(back.display_cell(0, 0, 1), "2026-11-16");
        assert_eq!(back.display_cell(0, 0, 2), "2026/11/16");
    }

    #[test]
    fn writes_formula_records() {
        let mut wb = sample();
        wb.sheets[0].set(2, 0, crate::model::Cell {
            value: Value::Number(3.0),
            formula: Some("=1+2".into()),
        });
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let p = dir.join("f.xls");
        write(&p, &wb).unwrap();

        // 文件里必须真的有一条 FORMULA 记录（0x0006），而不是把公式降级成值
        let cf = crate::cfb::Compound::open(std::fs::read(&p).unwrap()).unwrap();
        let stream = cf.stream_by_path("Workbook").unwrap();
        let mut i = 0usize;
        let mut found = false;
        while i + 4 <= stream.len() {
            let t = u16::from_le_bytes([stream[i], stream[i + 1]]);
            let l = u16::from_le_bytes([stream[i + 2], stream[i + 3]]) as usize;
            if t == 0x0006 {
                found = true;
                break;
            }
            let n = (i + 4 + l).min(stream.len());
            if n <= i {
                break;
            }
            i = n;
        }
        assert!(found, "应写出 FORMULA 记录");

        // 再读回来：值仍是公式算出来的 3
        let back = crate::xlsx::load(&p).unwrap();
        match &back.sheets[0].get(2, 0).unwrap().value {
            Value::Number(n) => assert!((n - 3.0).abs() < 1e-9),
            v => panic!("应为 3，得到 {v:?}"),
        }
    }

    #[test]
    fn round_trips_calc_mode_through_xls() {
        let dir = std::env::temp_dir().join("sc_xls_calc_mode");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(format!("calc_{}.xls", std::process::id()));
        let mut wb = sample();
        wb.calc_manual = true;
        write(&p, &wb).unwrap();
        let back = crate::xlsx::load(&p).unwrap();
        assert!(back.calc_manual, "BIFF CALCMODE 手动模式应读回");
        // 旧实现把 CALCMODE 插在全局流 BOF 之后；Excel/WPS 都忽略，按自动模式打开。
        // 这里额外锁定记录位置：必须位于第一张工作表 BOF 之后；这是 Excel/WPS
        // 识别逐表 CALCMODE 的必要条件（本断言不声称已验证每条记录都紧邻）。
        let bytes = std::fs::read(&p).unwrap();
        let cf = crate::cfb::Compound::open(bytes).unwrap();
        let stream = cf.stream_by_path("Workbook").unwrap();
        let mut i = 0usize;
        let mut sheet_bof = None;
        let mut calc_at = None;
        while i + 4 <= stream.len() {
            let t = u16::from_le_bytes([stream[i], stream[i + 1]]);
            let l = u16::from_le_bytes([stream[i + 2], stream[i + 3]]) as usize;
            if t == BOF && i + 8 <= stream.len() {
                let dt = u16::from_le_bytes([stream[i + 6], stream[i + 7]]);
                if dt == 0x0010 && sheet_bof.is_none() {
                    sheet_bof = Some(i);
                }
            }
            if t == CALCMODE && calc_at.is_none() {
                calc_at = Some(i);
            }
            let n = (i + 4 + l).min(stream.len());
            if n <= i {
                break;
            }
            i = n;
        }
        assert!(
            sheet_bof.is_some() && calc_at.is_some() && calc_at > sheet_bof,
            "CALCMODE 必须在工作表 BOF 之后（Excel/WPS 才认）：bof={sheet_bof:?} calc={calc_at:?}"
        );
        wb.calc_manual = false;
        write(&p, &wb).unwrap();
        let back = crate::xlsx::load(&p).unwrap();
        assert!(!back.calc_manual, "BIFF CALCMODE 自动模式应读回");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn unsupported_formula_save_keeps_target_and_reports_compatibility() {
        let dir = std::env::temp_dir().join(format!(
            "sc_xls_unsupported_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("keep.xls");
        std::fs::write(&target, b"ORIGINAL").unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].set(0, 0, crate::model::Cell {
            value: Value::Number(7.0),
            formula: Some("=SUM(A1#)".into()),
        });
        let err = write(&target, &wb).expect_err("溢出引用不能写 .xls");
        let text = format!("{err:#}");
        assert!(text.contains("兼容提示"), "应给兼容提示：{text}");
        assert!(text.contains("Data!A1"), "应指出单元格：{text}");
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL", "失败不得覆盖目标");
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().formula.as_deref(), Some("=SUM(A1#)"));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(7.0));

        // 同一工作簿用 xlsx 保存仍保留公式和缓存，不是只在内存里假装。
        let xlsx = dir.join("keep.xlsx");
        crate::xlsx::save(&xlsx, &wb).unwrap();
        let back = crate::xlsx::load(&xlsx).unwrap();
        assert_eq!(back.sheets[0].get(0, 0).unwrap().formula.as_deref(), Some("=SUM(A1#)"));
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(7.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rk_and_sst_continue_roundtrip_calamine_and_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sst_rk.xls");
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.name = "海量对账".into();
        // 构造超过 8224 字节 SST 上限的重复中文与 ASCII 共享字符串（触发 SST + CONTINUE + LABELSST）
        for i in 0..320u32 {
            let s = format!("华东大区_往来科目_凭证摘要明细_第{i:04}组_重复共享文本测试");
            sh.set(i * 2, 0, crate::model::Cell { value: Value::Text(s.clone().into()), formula: None });
            sh.set(i * 2 + 1, 0, crate::model::Cell { value: Value::Text(s.into()), formula: None });
            let ascii_dup = format!("DEPT_CODE_{i:04}_REPEATED_ASCII_ENTRY");
            sh.set(i * 2, 1, crate::model::Cell { value: Value::Text(ascii_dup.clone().into()), formula: None });
            sh.set(i * 2 + 1, 1, crate::model::Cell { value: Value::Text(ascii_dup.into()), formula: None });
        }
        // 唯一字符串仍走内联 LABEL
        sh.set(0, 2, crate::model::Cell { value: Value::Text("唯一内联备注_Unique".into()), formula: None });
        // 各类数值：整数 RK、二进制定点 RK、百分位 RK、不可损压缩的普通 NUMBER、负零
        let nums = [0.0, -0.0, 100.0, -42.0, 42.5, 12.34, -9876.54, std::f64::consts::PI, 1e-12];
        for (idx, &n) in nums.iter().enumerate() {
            sh.set(idx as u32, 3, crate::model::Cell { value: Value::Number(n), formula: None });
        }

        write(&p, &wb).unwrap();
        assert!(!crate::cfb::has_encrypted_package_file(&p));

        let stream = crate::cfb::read_workbook_stream_file(&p).expect("应直接按扇区读出 Workbook 流");
        let mut has_sst = false;
        let mut has_continue = false;
        let mut has_labelsst = false;
        let mut has_rk = false;
        let mut pos = 0usize;
        while pos + 4 <= stream.len() {
            let t = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
            let l = u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]) as usize;
            has_sst |= t == SST;
            has_continue |= t == CONTINUE;
            has_labelsst |= t == LABELSST;
            has_rk |= t == RK;
            let next = (pos + 4 + l).min(stream.len());
            if next <= pos {
                break;
            }
            pos = next;
        }
        assert!(has_sst && has_continue && has_labelsst, "应写出 SST + CONTINUE + LABELSST");
        assert!(has_rk, "整数/定点数应写出紧凑 RK 记录");

        // 1) 主路径（calamine + 单遍流式样式/版面）读回校验
        let back_calamine = crate::xlsx::load(&p).unwrap();
        // 2) 内置兜底读取器读回校验
        let back_builtin = crate::xls_read::load(&p).unwrap();

        for back in [&back_calamine, &back_builtin] {
            let bsh = &back.sheets[0];
            for i in 0..320u32 {
                let expected = format!("华东大区_往来科目_凭证摘要明细_第{i:04}组_重复共享文本测试");
                assert_eq!(bsh.value(i * 2, 0), Value::Text(expected.clone().into()));
                assert_eq!(bsh.value(i * 2 + 1, 0), Value::Text(expected.into()));
                let exp_ascii = format!("DEPT_CODE_{i:04}_REPEATED_ASCII_ENTRY");
                assert_eq!(bsh.value(i * 2, 1), Value::Text(exp_ascii.clone().into()));
                assert_eq!(bsh.value(i * 2 + 1, 1), Value::Text(exp_ascii.into()));
            }
            assert_eq!(bsh.value(0, 2), Value::Text("唯一内联备注_Unique".into()));
            for (idx, &n) in nums.iter().enumerate() {
                match bsh.value(idx as u32, 3) {
                    Value::Number(got) => assert!((got - n).abs() == 0.0, "数值 #{idx} 失真: {got} vs {n}"),
                    other => panic!("数值 #{idx} 类型错误: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn lossy_features_detects_pivots_cell_images_arrays_and_scenarios() {
        let mut wb = Workbook::new_blank();
        assert!(lossy_features(&wb).is_empty());

        wb.sheets[0].arrays.push((crate::model::CellRef::new(0, 0), (0, 0, 1, 1)));
        assert!(lossy_features(&wb).iter().any(|w| w.contains("数组")));

        wb.sheets[0].arrays.clear();
        wb.sheets[0].scenarios.push(crate::scenarios::Scenario::new("乐观"));
        assert!(lossy_features(&wb).iter().any(|w| w.contains("方案")));

        wb.sheets[0].scenarios.clear();
        let mut run = crate::richtext::RichRun::plain("富文本");
        run.bold = true;
        wb.sheets[0].set(0, 0, crate::model::Cell { value: Value::Text("富文本".into()), formula: None });
        wb.sheets[0].rich.insert((0, 0), vec![run]);
        assert!(lossy_features(&wb).is_empty());

        wb.sheets[0].rich.clear();
        wb.cell_images.insert(
            "img1".into(),
            crate::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0u8; 4]),
                ext: "png".into(),
                alt: String::new(),
                width: 1,
                height: 1,
            },
        );
        assert!(lossy_features(&wb).iter().any(|w| w.contains("嵌入式单元格图片")));

        wb.cell_images.clear();
        wb.pivots.push(crate::pivot_engine::PivotTableModel::new(
            "P1".into(),
            "Sheet1".into(),
            None,
            0,
            (0, 0),
            crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 1, 1),
                rows: vec![],
                cols: vec![],
                values: vec![],
                filters: vec![],
                layout: Default::default(),
            },
        ));
        assert!(lossy_features(&wb).iter().any(|w| w.contains("数据透视表")));
        wb.sheets[0].threads.insert(
            crate::model::CellRef::new(0, 0),
            crate::notes::ThreadedComment { r: 0, c: 0, resolved: false, entries: Vec::new() },
        );
        let warnings = compatibility_warnings(&wb);
        assert!(warnings.iter().any(|w| w.contains("数据透视表仅支持部分布局")));
        assert!(warnings.iter().any(|w| w.contains("传统批注摘要") && w.contains("解决状态")));
    }

    #[test]
    fn multisheet_partial_cf_and_table_write_preserves_supported_objects_and_warns() {
        use crate::cf::{CfBlock, CfKind, CfOp, CfRule, Cfvo, Dxf};
        use crate::model::Cell;
        use crate::sort_filter::{CmpOp, Criterion, Filter};
        use crate::table::Table;
        use std::collections::BTreeMap;

        let mut wb = Workbook::new_blank();

        // Sheet A: 4-rule classic CF (chunked to ccf=3 + ccf=1) + ordinary Table with totals row
        wb.sheets[0].name = "经典汇总".into();
        {
            let sa = &mut wb.sheets[0];
            for (c, hdr) in ["编号", "品名", "金额"].iter().enumerate() {
                sa.set(0, c as u32, Cell { value: Value::Text((*hdr).into()), formula: None });
            }
            for r in 1..=2u32 {
                sa.set(r, 0, Cell { value: Value::Text(format!("A0{r}").into()), formula: None });
                sa.set(r, 1, Cell { value: Value::Text("商品".into()), formula: None });
                sa.set(r, 2, Cell { value: Value::Number((r * 15) as f64), formula: None });
            }
            sa.set(3, 0, Cell { value: Value::Text("合计".into()), formula: None });
            sa.set(3, 2, Cell { value: Value::Number(45.0), formula: Some("=SUBTOTAL(109,C2:C3)".into()) });

            let colors = [[255, 0, 0], [0, 176, 80], [0, 112, 192], [255, 192, 0]];
            let mut rules = Vec::new();
            for (i, rgb) in colors.iter().enumerate() {
                let dxf = sa.cf.dxfs.len();
                sa.cf.dxfs.push(Dxf {
                    bold: i % 2 == 0,
                    fill: Some(*rgb),
                    ..Default::default()
                });
                rules.push(CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: ((i + 1) * 10).to_string(),
                        b: String::new(),
                        dxf,
                    },
                    stop: i % 2 == 1,
                    priority: (i + 1) as u32,
                });
            }
            sa.cf.blocks.push(CfBlock {
                ranges: vec![(1, 2, 2, 2)],
                rules,
                pivot: false,
            });
            sa.tables.push(Table {
                name: "ValidTableA".into(),
                display: "ValidTableA".into(),
                range: (0, 0, 3, 2),
                columns: vec!["编号".into(), "品名".into(), "金额".into()],
                column_ids: vec![1, 2, 3],
                header_row: true,
                totals_row: true,
                style_name: "TableStyleMedium2".into(),
                totals_fns: vec!["none".into(), "none".into(), "sum".into()],
                calculated_columns: BTreeMap::new(),
                filter: None,
            });
        }

        // Sheet B: unsupported DataBar CF + classic CF + unsupported CalcCol/Filtered tables + valid Table
        let mut sb = Sheet::new("扩展对象");
        for (c, hdr) in ["键", "值"].iter().enumerate() {
            sb.set(0, c as u32, Cell { value: Value::Text((*hdr).into()), formula: None });
            sb.set(0, (c + 4) as u32, Cell { value: Value::Text((*hdr).into()), formula: None });
            sb.set(0, (c + 8) as u32, Cell { value: Value::Text((*hdr).into()), formula: None });
        }
        sb.set(1, 0, Cell { value: Value::Text("K1".into()), formula: None });
        sb.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        sb.set(1, 4, Cell { value: Value::Text("F1".into()), formula: None });
        sb.set(1, 5, Cell { value: Value::Number(200.0), formula: None });
        sb.set(1, 8, Cell { value: Value::Text("V1".into()), formula: None });
        sb.set(1, 9, Cell { value: Value::Number(300.0), formula: None });

        let dxf_b = sb.cf.dxfs.len();
        sb.cf.dxfs.push(Dxf { italic: true, fill: Some([198, 239, 206]), ..Default::default() });
        sb.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 1, 1)],
            rules: vec![CfRule {
                kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sb.cf.blocks.push(CfBlock {
            ranges: vec![(1, 9, 1, 9)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::GreaterEq,
                    a: "100".into(),
                    b: String::new(),
                    dxf: dxf_b,
                },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });

        let mut calc_cols = BTreeMap::new();
        calc_cols.insert("值".into(), "=A2*2".into());
        sb.tables.push(Table {
            name: "CalcTableB".into(),
            display: "CalcTableB".into(),
            range: (0, 0, 1, 1),
            columns: vec!["键".into(), "值".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: calc_cols,
            filter: None,
        });
        let mut active_flt = Filter::new(0, 4, 1, 5);
        active_flt.criteria.insert(5, Criterion::new(CmpOp::Gt, "50"));
        sb.tables.push(Table {
            name: "FilterTableB".into(),
            display: "FilterTableB".into(),
            range: (0, 4, 1, 5),
            columns: vec!["键".into(), "值".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: Some(Box::new(active_flt)),
        });
        sb.tables.push(Table {
            name: "ValidTableB".into(),
            display: "ValidTableB".into(),
            range: (0, 8, 1, 9),
            columns: vec!["键".into(), "值".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium9".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        wb.sheets.push(sb);

        // 1. lossy_features preserves expected substrings AND reports exact degraded sheet/table details
        let warns = lossy_features(&wb);
        let cf_warn = warns
            .iter()
            .find(|w| w.contains("部分条件格式规则"))
            .expect("must report CF warning");
        assert!(cf_warn.contains("扩展对象"), "CF warning must name Sheet B: {cf_warn}");
        assert!(!cf_warn.contains("经典汇总"), "CF warning must not blame Sheet A: {cf_warn}");

        let tbl_warn = warns
            .iter()
            .find(|w| w.contains("部分超级表"))
            .expect("must report Table warning");
        assert!(tbl_warn.contains("扩展对象!CalcTableB"), "Table warning must name CalcTableB: {tbl_warn}");
        assert!(tbl_warn.contains("扩展对象!FilterTableB"), "Table warning must name FilterTableB: {tbl_warn}");
        assert!(!tbl_warn.contains("ValidTableA"), "Table warning must not blame ValidTableA: {tbl_warn}");
        assert!(!tbl_warn.contains("ValidTableB"), "Table warning must not blame ValidTableB: {tbl_warn}");

        // 2. Write .xls and verify every emitted CONDFMT record strictly enforces 1 <= ccf <= 3
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("multisheet_partial.xls");
        write(&out, &wb).expect("xls_write::write must succeed with partial CF/Table support");

        let stream = crate::cfb::read_workbook_stream_file(&out).unwrap();
        let mut condfmt_ccfs = Vec::new();
        let mut p = 0usize;
        while p + 4 <= stream.len() {
            let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
            let len = u16::from_le_bytes([stream[p + 2], stream[p + 3]]) as usize;
            if p + 4 + len > stream.len() {
                break;
            }
            if tag == crate::xls_cf::CONDFMT && len >= 2 {
                let ccf = u16::from_le_bytes([stream[p + 4], stream[p + 5]]);
                assert!((1..=3).contains(&ccf), "emitted CONDFMT violated ccf 1..=3: {ccf}");
                condfmt_ccfs.push(ccf);
            }
            p += 4 + len;
        }
        // Sheet A: 4 rules -> [3, 1]; Sheet B: 1 surviving classic rule -> [1]
        assert_eq!(condfmt_ccfs, vec![3, 1, 1]);

        // 3. Reload via xlsx::load_diag: Sheet A's 4 CF rules & ValidTableA + Sheet B's classic CF & ValidTableB survive!
        let (re, diag) = crate::xlsx::load_diag(&out).unwrap();
        assert!(!diag.has_fatal(), "reopened .xls must not be fatal: {:?}", diag.problems);
        assert_eq!(re.sheets.len(), 2);

        let re_a = &re.sheets[0];
        let a_rules: usize = re_a.cf.blocks.iter().map(|b| b.rules.len()).sum();
        assert_eq!(a_rules, 4, "Sheet A's 4 classic CF rules must survive despite Sheet B's DataBar");
        assert_eq!(re_a.tables.len(), 1);
        assert_eq!(re_a.tables[0].name, "ValidTableA");
        assert_eq!(re_a.tables[0].range, (0, 0, 3, 2));
        assert!(re_a.tables[0].totals_row);

        let re_b = &re.sheets[1];
        let b_rules: usize = re_b.cf.blocks.iter().map(|b| b.rules.len()).sum();
        assert_eq!(b_rules, 1, "Sheet B's classic CF block must survive while DataBar is skipped");
        assert_eq!(re_b.tables.len(), 1, "Sheet B's ValidTableB must survive while Calc/Filter tables are skipped");
        assert_eq!(re_b.tables[0].name, "ValidTableB");
        assert_eq!(re_b.tables[0].range, (0, 8, 1, 9));
        assert_eq!(re_b.tables[0].style_name, "TableStyleMedium9");
    }

    #[test]
    fn styled_parallel_banding_matches_sequential_bytes_and_roundtrips_styles() {
        use crate::model::Cell;
        let mut wb = Workbook::new_blank();
        let s_bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            color: [180, 0, 0],
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let s_row = wb.styles.intern(crate::style::CellStyle {
            italic: true,
            fill: Some([230, 240, 255]),
            ..Default::default()
        });
        let s_col = wb.styles.intern(crate::style::CellStyle {
            halign: 2,
            format: "0.00%".into(),
            ..Default::default()
        });
        let s_uniform = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            halign: 1,
            ..Default::default()
        });
        let s_blank = wb.styles.intern(crate::style::CellStyle {
            fill: Some([255, 250, 200]),
            ..Default::default()
        });

        let sh = &mut wb.sheets[0];
        // 2,500 rows × 8 cols = 20,000 cells (>= 16,384 threshold across 10 pages -> multiple parallel bands)
        sh.col_styles.insert(2, s_col);
        for r in 0..2_500u32 {
            if r % 10 == 0 {
                sh.row_styles.insert(r, s_row);
            }
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None }); // RK int
            sh.set(r, 1, Cell { value: Value::Number(r as f64 + 0.123456789), formula: None }); // IEEE float
            sh.set(r, 2, Cell { value: Value::Number((r % 100) as f64 / 100.0), formula: None }); // inherits col_style (or row_style on r%10==0)
            sh.set(r, 3, Cell { value: Value::Text(format!("ROW-{}", r % 17).into()), formula: None });
            sh.set(r, 4, Cell { value: Value::Bool(r % 2 == 0), formula: None });
            sh.set(r, 5, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
            sh.set(r, 6, Cell { value: Value::Number((r * 3) as f64), formula: None });
            sh.set(r, 7, Cell { value: Value::Number((r * 5) as f64), formula: None });
            if r % 7 == 0 {
                sh.set_style(r, 0, s_bold);
            }
            if r % 13 == 0 {
                // Styled empty cell -> BLANK record with explicit style
                sh.set_style(r, 8, s_blank);
            }
        }
        // Create a Uniform StyleColumn on col 6 across an entire 256-row page (rows 256..512)
        for r in 256..512u32 {
            sh.set_style(r, 6, s_uniform);
        }

        // Compare parallel styled banding stream vs sequential stream byte-for-byte!
        let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let books: Vec<crate::xls_formula::BookSheets> = Vec::new();
        let mut tables = Tables::new();
        let sst = XlsSst::from_workbook(&wb, &mut tables).unwrap();
        let mut styles_cache = Vec::new();
        let mut xf_table = vec![u16::MAX; wb.styles.len()];
        for sid in 0..wb.styles.len() {
            xf_table[sid] = tables.xf_for_id(&wb.styles, sid as u16);
        }
        let note_drawings = notes::NoteDrawings::new(&wb).unwrap();
        let mut externs = crate::xls_formula::Externs::default();
        let mut names = crate::xls_formula::NameSpace::default();
        let mut par_xf = |sid: u16| xf_table[usize::from(sid)];
        let par_bytes = sheet_stream_with_xf(
            &wb.sheets[0],
            0,
            true,
            &sheet_names,
            None,
            &books,
            &mut par_xf,
            Some(&xf_table),
            &sst,
            &note_drawings,
            false,
            &[],
            &[],
            &HashMap::new(),
        )
        .expect("parallel styled sheet_stream must succeed");

        let mut next_table_id = 1u32;
        let mut seen_table_names = std::collections::HashSet::new();
        let seq_bytes = sheet_stream(
            &wb.sheets[0],
            0,
            true,
            &sheet_names,
            &mut externs,
            &mut names,
            &books,
            &wb.styles,
            &mut tables,
            &mut styles_cache,
            &sst,
            &note_drawings,
            false,
            &mut next_table_id,
            &mut seen_table_names,
            &HashMap::new(),
        )
        .expect("sheet_stream must succeed");
        // Also compare directly against forced-sequential `ro_xf_table: None`.
        let mut seq_xf = |sid: u16| xf_table[usize::from(sid)];
        let forced_seq_bytes = sheet_stream_with_xf(
            &wb.sheets[0],
            0,
            true,
            &sheet_names,
            Some((&mut externs, &mut names)),
            &books,
            &mut seq_xf,
            None,
            &sst,
            &note_drawings,
            false,
            &[],
            &[],
            &HashMap::new(),
        )
        .expect("forced sequential sheet_stream_with_xf must succeed");
        assert_eq!(par_bytes, forced_seq_bytes, "styled parallel banding must match sequential BIFF8 stream byte-for-byte");
        assert_eq!(par_bytes, seq_bytes);

        // Full .xls write + reload roundtrip check on values & style precedence (explicit > row > col > 0)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("styled_parallel.xls");
        write(&path, &wb).expect("xls_write::write must succeed");
        let (re, diag) = crate::xlsx::load_diag(&path).expect("reload styled_parallel.xls");
        assert!(!diag.has_fatal(), "fatal load diagnostics: {:?}", diag.problems);
        let rsh = &re.sheets[0];
        assert_eq!(rsh.value(0, 0), Value::Number(0.0));
        match rsh.value(1000, 1) {
            Value::Number(n) => assert!((n - 1000.123456789).abs() < 1e-9),
            other => panic!("expected IEEE float at (1000, 1), got {other:?}"),
        }
        assert_eq!(rsh.value(1234, 3), Value::Text(format!("ROW-{}", 1234 % 17).into()));
        assert_eq!(rsh.value(2499, 4), Value::Bool(false));
        assert_eq!(rsh.value(2499, 5), Value::Error(crate::formula::ErrKind::Div0));
        // Explicit cell style wins over row_style at (0, 0)
        let st_0_0 = re.styles.get(rsh.style_of(0, 0));
        assert!(st_0_0.bold && st_0_0.format == "#,##0.00");
        // Row style wins over col_style at (10, 2)
        let st_10_2 = re.styles.get(rsh.style_of(10, 2));
        assert!(st_10_2.italic && st_10_2.fill.is_some());
        // Col style applies at (11, 2)
        let st_11_2 = re.styles.get(rsh.style_of(11, 2));
        assert_eq!(st_11_2.format, "0.00%");
        // Uniform page style on col 6 row 300
        let st_300_6 = re.styles.get(rsh.style_of(300, 6));
        assert!(st_300_6.bold && st_300_6.halign == 1);
        // Styled blank cell at (13, 8)
        assert!(rsh.get(13, 8).is_none());
        assert!(re.styles.get(rsh.style_of(13, 8)).fill.is_some());
    }

    #[test]
    fn bounds_check_rejects_million_row_axis_and_row_styles_in_o1() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new_blank();
        let sid = wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].row_styles.set_range(0, 999_999, sid);
        // Judge the fastest of several attempts: a scan over a million rows is slow every time,
        // while a busy machine only delays some of them.
        let fastest = |name: &str, wb: &Workbook| {
            (0..20)
                .map(|_| {
                    let start = std::time::Instant::now();
                    let err = write(&dir.path().join(name), wb).unwrap_err();
                    (start.elapsed(), err)
                })
                .min_by_key(|(elapsed, _)| *elapsed)
                .unwrap()
        };
        let (elapsed, err) = fastest("oob_row_styles.xls", &wb);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "OOB row_styles check must inspect last span in O(1), took {elapsed:?}"
        );
        assert!(format!("{err:#}").contains("65536"), "{err:#}");

        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0].rows.set(70_000, 24.0);
        let (elapsed2, err2) = fastest("oob_rows.xls", &wb2);
        assert!(elapsed2 < std::time::Duration::from_millis(100), "took {elapsed2:?}");
        assert!(format!("{err2:#}").contains("65536"), "{err2:#}");
    }

    #[test]
    fn biff8_outline_records_roundtrip_grouped_empty_axes_and_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outline.xls");
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, crate::model::Cell { value: Value::Number(42.0), formula: None });
        sh.row_levels.extend([(1, 1), (2, 2), (3, 1)]);
        sh.col_levels.extend([(1, 1), (2, 2), (3, 1)]);
        sh.rows.set(2, 42.0);
        sh.cols.set(2, 125.0);
        sh.hidden_rows_user.insert(2);
        sh.hidden_cols.insert(2);
        sh.outline_summary_below = false;
        sh.outline_summary_right = true;
        sh.outline_symbols = false;
        write(&path, &wb).unwrap();

        // Also check raw BIFF fields so matching reader/writer mistakes cannot hide drift.
        let raw = crate::cfb::read_workbook_stream_file(&path).unwrap();
        let word = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let mut rows = BTreeMap::new();
        let mut cols = BTreeMap::new();
        let mut guts = None;
        let mut pos = 0;
        while pos + 4 <= raw.len() {
            let id = word(&raw, pos);
            let len = usize::from(word(&raw, pos + 2));
            pos += 4;
            let body = &raw[pos..pos + len];
            pos += len;
            match id {
                ROW => { rows.insert(word(body, 0), word(body, 12)); }
                COLINFO => { cols.insert(word(body, 0), word(body, 8)); }
                crate::xls_layout::GUTS => guts = Some((word(body, 4), word(body, 6))),
                EOF if guts.is_some() => break,
                _ => {}
            }
        }
        assert_eq!(guts, Some((3, 3)));
        assert_eq!(rows[&1] & 0x67, 1);
        assert_eq!(rows[&2] & 0x67, 0x62);
        assert_eq!(cols[&1] & 0x703, 0x100);
        assert_eq!(cols[&2] & 0x703, 0x203);
        let fallback = crate::xls_layout::parse(&raw);
        let meta = &fallback.sheets[0];
        assert_eq!(meta.row_levels, [(1, 1), (2, 2), (3, 1)]);
        assert_eq!(meta.col_levels, [(1, 1, 1), (2, 2, 2), (3, 3, 1)]);
        assert_eq!(meta.outline_summary, Some((false, true)));
        assert_eq!(meta.outline_symbols, Some(false));

        let loaded = crate::xlsx::load(&path).unwrap();
        let sh = loaded.sheet(0);
        assert_eq!(sh.row_levels, wb.sheet(0).row_levels);
        assert_eq!(sh.col_levels, wb.sheet(0).col_levels);
        assert!(!sh.outline_summary_below && sh.outline_summary_right && !sh.outline_symbols);
        assert!(sh.hidden_rows_user.contains(&2) && sh.hidden_cols.contains(&2));
        assert_eq!(sh.rows.size(2), 42.0);
        assert!((sh.cols.size(2) - 125.0).abs() <= 1.0);
        assert_eq!(sh.cols.custom_size_at(1), None);
    }

    #[test]
    fn biff8_outline_rejects_overflow_without_replacing_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("safe.xls");
        write(&path, &Workbook::new_blank()).unwrap();
        let original = std::fs::read(&path).unwrap();
        for (row, col, level) in [(65_536, 0, 1), (0, 256, 1), (0, 0, 8)] {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            sh.row_levels.insert(row, level);
            sh.col_levels.insert(col, level);
            sh.layout_dirty = true;
            assert!(workbook_stream(&wb).is_err());
            assert!(crate::xlsx::save_atomic(&path, &wb).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn biff8_write_and_native_diff_preserve_auto_row_heights_and_default_row_height() {
        use crate::model::Cell;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto_rows.xls");

        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.name = "Wrap".into();
            sh.rows.set_default(24.0); // 18pt = 360 twips
            sh.set(0, 0, Cell { value: Value::Text("Default".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("Wrapped Auto".into()), formula: None });
            sh.rows.set(1, 42.0);
            sh.auto_row_heights.insert(1);
            sh.set(2, 0, Cell { value: Value::Text("Manual Tall".into()), formula: None });
            sh.rows.set(2, 48.0);
            sh.hidden_rows_user.insert(3);
            sh.set(4, 0, Cell { value: Value::Text("Later Auto".into()), formula: None });
        }
        write(&path, &wb).expect("write auto_rows.xls");

        // Inspect raw ROW records inside the written BIFF8 Workbook stream.
        let raw_stream = crate::cfb::read_workbook_stream_file(&path).expect("Workbook stream");
        let mut saw_row1 = None;
        let mut saw_row2 = None;
        let mut saw_row3 = None;
        let mut pos = 0usize;
        let mut bof_count = 0usize;
        while pos + 4 <= raw_stream.len() {
            let typ = u16::from_le_bytes([raw_stream[pos], raw_stream[pos + 1]]);
            let len = u16::from_le_bytes([raw_stream[pos + 2], raw_stream[pos + 3]]) as usize;
            let body = &raw_stream[pos + 4..(pos + 4 + len).min(raw_stream.len())];
            if typ == 0x0809 {
                bof_count += 1;
            } else if bof_count == 2 && typ == 0x0208 && body.len() >= 14 {
                let rw = u16::from_le_bytes([body[0], body[1]]);
                let miy_rw = u16::from_le_bytes([body[6], body[7]]);
                let grbit = u16::from_le_bytes([body[12], body[13]]);
                match rw {
                    1 => saw_row1 = Some((miy_rw, grbit)),
                    2 => saw_row2 = Some((miy_rw, grbit)),
                    3 => saw_row3 = Some((miy_rw, grbit)),
                    _ => {}
                }
            }
            pos += 4 + len;
        }
        let (r1_h, r1_g) = saw_row1.expect("ROW 1 emitted");
        assert_eq!(r1_h & 0x8000, 0, "auto row 1 has explicit height without fDefault");
        assert_eq!(r1_g & 0x0040, 0, "auto row 1 must have fUnsynced=0");
        let (r2_h, r2_g) = saw_row2.expect("ROW 2 emitted");
        assert_eq!(r2_h & 0x8000, 0, "manual row 2 has explicit height");
        assert_ne!(r2_g & 0x0040, 0, "manual row 2 must have fUnsynced=1");
        let (r3_h, r3_g) = saw_row3.expect("ROW 3 emitted");
        assert_ne!(r3_h & 0x8000, 0, "hidden default-height row 3 must set fDefault");
        assert_eq!(r3_g & 0x0040, 0, "hidden default-height row 3 must have fUnsynced=0");

        // Reload and verify auto_row_heights + default_row_height fidelity.
        let mut loaded = crate::xlsx::load(&path).expect("reload auto_rows.xls");
        {
            let sh = loaded.sheet(0);
            assert!((sh.rows.default_size() - 24.0).abs() < 0.5);
            assert!((sh.rows.size(1) - 42.0).abs() < 0.8);
            assert!(sh.auto_row_heights.contains(&1), "auto row 1 must round-trip as auto");
            assert!((sh.rows.size(2) - 48.0).abs() < 0.8);
            assert!(!sh.auto_row_heights.contains(&2), "manual row 2 must stay manual");
            assert!((sh.rows.size(3) - 24.0).abs() < 0.5);
            assert!(sh.hidden_rows_user.contains(&3));
        }

        // Flip row 1 from auto to manual (same height!) and mark row 4 auto; incremental save must persist both.
        loaded.sheet_mut(0).auto_row_heights.remove(&1);
        loaded.sheet_mut(0).rows.set(4, 46.0);
        loaded.sheet_mut(0).auto_row_heights.insert(4);
        loaded.sheet_mut(0).layout_dirty = true;
        loaded.dirty = true;
        crate::xlsx::save_atomic(&path, &loaded).expect("incremental native save");

        let re = crate::xlsx::load(&path).expect("reload after incremental save");
        let rsh = re.sheet(0);
        assert!((rsh.rows.size(1) - 42.0).abs() < 0.8);
        assert!(!rsh.auto_row_heights.contains(&1), "row 1 must now be manual (fUnsynced=1)");
        assert!((rsh.rows.size(4) - 46.0).abs() < 0.8);
        assert!(rsh.auto_row_heights.contains(&4), "row 4 must persist as auto (fUnsynced=0)");
    }

    #[test]
    fn biff8_roundtrip_sheet_protection_range_protection_and_tab_color() {
        use crate::model::Cell;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prot_tab.xls");

        let mut wb = Workbook::new_blank();
        let mut perms = crate::protection::ProtPerms::default();
        perms.select_locked = true;
        perms.select_unlocked = false;
        perms.format_cells = true;
        perms.format_columns = false;
        perms.format_rows = true;
        perms.insert_columns = true;
        perms.insert_rows = false;
        perms.insert_links = true;
        perms.delete_columns = false;
        perms.delete_rows = true;
        perms.sort = true;
        perms.auto_filter = true;
        perms.pivot_tables = true;
        perms.edit_objects = false;
        perms.edit_scenarios = true;

        let prot = crate::protection::SheetProtection {
            sheet: true,
            objects: true,
            scenarios: false,
            legacy: Some(0xABCD),
            perms,
            ..Default::default()
        };
        let range_a = crate::protection::ProtectedRange {
            title: "财务录入区".into(),
            security_descriptor: String::new(),
            sqref: vec![(1, 0, 5, 2), (7, 0, 9, 2)],
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: Some(0x1234),
        };
        let range_b = crate::protection::ProtectedRange {
            title: "OpenNotes".into(),
            security_descriptor: String::new(),
            sqref: vec![(0, 4, 2, 5)],
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
        };
        {
            let sh = wb.sheet_mut(0);
            sh.name = "Protected".into();
            sh.tab_color = Some([0x1F, 0x7A, 0xE0]);
            sh.protection = Some(prot.clone());
            sh.protected_ranges = vec![range_a.clone(), range_b.clone()];
            sh.set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        }

        write(&path, &wb).expect("write prot_tab.xls");
        let (re, diag) = crate::xlsx::load_diag(&path).expect("reload prot_tab.xls");
        assert!(!diag.has_fatal(), "fatal load diagnostics: {:?}", diag.problems);
        assert!(
            diag.problems
                .iter()
                .all(|p| !p.fatal && p.what == "BIFF8 原包写回"),
            "modeled protection + tab_color must not emit unmodeled warnings: {:?}",
            diag.problems
        );

        let rsh = re.sheet(0);
        assert_eq!(rsh.tab_color, Some([0x1F, 0x7A, 0xE0]));
        let rprot = rsh.protection.as_ref().expect("SheetProtection must round-trip");
        assert!(rprot.sheet);
        assert_eq!(rprot.legacy, Some(0xABCD));
        assert_eq!(rprot.perms, perms, "all 15 ProtPerms flags must round-trip via SHEETPROTECTION");
        assert_eq!(rsh.protected_ranges.len(), 2);
        assert_eq!(rsh.protected_ranges[0], range_a);
        assert_eq!(rsh.protected_ranges[1], range_b);

        // Verify xls_layout::read parity on the same stream.
        let layout = crate::xls_layout::read(&path).expect("xls_layout::read");
        assert_eq!(layout.sheets[0].tab_color, Some([0x1F, 0x7A, 0xE0]));
        assert_eq!(layout.sheets[0].protection.as_ref().unwrap().perms, perms);
        assert_eq!(layout.sheets[0].protected_ranges, vec![range_a, range_b]);
    }

    #[test]
    fn h15_xls_write_emits_xct_crn_and_externname_surviving_offline_reload_recalc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ext_cached.xls");

        let mut wb = Workbook::new_blank();
        let mut link = crate::xlinks::ExternalBook {
            index: 1,
            target: "missing_rates.xls".into(),
            sheets: vec!["Rates".into(), "Meta".into()],
            defined_names: vec![("GlobalTax".into(), None, "Rates!$A$1".into())],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(42.5));
        link.cache.insert((0, 0, 1), Value::Text("人民币USD".into()));
        link.cache.insert((0, 0, 2), Value::Bool(true));
        link.cache.insert((0, 0, 3), Value::Error(crate::formula::ErrKind::Div0));
        link.cache.insert((0, 1, 0), Value::Number(100.0));
        link.cache.insert((1, 0, 0), Value::Text("MetaOK".into()));
        // Unreferenced cell must be filtered out by build_book_filters.
        link.cache.insert((0, 50, 0), Value::Number(999.0));
        wb.links.push(link);

        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, crate::Cell { value: Value::Empty, formula: Some("=[1]Rates!A1".into()) });
            sh.set(0, 1, crate::Cell { value: Value::Empty, formula: Some("=[1]Rates!B1".into()) });
            sh.set(0, 2, crate::Cell { value: Value::Empty, formula: Some("=[1]Rates!C1".into()) });
            sh.set(0, 3, crate::Cell { value: Value::Empty, formula: Some("=[1]Rates!D1".into()) });
            sh.set(0, 4, crate::Cell { value: Value::Empty, formula: Some("=[1]Rates!A2".into()) });
            sh.set(0, 5, crate::Cell { value: Value::Empty, formula: Some("=[1]Meta!A1".into()) });
            sh.set(0, 6, crate::Cell { value: Value::Empty, formula: Some("=A1+E1".into()) });
        }
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 6), Value::Number(142.5));

        write(&path, &wb).expect("write ext_cached.xls");

        // Verify raw BIFF8 stream includes EXTERNNAME, XCT, and CRN after external SUPBOOK.
        let stream = crate::cfb::read_workbook_stream_file(&path).unwrap();
        let mut saw_externname = false;
        let mut saw_xct = false;
        let mut saw_crn = false;
        let mut off = 0usize;
        while off + 4 <= stream.len() {
            let tag = u16::from_le_bytes([stream[off], stream[off + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[off + 2], stream[off + 3]]));
            let body = &stream[off + 4..(off + 4 + len).min(stream.len())];
            match tag {
                EXTERNNAME => {
                    if crate::xls_formula::parse_externname(body).as_deref() == Some("GlobalTax") {
                        saw_externname = true;
                    }
                }
                XCT => saw_xct = true,
                CRN => saw_crn = true,
                0x000A => break,
                _ => {}
            }
            off += 4 + len;
        }
        assert!(saw_externname, "must emit EXTERNNAME for external defined name");
        assert!(saw_xct && saw_crn, "must emit XCT and CRN for cached external values");

        // Reload offline (source missing_rates.xls does not exist) and force full recalculation.
        let mut loaded = crate::xlsx::load(&path).expect("reload ext_cached.xls");
        assert_eq!(loaded.links.len(), 1);
        assert_eq!(loaded.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.5)));
        assert_eq!(loaded.links[0].cache.get(&(0, 0, 1)), Some(&Value::Text("人民币USD".into())));
        assert_eq!(loaded.links[0].cache.get(&(0, 0, 2)), Some(&Value::Bool(true)));
        assert_eq!(
            loaded.links[0].cache.get(&(0, 0, 3)),
            Some(&Value::Error(crate::formula::ErrKind::Div0))
        );
        assert_eq!(loaded.links[0].cache.get(&(0, 1, 0)), Some(&Value::Number(100.0)));
        assert_eq!(loaded.links[0].cache.get(&(1, 0, 0)), Some(&Value::Text("MetaOK".into())));
        assert_eq!(
            loaded.links[0].cache.get(&(0, 50, 0)),
            None,
            "unreferenced external cell must be omitted by build_book_filters"
        );

        crate::formula::recalc_all_force(&mut loaded);
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Number(42.5));
        assert_eq!(loaded.sheet(0).value(0, 1), Value::Text("人民币USD".into()));
        assert_eq!(loaded.sheet(0).value(0, 2), Value::Bool(true));
        assert_eq!(loaded.sheet(0).value(0, 3), Value::Error(crate::formula::ErrKind::Div0));
        assert_eq!(loaded.sheet(0).value(0, 4), Value::Number(100.0));
        assert_eq!(loaded.sheet(0).value(0, 5), Value::Text("MetaOK".into()));
        assert_eq!(loaded.sheet(0).value(0, 6), Value::Number(142.5));
    }

    #[test]
    fn cached_external_text_stays_within_the_length_excel_accepts() {
        for (text, units) in [("a".repeat(300), 255), ("\u{1F600}".repeat(200), 254), ("b".repeat(255), 255)] {
            let mut out = Vec::new();
            encode_crn_serar(&mut out, &Value::Text(text.as_str().into()));
            assert_eq!(u16::from_le_bytes([out[1], out[2]]), units);
        }
    }

    #[test]
    fn biff_rebuild_preserves_two_path_owners_and_distinct_sheet_slots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Reports.xls");
        let mut wb = Workbook::new_blank();
        for (i,(target,name)) in [("north/Rates.xls","April"),("south/Rates.xls","May"),("Other.xls","June")].into_iter().enumerate() {
            let mut link = crate::xlinks::ExternalBook {
                index:i+1,target:target.into(),sheets:vec![name.into()],..Default::default()
            };
            link.cache.insert((0,0,0),Value::Number(111.+i as f64));
            wb.links.push(link);
            wb.sheet_mut(0).set(0,i as u32,crate::Cell {
                formula:Some(format!("=[{}]{name}!A1",i+1).into()),value:Value::Empty
            });
        }
        crate::formula::recalc_all_force(&mut wb);
        write(&path,&wb).unwrap();
        let stream = crate::cfb::read_workbook_stream_file(&path).unwrap();
        let (mut pos, mut external_count) = (0usize, 0);
        while pos + 4 <= stream.len() {
            let kind = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
            let data = &stream[pos + 4..pos + 4 + len];
            pos += 4 + len;
            if kind == 0x000a { break; } // global EOF
            if kind == SUPBOOK && !(len == 4 && (data[2..] == [1,4] || data[2..] == [1,0x3a])) {
                external_count += 1;
            }
        }
        assert_eq!(external_count, 3, "raw BIFF globals");
        let mut back = crate::xlsx::load(&path).unwrap();
        assert_eq!(back.links.len(),3, "one external SUPBOOK per source");
        crate::formula::recalc_all_force(&mut back);
        for (i,link) in wb.links.iter().enumerate() {
            assert_eq!(back.links[i].target.replace('\\',"/"),link.target);
            assert_eq!(back.links[i].sheets,link.sheets);
            assert_eq!(back.sheet(0).value(0,i as u32),Value::Number(111.+i as f64));
        }
        // A truly ambiguous owner is not a reason to lend the first book to the second.
        wb.links[1].target = wb.links[0].target.clone();
        let intact = std::fs::read(&path).unwrap();
        assert!(write(&path,&wb).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),intact);
    }

    #[test]
    fn same_named_external_books_do_not_lend_each_other_cached_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same_name.xls");
        let mut wb = Workbook::new_blank();
        for (index, (target, value)) in
            [("2024/rates.xlsx", 1.0), ("2025/rates.xlsx", 2.0), ("other.xlsx", 3.0)].into_iter().enumerate()
        {
            let mut link = crate::xlinks::ExternalBook {
                index: index + 1,
                target: target.into(),
                sheets: vec!["Data".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(value));
            wb.links.push(link);
            wb.sheet_mut(0).set(
                index as u32,
                0,
                crate::Cell { value: Value::Empty, formula: Some(format!("=[{}]Data!A1", index + 1).into()) },
            );
        }
        crate::formula::recalc_all_force(&mut wb);
        write(&path, &wb).unwrap();

        let mut loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheet(0).value(1, 0), Value::Number(2.0), "saved result is kept");
        crate::formula::recalc_all_force(&mut loaded);
        assert_eq!(loaded.links.len(),3);
        assert_eq!(loaded.links[0].target.replace('\\',"/"),"2024/rates.xlsx");
        assert_eq!(loaded.links[1].target.replace('\\',"/"),"2025/rates.xlsx");
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(loaded.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(loaded.sheet(0).value(2, 0), Value::Number(3.0));
    }

    #[test]
    fn h20_blocked_dynamic_spill_does_not_freeze_to_1x1_array_on_xls_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked_spill.xls");

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(3)".into()),
            },
        );
        wb.sheet_mut(0).set(
            1,
            0,
            crate::Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(
            wb.sheet(0).value(0, 0),
            Value::Error(crate::formula::ErrKind::Spill)
        );
        assert_eq!(
            wb.sheet(0).spill_shapes.get(&crate::CellRef::new(0, 0)),
            Some(&(0, 0))
        );

        write(&path, &wb).expect("write blocked_spill.xls");
        let mut loaded = crate::xlsx::load(&path).expect("reload blocked_spill.xls");
        assert!(
            loaded.sheet(0).arrays.is_empty(),
            "blocked #SPILL! must NOT be persisted as a fixed 1x1 BIFF8 ARRAY record: {:?}",
            loaded.sheet(0).arrays
        );

        // Clear the obstacle A2 and recalculate: A1:A3 must spill [1, 2, 3].
        loaded.sheet_mut(0).set(1, 0, crate::Cell::default());
        crate::formula::recalc_all_force(&mut loaded);
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(loaded.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(loaded.sheet(0).value(2, 0), Value::Number(3.0));
        assert_eq!(
            loaded.sheet(0).spill_shapes.get(&crate::CellRef::new(0, 0)),
            Some(&(3, 1))
        );
    }

    #[test]
    fn h20_enforces_xf_4050_limit_and_reports_in_lossy_features() {
        let mut wb = Workbook::new_blank();
        // Generate > 4050 distinct XF combinations using indent(16) x rotation(90) x halign(3) = 4320
        // without hitting font(1022) or custom-format(206) limits.
        let mut row = 0u32;
        let mut col = 0u32;
        for halign in 0..3u8 {
            for indent in 0..16u8 {
                for rot in 0..85i16 {
                    let sid = wb.styles.intern(CellStyle {
                        halign,
                        indent,
                        rotation: rot,
                        ..Default::default()
                    });
                    wb.sheets[0].set_style(row, col, sid);
                    col += 1;
                    if col >= 200 {
                        col = 0;
                        row += 1;
                    }
                }
            }
        }
        assert!(wb.styles.len() > MAX_BIFF8_XFS);
        let warns = lossy_features(&wb);
        assert!(
            warns.iter().any(|w| w.contains("4050") && w.contains(".xlsx")),
            "lossy_features must report >4050 XF ceiling: {warns:?}"
        );
        let err = workbook_stream(&wb)
            .expect_err("workbook_stream must reject > 4050 XFs before ROW.ixfe wraps at 4096");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("4050") && msg.contains(".xlsx"),
            "error must cite 4050 limit and direct to .xlsx: {msg}"
        );
    }

    #[test]
    fn h20_push_formula_rec_splits_large_rgcb_into_continue_and_rejects_oversized_rgce() {
        let cached = 42.0f64.to_le_bytes();
        // 1) Oversized rgce (22 + 8203 = 8225 > 8224) must return Err cleanly.
        let mut out = Vec::new();
        let huge_rgce = vec![0x1Eu8; MAX_BIFF_BODY - 22 + 1];
        let err = push_formula_rec(&mut out, (0, 0, 15), &cached, &huge_rgce, &[])
            .expect_err("rgce > 8202 bytes must fail cleanly");
        assert!(format!("{err:#}").contains("8224"));

        // 2) Valid rgce + > 8224-byte rgcb (PtgArray of 1x1000 numbers = 9003 bytes) must split
        //    rgcb into CONTINUE records with every record body <= 8224 bytes and roundtrip via xls_read!
        let mut rgce = Vec::new();
        rgce.push(0x40); // PtgArray (V)
        rgce.extend_from_slice(&[0u8; 7]);
        rgce.extend_from_slice(&[0x42, 1, 4, 0]); // PtgFuncVar(argc=1, SUM=4)

        let n_rows: u16 = 1000;
        let mut rgcb = Vec::with_capacity(3 + usize::from(n_rows) * 9);
        rgcb.push(0); // cols_m1 = 0 (1 col)
        rgcb.extend_from_slice(&(n_rows - 1).to_le_bytes()); // rows_m1 = 999 (1000 rows)
        for k in 1..=usize::from(n_rows) {
            rgcb.push(0x01); // f64
            rgcb.extend_from_slice(&(k as f64).to_le_bytes());
        }
        assert!(22 + rgce.len() + rgcb.len() > MAX_BIFF_BODY);

        let mut formula_recs = Vec::new();
        push_formula_rec(&mut formula_recs, (0, 0, 15), &cached, &rgce, &rgcb)
            .expect("push_formula_rec must split rgcb into CONTINUE");

        let mut p = 0usize;
        let mut tags = Vec::new();
        while p + 4 <= formula_recs.len() {
            let tag = u16::from_le_bytes([formula_recs[p], formula_recs[p + 1]]);
            let len = usize::from(u16::from_le_bytes([formula_recs[p + 2], formula_recs[p + 3]]));
            assert!(len <= MAX_BIFF_BODY, "record 0x{tag:04X} exceeded 8224: {len}");
            tags.push(tag);
            p += 4 + len;
        }
        assert_eq!(p, formula_recs.len());
        assert_eq!(tags, vec![FORMULA, CONTINUE]);

        // Wrap in a minimal BIFF8 workbook stream and verify xls_read decodes the continued FORMULA!
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        let mut stream = Vec::new();
        rec(&mut stream, 0x0809, &bof_g);
        let bs_patch = stream.len() + 4;
        let mut bs = vec![0u8; 8];
        bs[6] = 6;
        bs.extend_from_slice(b"Sheet1");
        rec(&mut stream, BOUNDSHEET, &bs);
        rec(&mut stream, 0x000A, &[]);
        let off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        rec(&mut stream, 0x0809, &bof_s);
        stream.extend_from_slice(&formula_recs);
        rec(&mut stream, 0x000A, &[]);

        let loaded = crate::xls_read::try_load_biff8(
            Path::new("continued_formula.xls"),
            &stream,
            false,
            None,
        )
        .expect("try_load_biff8")
        .expect("valid BIFF8");
        assert!(loaded.formulas_complete, "continued FORMULA must decode completely");
        let f = loaded.workbook.sheets[0].formula_of(0, 0).expect("decoded formula");
        assert!(f.starts_with("=SUM({1;2;3;") && f.ends_with(";999;1000})"));
    }

    #[test]
    fn m13_xf_record_sets_spec_fatr_flags_and_roundtrips() {
        let base_key = XfKey {
            font: 0,
            format: 0,
            halign: 0,
            valign: 0,
            rotation: 0,
            indent: 0,
            shrink_to_fit: false,
            wrap: false,
            borders: [0; 4],
            border_colors: [0x40; 4],
            diagonal: (0, 0, 0),
            fill: (0, 0x40, 0x41),
            locked: true,
            hidden: false,
            quote_prefix: false,
        };
        // Byte 9 in XF body is offset 4 + 9 = 13 in the framed record.
        assert_eq!(xf_record(&base_key)[13], 0x04 | 0x08);
        assert_ne!(xf_record(&XfKey { halign: 2, ..base_key.clone() })[13] & 0x10, 0);
        assert_ne!(xf_record(&XfKey { wrap: true, ..base_key.clone() })[13] & 0x10, 0);
        assert_ne!(xf_record(&XfKey { rotation: 45, ..base_key.clone() })[13] & 0x10, 0);
        assert_ne!(xf_record(&XfKey { indent: 2, ..base_key.clone() })[13] & 0x10, 0);
        assert_ne!(xf_record(&XfKey { shrink_to_fit: true, ..base_key.clone() })[13] & 0x10, 0);
        assert_ne!(xf_record(&XfKey { borders: [1, 0, 0, 0], ..base_key.clone() })[13] & 0x20, 0);
        assert_ne!(xf_record(&XfKey { diagonal: (1, 1, 0x40), ..base_key.clone() })[13] & 0x20, 0);
        assert_ne!(xf_record(&XfKey { fill: (1, 10, 0x41), ..base_key.clone() })[13] & 0x40, 0);
        assert_ne!(xf_record(&XfKey { locked: false, ..base_key.clone() })[13] & 0x80, 0);
        assert_ne!(xf_record(&XfKey { hidden: true, ..base_key.clone() })[13] & 0x80, 0);

        // Full write -> reload roundtrip verifies all attributes survive via xls_style.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m13_fatr.xls");
        let mut wb = Workbook::new_blank();
        let mut rich = CellStyle {
            bold: true,
            format: "#,##0.00".into(),
            halign: 2,
            valign: 2,
            wrap: true,
            rotation: 45,
            indent: 2,
            shrink_to_fit: true,
            fill: Some([255, 255, 0]),
            locked: false,
            hidden: true,
            ..Default::default()
        };
        rich.set_all_borders(1, [0, 0, 255]);
        let sid = wb.styles.intern(rich);
        wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(12.34), formula: None });
        wb.sheets[0].set_style(0, 0, sid);
        write(&path, &wb).unwrap();

        let re = crate::xlsx::load(&path).unwrap();
        let st = re.styles.get(re.sheets[0].style_of(0, 0));
        assert!(st.bold);
        assert_eq!(st.format, "#,##0.00");
        assert_eq!(st.halign, 2);
        assert_eq!(st.valign, 2);
        assert!(st.wrap);
        assert_eq!(st.rotation, 45);
        assert_eq!(st.indent, 2);
        assert!(st.shrink_to_fit);
        assert_eq!(st.fill, Some([255, 255, 0]));
        assert!(!st.locked && st.hidden);
        assert!(st.border.iter().all(|b| b.style == 1 && b.color == [0, 0, 255]));
    }

    #[test]
    fn m13_lossy_features_warns_when_custom_rgb_colors_exceed_biff8_palette() {
        let mut ok_wb = Workbook::new_blank();
        for i in 0..10u8 {
            let sid = ok_wb.styles.intern(CellStyle {
                fill: Some([i * 19 + 3, 17, 113]),
                ..Default::default()
            });
            ok_wb.sheets[0].set_style(u32::from(i), 0, sid);
        }
        assert!(
            !lossy_features(&ok_wb).iter().any(|w| w.contains("调色板")),
            "<= 56 distinct colors must not warn about palette overflow"
        );

        let mut over_wb = Workbook::new_blank();
        for i in 0..60u8 {
            let sid = over_wb.styles.intern(CellStyle {
                fill: Some([i * 4 + 1, 17, 113]),
                ..Default::default()
            });
            over_wb.sheets[0].set_style(u32::from(i), 0, sid);
        }
        let warns = lossy_features(&over_wb);
        assert!(
            warns.iter().any(|w| w.contains("调色板") && w.contains("56")),
            "lossy_features must warn when custom RGB colors exceed 56 palette slots: {warns:?}"
        );
        let compat = compatibility_warnings(&over_wb);
        assert!(
            compat.iter().any(|w| w.contains("调色板")),
            "compatibility_warnings must surface palette overflow warning: {compat:?}"
        );

        // Saving in place still works: the colours are approximated, nothing else is lost.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many-colours.xls");
        crate::xlsx::save(&path, &ok_wb).unwrap();
        over_wb.path = Some(path.clone());
        crate::xlsx::save(&path, &over_wb).expect("many colours must not block Ctrl+S");
    }

    #[test]
    fn h13_externsheet_splits_across_continue_and_rejects_u16_overflow() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sheet0".into();
        for i in 1..54usize {
            let mut sh = crate::model::Sheet::new(format!("Sheet{i}"));
            sh.set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });
            wb.sheets.push(sh);
        }
        wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });

        // 54 * 53 / 2 = 1431 distinct 3D spans (> 1370 XTI per single EXTERNSHEET record).
        let mut row = 1u32;
        for i in 0..54usize {
            for j in (i + 1)..54usize {
                wb.sheets[0].set(
                    row,
                    0,
                    crate::Cell {
                        value: Value::Number((j - i + 1) as f64),
                        formula: Some(format!("=SUM(Sheet{i}:Sheet{j}!A1)").into()),
                    },
                );
                row += 1;
            }
        }
        assert_eq!(row - 1, 1431);

        let stream = workbook_stream(&wb).expect("1431 XTIs must serialize cleanly via CONTINUE");
        crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");

        // Inspect raw Globals framing: EXTERNSHEET (8222B) + CONTINUE (366B), every rec <= 8224B.
        let mut pos = 0usize;
        let mut ext_lens = Vec::new();
        while pos + 4 <= stream.len() {
            let typ = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
            assert!(len <= MAX_BIFF_BODY, "record 0x{typ:04X} exceeded 8224 bytes: {len}");
            pos += 4 + len;
            if typ == EXTERNSHEET {
                ext_lens.push(len);
                while pos + 4 <= stream.len()
                    && u16::from_le_bytes([stream[pos], stream[pos + 1]]) == CONTINUE
                {
                    let clen = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
                    assert!(clen <= MAX_BIFF_BODY);
                    ext_lens.push(clen);
                    pos += 4 + clen;
                }
            }
            if typ == EOF {
                break;
            }
        }
        assert_eq!(ext_lens, vec![2 + 1370 * 6, (1431 - 1370) * 6]);

        let loaded = crate::xls_read::try_load_biff8(Path::new("h13.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        assert!(loaded.formulas_complete, "all 1431 continued EXTERNSHEET formulas must decode");
        assert_eq!(loaded.workbook.sheets[0].formula_of(1, 0), Some("=SUM(Sheet0:Sheet1!A1)"));
        assert_eq!(loaded.workbook.sheets[0].formula_of(1431, 0), Some("=SUM(Sheet52:Sheet53!A1)"));

        // Direct overflow guard: 65536 XTIs exceeds u16::MAX and must fail explicitly.
        let mut too_many = crate::xls_formula::Externs::default();
        for first in 0..256u16 {
            for last in 0..256u16 {
                too_many.add(0, first, last);
            }
        }
        assert_eq!(too_many.entries.len(), 65_536);
        let mut out = Vec::new();
        assert!(
            emit_externsheet(&mut out, &too_many).is_err(),
            "65536 XTIs must return Err instead of wrapping u16"
        );
    }

    #[test]
    fn h14_external_supbook_splits_across_continue_and_rejects_oversized_string() {
        let mut wb = Workbook::new_blank();
        let ext_sheets: Vec<String> = (0..140)
            .map(|i| format!("预算明细工作表名称示例甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午{:03}", i))
            .collect();
        let first_sheet = ext_sheets[0].clone();
        let last_sheet = ext_sheets[139].clone();

        let mut cache = crate::xlinks::ExternalCache::new();
        cache.insert((0, 0, 0), Value::Number(123.5));
        cache.insert((139, 0, 0), Value::Number(987.25));
        wb.links.push(crate::xlinks::ExternalBook {
            index: 1,
            part: String::new(),
            target: "预算总表.xls".into(),
            abs: None,
            sheets: ext_sheets.clone(),
            defined_names: Vec::new(),
            cache,
            refreshed: false,
        });
        wb.sheets[0].set(
            0,
            0,
            crate::Cell {
                value: Value::Number(123.5),
                formula: Some(format!("='[预算总表.xls]{first_sheet}'!A1").into()),
            },
        );
        wb.sheets[0].set(
            1,
            0,
            crate::Cell {
                value: Value::Number(987.25),
                formula: Some(format!("='[预算总表.xls]{last_sheet}'!A1").into()),
            },
        );

        let stream = workbook_stream(&wb).expect("140 CJK sheet SUPBOOK must split across CONTINUE");
        crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");

        // Confirm external SUPBOOK emitted CONTINUE chunks and every record stays <= 8224B.
        let mut pos = 0usize;
        let mut ext_supbook_chunks = 0usize;
        while pos + 4 <= stream.len() {
            let typ = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
            assert!(len <= MAX_BIFF_BODY, "record 0x{typ:04X} exceeded 8224 bytes: {len}");
            let body = &stream[pos + 4..pos + 4 + len];
            pos += 4 + len;
            if typ == SUPBOOK && !(len == 4 && (body[2..4] == [0x01, 0x04] || body[2..4] == [0x01, 0x3A])) {
                ext_supbook_chunks += 1;
                while pos + 4 <= stream.len()
                    && u16::from_le_bytes([stream[pos], stream[pos + 1]]) == CONTINUE
                {
                    let clen = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
                    assert!(clen <= MAX_BIFF_BODY);
                    ext_supbook_chunks += 1;
                    pos += 4 + clen;
                }
            }
            if typ == EOF {
                break;
            }
        }
        assert!(
            ext_supbook_chunks >= 2,
            "140 CJK sheet names must span SUPBOOK + CONTINUE, got {ext_supbook_chunks} chunks"
        );

        let loaded = crate::xls_read::try_load_biff8(Path::new("h14.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        assert!(loaded.formulas_complete);
        let mut re = loaded.workbook;
        assert_eq!(re.links.len(), 1);
        assert_eq!(re.links[0].sheets.len(), 140);
        assert_eq!(re.links[0].sheets[0], first_sheet);
        assert_eq!(re.links[0].sheets[139], last_sheet);
        crate::formula::recalc_all(&mut re);
        assert_eq!(re.sheets[0].value(0, 0), Value::Number(123.5));
        assert_eq!(re.sheets[0].value(1, 0), Value::Number(987.25));

        // Oversized individual filename or sheet name must return explicit Err (never wrap u16).
        let mut scratch = Vec::new();
        assert!(
            emit_external_supbook(
                &mut scratch,
                &crate::xls_formula::BookSheets {
                    file: "表".repeat(4110),
                    sheets: vec!["S1".into()],
                },
            )
            .is_err()
        );
        assert!(
            emit_external_supbook(
                &mut scratch,
                &crate::xls_formula::BookSheets {
                    file: "ok.xls".into(),
                    sheets: vec!["页".repeat(4111)],
                },
            )
            .is_err()
        );
    }

    #[test]
    fn m8_sheet_name_utf16_limit_enforced_without_surrogate_split() {
        // 30 ASCII + 1 emoji = 31 chars but 32 UTF-16 code units -> must be rejected up front.
        let mut over = Workbook::new_blank();
        over.sheets[0].name = format!("{}😀", "A".repeat(30));
        assert_eq!(over.sheets[0].name.chars().count(), 31);
        assert_eq!(over.sheets[0].name.encode_utf16().count(), 32);
        assert!(
            workbook_stream(&over).is_err(),
            "sheet name with 32 UTF-16 code units must fail instead of splitting surrogate pair"
        );
        assert!(
            compatibility_issues(&over, true)
                .iter()
                .any(|w| w.contains("31")),
            "compatibility_issues must warn on >31 UTF-16 sheet name"
        );

        // Empty sheet name -> rejected.
        let mut empty = Workbook::new_blank();
        empty.sheets[0].name.clear();
        assert!(workbook_stream(&empty).is_err(), "empty sheet name must fail");

        // 29 ASCII + 1 emoji = 31 UTF-16 code units -> accepted and roundtrips intact.
        let mut ok = Workbook::new_blank();
        let valid_name = format!("{}😀", "A".repeat(29));
        assert_eq!(valid_name.encode_utf16().count(), 31);
        ok.sheets[0].name = valid_name.clone();
        let stream = workbook_stream(&ok).expect("31 UTF-16 code unit name must succeed");
        crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");
        let re = crate::xls_read::try_load_biff8(Path::new("m8.xls"), &stream, false, None)
            .unwrap()
            .unwrap()
            .workbook;
        assert_eq!(re.sheets[0].name, valid_name);
    }

    #[test]
    fn m9_font_name_surrogate_safe_truncation_and_height_clamping() {
        // Direct font_body checks: surrogate boundary at 31, huge name (>255), height clamp 20..=8191.
        let surrogate_key = FontKey {
            name: format!("{}😀", "A".repeat(30)),
            size: 20_000,
            bold: false,
            italic: false,
            underline: 0,
            strikethrough: false,
            vert_align: 0,
            color: 0,
        };
        let body = font_body(&surrogate_key);
        assert_eq!(u16::from_le_bytes([body[0], body[1]]), 8191, "dyHeight must clamp to 8191");
        assert_eq!(body[14], 30, "cch must drop surrogate pair straddling unit 31");
        assert_eq!(body.len(), 16 + 30 * 2, "cch must strictly match emitted UTF-16 bytes");
        let units: Vec<u16> = body[16..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).expect("valid UTF-16"), "A".repeat(30));

        let huge_key = FontKey {
            name: "B".repeat(300),
            size: 5,
            ..surrogate_key
        };
        let huge_body = font_body(&huge_key);
        assert_eq!(u16::from_le_bytes([huge_body[0], huge_body[1]]), 20, "dyHeight must clamp to 20");
        assert_eq!(huge_body[14], 31);
        assert_eq!(huge_body.len(), 16 + 31 * 2);

        // Full workbook roundtrip through Tables::font -> workbook_stream -> xls_read.
        let mut wb = Workbook::new_blank();
        let sid_big = wb.styles.intern(CellStyle {
            font: format!("{}😀", "F".repeat(30)),
            size: 500.0,
            ..Default::default()
        });
        let sid_tiny = wb.styles.intern(CellStyle {
            font: "宋体".into(),
            size: 0.25,
            ..Default::default()
        });
        wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });
        wb.sheets[0].set_style(0, 0, sid_big);
        wb.sheets[0].set(1, 0, crate::Cell { value: Value::Number(2.0), formula: None });
        wb.sheets[0].set_style(1, 0, sid_tiny);

        let stream = workbook_stream(&wb).expect("clamped font must serialize cleanly");
        crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");

        // Verify emitted FONT records in Globals carry clamped dyHeight (8191 and 20) and cch <= 31.
        let mut pos = 0usize;
        let mut saw_8191 = false;
        let mut saw_20 = false;
        while pos + 4 <= stream.len() {
            let typ = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
            let body = &stream[pos + 4..pos + 4 + len];
            pos += 4 + len;
            if typ == FONT {
                let height = u16::from_le_bytes([body[0], body[1]]);
                assert!((20..=8191).contains(&height), "FONT dyHeight out of MS-XLS bounds: {height}");
                if height == 8191 {
                    saw_8191 = true;
                    assert_eq!(body[14], 30);
                    assert_eq!(body.len(), 16 + 30 * 2);
                } else if height == 20 {
                    saw_20 = true;
                }
            }
            if typ == EOF {
                break;
            }
        }
        assert!(saw_8191 && saw_20, "expected clamped 8191 and 20 twip FONT records");

        let re = crate::xls_read::try_load_biff8(Path::new("m9.xls"), &stream, false, None)
            .unwrap()
            .unwrap()
            .workbook;
        let st_big = re.styles.get(re.sheets[0].style_of(0, 0));
        assert_eq!(st_big.font, "F".repeat(30));
        // xls_style quantizes dyHeight/20.0 to 0.25pt: 8191/20 = 409.55 -> 409.5.
        assert!((st_big.size - 409.5).abs() < 1e-4, "size={}", st_big.size);
        let st_tiny = re.styles.get(re.sheets[0].style_of(1, 0));
        assert!((st_tiny.size - 1.0).abs() < 1e-4, "size={}", st_tiny.size);
    }

    #[test]
    fn l3_format_and_filesharing_enforce_biff8_limits() {
        // FORMAT > 8224 bytes (4110 CJK UTF-16 units or 8220 ASCII bytes) must return explicit Err.
        for bad_fmt in ["元".repeat(4110), "0".repeat(8220)] {
            let mut wb = Workbook::new_blank();
            let sid = wb.styles.intern(CellStyle {
                format: bad_fmt,
                ..Default::default()
            });
            wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });
            wb.sheets[0].set_style(0, 0, sid);
            assert!(
                workbook_stream(&wb).is_err(),
                "oversized FORMAT record must return explicit Err"
            );
        }

        // Exact max FORMAT lengths (4109 CJK -> 8223B, 8219 ASCII -> 8224B) pass verify_biff8_stream.
        for ok_fmt in ["元".repeat(4109), "0".repeat(8219)] {
            let mut wb = Workbook::new_blank();
            let sid = wb.styles.intern(CellStyle {
                format: ok_fmt,
                ..Default::default()
            });
            wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });
            wb.sheets[0].set_style(0, 0, sid);
            let stream = workbook_stream(&wb).expect("exact-max FORMAT must succeed");
            crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");
        }

        // FILESHARING.user_name capped surrogate-safely to <= 54 UTF-16 units (MS-XLS §2.4.115).
        for (input_user, expected_user) in [
            (format!("{}😀", "u".repeat(53)), "u".repeat(53)),
            ("中".repeat(5000), "中".repeat(54)),
        ] {
            let mut wb = Workbook::new_blank();
            wb.file_sharing = Some(crate::file_sharing::FileSharing::new(true, input_user, None));
            let stream = workbook_stream(&wb).expect("FILESHARING with long user_name must cap safely");
            crate::xls_read::verify_biff8_stream(&stream).expect("verify_biff8_stream");
            let re = crate::xls_read::try_load_biff8(Path::new("l3.xls"), &stream, false, None)
                .unwrap()
                .unwrap()
                .workbook;
            let fs = re.file_sharing.expect("FILESHARING roundtripped");
            assert!(fs.read_only_recommended);
            assert_eq!(fs.user_name, expected_user);
            assert!(fs.user_name.encode_utf16().count() <= 54);
        }
    }
}

#[cfg(test)]
mod m5p2c_row_reset;
