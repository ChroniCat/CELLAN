//! BIFF8（`.xls`）原生稀疏单遍解析引擎与预检器。
//!
//! 取代 `calamine` 的稠密 `Range<Data>` + `Range<String>` 矩阵与多次重读 CFB/Workbook 流：
//! - `preflight_biff_stream`：零单元格/样式/SST 分配的线性头扫描（<1-5ms），判断能否走纯 Rust 快速原生路径；
//! - `load_biff_fast_stream`：单条 `Workbook` 字节流两趟（Globals 1 趟 + 逐表 1 趟）稀疏提取
//!   单元格值、公式（含 `SHRFMLA` `0x04BC`、`ARRAY` `0x0221`、三维引用、`_xlfn.*`、`PtgNameX`）、
//!   样式（`PALETTE`/`FONT`/`FORMAT`/`XF`/`XFExt`）、行列宽/高/隐藏/冻结/合并/超链接/保护/批注与兼容诊断；
//! - 保留旧入口 `read_stream` / `load` / `load_from_stream` / `read_calc_manual*` / `read_date1904` 完全兼容。

use crate::biff_text::{BiffPhonetics, BiffText, TextFonts, checked_runs};
use crate::cell_text::CellText;
use crate::model::{Cell, CellRef, Sheet, SheetVisibility, Value, Workbook};
use crate::richtext::RichRun;
use crate::xls_formula::{
    DecodeContext, DecodeScratch, DecodedSupBook, parse_externname, parse_externsheet,
    parse_name_record, parse_supbook,
};
use crate::xls_layout::{SCL, WINDOW2};
use crate::xls_style::{BiffStyleBuilder, ResolvedFont};
use crate::xls_validation::{DVAL, DV};
use anyhow::{Context, Result, bail, ensure};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

const BOUNDSHEET: u16 = 0x0085;
const LABELSST: u16 = 0x00FD;
const LABEL: u16 = 0x0204;
const RSTRING: u16 = 0x00D6;
const NUMBER: u16 = 0x0203;
const RK: u16 = 0x027E;
const MULRK: u16 = 0x00BD;
const BLANK: u16 = 0x0201;
const MULBLANK: u16 = 0x00BE;
const BOOLERR: u16 = 0x0205;
const FORMULA: u16 = 0x0006;
const SHRFMLA: u16 = 0x04BC;
const ARRAY_REC: u16 = 0x0221;
const TABLE_REC: u16 = 0x0236;
const STRING: u16 = 0x0207;
const SST: u16 = 0x00FC;
const CONTINUE: u16 = 0x003C;
const CALCMODE: u16 = 0x000D;
const PRECISION: u16 = 0x000E;
const DATEMODE: u16 = 0x0022;
const FILEPASS: u16 = 0x002F;
const WRITEPROT: u16 = 0x0086;
const FILESHARING: u16 = 0x005B;
const UNCALCED: u16 = 0x005E;
const RECALCID: u16 = 0x01C1;
const SUPBOOK: u16 = 0x01AE;
const EXTERNSHEET: u16 = 0x0017;
const EXTERNNAME: u16 = 0x0023;
const NAME_REC: u16 = 0x0018;
const COLINFO: u16 = 0x007D;
const ROW_REC: u16 = 0x0208;
const MERGEDCELLS: u16 = 0x00E5;
const PANE: u16 = 0x0041;
const HLINK: u16 = 0x01B8;
/// 工作表/工作簿保护：PROTECT(0x0012) + PASSWORD(0x0013) + WINDOWPROTECT(0x0019) + OBJPROTECT(0x0063) + SCENPROTECT(0x00DD)
const PROTECT: u16 = 0x0012;
const PASSWORD: u16 = 0x0013;
const WINDOWPROTECT: u16 = 0x0019;
const OBJPROTECT: u16 = 0x0063;
const SCENPROTECT: u16 = 0x00DD;
const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;

#[inline]
fn u16le(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

#[inline]
fn u32le(b: &[u8], i: usize) -> Option<u32> {
    let slice = b.get(i..i + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn is_biff8_workbook(stream: &[u8]) -> bool {
    u16le(stream, 0) == Some(BOF)
        && u16le(stream, 4) == Some(0x0600)
        && u16le(stream, 6) == Some(0x0005)
}

fn check_sheet_bounds(
    start: usize,
    limit: usize,
    globals_end: usize,
    stream_len: usize,
) -> Result<()> {
    ensure!(
        globals_end <= start && start < limit && limit <= stream_len,
        "工作表偏移错误"
    );
    Ok(())
}

fn check_sheet_bof(stream: &[u8], start: usize, worksheet: bool) -> Result<()> {
    ensure!(
        u16le(stream, start) == Some(BOF)
            && u16le(stream, start + 2).is_some_and(|len| len >= 4)
            && u16le(stream, start + 4) == Some(0x0600)
            && (!worksheet || u16le(stream, start + 6) == Some(0x0010)),
        "工作表 BOF 与 BOUNDSHEET 不匹配"
    );
    Ok(())
}

fn next_record<'a>(stream: &'a [u8], pos: &mut usize) -> Result<(u16, &'a [u8])> {
    let typ = u16le(stream, *pos).context("BIFF8 子流截断或缺少 EOF")?;
    let len = u16le(stream, *pos + 2).context("BIFF8 记录头不完整")?;
    let start = *pos + 4;
    let end = start + usize::from(len);
    let body = stream.get(start..end).context("BIFF8 记录体不完整")?;
    *pos = end;
    Ok((typ, body))
}

fn scan_sheet_records(
    stream: &[u8],
    start: usize,
    worksheet: bool,
    mut visit: impl FnMut(u16, &[u8]),
) -> Result<()> {
    check_sheet_bof(stream, start, worksheet)?;
    let mut pos = start;
    let mut depth = 0usize;
    loop {
        let (typ, body) = next_record(stream, &mut pos)?;
        visit(typ, body);
        match typ {
            BOF => depth += 1,
            EOF => {
                ensure!(body.is_empty(), "工作表 EOF 记录长度错误");
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
}

/// The compatibility readers can return partial data from a truncated worksheet.
/// Check the record envelopes before sending a BIFF8 stream to one of those readers.
pub(crate) fn validate_biff8_for_fallback(stream: &[u8]) -> Result<()> {
    if !is_biff8_workbook(stream) {
        return Ok(());
    }
    let mut slots = Vec::new();
    let mut pos = 0;
    loop {
        let start = pos;
        let (typ, body) = next_record(stream, &mut pos)?;
        match typ {
            BOF => ensure!(body.len() >= 4 && start == 0, "工作簿全局记录不完整"),
            BOUNDSHEET => {
                ensure!(body.len() >= 8, "工作表 BOUNDSHEET 不完整");
                slots.push((u32le(body, 0).unwrap() as usize, body[5] == 0));
            }
            EOF => {
                ensure!(body.is_empty(), "工作簿全局记录不完整");
                break;
            }
            _ => {}
        }
    }
    ensure!(!slots.is_empty(), "没有 BOUNDSHEET");
    slots.sort_unstable_by_key(|slot| slot.0);
    let globals_end = pos;
    for (idx, &(start, worksheet)) in slots.iter().enumerate() {
        let limit = slots.get(idx + 1).map_or(stream.len(), |slot| slot.0);
        check_sheet_bounds(start, limit, globals_end, stream.len())?;
        scan_sheet_records(&stream[..limit], start, worksheet, |_, _| {})?;
    }
    Ok(())
}

/// BIFF8 8-bit 压缩字符串按 MS-XLS 规范为 ISO-8859-1（逐字节零扩展为码点），不能用 UTF-8 lossy。
#[inline]
fn decode_latin1(raw: &[u8]) -> String {
    let mut s = String::with_capacity(raw.len());
    for &b in raw {
        s.push(char::from(b));
    }
    s
}

#[inline]
fn decode_utf16le(raw: &[u8], scratch: &mut Vec<u16>) -> String {
    scratch.clear();
    scratch.reserve(raw.len() / 2);
    for c in raw.chunks_exact(2) {
        scratch.push(u16::from_le_bytes([c[0], c[1]]));
    }
    String::from_utf16_lossy(scratch)
}

#[inline]
fn rk_value(rk: u32) -> f64 {
    let cents = rk & 1 != 0;
    let int = rk & 2 != 0;
    let mut v = if int {
        (rk as i32 >> 2) as f64
    } else {
        f64::from_bits(((rk as u64) & 0xFFFF_FFFC) << 32)
    };
    if cents {
        v /= 100.0;
    }
    v
}

/// 将单条 BIFF8 记录映射到原生写入器无法完整重建的特性标签（与 `xlsx_binary::diagnose_biff` 单源一致）。
/// 跳过被动 `_xlfn.*` 未来函数存根 `NAME (0x0018)`，使 `SUMIFS`/`COUNTIFS`/`IFERROR`/`XLOOKUP` 可走快速原生路径。
pub(crate) fn biff_unmodeled_feature(id: u16, body: &[u8]) -> Option<&'static str> {
    match id {
        0x01B0 | 0x01B1 | 0x0879 | 0x087A => Some("条件格式"),
        // Compatibility readers do not populate Sheet::dv. Only the full native
        // reader below may clear this diagnostic after decoding the collection.
        DVAL | DV => Some("数据验证"),
        0x00EC | 0x005D => Some("图形、图表或嵌入对象"),
        0x001C => Some("批注"),
        RSTRING => Some("RSTRING 分段格式"),
        0x00B0 => Some("数据透视表"),
        0x009B | 0x009D | 0x009E | 0x087E => Some("筛选条件"),
        0x01B8 if crate::xls_hyperlink::decode(body).is_none() => Some("复杂超链接"),
        0x0800 => Some("超链接提示文本"),
        0x0018 if !crate::xls_formula::is_passive_future_function_name(body) => Some("定义名称"),
        _ => None,
    }
}

/// 读 Workbook 流中的 CALCMODE：0=手动，1=自动，2=自动（表除外）。
/// Excel/WPS 会把该记录写在工作表 BOF 之后；本函数按记录流顺序扫描，不要求
/// 它出现在全局流里。
pub fn read_calc_manual(path: &Path) -> bool {
    let Some(stream) = crate::cfb::read_workbook_stream_file(path) else {
        return false;
    };
    read_calc_manual_stream(&stream)
}

pub fn read_calc_manual_stream(stream: &[u8]) -> bool {
    zero_setting(stream, CALCMODE)
}

pub(crate) fn precision_as_displayed(stream: &[u8]) -> bool {
    zero_setting(stream, PRECISION)
}

fn zero_setting(stream: &[u8], record: u16) -> bool {
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        let t = u16le(stream, i).unwrap();
        let l = u16le(stream, i + 2).unwrap() as usize;
        if t == record && l >= 2 {
            return u16le(stream, i + 4) == Some(0);
        }
        let n = (i + 4 + l).min(stream.len());
        if n <= i {
            break;
        }
        i = n;
    }
    false
}

/// 解析 `Workbook` 流里的表名与单元格值（旧轻量接口，保留向后兼容）
pub struct SheetData {
    pub name: String,
    pub cells: Vec<(u32, u32, Cell)>,
    pub merges: Vec<(u32, u32, u32, u32)>,
    /// .xls 的 PROTECT/PASSWORD（只有旧式 16 位哈希）
    pub protection: Option<crate::protection::SheetProtection>,
}

/// BIFF8 错误码 → ErrKind（与 xls_write::biff_error_code 互为反函数）
pub(crate) fn err_kind_from_biff(code: u8) -> Option<crate::formula::ErrKind> {
    use crate::formula::ErrKind as K;
    Some(match code {
        0x00 => K::Null,
        0x07 => K::Div0,
        0x0F => K::Value,
        0x17 => K::Ref,
        0x1D => K::Name,
        0x24 => K::Num,
        0x2A => K::Na,
        _ => return None,
    })
}

/// DATEMODE (0x0022)：1 = 1904 体系。只在全局流里出现一次。
pub fn read_date1904(stream: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        let t = u16le(stream, i).unwrap_or(0);
        let l = u16le(stream, i + 2).unwrap_or(0) as usize;
        if t == DATEMODE && i + 6 <= stream.len() {
            return u16le(stream, i + 4).unwrap_or(0) == 1;
        }
        if t == EOF {
            break;
        }
        let n = (i + 4 + l).min(stream.len());
        if n <= i {
            break;
        }
        i = n;
    }
    false
}

/// 零单元格分配的 BIFF8 流预检结果（单趟扫描全部记录头）。
#[derive(Clone, Debug, Default)]
pub struct BiffPreflight {
    pub is_biff8: bool,
    pub has_filepass: bool,
    pub has_write_protect: bool,
    pub has_file_sharing: bool,
    pub has_wb_protection: bool,
    pub calc_manual: bool,
    pub has_external_links: bool,
    pub has_non_worksheet: bool,
    pub has_array_or_table: bool,
    pub has_rich_sst: bool,
    pub has_unmodeled: bool,
    pub missing_features: Vec<&'static str>,
    pub sheet_count: usize,
    pub xf_count: usize,
}

/// Scan SST headers without materializing text, fonts or phonetic data. The
/// record cursor still follows compression changes when skipping character data.
/// An incomplete scan cannot rule out later resources before an Office conversion.
pub(crate) fn sst_has_character_resources(stream: &[u8], start: usize, len: usize) -> (bool, usize) {
    if start > stream.len() {
        return (true, stream.len());
    }
    let mut input = StringChunks::new(stream, start, len, 8);
    let Some(unique) = u32le(input.chunks[0], 4) else {
        return (true, input.after);
    };
    for _ in 0..unique {
        let Some(cch) = input.word() else { return (true, input.after) };
        let Some(flags) = input.byte() else { return (true, input.after) };
        if flags & !0x09 != 0 || cch > 32767 || flags & 8 != 0 && input.word() != Some(0) {
            return (true, input.after);
        }
        if input.walk_chars(usize::from(cch), flags & 1 != 0, |_, _| {}).is_none() {
            return (true, input.after);
        }
    }
    (!input.complete || input.remaining_chunk().is_some(), input.after)
}

/// 超轻量单遍 BIFF8 预检：不分配单元格/SST/样式，快速提取路由所需全部信号。
pub fn preflight_biff_stream(stream: &[u8]) -> BiffPreflight {
    let mut out = BiffPreflight::default();
    if stream.len() < 8 {
        return out;
    }
    let first_id = u16le(stream, 0).unwrap_or(0);
    let first_len = u16le(stream, 2).unwrap_or(0) as usize;
    if first_id == BOF && first_len >= 4 && stream.len() >= 8 {
        let ver = u16le(stream, 4).unwrap_or(0);
        let dt = u16le(stream, 6).unwrap_or(0);
        out.is_biff8 = ver == 0x0600 && dt == 0x0005;
    }

    let mut missing: BTreeSet<&'static str> = BTreeSet::new();
    let mut in_globals = true;
    let mut saw_calcmode = false;
    let mut stream_depth = 0u32;
    let mut validations = crate::xls_validation::Collection::default();
    let mut worksheet = false;
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        let typ = u16le(stream, i).unwrap();
        let len = u16le(stream, i + 2).unwrap() as usize;
        if typ == 0 && len == 0 && stream[i..].iter().all(|&b| b == 0) {
            break;
        }
        let body_start = i + 4;
        let Some(body_end) = body_start.checked_add(len).filter(|&e| e <= stream.len()) else {
            break;
        };
        let body = &stream[body_start..body_end];

        if !validations.observe(typ, body) {
            missing.insert("数据验证");
        }
        if matches!(typ, DVAL | DV) {
            if !worksheet || stream_depth != 1 || !crate::xls_validation::modeled_record(typ, body) {
                missing.insert("数据验证");
            }
        } else if let Some(item) = biff_unmodeled_feature(typ, body) {
            missing.insert(item);
        }

        if in_globals {
            match typ {
                EOF => in_globals = false,
                FILEPASS => out.has_filepass = true,
                WRITEPROT => out.has_write_protect = true,
                FILESHARING => out.has_file_sharing = true,
                PROTECT | WINDOWPROTECT | PASSWORD | 0x01AF | 0x01BC
                    if u16le(body, 0).is_some_and(|v| v != 0) =>
                {
                    out.has_wb_protection = true;
                }
                CALCMODE if !saw_calcmode && body.len() >= 2 => {
                    out.calc_manual = u16le(body, 0) == Some(0);
                    saw_calcmode = true;
                }
                0x00E0 => out.xf_count += 1,
                BOUNDSHEET => {
                    out.sheet_count += 1;
                    if body.get(5) != Some(&0) {
                        out.has_non_worksheet = true;
                    }
                }
                SUPBOOK => {
                    let is_self = body.len() == 4 && body[2..4] == [0x01, 0x04];
                    let is_addin = body.len() == 4 && body[2..4] == [0x01, 0x3A];
                    if !is_self && !is_addin {
                        out.has_external_links = true;
                    }
                }
                0x0050 | 0x0051 | 0x0052 | 0x01AD | 0x01B5 | 0x0876 | 0x0801 => {
                    out.has_external_links = true;
                }
                SST => {
                    let (has_rich, after) = sst_has_character_resources(stream, body_start, len);
                    if has_rich {
                        out.has_rich_sst = true;
                    }
                    i = after;
                    continue;
                }
                _ => {}
            }
        } else {
            match typ {
                BOF => {
                    if stream_depth == 0 {
                        validations = Default::default();
                        worksheet = u16le(body, 2) == Some(0x0010);
                    }
                    stream_depth += 1;
                }
                EOF => {
                    if stream_depth > 0 {
                        stream_depth -= 1;
                    }
                }
                _ if stream_depth == 1 => match typ {
                    CALCMODE if !saw_calcmode && body.len() >= 2 => {
                        out.calc_manual = u16le(body, 0) == Some(0);
                        saw_calcmode = true;
                    }
                    ARRAY_REC | TABLE_REC => out.has_array_or_table = true,
                    0x0050 | 0x0051 | 0x0052 | 0x01AD | 0x01B5 | 0x0876 | 0x0801 => {
                        out.has_external_links = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        i = body_end;
    }

    if !validations.observe(EOF, &[]) {
        missing.insert("数据验证");
    }
    out.missing_features = missing.into_iter().collect();
    out.has_unmodeled = !out.missing_features.is_empty();
    out
}

/// 原生稀疏单遍 BIFF8 加载结果。
pub struct BiffLoadResult {
    pub workbook: Workbook,
    /// All SST and RSTRING values, run tables, referenced fonts and ExtRst data were recovered.
    pub(crate) text_complete: bool,
    /// 与 `diagnose_biff` 完全一致的未建模特性清单
    pub missing_features: Vec<&'static str>,
    /// 全部公式是否都成功原生解码（无未知 Ptg / 模拟运算表 / 残缺栈）
    pub formulas_complete: bool,
    /// False if an expected cell value or formula cache entry could not be decoded.
    pub(crate) values_complete: bool,
    pub(crate) uses_biff_external_operand: bool,
    pub(crate) uses_biff_addin_operand: bool,
    /// 未能原生解码的公式单元格明细 `(sheet_name, row, col, reason)`
    pub formula_issues: Vec<(String, u32, u32, String)>,
    /// 当且仅当 `RECALCID != 0`（单次出现）、无 `UNCALCED`、公式全部解码且全部缓存值完整时为 true
    pub cache_declared_current: bool,
    /// 带有 `fAlwaysCalc` / `fCalcOnLoad` 标记的公式单元格 `(sheet_idx, row, col)`
    pub dirty_formulas: Vec<(usize, u32, u32)>,
}

/// 组装可能带 `CONTINUE (0x003C)` 的普通二进制记录体（99.99% 情况下零拷贝借用）。
#[inline]
fn assemble_continued<'a>(stream: &'a [u8], body_start: usize, len: usize) -> (Cow<'a, [u8]>, usize) {
    let body_end = (body_start + len).min(stream.len());
    let mut next = body_end;
    if next + 4 > stream.len() || u16le(stream, next) != Some(CONTINUE) {
        return (Cow::Borrowed(&stream[body_start..body_end]), next);
    }
    let mut buf = Vec::with_capacity(len * 2);
    buf.extend_from_slice(&stream[body_start..body_end]);
    while next + 4 <= stream.len() && u16le(stream, next) == Some(CONTINUE) {
        let clen = u16le(stream, next + 2).unwrap() as usize;
        let cs = (next + 4).min(stream.len());
        let ce = (cs + clen).min(stream.len());
        buf.extend_from_slice(&stream[cs..ce]);
        next = ce;
    }
    (Cow::Owned(buf), next)
}

/// 读取可能跨 `CONTINUE (0x003C)` 续接的 `XLUnicodeString`（`STRING`/`LABEL`/`RSTRING`）。
/// 无 `CONTINUE` 时走零额外切片分配快路径。
fn read_continued_xl_unicode_string(
    stream: &[u8],
    body_start: usize,
    len: usize,
    body_off: usize,
    u16_scratch: &mut Vec<u16>,
) -> (Option<String>, usize) {
    let body_end = (body_start + len).min(stream.len());
    let has_cont = body_end + 4 <= stream.len() && u16le(stream, body_end) == Some(CONTINUE);
    if !has_cont {
        let body = &stream[body_start..body_end];
        let Some(cch) = u16le(body, body_off).map(usize::from) else {
            return (None, body_end);
        };
        let Some(&flags) = body.get(body_off + 2) else {
            return (None, body_end);
        };
        let wide = flags & 1 != 0;
        let bytes = if wide { cch.saturating_mul(2) } else { cch };
        let Some(raw) = body.get(body_off + 3..body_off + 3 + bytes) else {
            return (None, body_end);
        };
        let s = if wide {
            decode_utf16le(raw, u16_scratch)
        } else {
            decode_latin1(raw)
        };
        return (Some(s), body_end);
    }

    let mut input = StringChunks::new(stream, body_start, len, body_off);
    let text = input.word().and_then(|cch| {
        let flags = input.byte()?;
        input.chars(usize::from(cch), flags & 1 != 0, u16_scratch)
    });
    (text, input.after)
}

/// Character data can change compression mode at CONTINUE. Formatting runs and
/// ExtRst use raw bytes at exactly the same boundary, without a compression flag.
struct StringChunks<'a> {
    chunks: Vec<&'a [u8]>,
    at: usize,
    offset: usize,
    after: usize,
    complete: bool,
}

impl<'a> StringChunks<'a> {
    fn new(stream: &'a [u8], start: usize, len: usize, offset: usize) -> Self {
        let end = start.saturating_add(len).min(stream.len());
        let mut chunks = vec![&stream[start..end]];
        let mut after = end;
        let mut complete = end - start == len && len <= 8224;
        while u16le(stream, after) == Some(CONTINUE) {
            let Some(length) = u16le(stream, after + 2) else {
                complete = false;
                break;
            };
            let start = after + 4;
            let len = usize::from(length);
            after = (start + len).min(stream.len());
            complete &= after - start == len && len <= 8224;
            chunks.push(&stream[start..after]);
        }
        Self { chunks, at: 0, offset, after, complete }
    }

    fn remaining_chunk(&mut self) -> Option<&'a [u8]> {
        while self.offset == self.chunks.get(self.at)?.len() {
            self.at += 1;
            self.offset = 0;
        }
        self.chunks.get(self.at)?.get(self.offset..)
    }

    fn byte(&mut self) -> Option<u8> {
        let b = *self.remaining_chunk()?.first()?;
        self.offset += 1;
        Some(b)
    }

    fn word(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes([self.byte()?, self.byte()?]))
    }

    fn dword(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes([self.byte()?, self.byte()?, self.byte()?, self.byte()?]))
    }

    fn bytes(&mut self, mut count: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        while count > 0 {
            let raw = self.remaining_chunk()?;
            let take = raw.len().min(count);
            bytes.extend_from_slice(&raw[..take]);
            self.offset += take;
            count -= take;
        }
        Some(bytes)
    }

    fn runs(&mut self, count: usize) -> Option<Vec<(u16, u16)>> {
        let mut runs = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            runs.push((self.word()?, self.word()?));
        }
        Some(runs)
    }

    fn walk_chars(&mut self, mut count: usize, mut wide: bool, mut take: impl FnMut(&[u8], bool)) -> Option<()> {
        while count > 0 {
            let raw = self.chunks.get(self.at)?.get(self.offset..)?;
            if raw.is_empty() {
                self.at += 1;
                let next = self.chunks.get(self.at)?;
                self.offset = 0;
                if let Some(&flags) = next.first() {
                    self.complete &= flags <= 1;
                    wide = flags & 1 != 0;
                    self.offset = 1;
                }
                continue;
            }
            let width = if wide { 2 } else { 1 };
            let n = (raw.len() / width).min(count);
            if n == 0 {
                return None;
            }
            take(&raw[..n * width], wide);
            self.offset += n * width;
            count -= n;
        }
        Some(())
    }

    fn chars(&mut self, count: usize, wide: bool, scratch: &mut Vec<u16>) -> Option<String> {
        let raw = self.chunks.get(self.at)?.get(self.offset..)?;
        if !wide && let Some(all) = raw.get(..count) {
            self.offset += count;
            return Some(decode_latin1(all));
        }
        scratch.clear();
        self.walk_chars(count, wide, |raw, wide| {
            if wide {
                scratch.extend(raw.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])));
            } else {
                scratch.extend(raw.iter().copied().map(u16::from));
            }
        })?;
        Some(String::from_utf16(scratch).unwrap_or_else(|_| {
            self.complete = false;
            String::from_utf16_lossy(scratch)
        }))
    }
}

#[derive(Default)]
pub(crate) struct RawTextFormat {
    pub(crate) runs: Vec<(u16, u16)>,
    pub(crate) extension: Option<Vec<u8>>,
}

#[derive(Default)]
pub(crate) struct ParsedSst {
    pub(crate) texts: Vec<Arc<str>>,
    pub(crate) formats: HashMap<usize, RawTextFormat>,
    pub(crate) incomplete: bool,
}

pub(crate) fn parse_sst_full(stream: &[u8], start: usize, len: usize) -> (ParsedSst, usize) {
    let mut input = StringChunks::new(stream, start, len, 8);
    let mut parsed = ParsedSst::default();
    let Some(unique) = u32le(input.chunks[0], 4) else {
        parsed.incomplete = true;
        return (parsed, input.after);
    };
    let mut scratch = Vec::new();
    parsed.texts.reserve((unique as usize).min(65_536));
    for index in 0..unique as usize {
        let Some(cch) = input.word() else { break };
        let Some(flags) = input.byte() else { break };
        input.complete &= flags & !0x0d == 0 && cch <= 32767;
        let runs = if flags & 8 != 0 {
            let Some(n) = input.word() else { break };
            usize::from(n)
        } else { 0 };
        let ext = if flags & 4 != 0 {
            let Some(n) = input.dword() else { break };
            // ExtRst::cb counts the payload after the four-byte header.
            if !(4..=u32::from(u16::MAX) + 4).contains(&n) { break }
            n as usize
        } else { 0 };
        let Some(text) = input.chars(usize::from(cch), flags & 1 != 0, &mut scratch) else { break };
        if runs > 0 || ext > 0 {
            let Some(table) = input.runs(runs) else { break };
            let extension = if ext > 0 {
                let Some(bytes) = input.bytes(ext) else { break };
                Some(bytes)
            } else { None };
            parsed.formats.insert(index, RawTextFormat { runs: table, extension });
        }
        parsed.texts.push(Arc::from(text));
    }
    parsed.incomplete = !input.complete || parsed.texts.len() != unique as usize
        || input.remaining_chunk().is_some();
    (parsed, input.after)
}

#[cfg(test)]
#[path = "../tests/support/stress.rs"]
mod text_stress;

#[cfg(test)]
mod character_resource_tests {
    use super::*;

    fn continuation(stream: &mut Vec<u8>, bytes: &[u8]) {
        stream.extend(CONTINUE.to_le_bytes());
        stream.extend((bytes.len() as u16).to_le_bytes());
        stream.extend(bytes);
    }

    #[test]
    fn preflight_requires_a_complete_scan_to_rule_out_character_resources() {
        let mut sst = vec![1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, b'A'];
        assert!(!sst_has_character_resources(&sst, 0, sst.len()).0);
        sst.pop();
        assert!(sst_has_character_resources(&sst, 0, sst.len()).0);
        sst[10] = 4;
        sst.extend([0; 4]);
        assert!(sst_has_character_resources(&sst, 0, sst.len()).0);
        assert!(parse_sst_full(&sst, 0, sst.len()).0.incomplete);
    }

    #[test]
    fn continued_text_uses_flags_only_in_characters_and_keeps_all_format_bytes() {
        let text = "日🌱本";
        let chars: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let ext: Vec<_> = [1u16, 24, 0, 0x37, 1, 4, 4].into_iter()
            .chain("に🌱ん".encode_utf16()).chain([0, 0, 4])
            .flat_map(u16::to_le_bytes).collect();
        let formats: Vec<_> = [1u16, 5, 3, 1].into_iter().flat_map(u16::to_le_bytes)
            .chain(ext.iter().copied()).collect();
        for seed in 0..text_stress::count("CELLAN_STRESS_SEEDS", 4) {
            let mut rng = text_stress::Rng::new(seed);
            for _ in 0..text_stress::count("CELLAN_STRESS_STEPS", 16) {
                let split = 2 * rng.below(5);
                let mut stream = vec![2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, b'A', 4, 0, 13, 2, 0];
                stream.extend((ext.len() as u32).to_le_bytes());
                stream.extend(&chars[..split]);
                let first_len = stream.len();
                if split < chars.len() {
                    let mut next = vec![1];
                    next.extend(&chars[split..]);
                    continuation(&mut stream, &next);
                }
                let mut rest = formats.as_slice();
                while !rest.is_empty() {
                    let n = rest.len().min(1 + rng.below(12));
                    continuation(&mut stream, &rest[..n]);
                    rest = &rest[n..];
                }
                assert_eq!(sst_has_character_resources(&stream, 0, first_len), (true, stream.len()));
                let (parsed, after) = parse_sst_full(&stream, 0, first_len);
                assert_eq!(after, stream.len());
                assert!(!parsed.incomplete, "seed {seed}");
                assert_eq!(parsed.texts[1].as_ref(), text);
                assert_eq!(&parsed.formats[&1].runs, &[(1, 5), (3, 1)]);
                assert_eq!(parsed.formats[&1].extension.as_ref(), Some(&ext));
                stream.pop();
                assert!(parse_sst_full(&stream, 0, first_len).0.incomplete);
            }
        }
    }
}

fn build_rich_runs(
    text: &str, raw_runs: &[(u16, u16)], fonts: &[ResolvedFont], source: &TextFonts<'_>,
) -> Option<Vec<RichRun>> {
    if text.is_empty() || raw_runs.is_empty() {
        return None;
    }
    // Map UTF-16 code unit offset -> UTF-8 byte offset.
    let mut u16_to_byte: Vec<usize> = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        u16_to_byte.push(byte_idx);
        if ch.len_utf16() == 2 {
            u16_to_byte.push(byte_idx);
        }
    }
    u16_to_byte.push(text.len());
    let total_u16 = u16_to_byte.len() - 1;

    let mut out: Vec<RichRun> = Vec::with_capacity(raw_runs.len() + 1);
    let first_pos = usize::from(raw_runs[0].0).min(total_u16);
    if first_pos > 0 {
        let end_b = u16_to_byte[first_pos];
        if end_b > 0 {
            out.push(RichRun::plain(&text[..end_b]));
        }
    }
    for (idx, &(ich, ifnt)) in raw_runs.iter().enumerate() {
        let start_u16 = usize::from(ich).min(total_u16);
        let end_u16 = raw_runs
            .get(idx + 1)
            .map(|&(next_ich, _)| usize::from(next_ich).min(total_u16))
            .unwrap_or(total_u16);
        if end_u16 <= start_u16 {
            continue;
        }
        let sb = u16_to_byte[start_u16];
        let eb = u16_to_byte[end_u16];
        if eb <= sb {
            continue;
        }
        let seg = text[sb..eb].to_string();
        if let Some(f) = fonts.get(source.projection_index(ifnt).unwrap_or(usize::from(ifnt))) {
            let size = if f.height_twips > 0 {
                Some(f32::from(f.height_twips) / 20.0)
            } else {
                None
            };
            out.push(RichRun {
                text: seg,
                bold: f.bold,
                italic: f.italic,
                underline: f.underline,
                strikethrough: f.strikethrough,
                vert_align: f.vert_align,
                color: (!f.automatic_color).then_some(f.color),
                size,
                font: (!f.norm_name.is_empty()).then(|| f.norm_name.clone()),
            });
        } else {
            out.push(RichRun::plain(seg));
        }
    }
    if out.is_empty() || !out.iter().any(|r| !r.is_plain()) {
        return None;
    }
    if out.iter().map(|r| r.text.len()).sum::<usize>() != text.len() {
        return None;
    }
    Some(out)
}

enum TextFormat {
    Projected(Vec<RichRun>),
    Source(Arc<BiffText>),
}

impl TextFormat {
    fn read(
        text: &str,
        runs: &[(u16, u16)],
        extension: Option<Vec<u8>>,
        fonts: &mut TextFonts<'_>,
        resolved: &[ResolvedFont],
        missing: &mut BTreeSet<&'static str>,
        retain_fonts: bool,
    ) -> Self {
        let units: Vec<u16> = text.encode_utf16().collect();
        let Some(runs) = checked_runs(&units, runs) else {
            missing.insert("无效的字符格式范围");
            return Self::Projected(build_rich_runs(text, runs, resolved, fonts).unwrap_or_default());
        };
        let projection = build_rich_runs(text, runs, resolved, fonts).unwrap_or_default();
        let mut source_runs = Vec::with_capacity(runs.len());
        let mut special = false;
        for &(offset, index) in runs {
            let Some(font) = fonts.get(index) else {
                missing.insert("无效的分段字体引用");
                return Self::Projected(projection);
            };
            special |= font.has_unmodeled();
            source_runs.push((offset, font));
        }
        let phonetics = if let Some(bytes) = extension {
            let Some(phonetics) = BiffPhonetics::read(bytes, &units, fonts) else {
                missing.insert("未完整读取的共享字符串注音");
                return Self::Projected(projection);
            };
            Some(phonetics)
        } else { None };
        if special || phonetics.is_some() || (retain_fonts && !source_runs.is_empty()) {
            Self::Source(Arc::new(BiffText { runs: source_runs, phonetics, projection }))
        } else {
            Self::Projected(projection)
        }
    }
}

fn set_formatted_text(sh: &mut Sheet, r: u32, c: u32, text: &Arc<str>, format: Option<&TextFormat>) {
    let (cell_text, rich): (_, &[RichRun]) = match format {
        Some(TextFormat::Source(source)) => (
            CellText::with_biff_text(Arc::clone(text), Arc::clone(source)),
            &source.projection,
        ),
        Some(TextFormat::Projected(runs)) => (CellText::from(Arc::clone(text)), runs),
        None => (CellText::from(Arc::clone(text)), &[]),
    };
    if !text.is_empty() || cell_text.biff_text().is_some() {
        sh.set(r, c, Cell { value: Value::Text(cell_text), formula: None });
    }
    if !rich.is_empty() {
        sh.rich.insert((r, c), rich.to_vec());
    }
}

// A cell's default XF can override its row or column XF, even on BLANK records.
#[inline]
fn set_biff_cell_style(sheet: &mut Sheet, row: u32, col: u32, style: u16) {
    if style != 0 || sheet.row_styles.contains_key(&row) || sheet.col_styles.contains_key(&col) {
        sheet.styles.insert(CellRef::new(row, col), style);
    }
}

/// 快速、稀疏、单流两趟（Globals + 逐表线性扫描）原生 BIFF8 加载器。
/// 兼容读取器只可接收结构完整的 BIFF8 工作簿，旧版 BIFF 单独走兼容路径。
pub fn load_biff_fast_stream(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<BiffLoadResult> {
    try_load_biff8(path, stream, has_vba, cancelled)?
        .ok_or_else(|| anyhow::anyhow!("不是 BIFF8 工作簿或没有普通工作表"))
}

/// Only unsupported input may go on to a compatibility reader. A recognized
/// workbook with broken record boundaries returns its original parse error.
pub(crate) fn try_load_biff8(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<Option<BiffLoadResult>> {
    read_biff8(path, stream, has_vba, cancelled, false)
}

/// For staged saves, keep even ordinary run fonts so a user can explicitly
/// remove the last unmodeled attribute and still have the resulting FONT verified.
pub(crate) fn read_biff8_character_fonts(path: &Path, stream: &[u8]) -> Result<Workbook> {
    Ok(read_biff8(path, stream, false, None, true)?
        .context("未找到 BIFF8 工作簿")?.workbook)
}

fn read_biff8(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    cancelled: Option<&dyn Fn() -> bool>,
    retain_fonts: bool,
) -> Result<Option<BiffLoadResult>> {
    if !is_biff8_workbook(stream) {
        return Ok(None);
    }
    ensure!(u16le(stream, 2).is_some_and(|len| len >= 4), "工作簿 BOF 不完整");

    let mut missing: BTreeSet<&'static str> = BTreeSet::new();
    let mut text_issues = BTreeSet::new();
    let mut style_builder = BiffStyleBuilder::new();
    let mut formula_ctx = DecodeContext::default();
    let mut sst = ParsedSst::default();
    let mut saw_sst = false;
    let mut text_fonts = TextFonts::default();

    struct SheetSlot {
        bof_offset: usize,
        ws_idx: Option<usize>, // Some(idx) for worksheets (dt == 0), None for chart/macro sheets
    }
    let mut all_slots: Vec<SheetSlot> = Vec::new();
    let mut ws_meta: Vec<(String, SheetVisibility)> = Vec::new();

    let mut date1904 = false;
    let mut calc_manual = false;
    let mut saw_calcmode = false;
    let mut precision_as_displayed = false;
    let mut wb_protection = crate::protection::WorkbookProtection {
        lock_structure: false,
        ..Default::default()
    };
    let mut file_sharing: Option<crate::file_sharing::FileSharing> = None;
    let mut recalc_id_count = 0usize;
    let mut recalc_id_nonzero = false;

    let mut u16_scratch: Vec<u16> = Vec::with_capacity(256);

    // ---- Pass 1: Workbook Globals (0 .. first EOF) ----
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        let typ = u16le(stream, i).unwrap();
        let len = u16le(stream, i + 2).unwrap() as usize;
        let body_start = i + 4;
        let Some(body_end) = body_start.checked_add(len).filter(|&e| e <= stream.len()) else {
            break;
        };
        let body = &stream[body_start..body_end];

        text_fonts.observe(typ, body);
        if typ == RSTRING {
            text_issues.insert("RSTRING 分段格式");
        } else if matches!(typ, DVAL | DV) {
            missing.insert("数据验证");
        } else if let Some(item) = biff_unmodeled_feature(typ, body) {
            missing.insert(item);
        }

        match typ {
            EOF => break,
            BOF if i != 0 => bail!("工作簿全局记录不完整"),
            DATEMODE if body.len() >= 2 => {
                date1904 = u16le(body, 0) == Some(1);
            }
            CALCMODE if !saw_calcmode && body.len() >= 2 => {
                calc_manual = u16le(body, 0) == Some(0);
                saw_calcmode = true;
            }
            PRECISION if body.len() >= 2 => {
                precision_as_displayed = u16le(body, 0) == Some(0);
            }
            PROTECT if body.len() >= 2 => {
                wb_protection.lock_structure = u16le(body, 0).unwrap_or(0) != 0;
            }
            WINDOWPROTECT if body.len() >= 2 => {
                wb_protection.lock_windows = u16le(body, 0).unwrap_or(0) != 0;
            }
            PASSWORD if body.len() >= 2 => {
                let first = u16le(body, 0).unwrap_or(0);
                wb_protection.legacy = (first != 0).then_some(first);
            }
            FILESHARING if body.len() >= 6 => {
                let first = u16le(body, 0).unwrap_or(0);
                let reservation = u16le(body, 2).unwrap_or(0);
                let count = usize::from(u16le(body, 4).unwrap_or(0));
                let user = if count == 0 {
                    String::new()
                } else if body.get(6).is_some_and(|v| v & 1 != 0) {
                    decode_utf16le(body.get(7..7 + 2 * count).unwrap_or_default(), &mut u16_scratch)
                } else {
                    decode_latin1(body.get(7..7 + count).unwrap_or_default())
                };
                file_sharing = Some(crate::file_sharing::FileSharing::new(
                    first != 0,
                    user,
                    (reservation != 0).then_some(reservation),
                ));
            }
            RECALCID => {
                recalc_id_count += 1;
                if body.len() == 8
                    && u16le(body, 0) == Some(RECALCID)
                    && u32le(body, 4).is_some_and(|v| v != 0)
                {
                    recalc_id_nonzero = true;
                } else {
                    recalc_id_nonzero = false;
                }
            }
            BOUNDSHEET => {
                ensure!(body.len() >= 8, "工作表 BOUNDSHEET 不完整");
                let pos = u32le(body, 0).unwrap_or(0) as usize;
                let vis = match body[4] & 3 {
                    1 => SheetVisibility::Hidden,
                    2 => SheetVisibility::VeryHidden,
                    _ => SheetVisibility::Visible,
                };
                let dt = body[5];
                let cch = body[6] as usize;
                let flags = body[7];
                let raw = &body[8..(8 + if flags & 1 == 0 { cch } else { cch * 2 }).min(body.len())];
                let name = if flags & 1 == 0 {
                    decode_latin1(raw)
                } else {
                    decode_utf16le(raw, &mut u16_scratch)
                };
                // EXTERNSHEET indexes BOUNDSHEET entries in file order regardless of substream type.
                formula_ctx.sheets.push(name.clone());
                if dt == 0 {
                    let ws_idx = ws_meta.len();
                    ws_meta.push((name, vis));
                    all_slots.push(SheetSlot {
                        bof_offset: pos,
                        ws_idx: Some(ws_idx),
                    });
                } else {
                    missing.insert("图形、图表或嵌入对象");
                    all_slots.push(SheetSlot {
                        bof_offset: pos,
                        ws_idx: None,
                    });
                }
            }
            SUPBOOK => {
                let sb = parse_supbook(body);
                if matches!(sb, DecodedSupBook::External { .. }) {
                    // External book refs stay represented in formula text; preflight also marks external links.
                }
                formula_ctx.supbooks.push(sb);
                formula_ctx.extern_names.push(Vec::new());
            }
            EXTERNNAME => {
                if let Some(list) = formula_ctx.extern_names.last_mut() {
                    list.push(parse_externname(body).unwrap_or_default());
                }
            }
            EXTERNSHEET => {
                parse_externsheet(body, &mut formula_ctx.extern_sheets);
            }
            NAME_REC => {
                if let Some(dn) = parse_name_record(body) {
                    formula_ctx.names.push(dn);
                } else {
                    formula_ctx.names.push(crate::xls_formula::DecodedName {
                        name: String::new(),
                        is_builtin: false,
                        scope_sheet: 0,
                    });
                }
            }
            SST => {
                let (parsed, after) = parse_sst_full(stream, body_start, len);
                if parsed.incomplete || saw_sst {
                    text_issues.insert("未完整读取的共享字符串");
                }
                saw_sst = true;
                sst = parsed;
                i = after;
                continue;
            }
            _ => style_builder.feed_record(typ, body),
        }
        i = body_end;
    }

    if u16le(stream, i) != Some(EOF) || u16le(stream, i + 2) != Some(0) {
        bail!("工作簿全局记录不完整");
    }
    if ws_meta.is_empty() {
        validate_biff8_for_fallback(stream)?;
        return Ok(None);
    }
    let globals_end = i + 4;

    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    wb.path = Some(path.to_path_buf());
    wb.has_vba = has_vba;
    wb.precision_as_displayed = precision_as_displayed;
    wb.date_system = if date1904 {
        crate::model::DateSystem::D1904
    } else {
        crate::model::DateSystem::D1900
    };
    wb.protection = (wb_protection.lock_structure
        || wb_protection.lock_windows
        || wb_protection.has_password())
    .then_some(wb_protection);
    wb.file_sharing = file_sharing;

    let (xf_ids, resolved_fonts) = style_builder.finish_interned(&mut wb.styles);
    let mut sst_formats = HashMap::with_capacity(sst.formats.len());
    for (index, raw) in sst.formats {
        if let Some(text) = sst.texts.get(index) {
            let format = TextFormat::read(text, &raw.runs, raw.extension, &mut text_fonts, &resolved_fonts, &mut text_issues, retain_fonts);
            sst_formats.insert(index, format);
        }
    }
    let style_id = |ixfe: u16| -> u16 { xf_ids.get(ixfe as usize).copied().unwrap_or(0) };

    wb.sheets.clear();
    wb.sheets.reserve(ws_meta.len());
    for (name, vis) in ws_meta {
        let mut sh = Sheet::new(name);
        sh.loading = true;
        sh.hidden = vis != SheetVisibility::Visible;
        sh.very_hidden = vis == SheetVisibility::VeryHidden;
        wb.sheets.push(sh);
    }

    // Sort all substreams by byte offset to determine exact end bounds for each substream.
    all_slots.sort_by_key(|s| s.bof_offset);

    let mut formulas_complete = true;
    let mut formula_issues: Vec<(String, u32, u32, String)> = Vec::new();
    let mut dirty_formulas: Vec<(usize, u32, u32)> = Vec::new();
    let mut saw_uncalced = false;
    let mut missing_cached_string = false;
    let mut values_complete = true;

    let mut formula_scratch = DecodeScratch::new();
    let mut note_state = crate::notes::XlsSheetNoteState::default();

    // ---- Pass 2: Single linear pass per substream ----
    for slot_idx in 0..all_slots.len() {
        if cancelled.is_some_and(|f| f()) {
            bail!("已取消打开");
        }
        let start = all_slots[slot_idx].bof_offset;
        let limit = all_slots
            .get(slot_idx + 1)
            .map(|s| s.bof_offset)
            .unwrap_or(stream.len());
        check_sheet_bounds(start, limit, globals_end, stream.len())?;
        // Continuation readers must stop at the same boundary as the record loop.
        let stream = &stream[..limit];

        let Some(ws_idx) = all_slots[slot_idx].ws_idx else {
            // Non-worksheet substream (chartsheet/macro): still collect unmodeled diagnostics.
            scan_sheet_records(stream, start, false, |typ, body| {
                if typ == RSTRING {
                    text_issues.insert("RSTRING 分段格式");
                } else if matches!(typ, DVAL | DV) {
                    missing.insert("数据验证");
                } else if let Some(item) = biff_unmodeled_feature(typ, body) {
                    missing.insert(item);
                }
            })?;
            continue;
        };

        check_sheet_bof(stream, start, true)?;
        let sh = &mut wb.sheets[ws_idx];
        note_state.reset();
        let mut frozen = false;
        let mut windows_seen = 0;
        let mut stream_depth = 0u32;
        let mut saw_worksheet_eof = false;
        let mut validations = crate::xls_validation::Collection::default();
        let mut col_widths: Vec<(u32, f32)> = Vec::new();
        let mut row_heights: Vec<(u32, f32)> = Vec::new();
        let mut hidden_cols: Vec<(u32, u32)> = Vec::new();
        let mut hidden_rows: Vec<u32> = Vec::new();
        let mut pending_string: Option<(u32, u32)> = None;
        let mut shared_formulas: HashMap<(u32, u32), (Cow<'_, [u8]>, Cow<'_, [u8]>)> = HashMap::new();
        let mut array_formulas: HashMap<(u32, u32), (Cow<'_, [u8]>, Cow<'_, [u8]>)> = HashMap::new();
        let mut pending_ptg_exp: Vec<(u32, u32, u32, u32)> = Vec::new();

        let mut p = start;
        while p + 4 <= limit {
            let bs = p + 4;
            let mut be = p;
            let (typ, body) = next_record(stream, &mut be)?;
            let len = body.len();
            if typ == 0 && len == 0 && stream[p..limit].iter().all(|&b| b == 0) {
                break;
            }

            let valid_collection = validations.observe(typ, body);
            if !valid_collection {
                missing.insert("数据验证");
            }
            if matches!(typ, DVAL | DV) {
                if stream_depth != 1 {
                    missing.insert("数据验证");
                }
            } else if typ == RSTRING {
                if stream_depth != 1 || body.len() < 8 {
                    text_issues.insert("RSTRING 分段格式");
                }
            } else if typ == LABELSST && body.len() < 10 {
                text_issues.insert("无效的共享字符串索引");
            } else if let Some(item) = biff_unmodeled_feature(typ, body) {
                missing.insert(item);
            }

            if typ == BOF {
                stream_depth += 1;
                p = be;
                continue;
            }
            if typ == EOF {
                ensure!(len == 0, "工作表 EOF 记录长度错误");
                if stream_depth > 1 {
                    stream_depth -= 1;
                    p = be;
                    continue;
                }
                if stream_depth == 1 {
                    saw_worksheet_eof = true;
                    break;
                }
                p = be;
                continue;
            }
            if stream_depth != 1 {
                p = be;
                continue;
            }

            // Records other than SHRFMLA/ARRAY/TABLE/STRING/CONTINUE end a pending FORMULA string expectation.
            if pending_string.is_some()
                && !matches!(typ, SHRFMLA | ARRAY_REC | TABLE_REC | STRING | CONTINUE)
            {
                pending_string = None;
                missing_cached_string = true;
            }

            match typ {
                DV if valid_collection => {
                    if let Some(rule) = crate::xls_validation::decode(body, &formula_ctx, &mut formula_scratch) {
                        sh.dv.push(rule);
                    } else {
                        missing.insert("数据验证");
                    }
                }
                CALCMODE if !saw_calcmode && body.len() >= 2 => {
                    calc_manual = u16le(body, 0) == Some(0);
                    saw_calcmode = true;
                }
                UNCALCED => {
                    saw_uncalced = true;
                }
                NUMBER if body.len() >= 14 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    let v = f64::from_le_bytes(body[6..14].try_into().unwrap());
                    sh.set(r, c, Cell { value: Value::Number(v), formula: None });
                }
                RK if body.len() >= 10 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    let rk = u32le(body, 6).unwrap();
                    sh.set(r, c, Cell { value: Value::Number(rk_value(rk)), formula: None });
                }
                MULRK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c1 = u16le(body, 2).unwrap() as u32;
                    let n = (body.len().saturating_sub(6)) / 6;
                    values_complete &= n > 0 && (body.len() - 6) % 6 == 0
                        && u16le(body, body.len() - 2).map(u32::from) == Some(c1 + n as u32 - 1);
                    for k in 0..n {
                        let c = c1 + k as u32;
                        let sid = style_id(u16le(body, 4 + k * 6).unwrap());
                        set_biff_cell_style(sh, r, c, sid);
                        if let Some(rk) = u32le(body, 4 + k * 6 + 2) {
                            sh.set(r, c, Cell { value: Value::Number(rk_value(rk)), formula: None });
                        }
                    }
                }
                LABELSST if body.len() >= 10 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    let idx = u32le(body, 6).unwrap() as usize;
                    values_complete &= idx < sst.texts.len();
                    if let Some(text) = sst.texts.get(idx) {
                        set_formatted_text(sh, r, c, text, sst_formats.get(&idx));
                    } else {
                        text_issues.insert("无效的共享字符串索引");
                    }
                }
                LABEL | RSTRING if body.len() >= 8 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    if typ == RSTRING {
                        let mut input = StringChunks::new(stream, bs, len, 6);
                        let text = input.word().and_then(|cch| {
                            let flags = input.byte()?;
                            input.complete &= flags <= 1 && cch <= 32767;
                            input.chars(usize::from(cch), flags & 1 != 0, &mut u16_scratch)
                        });
                        values_complete &= text.is_some() && input.complete;
                        let table = input.word().and_then(|n| input.runs(usize::from(n)));
                        let format = if let (Some(text), Some(table)) = (&text, &table)
                            && input.complete && input.remaining_chunk().is_none()
                        {
                            Some(TextFormat::read(text, table, None, &mut text_fonts, &resolved_fonts, &mut text_issues, retain_fonts))
                        } else {
                            text_issues.insert("RSTRING 分段格式");
                            None
                        };
                        if let Some(text) = text {
                            set_formatted_text(sh, r, c, &Arc::from(text), format.as_ref());
                        }
                        p = input.after;
                        continue;
                    }
                    let (text_opt, after) =
                        read_continued_xl_unicode_string(stream, bs, len, 6, &mut u16_scratch);
                    values_complete &= text_opt.is_some();
                    if let Some(text) = text_opt
                        && !text.is_empty()
                    {
                        sh.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
                    }
                    p = after;
                    continue;
                }
                BOOLERR if body.len() >= 8 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    if body[7] == 0 {
                        values_complete &= body[6] <= 1;
                        sh.set(r, c, Cell { value: Value::Bool(body[6] != 0), formula: None });
                    } else if let Some(k) = err_kind_from_biff(body[6]) {
                        values_complete &= body[7] == 1;
                        sh.set(r, c, Cell { value: Value::Error(k), formula: None });
                    } else {
                        values_complete = false;
                    }
                }
                BLANK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let sid = style_id(u16le(body, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                }
                MULBLANK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c1 = u16le(body, 2).unwrap() as u32;
                    let n = (body.len().saturating_sub(6)) / 2;
                    values_complete &= n > 0 && (body.len() - 6) % 2 == 0
                        && u16le(body, body.len() - 2).map(u32::from) == Some(c1 + n as u32 - 1);
                    for k in 0..n {
                        let sid = style_id(u16le(body, 4 + k * 2).unwrap());
                        set_biff_cell_style(sh, r, c1 + k as u32, sid);
                    }
                }
                FORMULA if body.len() >= 14 => {
                    let (payload, after) = assemble_continued(stream, bs, len);
                    let r = u16le(&payload, 0).unwrap() as u32;
                    let c = u16le(&payload, 2).unwrap() as u32;
                    let sid = style_id(u16le(&payload, 4).unwrap());
                    set_biff_cell_style(sh, r, c, sid);
                    if payload.len() >= 16 {
                        let grbit = u16le(&payload, 14).unwrap();
                        if grbit & 0x0003 != 0 {
                            dirty_formulas.push((ws_idx, r, c));
                        }
                    }
                    let val = if payload[12] == 0xFF && payload[13] == 0xFF {
                        match payload[6] {
                            0 => {
                                pending_string = Some((r, c));
                                Value::Empty
                            }
                            1 => Value::Bool(payload[8] != 0),
                            2 => err_kind_from_biff(payload[8])
                                .map(Value::Error)
                                .unwrap_or_else(|| {
                                    missing_cached_string = true;
                                    Value::Empty
                                }),
                            3 => Value::Empty,
                            _ => {
                                missing_cached_string = true;
                                Value::Empty
                            }
                        }
                    } else {
                        let v = f64::from_le_bytes(payload[6..14].try_into().unwrap());
                        Value::Number(v)
                    };

                    let mut formula_str: Option<Arc<str>> = None;
                    let mut is_ptg_exp = false;
                    if payload.len() >= 22 {
                        let cce = u16le(&payload, 20).unwrap() as usize;
                        if let Some(rgce) = payload.get(22..22 + cce) {
                            let rgcb = &payload[22 + cce..];
                            if rgce.len() == 5 && rgce[0] == 0x01 {
                                let ar = u16le(rgce, 1).unwrap() as u32;
                                let ac = u16le(rgce, 3).unwrap() as u32;
                                // In BIFF8, SHRFMLA immediately follows its top-left anchor FORMULA,
                                // so ~98%+ of shared formula cells can be decoded inline here without
                                // deferring or later promoting the slab via `get_mut`.
                                if let Some((s_rgce, s_rgcb)) = shared_formulas.get(&(ar, ac)) {
                                    match formula_ctx.decode_rgce(
                                        s_rgce.as_ref(),
                                        s_rgcb.as_ref(),
                                        (r, c),
                                        Some((ar, ac)),
                                        &mut formula_scratch,
                                    ) {
                                        Ok(f) => formula_str = Some(f.into()),
                                        Err(err) => {
                                            formulas_complete = false;
                                            formula_issues.push((
                                                sh.name.clone(),
                                                r,
                                                c,
                                                err.to_string(),
                                            ));
                                        }
                                    }
                                } else {
                                    is_ptg_exp = true;
                                    pending_ptg_exp.push((r, c, ar, ac));
                                }
                            } else if !rgce.is_empty() {
                                match formula_ctx.decode_rgce(
                                    rgce,
                                    rgcb,
                                    (r, c),
                                    None,
                                    &mut formula_scratch,
                                ) {
                                    Ok(f) => formula_str = Some(f.into()),
                                    Err(err) => {
                                        formulas_complete = false;
                                        formula_issues.push((
                                            sh.name.clone(),
                                            r,
                                            c,
                                            err.to_string(),
                                        ));
                                    }
                                }
                            }
                        }
                    }

                    if val != Value::Empty
                        || formula_str.is_some()
                        || is_ptg_exp
                        || pending_string.is_some()
                    {
                        sh.set(
                            r,
                            c,
                            Cell {
                                value: val,
                                formula: formula_str,
                            },
                        );
                    }
                    p = after;
                    continue;
                }
                SHRFMLA if body.len() >= 10 => {
                    let (payload, after) = assemble_continued(stream, bs, len);
                    let rw_first = u16le(&payload, 0).unwrap() as u32;
                    let col_first = u32::from(payload[4]);
                    let cce = u16le(&payload, 8).unwrap() as usize;
                    if 10 + cce <= payload.len() {
                        match payload {
                            Cow::Borrowed(slice) => {
                                shared_formulas.insert(
                                    (rw_first, col_first),
                                    (
                                        Cow::Borrowed(&slice[10..10 + cce]),
                                        Cow::Borrowed(&slice[10 + cce..]),
                                    ),
                                );
                            }
                            Cow::Owned(vec) => {
                                let rgce = vec[10..10 + cce].to_vec();
                                let rgcb = vec[10 + cce..].to_vec();
                                shared_formulas.insert(
                                    (rw_first, col_first),
                                    (Cow::Owned(rgce), Cow::Owned(rgcb)),
                                );
                            }
                        }
                    }
                    p = after;
                    continue;
                }
                ARRAY_REC if body.len() >= 14 => {
                    let (payload, after) = assemble_continued(stream, bs, len);
                    let rw_first = u16le(&payload, 0).unwrap() as u32;
                    let rw_last = u16le(&payload, 2).unwrap() as u32;
                    let col_first = u32::from(payload[4]);
                    let col_last = u32::from(payload[5]);
                    let cce = u16le(&payload, 12).unwrap() as usize;
                    sh.arrays.push((
                        CellRef::new(rw_first, col_first),
                        (rw_first, col_first, rw_last, col_last),
                    ));
                    if 14 + cce <= payload.len() {
                        match payload {
                            Cow::Borrowed(slice) => {
                                array_formulas.insert(
                                    (rw_first, col_first),
                                    (
                                        Cow::Borrowed(&slice[14..14 + cce]),
                                        Cow::Borrowed(&slice[14 + cce..]),
                                    ),
                                );
                            }
                            Cow::Owned(vec) => {
                                let rgce = vec[14..14 + cce].to_vec();
                                let rgcb = vec[14 + cce..].to_vec();
                                array_formulas.insert(
                                    (rw_first, col_first),
                                    (Cow::Owned(rgce), Cow::Owned(rgcb)),
                                );
                            }
                        }
                    }
                    p = after;
                    continue;
                }
                TABLE_REC => {
                    formulas_complete = false;
                }
                STRING => {
                    let (text_opt, after) =
                        read_continued_xl_unicode_string(stream, bs, len, 0, &mut u16_scratch);
                    if let Some((r, c)) = pending_string.take() {
                        if let Some(text) = text_opt {
                            let val = Value::Text(text.into());
                            if let Some(existing) = sh.get_mut(r, c) {
                                existing.value = val;
                            } else {
                                sh.set(r, c, Cell { value: val, formula: None });
                            }
                        } else {
                            missing_cached_string = true;
                        }
                    }
                    p = after;
                    continue;
                }
                MERGEDCELLS if body.len() >= 2 => {
                    let n = u16le(body, 0).unwrap_or(0) as usize;
                    for k in 0..n {
                        let at = 2 + k * 8;
                        if at + 8 > body.len() {
                            break;
                        }
                        sh.merges.push((
                            u16le(body, at).unwrap() as u32,
                            u16le(body, at + 4).unwrap() as u32,
                            u16le(body, at + 2).unwrap() as u32,
                            u16le(body, at + 6).unwrap() as u32,
                        ));
                    }
                }
                COLINFO if body.len() >= 6 => {
                    if let Some((c1, c2)) = crate::xls_layout::physical_columns(body) {
                        if u16le(body, 8).is_some_and(|bits| bits & 1 != 0) {
                            hidden_cols.push((c1, c2));
                        }
                        let chars = u16le(body, 4).unwrap() as f32 / 256.0;
                        if chars > 0.0 {
                            let px = crate::layout::col_width_to_px(chars);
                            if (px - crate::layout::DEFAULT_COL_W).abs() > 0.5 {
                                if c2.saturating_sub(c1) < 1024 {
                                    for col in c1..=c2 {
                                        col_widths.push((col, px));
                                    }
                                } else {
                                    sh.cols.set_default(px);
                                }
                            }
                        }
                        if body.len() >= 8 {
                            let ixfe = u16le(body, 6).unwrap_or(15);
                            if ixfe != 0 && ixfe != 15 {
                                let sid = style_id(ixfe);
                                if sid != 0 {
                                    for col in c1..=c2 {
                                        sh.set_col_style_loaded(col, sid);
                                    }
                                }
                            }
                        }
                    }
                }
                ROW_REC if body.len() >= 8 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let grbit = u16le(body, 12).unwrap_or(0);
                    if grbit & 0x0020 != 0 {
                        hidden_rows.push(r);
                    }
                    let twips = u16le(body, 6).unwrap();
                    if twips != 0 && twips != 0x00FF {
                        let px = crate::layout::pt_to_px(twips as f32 / 20.0);
                        if (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
                            row_heights.push((r, px));
                        }
                    }
                    if body.len() >= 16 && grbit & 0x0080 != 0 {
                        let ixfe = u16le(body, 14).unwrap_or(15) & 0x0FFF;
                        let sid = style_id(ixfe);
                        if sid != 0 {
                            sh.set_row_style_loaded(r, sid);
                        }
                    }
                }
                WINDOW2 if body.len() >= 2 => {
                    windows_seen += 1;
                    frozen = u16le(body, 0).unwrap() & 8 != 0;
                }
                SCL if windows_seen == 1 => {
                    if let Some(percent) = crate::xls_layout::scl_percent(body) {
                        sh.zoom_scale = percent;
                    }
                }
                PANE if frozen && body.len() >= 10 => {
                    let pos = (
                        u32::from(u16le(body, 2).unwrap()),
                        u32::from(u16le(body, 0).unwrap()),
                    );
                    if pos != (0, 0) {
                        sh.freeze = Some(pos);
                    }
                }
                HLINK => {
                    if let Some((addr, link)) = crate::xls_hyperlink::decode(body) {
                        sh.hyperlinks.insert(addr, link);
                    }
                }
                PROTECT | PASSWORD | OBJPROTECT | SCENPROTECT if body.len() >= 2 => {
                    let n = u16le(body, 0).unwrap();
                    let prot = sh.protection.get_or_insert_with(|| {
                        crate::protection::SheetProtection {
                            sheet: false,
                            objects: false,
                            scenarios: false,
                            ..Default::default()
                        }
                    });
                    match typ {
                        PROTECT => prot.sheet = n != 0,
                        PASSWORD => prot.legacy = (n != 0).then_some(n),
                        OBJPROTECT => {
                            prot.objects = n != 0;
                            prot.perms.edit_objects = n == 0;
                        }
                        _ => {
                            prot.scenarios = n != 0;
                            prot.perms.edit_scenarios = n == 0;
                        }
                    }
                }
                0x005D | 0x01B6 | CONTINUE | 0x001C => {
                    note_state.feed(typ, body);
                }
                NUMBER | RK | MULRK | LABELSST | LABEL | BOOLERR | BLANK | MULBLANK | FORMULA => {
                    // The guarded decode arms above skip records shorter than their cell fields.
                    values_complete = false;
                }
                _ => {}
            }
            p = be;
        }

        if !saw_worksheet_eof {
            bail!("工作表子流截断或缺少 EOF");
        }
        if pending_string.take().is_some() {
            missing_cached_string = true;
        }

        // Expand all PtgExp cells (SHRFMLA and ARRAY) for this worksheet.
        for (r, c, ar, ac) in pending_ptg_exp {
            if let Some((rgce, rgcb)) = shared_formulas.get(&(ar, ac)) {
                match formula_ctx.decode_rgce(
                    rgce.as_ref(),
                    rgcb.as_ref(),
                    (r, c),
                    Some((ar, ac)),
                    &mut formula_scratch,
                ) {
                    Ok(f) => {
                        let arc: Arc<str> = f.into();
                        if !sh.set_formula_in_place(r, c, arc.clone()) {
                            sh.set(
                                r,
                                c,
                                Cell {
                                    value: Value::Empty,
                                    formula: Some(arc),
                                },
                            );
                        }
                    }
                    Err(err) => {
                        formulas_complete = false;
                        formula_issues.push((sh.name.clone(), r, c, err.to_string()));
                    }
                }
            } else if let Some((rgce, rgcb)) = array_formulas.get(&(ar, ac)) {
                if (r, c) == (ar, ac) {
                    match formula_ctx.decode_rgce(
                        rgce.as_ref(),
                        rgcb.as_ref(),
                        (r, c),
                        None,
                        &mut formula_scratch,
                    ) {
                        Ok(f) => {
                            if let Some(existing) = sh.get_mut(r, c) {
                                existing.formula = Some(f.into());
                            } else {
                                sh.set(
                                    r,
                                    c,
                                    Cell {
                                        value: Value::Empty,
                                        formula: Some(f.into()),
                                    },
                                );
                            }
                        }
                        Err(err) => {
                            formulas_complete = false;
                            formula_issues.push((sh.name.clone(), r, c, err.to_string()));
                        }
                    }
                }
            } else {
                formulas_complete = false;
                formula_issues.push((
                    sh.name.clone(),
                    r,
                    c,
                    format!("未找到共享/数组公式定义 ({},{})", ar + 1, ac + 1),
                ));
            }
        }

        // Flush worksheet layout, protection, and notes.
        if !col_widths.is_empty() {
            sh.cols.set_many(col_widths.into_iter());
        }
        if !row_heights.is_empty() {
            sh.rows.set_many(row_heights.into_iter());
        }
        if !hidden_cols.is_empty() {
            sh.hidden_cols = crate::layout::HiddenIndices::from_intervals(hidden_cols.into_iter());
        }
        if !hidden_rows.is_empty() {
            sh.hidden_rows_user =
                crate::layout::HiddenIndices::from_intervals(hidden_rows.into_iter().map(|r| (r, r)));
        }
        sh.protection = sh
            .protection
            .take()
            .filter(|p| p.sheet || p.objects || p.scenarios);
        for note in note_state.flush() {
            sh.notes.insert(CellRef::new(note.r, note.c), note);
        }
        sh.loading = false;
        sh.edited = false;
    }

    wb.calc_manual = calc_manual;
    let cache_declared_current = recalc_id_count == 1
        && recalc_id_nonzero
        && !saw_uncalced
        && formulas_complete
        && !missing_cached_string;

    let text_complete = text_issues.is_empty();
    missing.extend(text_issues);
    if !values_complete {
        missing.insert("未完整读取的单元格值或样式记录");
    }
    Ok(Some(BiffLoadResult {
        workbook: wb,
        text_complete,
        missing_features: missing.into_iter().collect(),
        formulas_complete,
        values_complete: values_complete && !missing_cached_string,
        uses_biff_external_operand: formula_scratch.uses_external_operand,
        uses_biff_addin_operand: formula_scratch.uses_addin_operand,
        formula_issues,
        cache_declared_current,
        dirty_formulas,
    }))
}

pub fn read_stream(stream: &[u8]) -> Result<Vec<SheetData>> {
    validate_biff8_for_fallback(stream)?;
    // 表名 + BOF 偏移（仅扫 Globals 区段）
    let mut bounds: Vec<(u32, String)> = Vec::new();
    let mut sst: Vec<Arc<str>> = Vec::new();
    let mut min_bound = usize::MAX;
    let mut u16_scratch = Vec::with_capacity(256);
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        if i >= min_bound {
            break;
        }
        let t = u16le(stream, i).unwrap();
        let l = u16le(stream, i + 2).unwrap() as usize;
        if t == EOF {
            break;
        }
        let bs = (i + 4).min(stream.len());
        let be = (i + 4 + l).min(stream.len());
        let body = &stream[bs..be];
        if t == BOUNDSHEET && body.len() >= 8 {
            let pos = u32le(body, 0).unwrap_or(0);
            if (pos as usize) > i {
                min_bound = min_bound.min(pos as usize);
            }
            let cch = body[6] as usize;
            let flags = body[7];
            let raw = &body[8..(8 + if flags & 1 == 0 { cch } else { cch * 2 }).min(body.len())];
            let name = if flags & 1 == 0 {
                decode_latin1(raw)
            } else {
                decode_utf16le(raw, &mut u16_scratch)
            };
            bounds.push((pos, name));
        }
        if t == SST {
            let (parsed, after) = parse_sst_full(stream, bs, l);
            sst = parsed.texts;
            i = after;
            continue;
        }
        if be <= i {
            break;
        }
        i = be;
    }
    bounds.sort_by_key(|(p, _)| *p);
    if bounds.is_empty() {
        bail!("没有 BOUNDSHEET");
    }

    let mut out: Vec<SheetData> = bounds
        .iter()
        .map(|(_, n)| SheetData {
            name: n.clone(),
            cells: Vec::new(),
            merges: Vec::new(),
            protection: None,
        })
        .collect();

    let mut cur: Option<usize> = None;
    // FORMULA 的字符串结果放在紧随其后的 STRING 记录里
    let mut pending_string: Option<(u32, u32)> = None;
    let mut next_bound = 0usize;
    let mut stream_depth = 0u32;
    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            cur = Some(next_bound);
            stream_depth = 0;
            pending_string = None;
            next_bound += 1;
        }
        let t = u16le(stream, i).unwrap();
        let l = u16le(stream, i + 2).unwrap() as usize;
        let bs = (i + 4).min(stream.len());
        let be = (i + 4 + l).min(stream.len());
        let body = &stream[bs..be];
        if let Some(si) = cur {
            match t {
                BOF => {
                    stream_depth += 1;
                    i = be;
                    continue;
                }
                EOF if stream_depth > 1 => {
                    stream_depth -= 1;
                    i = be;
                    continue;
                }
                _ if stream_depth > 1 => {
                    i = be;
                    continue;
                }
                _ => {}
            }
            let mut push = |r: u32, c: u32, v: Value| {
                if v != Value::Empty {
                    out[si].cells.push((
                        r,
                        c,
                        Cell {
                            value: v,
                            formula: None,
                        },
                    ));
                }
            };
            match t {
                NUMBER if body.len() >= 14 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let mut b8 = [0u8; 8];
                    b8.copy_from_slice(&body[6..14]);
                    push(r, c, Value::Number(f64::from_le_bytes(b8)));
                }
                RK if body.len() >= 10 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let rk = u32le(body, 6).unwrap();
                    push(r, c, Value::Number(rk_value(rk)));
                }
                MULRK if body.len() >= 6 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c1 = u16le(body, 2).unwrap() as u32;
                    let n = (body.len().saturating_sub(6)) / 6;
                    for k in 0..n {
                        if let Some(rk) = u32le(body, 4 + k * 6 + 2) {
                            push(r, c1 + k as u32, Value::Number(rk_value(rk)));
                        }
                    }
                }
                PROTECT if body.len() >= 2 => {
                    let g = u16le(body, 0).unwrap();
                    let mut p = out[si]
                        .protection
                        .clone()
                        .unwrap_or_else(crate::protection::SheetProtection::default);
                    p.sheet = g & 0x0001 != 0;
                    p.objects = g & 0x0002 != 0;
                    p.scenarios = g & 0x0004 != 0;
                    out[si].protection = Some(p);
                }
                PASSWORD if body.len() >= 2 => {
                    let h = u16le(body, 0).unwrap();
                    let mut p = out[si]
                        .protection
                        .clone()
                        .unwrap_or_else(crate::protection::SheetProtection::default);
                    p.sheet = true;
                    p.legacy = Some(h);
                    out[si].protection = Some(p);
                }
                LABEL | RSTRING if body.len() >= 8 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let (s_opt, after) =
                        read_continued_xl_unicode_string(stream, bs, l, 6, &mut u16_scratch);
                    if let Some(s) = s_opt {
                        push(r, c, Value::Text(s.into()));
                    }
                    i = after;
                    continue;
                }
                LABELSST if body.len() >= 10 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    let idx = u32le(body, 6).unwrap() as usize;
                    if let Some(s) = sst.get(idx) {
                        push(r, c, Value::text(Arc::clone(s)));
                    }
                }
                STRING if body.len() >= 2 => {
                    let (s_opt, after) =
                        read_continued_xl_unicode_string(stream, bs, l, 0, &mut u16_scratch);
                    if let Some((r, c)) = pending_string.take()
                        && let Some(t) = s_opt
                    {
                        push(r, c, Value::Text(t.into()));
                    }
                    i = after;
                    continue;
                }
                BOOLERR if body.len() >= 8 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    if body[7] == 0 {
                        push(r, c, Value::Bool(body[6] != 0));
                    } else if let Some(k) = err_kind_from_biff(body[6]) {
                        push(r, c, Value::Error(k));
                    }
                }
                FORMULA if body.len() >= 14 => {
                    let r = u16le(body, 0).unwrap() as u32;
                    let c = u16le(body, 2).unwrap() as u32;
                    if body[12] == 0xFF && body[13] == 0xFF {
                        match body[6] {
                            0 => pending_string = Some((r, c)),
                            1 => push(r, c, Value::Bool(body[8] != 0)),
                            2 => {
                                if let Some(k) = err_kind_from_biff(body[8]) {
                                    push(r, c, Value::Error(k));
                                }
                            }
                            3 => push(r, c, Value::Empty),
                            _ => {}
                        }
                    } else {
                        let mut b8 = [0u8; 8];
                        b8.copy_from_slice(&body[6..14]);
                        push(r, c, Value::Number(f64::from_le_bytes(b8)));
                    }
                }
                MERGEDCELLS if body.len() >= 2 => {
                    let n = u16le(body, 0).unwrap_or(0) as usize;
                    for k in 0..n {
                        let at = 2 + k * 8;
                        if at + 8 > body.len() {
                            break;
                        }
                        out[si].merges.push((
                            u16le(body, at).unwrap() as u32,
                            u16le(body, at + 4).unwrap() as u32,
                            u16le(body, at + 2).unwrap() as u32,
                            u16le(body, at + 6).unwrap() as u32,
                        ));
                    }
                }
                _ => {}
            }
        }
        if be <= i {
            break;
        }
        i = be;
    }
    Ok(out)
}

/// BIFF8 stores its VBA project in a CFB storage beside the Workbook stream.
pub(crate) fn has_vba_project(path: &Path) -> Result<bool> {
    if let Ok(cfb) = cfb::open(path) {
        return Ok(cfb.is_storage("/_VBA_PROJECT_CUR"));
    }
    // The built-in reader also accepts some files that the general CFB reader rejects.
    let cfb = crate::cfb::Compound::open(std::fs::read(path)?)?;
    Ok(cfb
        .entries
        .iter()
        .any(|e| e.kind == 1 && e.name.eq_ignore_ascii_case("_VBA_PROJECT_CUR")))
}

/// 读一个 .xls 文件（单次 CFB 打开 → 原生稀疏 BIFF8 加载器）
pub fn load(path: &Path) -> Result<Workbook> {
    if let Some(container) = crate::cfb::read_biff_container_file(path, false) {
        return load_stream_with_vba(path, &container.stream, container.has_vba);
    }
    let bytes = std::fs::read(path)?;
    let cf = crate::cfb::Compound::open(bytes)?;
    let stream = cf
        .stream_by_path("Workbook")
        .or_else(|| cf.stream_by_path("Book"))
        .ok_or_else(|| anyhow::anyhow!("没有 Workbook 流"))?;
    let has_vba = cf
        .entries
        .iter()
        .any(|e| e.kind == 1 && e.name.eq_ignore_ascii_case("_VBA_PROJECT_CUR"));
    load_stream_with_vba(path, &stream, has_vba)
}

pub fn load_from_stream(path: &Path, stream: &[u8]) -> Result<Workbook> {
    load_stream_with_vba(path, stream, false)
}

fn load_stream_with_vba(path: &Path, stream: &[u8], has_vba: bool) -> Result<Workbook> {
    if let Some(res) = try_load_biff8(path, stream, has_vba, None)? {
        return Ok(res.workbook);
    }
    let parsed = read_stream(stream)?;
    let date1904 = read_date1904(stream);
    let calc_manual = read_calc_manual_stream(stream);

    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    wb.has_vba = has_vba;
    wb.calc_manual = calc_manual;
    wb.precision_as_displayed = precision_as_displayed(stream);
    if date1904 {
        wb.date_system = crate::model::DateSystem::D1904;
    }
    wb.path = Some(path.to_path_buf());
    wb.sheets.clear();
    for sd in parsed {
        let mut sh = Sheet::new(sd.name);
        sh.loading = true;
        for (r, c, cell) in sd.cells {
            sh.set(r, c, cell);
        }
        sh.loading = false;
        sh.edited = false;
        sh.merges = sd.merges.into();
        sh.protection = sd.protection;
        wb.sheets.push(sh);
    }
    if wb.sheets.is_empty() {
        bail!("文件里没有工作表");
    }
    Ok(wb)
}
