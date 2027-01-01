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
    parse_name_record, parse_supbook_with_target as parse_supbook,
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
const XCT_REC: u16 = 0x0059;
const CRN_REC: u16 = 0x005A;
const EXTERNSHEET: u16 = 0x0017;
const EXTERNNAME: u16 = 0x0023;
const NAME_REC: u16 = 0x0018;
const COLINFO: u16 = 0x007D;
const ROW_REC: u16 = 0x0208;
const MERGEDCELLS: u16 = 0x00E5;
const PANE: u16 = 0x0041;
const WINDOW1: u16 = 0x003D;
const SELECTION: u16 = 0x001D;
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

const CANCEL_RECORD_STRIDE: usize = 256;

/// Panic-safe cancellation bridge that polls a potentially non-`Sync` `cancelled` closure
/// exclusively on the main thread while scoped worker threads decode BIFF worksheets in parallel.
struct ParallelCancelBridge {
    cancelled: std::sync::atomic::AtomicBool,
    state: std::sync::Mutex<CancelBridgeState>,
    main_cv: std::sync::Condvar,
    worker_cv: std::sync::Condvar,
}

struct CancelBridgeState {
    remaining_workers: usize,
    req_seq: usize,
    ack_seq: usize,
}

impl ParallelCancelBridge {
    fn new(workers: usize) -> Self {
        Self {
            cancelled: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(CancelBridgeState {
                remaining_workers: workers,
                req_seq: 0,
                ack_seq: 0,
            }),
            main_cv: std::sync::Condvar::new(),
            worker_cv: std::sync::Condvar::new(),
        }
    }

    #[inline]
    fn is_cancelled_fast(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    fn poll_from_worker(&self) -> bool {
        if self.is_cancelled_fast() {
            return true;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled_fast() {
            return true;
        }
        st.req_seq += 1;
        let my_seq = st.req_seq;
        self.main_cv.notify_one();
        while st.ack_seq < my_seq && !self.is_cancelled_fast() {
            st = self.worker_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        self.is_cancelled_fast()
    }

    fn worker_done(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.remaining_workers = st.remaining_workers.saturating_sub(1);
        self.main_cv.notify_one();
    }

    fn drive_on_main(&self, cancel_fn: &dyn Fn() -> bool) {
        struct MainPanicGuard<'a>(&'a ParallelCancelBridge);
        impl Drop for MainPanicGuard<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0
                        .cancelled
                        .store(true, std::sync::atomic::Ordering::Release);
                    let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.ack_seq = st.req_seq;
                    self.0.worker_cv.notify_all();
                }
            }
        }
        let _panic_guard = MainPanicGuard(self);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.remaining_workers > 0 {
            if st.req_seq > st.ack_seq {
                let target = st.req_seq;
                if self.is_cancelled_fast() {
                    st.ack_seq = target;
                    self.worker_cv.notify_all();
                    continue;
                }
                drop(st);
                let hit = cancel_fn();
                st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if hit {
                    self.cancelled
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                st.ack_seq = target;
                self.worker_cv.notify_all();
            } else {
                st = self.main_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

struct CancelWorkerGuard<'a>(&'a ParallelCancelBridge);
impl Drop for CancelWorkerGuard<'_> {
    fn drop(&mut self) {
        self.0.worker_done();
    }
}

fn scan_sheet_records(
    stream: &[u8],
    start: usize,
    worksheet: bool,
    cancelled: Option<&dyn Fn() -> bool>,
    mut visit: impl FnMut(u16, &[u8]),
) -> Result<()> {
    check_sheet_bof(stream, start, worksheet)?;
    let mut pos = start;
    let mut depth = 0usize;
    let mut records = 0usize;
    loop {
        records += 1;
        if (records & (CANCEL_RECORD_STRIDE - 1)) == 0 && cancelled.is_some_and(|f| f()) {
            bail!("已取消打开");
        }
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
        scan_sheet_records(&stream[..limit], start, worksheet, None, |_, _| {})?;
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

/// 判断 BIFF8 `NOTE (0x001C)` 记录是否为可完整建模的标准纯文本单元格批注：
/// `grbit == 0`（非固定显示/特殊标志）、非零 `idObj`（BIFF8 OBJ/TXO 批注，非旧 BIFF5 内联批注），
/// 且 `stAuthor` 长度在 MS-XLS 规定的 1..=54 UTF-16 码元范围内且未截断。
fn is_modeled_note_record(body: &[u8]) -> bool {
    if body.len() < 11 {
        return false;
    }
    let grbit = u16::from_le_bytes([body[4], body[5]]);
    let id_obj = u16::from_le_bytes([body[6], body[7]]);
    let cch = usize::from(u16::from_le_bytes([body[8], body[9]]));
    let str_flags = body[10];
    if grbit != 0 || id_obj == 0 || !(1..=54).contains(&cch) || str_flags > 1 {
        return false;
    }
    let wide = (str_flags & 1) != 0;
    let Some(author_bytes) = cch.checked_mul(if wide { 2 } else { 1 }) else {
        return false;
    };
    11usize
        .checked_add(author_bytes)
        .is_some_and(|end| end <= body.len())
}

/// 判断 BIFF8 `OBJ (0x005D)` 记录是否为已建模的批注框（`ot=25`）或自动筛选/数据验证下拉按钮（`ot=20`）。
/// 其余所有对象（图表 `ot=5`、文本框 `ot=6`、图片 `ot=8`、自选图形 `ot=30`、带宏/单元格链接的窗体控件等）
/// 均视为未建模图形/图表对象。
fn is_modeled_obj_record(body: &[u8]) -> bool {
    // MS-XLS §2.4.181 Obj 必须以 FtCmo (ft=0x0015, cb=18 -> 22 字节) 起始。
    if body.len() < 26 || body[..4] != [0x15, 0x00, 0x12, 0x00] {
        return false;
    }
    let ot = u16::from_le_bytes([body[4], body[5]]);
    match ot {
        // ot = 25 (0x0019): 单元格批注框，仅允许 FtNts (0x000D, cb=22) 与 FtEnd (0x0000)
        0x0019 => {
            let mut p = 22usize;
            while p + 4 <= body.len() {
                let ft = u16::from_le_bytes([body[p], body[p + 1]]);
                let cb = usize::from(u16::from_le_bytes([body[p + 2], body[p + 3]]));
                match ft {
                    0x0000 => return cb == 0 && p + 4 == body.len(),
                    0x000D if cb == 22 => {
                        let Some(next) = p.checked_add(4 + cb) else {
                            return false;
                        };
                        if next > body.len() {
                            return false;
                        }
                        p = next;
                    }
                    _ => return false,
                }
            }
            false
        }
        // ot = 20 (0x0014): 自动筛选/数据验证下拉 ComboBox，仅允许 FtSbs (0x000C) +
        // 被动 FtLbsData (0x0013, cbFmla == 0, lct in AutoFilter(3) | DV(5)) 或纯 FtEnd
        0x0014 => {
            let mut p = 22usize;
            while p + 4 <= body.len() {
                let ft = u16::from_le_bytes([body[p], body[p + 1]]);
                let cb = usize::from(u16::from_le_bytes([body[p + 2], body[p + 3]]));
                match ft {
                    0x0000 => return cb == 0 && p + 4 == body.len(),
                    0x000C => {
                        let Some(next) = p.checked_add(4 + cb) else {
                            return false;
                        };
                        if next > body.len() {
                            return false;
                        }
                        p = next;
                    }
                    0x0013 => {
                        if p + 12 > body.len() {
                            return false;
                        }
                        let cb_fmla = u16::from_le_bytes([body[p + 4], body[p + 5]]);
                        let lct = body[p + 11];
                        return cb_fmla == 0 && matches!(lct, 0x03 | 0x05);
                    }
                    _ => return false,
                }
            }
            false
        }
        _ => false,
    }
}

/// 返回 `MSODRAWING (0x00EC)` 若仅承载已建模批注/筛选下拉的 Escher 包装时，期望紧随其后的 BIFF8 记录标签
/// (`Some(0x005D)` 对应 `ClientData`，`Some(0x01B6)` 对应 `ClientTextbox`)；否则返回 `None`（视为未建模图形）。
fn modeled_msodrawing_expected_follow(body: &[u8]) -> Option<u16> {
    const MAX_ESCHER_DEPTH: usize = 16;
    if body.len() < 8 {
        return None;
    }
    fn walk(buf: &[u8], off: usize, end: usize, depth: usize, last_atom: &mut Option<u16>) -> bool {
        if depth > MAX_ESCHER_DEPTH {
            return false;
        }
        let mut p = off;
        while p < end {
            if p + 8 > end {
                return false;
            }
            let ver_inst = u16::from_le_bytes([buf[p], buf[p + 1]]);
            let rtype = u16::from_le_bytes([buf[p + 2], buf[p + 3]]);
            let rlen = u32::from_le_bytes([buf[p + 4], buf[p + 5], buf[p + 6], buf[p + 7]]) as usize;
            let ver = ver_inst & 0x0F;
            let inst = ver_inst >> 4;
            if ver == 0x0F {
                if !matches!(rtype, 0xF002 | 0xF003 | 0xF004) {
                    return false;
                }
                let Some(full_end) = p.checked_add(8).and_then(|v| v.checked_add(rlen)) else {
                    return false;
                };
                let sub_end = full_end.min(end);
                if !walk(buf, p + 8, sub_end, depth + 1, last_atom) {
                    return false;
                }
                if full_end > end {
                    // Escher 容器跨多条 BIFF MSODRAWING 记录延续
                    return true;
                }
                p = sub_end;
            } else {
                let Some(atom_end) = p.checked_add(8).and_then(|v| v.checked_add(rlen)) else {
                    return false;
                };
                if atom_end > end {
                    return false;
                }
                match rtype {
                    // OfficeArtFSP: 0=组父节点, 201=HostControl(AutoFilter/DV), 202=TextBox(批注/文本框，由后续 OBJ 区分)
                    0xF00A => {
                        if !matches!(inst, 0 | 201 | 202) {
                            return false;
                        }
                    }
                    0xF011 | 0xF00D => {
                        if rlen != 0 {
                            return false;
                        }
                    }
                    0xF008 | 0xF009 | 0xF00B | 0xF122 | 0xF010 | 0xF012 | 0xF11F | 0xF121 => {}
                    _ => return false,
                }
                *last_atom = Some(rtype);
                p = atom_end;
            }
        }
        true
    }
    let mut last_atom = None;
    if !walk(body, 0, body.len(), 0, &mut last_atom) {
        return None;
    }
    match last_atom {
        Some(0xF011) => Some(0x005D),
        Some(0xF00D) => Some(0x01B6),
        _ => None,
    }
}

/// 将单条 BIFF8 记录映射到原生写入器无法完整重建的特性标签（与 `xlsx_binary::diagnose_biff` 单源一致）。
/// 跳过被动 `_xlfn.*` 未来函数存根 `NAME (0x0018)`，并区分已建模的标准批注 `NOTE (0x001C)`、
/// 批注框 `OBJ (ot=25)`、自动筛选/数据验证下拉 `OBJ (ot=20)` 及其配套 `MSODRAWING (0x00EC)` 与真正的图形/图表/嵌入对象。
pub(crate) fn biff_unmodeled_feature(id: u16, body: &[u8]) -> Option<&'static str> {
    match id {
        0x01B0 | 0x01B1 | 0x0879 | 0x087A | 0x087B => Some("条件格式"),
        // Compatibility readers do not populate Sheet::dv. Only the full native
        // reader below may clear this diagnostic after decoding the collection.
        DVAL | DV => Some("数据验证"),
        0x00EC => modeled_msodrawing_expected_follow(body)
            .is_none()
            .then_some("图形、图表或嵌入对象"),
        0x005D => (!is_modeled_obj_record(body)).then_some("图形、图表或嵌入对象"),
        0x001C => (!is_modeled_note_record(body)).then_some("批注"),
        RSTRING => Some("RSTRING 分段格式"),
        0x00B0 => Some("数据透视表"),
        0x0871 | 0x0872 | 0x0877 | 0x0878 => Some("表格对象"),
        0x009B | 0x009D | 0x009E | 0x087E => Some("筛选条件"),
        0x01B8 if !crate::xls_hyperlink::is_losslessly_encodable(body) => Some("复杂超链接"),
        0x0800 => Some("超链接提示文本"),
        crate::xls_layout::HEADERFOOTER if crate::xls_layout::has_unmodeled_header_footer(body) => {
            Some("首页或奇偶页不同页眉页脚")
        }
        crate::xls_layout::SHEETPROTECTION => matches!(
            crate::xls_layout::parse_sheet_protection(body),
            crate::xls_layout::BiffSheetProtection::Unmodeled
        )
        .then_some("增强工作表保护"),
        crate::xls_layout::RANGEPROTECTION => matches!(
            crate::xls_layout::parse_range_protection(body),
            crate::xls_layout::BiffRangeProtection::Unmodeled(_)
        )
        .then_some("工作表受保护区域"),
        0x0018 if !crate::xls_formula::is_passive_future_function_name(body) => Some("定义名称"),
        _ => None,
    }
}

/// Decode a BIFF8 `CRN (0x005A)` cached external row record (MS-XLS §2.4.65 / §2.5.198 `SerAr`)
/// into `ExternalCache` for `(sheet_slot, row, col)`.
fn decode_biff_crn_into_cache(
    payload: &[u8],
    sheet_slot: usize,
    cache: &mut crate::xlinks::ExternalCache,
    u16_scratch: &mut Vec<u16>,
) {
    if payload.len() < 4 {
        return;
    }
    let col_last = payload[0];
    let col_first = payload[1];
    let row = u32::from(u16le(payload, 2).unwrap());
    if col_first > col_last {
        return;
    }
    let mut off = 4usize;
    for col in col_first..=col_last {
        let Some(&tag) = payload.get(off) else {
            break;
        };
        off += 1;
        let val = match tag {
            0 => {
                if off + 8 > payload.len() {
                    break;
                }
                off += 8;
                Value::Empty
            }
            1 => {
                let Some(slice) = payload.get(off..off + 8) else {
                    break;
                };
                off += 8;
                let n = f64::from_le_bytes(slice.try_into().unwrap());
                if !n.is_finite() {
                    break;
                }
                Value::Number(n)
            }
            2 => {
                let (Some(cch), Some(&flags)) = (u16le(payload, off), payload.get(off + 2)) else {
                    break;
                };
                off += 3;
                let c_run = if (flags & 0x08) != 0 {
                    let Some(n) = u16le(payload, off) else {
                        break;
                    };
                    off += 2;
                    usize::from(n)
                } else {
                    0
                };
                let cb_ext = if (flags & 0x04) != 0 {
                    let Some(n) = u32le(payload, off) else {
                        break;
                    };
                    off += 4;
                    n as usize
                } else {
                    0
                };
                let wide = (flags & 0x01) != 0;
                let Some(byte_len) = usize::from(cch).checked_mul(if wide { 2 } else { 1 }) else {
                    break;
                };
                let Some(raw) = payload.get(off..off.saturating_add(byte_len)) else {
                    break;
                };
                off += byte_len;
                let text = if wide {
                    decode_utf16le(raw, u16_scratch)
                } else {
                    decode_latin1(raw)
                };
                let Some(tail) = c_run.checked_mul(4).and_then(|v| v.checked_add(cb_ext)) else {
                    break;
                };
                if off.saturating_add(tail) > payload.len() {
                    break;
                }
                off += tail;
                Value::Text(text.into())
            }
            4 => {
                let Some(slice) = payload.get(off..off + 8) else {
                    break;
                };
                off += 8;
                if slice[0] > 1 {
                    break;
                }
                Value::Bool(slice[0] != 0)
            }
            0x10 => {
                let Some(slice) = payload.get(off..off + 8) else {
                    break;
                };
                off += 8;
                let Some(ek) = err_kind_from_biff(slice[0]) else {
                    break;
                };
                Value::Error(ek)
            }
            _ => break,
        };
        cache.insert((sheet_slot, row, u32::from(col)), val);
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

/// 迭代开关、最多次数和最大误差。每张工作表开头都写一份，取最先出现的；没有记录的项保持不变。
pub(crate) fn apply_iteration_settings(stream: &[u8], wb: &mut Workbook) {
    const CALCCOUNT: u16 = 0x000C;
    const CALCDELTA: u16 = 0x0010;
    const CALCITER: u16 = 0x0011;
    const DIMENSIONS: u16 = 0x0200;
    let (mut count, mut delta, mut iterate) = (None, None, None);
    let mut at = 0usize;
    while let (Some(tag), Some(len)) = (u16le(stream, at), u16le(stream, at + 2)) {
        let Some(body) = stream.get(at + 4..at + 4 + usize::from(len)) else { break };
        match tag {
            CALCCOUNT if count.is_none() => count = u16le(body, 0),
            CALCITER if iterate.is_none() => iterate = u16le(body, 0),
            CALCDELTA if delta.is_none() => {
                delta = body.first_chunk::<8>().map(|b| f64::from_le_bytes(*b));
            }
            DIMENSIONS | EOF if count.is_some() || delta.is_some() || iterate.is_some() => break,
            _ => {}
        }
        at += 4 + usize::from(len);
    }
    if let Some(on) = iterate {
        wb.calc_iterate = on != 0;
    }
    if let Some(n) = count.filter(|n| (1..=32_767).contains(n)) {
        wb.calc_max_iterations = u32::from(n);
    }
    if let Some(d) = delta.filter(|d| d.is_finite() && *d >= 0.0) {
        wb.calc_max_change = d;
    }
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
    let mut expected_drawing_follow: Option<u16> = None;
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

        if let Some(expected) = expected_drawing_follow.take() {
            if typ != expected {
                missing.insert("图形、图表或嵌入对象");
            }
        }
        if !validations.observe(typ, body) {
            missing.insert("数据验证");
        }
        if matches!(typ, DVAL | DV) {
            if !worksheet || stream_depth != 1 || !crate::xls_validation::modeled_record(typ, body) {
                missing.insert("数据验证");
            }
        } else if typ == 0x00EC {
            if !worksheet || stream_depth != 1 {
                missing.insert("图形、图表或嵌入对象");
            } else if let Some(follow) = modeled_msodrawing_expected_follow(body) {
                expected_drawing_follow = Some(follow);
            } else {
                missing.insert("图形、图表或嵌入对象");
            }
        } else if typ == 0x005D {
            if !worksheet || stream_depth != 1 || !is_modeled_obj_record(body) {
                missing.insert("图形、图表或嵌入对象");
            }
        } else if typ == 0x001C {
            if !worksheet || stream_depth != 1 || !is_modeled_note_record(body) {
                missing.insert("批注");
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
                    let (payload, after) = assemble_continued(stream, body_start, len);
                    let is_self = payload.len() == 4 && payload[2..4] == [0x01, 0x04];
                    let is_addin = payload.len() == 4 && payload[2..4] == [0x01, 0x3A];
                    if !is_self && !is_addin && !crate::xls_formula::is_same_sheet_supbook(&payload) {
                        out.has_external_links = true;
                    }
                    i = after;
                    continue;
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

    if expected_drawing_follow.is_some() {
        missing.insert("图形、图表或嵌入对象");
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

/// 解析可能跨 `CONTINUE (0x003C)` 续接的 `SUPBOOK (0x01AE)` 记录：
/// 无 `CONTINUE` 时走零分配快路径；带 `CONTINUE` 时同时兼容 `XLUnicodeString` 边界分片
/// 与字符串内部续接分片（MS-XLS §2.4.271）。
pub(crate) fn parse_supbook_with_continuations(
    stream: &[u8],
    body_start: usize,
    len: usize,
    u16_scratch: &mut Vec<u16>,
) -> (DecodedSupBook, usize) {
    let body_end = (body_start + len).min(stream.len());
    let has_cont = body_end + 4 <= stream.len() && u16le(stream, body_end) == Some(CONTINUE);
    if !has_cont {
        return (parse_supbook(&stream[body_start..body_end]), body_end);
    }
    let mut input = StringChunks::new(stream, body_start, len, 0);
    let total_len: usize = input.chunks.iter().map(|c| c.len()).sum();
    if total_len <= 7 {
        let (payload, after) = assemble_continued(stream, body_start, len);
        return (parse_supbook(&payload), after);
    }
    let Some(ctab) = input.word() else {
        return (DecodedSupBook::Unknown, input.after);
    };
    let read_str = |input: &mut StringChunks<'_>, scratch: &mut Vec<u16>| -> Option<String> {
        let cch = usize::from(input.word()?);
        let flags = input.byte()?;
        let rich_runs = if flags & 8 != 0 {
            usize::from(input.word()?)
        } else {
            0
        };
        let ext_len = if flags & 4 != 0 {
            input.dword()? as usize
        } else {
            0
        };
        let text = input.chars(cch, flags & 1 != 0, scratch)?;
        if rich_runs > 0 {
            input.runs(rich_runs)?;
        }
        if ext_len > 0 {
            input.bytes(ext_len)?;
        }
        Some(text)
    };
    let Some(raw_path) = read_str(&mut input, u16_scratch) else {
        return (DecodedSupBook::Unknown, input.after);
    };
    let file = crate::xls_formula::decode_virtual_path(&raw_path);
    let mut sheets = Vec::with_capacity(usize::from(ctab).min(256));
    for _ in 0..ctab {
        let Some(sh) = read_str(&mut input, u16_scratch) else {
            break;
        };
        sheets.push(sh);
    }
    (DecodedSupBook::External { file, sheets }, input.after)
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
        let projection = build_rich_runs(text, &runs, resolved, fonts).unwrap_or_default();
        let mut source_runs = Vec::with_capacity(runs.len());
        let mut special = false;
        for &(offset, index) in runs.iter() {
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

fn set_formatted_text(
    sh: &mut Sheet,
    r: u32,
    c: u32,
    text: &Arc<str>,
    format: Option<&TextFormat>,
) {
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
fn push_biff_cell_style(
    sheet: &Sheet,
    styles: &mut Vec<(CellRef, u16)>,
    row: u32,
    col: u32,
    style: u16,
) {
    if style != 0
        || (!sheet.row_styles.is_empty() && sheet.row_styles.contains_key(&row))
        || (!sheet.col_styles.is_empty() && sheet.col_styles.contains_key(&col))
    {
        styles.push((CellRef::new(row, col), style));
    }
}

fn flush_biff_styles(sh: &mut Sheet, styles: &mut Vec<(CellRef, u16)>) {
    if styles.len() >= 32 {
        let mut strictly_ordered = true;
        let mut prev: Option<(u32, u32)> = None;
        for &(k, _) in styles.iter() {
            let cur = (k.row, k.col);
            if let Some(p) = prev
                && cur <= p
            {
                strictly_ordered = false;
                break;
            }
            prev = Some(cur);
        }
        if strictly_ordered {
            styles.sort_unstable_by_key(|&(k, _)| (k.row / crate::store::PAGE_ROWS, k.col, k.row));
        } else {
            styles.sort_by_key(|&(k, _)| (k.row / crate::store::PAGE_ROWS, k.col, k.row));
            let mut w = 0usize;
            for r in 0..styles.len() {
                if w > 0 && styles[w - 1].0 == styles[r].0 {
                    styles[w - 1] = styles[r];
                } else {
                    styles[w] = styles[r];
                    w += 1;
                }
            }
            styles.truncate(w);
        }
        let mut idx = 0usize;
        while idx < styles.len() {
            let (first, sid) = styles[idx];
            let page = first.row / crate::store::PAGE_ROWS;
            let col = first.col;
            let mut last_row = first.row;
            idx += 1;
            while idx < styles.len() {
                let (k, s) = styles[idx];
                if s == sid
                    && k.col == col
                    && k.row == last_row + 1
                    && (k.row / crate::store::PAGE_ROWS) == page
                {
                    last_row = k.row;
                    idx += 1;
                } else {
                    break;
                }
            }
            if last_row > first.row {
                sh.styles.insert_rect(first.row, col, last_row, col, sid);
            } else {
                sh.styles.insert(first, sid);
            }
        }
        styles.clear();
    } else {
        for (k, sid) in styles.drain(..) {
            sh.styles.insert(k, sid);
        }
    }
}

struct SlotPassResult {
    missing: BTreeSet<&'static str>,
    text_issues: BTreeSet<&'static str>,
    formulas_complete: bool,
    formula_issues: Vec<(String, u32, u32, String)>,
    dirty_formulas: Vec<(usize, u32, u32)>,
    saw_uncalced: bool,
    missing_cached_string: bool,
    values_complete: bool,
    calc_manual: Option<bool>,
    uses_external_operand: bool,
    uses_addin_operand: bool,
    is_active_sheet: bool,
}

#[allow(clippy::too_many_arguments)]
fn parse_biff_worksheet_slot(
    stream: &[u8],
    start: usize,
    limit: usize,
    ws_idx: usize,
    sh: &mut Sheet,
    xf_ids: &[u16],
    sst: &ParsedSst,
    sst_formats: &HashMap<usize, TextFormat>,
    formula_ctx: &DecodeContext,
    resolved_fonts: &[ResolvedFont],
    text_fonts: &std::sync::Mutex<TextFonts<'_>>,
    retain_fonts: bool,
    filter_db_range: Option<(u32, u32, u32, u32)>,
    palette: &[[u8; 3]; 64],
    theme_palette: &[[u8; 3]],
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<SlotPassResult> {
    check_sheet_bof(stream, start, true)?;
    let style_id = |ixfe: u16| -> u16 { xf_ids.get(ixfe as usize).copied().unwrap_or(0) };

    let mut missing: BTreeSet<&'static str> = BTreeSet::new();
    let mut text_issues: BTreeSet<&'static str> = BTreeSet::new();
    let mut formulas_complete = true;
    let mut formula_issues: Vec<(String, u32, u32, String)> = Vec::new();
    let mut dirty_formulas: Vec<(usize, u32, u32)> = Vec::new();
    let mut saw_uncalced = false;
    let mut missing_cached_string = false;
    let mut values_complete = true;
    let mut calc_manual: Option<bool> = None;

    let mut formula_scratch = DecodeScratch::new();
    if !formula_ctx.names.is_empty() {
        formula_scratch.owner_sheet = Some(sh.name.clone());
    }
    let mut u16_scratch: Vec<u16> = Vec::with_capacity(256);
    let mut note_state = crate::notes::XlsSheetNoteState::default();

    let mut frozen = false;
    let mut is_active_sheet = false;
    let mut active_pane: Option<u8> = None;
    let mut matched_sel = false;
    let mut windows_seen = 0;
    let mut stream_depth = 0u32;
    let mut saw_worksheet_eof = false;
    let mut validations = crate::xls_validation::Collection::default();
    let mut saw_dval = false;
    let mut expected_drawing_follow: Option<u16> = None;
    let mut col_widths: Vec<(u32, f32)> = Vec::new();
    let mut table_arrows = std::collections::HashSet::new();
    let mut row_heights: Vec<(u32, f32)> = Vec::new();
    let mut default_row_px: Option<f32> = None;
    let mut auto_row_heights: Vec<u32> = Vec::new();
    let mut saw_sheet_protection = false;
    let mut hidden_cols: Vec<(u32, u32)> = Vec::new();
    let mut hidden_rows: Vec<u32> = Vec::new();
    let mut rows_hidden_by_default = false;
    let mut visible_rows = Vec::new();
    let mut pending_string: Option<(u32, u32)> = None;
    let mut last_formula_cell: Option<(u32, u32)> = None;
    let mut shared_formulas: HashMap<(u32, u32), ((u32, u32), Cow<'_, [u8]>, Cow<'_, [u8]>)> =
        HashMap::new();
    let mut shared_formula_rects: Vec<((u32, u32, u32, u32), (u32, u32), Cow<'_, [u8]>, Cow<'_, [u8]>)> =
        Vec::new();
    let mut array_formulas: HashMap<(u32, u32), (Cow<'_, [u8]>, Cow<'_, [u8]>)> = HashMap::new();
    let mut pending_ptg_exp: Vec<(u32, u32, u32, u32)> = Vec::new();

    let mut pending_styles: Vec<(CellRef, u16)> = Vec::with_capacity(4096);
    let mut cur_page: Option<u32> = None;

    let mut p = start;
    let mut rec_count = 0usize;
    while p + 4 <= limit {
        rec_count += 1;
        if (rec_count & (CANCEL_RECORD_STRIDE - 1)) == 0 && cancelled.is_some_and(|f| f()) {
            bail!("已取消打开");
        }
        let bs = p + 4;
        let mut be = p;
        let (typ, body) = next_record(stream, &mut be)?;
        let len = body.len();
        if typ == 0 && len == 0 && stream[p..limit].iter().all(|&b| b == 0) {
            break;
        }

        if typ == crate::xls_layout::USERSVIEWBEGIN && stream_depth == 1 {
            p = crate::xls_layout::after_saved_view(&stream[..limit], be)
                .ok_or_else(|| anyhow::anyhow!("工作表 {} 的自定义视图不完整", sh.name))?;
            continue;
        }
        // Fast-path hot cell records that never match biff_unmodeled_feature and cannot
        // participate in DVAL/DV unless an active DVAL collection is open.
        let is_hot_cell = matches!(
            typ,
            MULRK | RK | NUMBER | LABELSST | BLANK | MULBLANK | BOOLERR | FORMULA | STRING | ROW_REC
        );
        // Flush styles per 256-row page so sorting stays inside L2 cache and coalesces into
        // `StyleColumn::Uniform` pages via `insert_rect`, while cells write directly into `sh`.
        if is_hot_cell
            && typ != STRING
            && body.len() >= 2
            && pending_styles.len() >= 1024
        {
            let r_page = (u16le(body, 0).unwrap() as u32) / crate::store::PAGE_ROWS;
            if cur_page.is_some_and(|cp| cp != r_page) || pending_styles.len() >= 16_384 {
                flush_biff_styles(sh, &mut pending_styles);
            }
            cur_page = Some(r_page);
        } else if is_hot_cell && typ != STRING && cur_page.is_none() && body.len() >= 2 {
            cur_page = Some((u16le(body, 0).unwrap() as u32) / crate::store::PAGE_ROWS);
        }
        let valid_collection = if !is_hot_cell || saw_dval {
            if typ == DVAL {
                saw_dval = true;
            }
            let ok = validations.observe(typ, body);
            if !ok {
                missing.insert("数据验证");
            }
            ok
        } else {
            true
        };
        if let Some(expected) = expected_drawing_follow.take() {
            if typ != expected {
                missing.insert("图形、图表或嵌入对象");
            }
        }
        if !is_hot_cell {
            if matches!(typ, DVAL | DV) {
                if stream_depth != 1 {
                    missing.insert("数据验证");
                }
            } else if matches!(
                typ,
                crate::xls_autofilter::FILTERMODE
                    | crate::xls_autofilter::AUTOFILTERINFO
                    | crate::xls_autofilter::AUTOFILTER
                    | crate::xls_autofilter::AUTOFILTER12
            ) {
                if stream_depth != 1 {
                    missing.insert("筛选条件");
                }
            } else if matches!(
                typ,
                crate::xls_cf::CONDFMT
                    | crate::xls_cf::CF
                    | crate::xls_cf::CONDFMT12
                    | crate::xls_cf::CF12
                    | crate::xls_cf::CFEX
            ) {
                if stream_depth != 1 {
                    missing.insert("条件格式");
                }
            } else if matches!(
                typ,
                crate::xls_table::FEATHDR11
                    | crate::xls_table::FEATURE11
                    | crate::xls_table::LIST12
                    | crate::xls_table::FEATURE12
            ) {
                if stream_depth != 1 {
                    missing.insert("表格对象");
                } else if matches!(typ, crate::xls_table::FEATURE11 | crate::xls_table::FEATURE12)
                    && let Some(range) = crate::xls_table::arrow_range(body)
                {
                    table_arrows.insert(range);
                }
            } else if typ == RSTRING {
                if stream_depth != 1 || body.len() < 8 {
                    text_issues.insert("RSTRING 分段格式");
                }
            } else if typ == 0x00EC {
                if stream_depth != 1 {
                    missing.insert("图形、图表或嵌入对象");
                } else if let Some(follow) = modeled_msodrawing_expected_follow(body) {
                    expected_drawing_follow = Some(follow);
                } else {
                    missing.insert("图形、图表或嵌入对象");
                }
            } else if typ == 0x005D {
                if stream_depth != 1 || !is_modeled_obj_record(body) {
                    missing.insert("图形、图表或嵌入对象");
                }
            } else if typ == 0x001C {
                if stream_depth != 1 || !is_modeled_note_record(body) {
                    missing.insert("批注");
                }
            } else if typ == crate::xls_layout::RANGEPROTECTION {
                // Defer depth-1 RANGEPROTECTION validation until `assemble_continued` in the main dispatch.
                if stream_depth != 1
                    && !matches!(
                        crate::xls_layout::parse_range_protection(body),
                        crate::xls_layout::BiffRangeProtection::IgnoredOtherFeature
                    )
                {
                    missing.insert("工作表受保护区域");
                }
            } else if let Some(item) = biff_unmodeled_feature(typ, body) {
                missing.insert(item);
            }
        } else if typ == LABELSST && body.len() < 10 {
            text_issues.insert("无效的共享字符串索引");
        }

        if typ == BOF {
            stream_depth += 1;
            last_formula_cell = None;
            p = be;
            continue;
        }
        if typ == EOF {
            ensure!(len == 0, "工作表 EOF 记录长度错误");
            last_formula_cell = None;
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

        if pending_string.is_some()
            && !matches!(typ, SHRFMLA | ARRAY_REC | TABLE_REC | STRING | CONTINUE)
        {
            pending_string = None;
            missing_cached_string = true;
        }
        if last_formula_cell.is_some()
            && typ != SHRFMLA
            && !(typ == STRING && pending_string.is_some())
        {
            last_formula_cell = None;
        }

        match typ {
            DV if valid_collection => {
                if let Some(rule) = crate::xls_validation::decode(body, formula_ctx, &mut formula_scratch) {
                    sh.dv.push(rule);
                } else {
                    missing.insert("数据验证");
                }
            }
            CALCMODE if calc_manual.is_none() && body.len() >= 2 => {
                calc_manual = Some(u16le(body, 0) == Some(0));
            }
            UNCALCED => {
                saw_uncalced = true;
            }
            NUMBER if body.len() >= 14 => {
                let r = u16le(body, 0).unwrap() as u32;
                let c = u16le(body, 2).unwrap() as u32;
                let sid = style_id(u16le(body, 4).unwrap());
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
                let v = f64::from_le_bytes(body[6..14].try_into().unwrap());
                sh.set(r, c, Cell { value: Value::Number(v), formula: None });
            }
            RK if body.len() >= 10 => {
                let r = u16le(body, 0).unwrap() as u32;
                let c = u16le(body, 2).unwrap() as u32;
                let sid = style_id(u16le(body, 4).unwrap());
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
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
                    push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
                    if let Some(rk) = u32le(body, 4 + k * 6 + 2) {
                        sh.set(r, c, Cell { value: Value::Number(rk_value(rk)), formula: None });
                    }
                }
            }
            LABELSST if body.len() >= 10 => {
                let r = u16le(body, 0).unwrap() as u32;
                let c = u16le(body, 2).unwrap() as u32;
                let sid = style_id(u16le(body, 4).unwrap());
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
                let idx = u32le(body, 6).unwrap() as usize;
                values_complete &= idx < sst.texts.len();
                if let Some(text) = sst.texts.get(idx) {
                    set_formatted_text(
                        sh,
                        r,
                        c,
                        text,
                        if sst_formats.is_empty() { None } else { sst_formats.get(&idx) },
                    );
                } else {
                    text_issues.insert("无效的共享字符串索引");
                }
            }
            LABEL | RSTRING if body.len() >= 8 => {
                let r = u16le(body, 0).unwrap() as u32;
                let c = u16le(body, 2).unwrap() as u32;
                let sid = style_id(u16le(body, 4).unwrap());
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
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
                        let mut tf = text_fonts.lock().unwrap();
                        Some(TextFormat::read(text, table, None, &mut tf, resolved_fonts, &mut text_issues, retain_fonts))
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
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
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
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
            }
            MULBLANK if body.len() >= 6 => {
                let r = u16le(body, 0).unwrap() as u32;
                let c1 = u16le(body, 2).unwrap() as u32;
                let n = (body.len().saturating_sub(6)) / 2;
                values_complete &= n > 0 && (body.len() - 6) % 2 == 0
                    && u16le(body, body.len() - 2).map(u32::from) == Some(c1 + n as u32 - 1);
                for k in 0..n {
                    let sid = style_id(u16le(body, 4 + k * 2).unwrap());
                    push_biff_cell_style(sh, &mut pending_styles, r, c1 + k as u32, sid);
                }
            }
            FORMULA if body.len() < 14 => {
                formulas_complete = false;
                formula_issues.push((sh.name.clone(), u16le(body, 0).unwrap_or(0) as u32,
                    u16le(body, 2).unwrap_or(0) as u32, "FORMULA 记录不完整".into()));
            }
            FORMULA => {
                let (payload, after) = assemble_continued(stream, bs, len);
                let r = u16le(&payload, 0).unwrap() as u32;
                let c = u16le(&payload, 2).unwrap() as u32;
                last_formula_cell = Some((r, c));
                let sid = style_id(u16le(&payload, 4).unwrap());
                push_biff_cell_style(sh, &mut pending_styles, r, c, sid);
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
                let cce = usize::from(u16le(&payload, 20).unwrap_or(0));
                if cce == 0 || 22 + cce > payload.len() {
                    formulas_complete = false;
                    formula_issues.push((sh.name.clone(), r, c, format!(
                        "FORMULA 的公式长度异常（声明 {cce} 字节，记录剩余 {} 字节）",
                        payload.len().saturating_sub(22)
                    )));
                } else {
                    if let Some(rgce) = payload.get(22..22 + cce) {
                        let rgcb = &payload[22 + cce..];
                        if rgce.len() == 5 && rgce[0] == 0x01 {
                            let ar = u16le(rgce, 1).unwrap() as u32;
                            let ac = u16le(rgce, 3).unwrap() as u32;
                            if let Some((origin, s_rgce, s_rgcb)) = shared_formulas.get(&(ar, ac)) {
                                match formula_ctx.decode_rgce(
                                    s_rgce.as_ref(),
                                    s_rgcb.as_ref(),
                                    (r, c),
                                    Some(*origin),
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
            SHRFMLA => {
                let owner_cell = last_formula_cell.take();
                if body.len() >= 10 {
                    let (payload, after) = assemble_continued(stream, bs, len);
                    let rw_first = u16le(&payload, 0).unwrap() as u32;
                    let rw_last = u16le(&payload, 2).unwrap() as u32;
                    let col_first = u32::from(payload[4]);
                    let col_last = u32::from(payload[5]);
                    let cce = u16le(&payload, 8).unwrap() as usize;
                    if 10 + cce <= payload.len() && rw_first <= rw_last && col_first <= col_last {
                        let (rgce, rgcb) = match payload {
                            Cow::Borrowed(slice) => (
                                Cow::Borrowed(&slice[10..10 + cce]),
                                Cow::Borrowed(&slice[10 + cce..]),
                            ),
                            Cow::Owned(vec) => (
                                Cow::Owned(vec[10..10 + cce].to_vec()),
                                Cow::Owned(vec[10 + cce..].to_vec()),
                            ),
                        };
                        let ref_key = (rw_first, col_first);
                        let origin = if let Some((hr, hc)) = owner_cell
                            && (hr, hc) != ref_key
                        {
                            // Excel/WPS can detach the top cell into a standalone FORMULA while
                            // keeping SHRFMLA's original Ref8U immediately after the first
                            // remaining shared FORMULA cell (hr, hc). Preserve any existing
                            // definition at ref_key and index the owning host cell too.
                            let origin = if (rw_first..=rw_last).contains(&hr)
                                && (col_first..=col_last).contains(&hc)
                            {
                                ref_key
                            } else {
                                (hr, hc)
                            };
                            shared_formulas
                                .entry(ref_key)
                                .or_insert_with(|| (ref_key, rgce.clone(), rgcb.clone()));
                            shared_formulas.insert((hr, hc), (origin, rgce.clone(), rgcb.clone()));
                            origin
                        } else {
                            shared_formulas.insert(ref_key, (ref_key, rgce.clone(), rgcb.clone()));
                            ref_key
                        };
                        shared_formula_rects.push((
                            (rw_first, col_first, rw_last, col_last),
                            origin,
                            rgce,
                            rgcb,
                        ));
                    } else {
                        formulas_complete = false;
                        formula_issues.push((
                            sh.name.clone(),
                            rw_first,
                            col_first,
                            "SHRFMLA 共享公式记录截断或范围非法".to_owned(),
                        ));
                    }
                    p = after;
                    continue;
                } else {
                    formulas_complete = false;
                    formula_issues.push((
                        sh.name.clone(),
                        0,
                        0,
                        "SHRFMLA 共享公式记录体不足 10 字节".to_owned(),
                    ));
                }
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
                        let f = sh.get(r, c).and_then(|cell| cell.formula.clone());
                        sh.set(
                            r,
                            c,
                            Cell {
                                value: Value::Text(text.into()),
                                formula: f,
                            },
                        );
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
            crate::xls_layout::STANDARDWIDTH => {
                if let Some(px) = crate::xls_layout::standard_width(body) {
                    sh.cols.set_default(px);
                }
            }
            COLINFO if body.len() >= 6 => {
                if let Some((c1, c2)) = crate::xls_layout::physical_columns(body) {
                    let flags = u16le(body, 8).unwrap_or(0);
                    if flags & 1 != 0 {
                        hidden_cols.push((c1, c2));
                    }
                    let level = ((flags >> 8) & 7) as u8;
                    if level != 0 {
                        sh.col_levels.extend((c1..=c2).map(|c| (c, level)));
                    }
                    let chars = u16le(body, 4).unwrap() as f32 / 256.0;
                    if chars > 0.0 && !crate::xls_layout::has_default_width(body) {
                        let px = crate::layout::col_width_to_px(chars);
                        if (px - sh.cols.default_size()).abs() > 0.5 {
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
            crate::xls_layout::DEFAULTROWHEIGHT if body.len() >= 4 => {
                default_row_px = crate::xls_layout::decode_default_row_height_px(body);
                rows_hidden_by_default = body[0] & 2 != 0;
            }
            ROW_REC if body.len() >= 8 => {
                let r = u16le(body, 0).unwrap() as u32;
                let grbit = u16le(body, 12).unwrap_or(0);
                if grbit & 7 != 0 {
                    sh.row_levels.insert(r, (grbit & 7) as u8);
                }
                if grbit & 0x0020 != 0 {
                    hidden_rows.push(r);
                } else if rows_hidden_by_default {
                    visible_rows.push(r);
                }
                let raw_miy_rw = u16le(body, 6).unwrap();
                if let Some((px, is_auto)) =
                    crate::xls_layout::decode_biff_row_height(raw_miy_rw, grbit, default_row_px)
                {
                    row_heights.push((r, px));
                    if is_auto {
                        auto_row_heights.push(r);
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
                let flags = u16le(body, 0).unwrap();
                frozen = flags & 8 != 0;
                if windows_seen == 1 {
                    sh.show_gridlines = (flags & 0x0002) != 0;
                    sh.show_headings = (flags & 0x0004) != 0;
                    sh.outline_symbols = flags & crate::xls_layout::SHOW_OUTLINE != 0;
                    is_active_sheet = (flags & 0x0400) != 0;
                    if body.len() >= 6 {
                        let rw_top = u32::from(u16le(body, 2).unwrap());
                        let col_left = u32::from(u16le(body, 4).unwrap());
                        if rw_top < crate::sync::MAX_ROWS && col_left < crate::sync::MAX_COLS {
                            sh.open_top_left = Some((rw_top, col_left));
                        }
                    }
                }
            }
            SCL if windows_seen == 1 => {
                if let Some(percent) = crate::xls_layout::scl_percent(body) {
                    sh.zoom_scale = percent;
                }
            }
            crate::xls_layout::SHEETEXT => {
                sh.tab_color =
                    crate::xls_layout::decode_sheetext_tab_color(body, palette, theme_palette);
            }
            PANE if windows_seen == 1 && body.len() >= 10 => {
                let pnn = u16le(body, 8).unwrap_or(3) as u8;
                active_pane = Some(pnn);
                if frozen {
                    let pos = (
                        u32::from(u16le(body, 2).unwrap()),
                        u32::from(u16le(body, 0).unwrap()),
                    );
                    if pos != (0, 0) {
                        sh.freeze = Some(pos);
                    }
                    let rw_top = u32::from(u16le(body, 4).unwrap());
                    let col_left = u32::from(u16le(body, 6).unwrap());
                    if rw_top < crate::sync::MAX_ROWS && col_left < crate::sync::MAX_COLS {
                        sh.open_top_left = Some((rw_top, col_left));
                    }
                }
            }
            SELECTION if windows_seen == 1 && body.len() >= 6 => {
                let pnn = body[0];
                let rw_act = u32::from(u16le(body, 1).unwrap());
                let col_act = u32::from(u16le(body, 3).unwrap());
                if rw_act < crate::sync::MAX_ROWS && col_act < crate::sync::MAX_COLS {
                    if active_pane == Some(pnn) {
                        sh.open_active_cell = Some((rw_act, col_act));
                        matched_sel = true;
                    } else if !matched_sel && sh.open_active_cell.is_none() {
                        sh.open_active_cell = Some((rw_act, col_act));
                    }
                }
            }
            HLINK => {
                if let Some((addr, link)) = crate::xls_hyperlink::decode(body) {
                    sh.hyperlinks.insert(addr, link);
                }
            }
            0x0800 => {
                if let Some((addr, tip)) = crate::xls_hyperlink::decode_tooltip(body)
                    && let Some(link) = sh.hyperlinks.get_mut(&addr)
                {
                    link.tooltip = tip;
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
                        if !saw_sheet_protection {
                            prot.perms.edit_objects = n == 0;
                        }
                    }
                    _ => {
                        prot.scenarios = n != 0;
                        if !saw_sheet_protection {
                            prot.perms.edit_scenarios = n == 0;
                        }
                    }
                }
            }
            crate::xls_layout::SHEETPROTECTION => {
                if let crate::xls_layout::BiffSheetProtection::Modeled(perms) =
                    crate::xls_layout::parse_sheet_protection(body)
                {
                    saw_sheet_protection = true;
                    let prot = sh.protection.get_or_insert_with(|| {
                        crate::protection::SheetProtection {
                            sheet: false,
                            objects: false,
                            scenarios: false,
                            ..Default::default()
                        }
                    });
                    prot.perms = perms;
                }
            }
            crate::xls_layout::RANGEPROTECTION => {
                let (payload, after) = assemble_continued(stream, bs, len);
                match crate::xls_layout::parse_range_protection(&payload) {
                    crate::xls_layout::BiffRangeProtection::IgnoredOtherFeature => {}
                    crate::xls_layout::BiffRangeProtection::Modeled(range) => {
                        sh.protected_ranges.push(range);
                    }
                    crate::xls_layout::BiffRangeProtection::Unmodeled(maybe_range) => {
                        if let Some(range) = maybe_range {
                            sh.protected_ranges.push(range);
                        }
                        missing.insert("工作表受保护区域");
                    }
                }
                p = after;
                continue;
            }
            0x005D | 0x01B6 | CONTINUE | 0x001C => {
                note_state.feed(typ, body);
            }
            crate::xls_layout::HEADER | crate::xls_layout::FOOTER => {
                let (payload, after) = assemble_continued(stream, bs, len);
                crate::xls_layout::apply_page_record(&mut sh.page, typ, &payload);
                p = after;
                continue;
            }
            crate::xls_layout::HORIZONTALPAGEBREAKS | crate::xls_layout::VERTICALPAGEBREAKS => {
                let (payload, after) = assemble_continued(stream, bs, len);
                crate::xls_layout::apply_page_record(&mut sh.page, typ, &payload);
                p = after;
                continue;
            }
            crate::xls_layout::LEFTMARGIN
            | crate::xls_layout::RIGHTMARGIN
            | crate::xls_layout::TOPMARGIN
            | crate::xls_layout::BOTTOMMARGIN
            | crate::xls_layout::PRINTHEADERS
            | crate::xls_layout::PRINTGRIDLINES
            | crate::xls_layout::WSBOOL
            | crate::xls_layout::HCENTER
            | crate::xls_layout::VCENTER
            | crate::xls_layout::SETUP => {
                if typ == crate::xls_layout::WSBOOL && let Some(flags) = u16le(body, 0) {
                    sh.outline_summary_below = flags & 0x40 != 0;
                    sh.outline_summary_right = flags & 0x80 != 0;
                }
                crate::xls_layout::apply_page_record(&mut sh.page, typ, body);
            }
            NUMBER | RK | MULRK | LABELSST | LABEL | BOOLERR | BLANK | MULBLANK | FORMULA => {
                values_complete = false;
            }
            _ => {}
        }
        p = be;
    }

    if !saw_worksheet_eof {
        bail!("工作表子流截断或缺少 EOF");
    }
    if cancelled.is_some_and(|f| f()) {
        bail!("已取消打开");
    }
    if pending_string.take().is_some() {
        missing_cached_string = true;
    }

    // Flush remaining batched styles before expanding deferred PtgExp shared/array formulas.
    flush_biff_styles(sh, &mut pending_styles);

    let mut shared_tpl_cache: HashMap<
        (u32, u32, usize, usize),
        Option<std::sync::Arc<crate::refs::SharedFormulaTemplate>>,
    > = HashMap::new();
    for (ptg_idx, (r, c, ar, ac)) in pending_ptg_exp.into_iter().enumerate() {
        if (ptg_idx & (CANCEL_RECORD_STRIDE - 1)) == (CANCEL_RECORD_STRIDE - 1)
            && cancelled.is_some_and(|f| f())
        {
            bail!("已取消打开");
        }
        let resolved_shared = shared_formulas
            .get(&(ar, ac))
            .map(|(origin, rgce, rgcb)| (*origin, rgce.as_ref(), rgcb.as_ref()))
            .or_else(|| {
                shared_formula_rects
                    .iter()
                    .find(|((r1, c1, r2, c2), ..)| {
                        (*r1..=*r2).contains(&ar)
                            && (*c1..=*c2).contains(&ac)
                            && (*r1..=*r2).contains(&r)
                            && (*c1..=*c2).contains(&c)
                    })
                    .or_else(|| {
                        shared_formula_rects.iter().find(|((r1, c1, r2, c2), ..)| {
                            (*r1..=*r2).contains(&ar) && (*c1..=*c2).contains(&ac)
                        })
                    })
                    .map(|(_, origin, rgce, rgcb)| (*origin, rgce.as_ref(), rgcb.as_ref()))
            });
        if let Some((origin, rgce, rgcb)) = resolved_shared {
            let cache_key = (origin.0, origin.1, rgce.as_ptr() as usize, rgce.len());
            let tpl_opt = shared_tpl_cache
                .entry(cache_key)
                .or_insert_with(|| {
                    formula_ctx
                        .decode_rgce(rgce, rgcb, origin, Some(origin), &mut formula_scratch)
                        .ok()
                        .map(|origin_f| {
                            std::sync::Arc::new(
                                crate::refs::SharedFormulaTemplate::compile_normalized(&origin_f),
                            )
                        })
                })
                .clone();
            let dr = i64::from(r) - i64::from(origin.0);
            let dc = i64::from(c) - i64::from(origin.1);
            if let Some(tpl) = tpl_opt
                && tpl.in_bounds_biff8(dr, dc)
            {
                sh.load_shared_formula_template(r, c, tpl, dr as i32, dc as i32);
            } else {
                match formula_ctx.decode_rgce(
                    rgce,
                    rgcb,
                    (r, c),
                    Some(origin),
                    &mut formula_scratch,
                ) {
                    Ok(f) => {
                        sh.load_shared_formula(r, c, f.into());
                    }
                    Err(err) => {
                        formulas_complete = false;
                        formula_issues.push((sh.name.clone(), r, c, err.to_string()));
                    }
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
                        sh.load_array_formula(r, c, f.into());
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

    if !col_widths.is_empty() {
        sh.cols.set_many(col_widths.into_iter());
    }
    if let Some(def_px) = default_row_px
        && (def_px - crate::layout::DEFAULT_ROW_H).abs() > 0.5
    {
        sh.rows.set_default(def_px);
    }
    if !row_heights.is_empty() {
        sh.rows.set_many(row_heights.into_iter());
    }
    if !auto_row_heights.is_empty() {
        sh.auto_row_heights = crate::layout::HiddenIndices::from_intervals(
            auto_row_heights.into_iter().map(|r| (r, r)),
        );
    }
    if !hidden_cols.is_empty() {
        sh.hidden_cols = crate::layout::HiddenIndices::from_intervals(hidden_cols.into_iter());
    }
    if rows_hidden_by_default || !hidden_rows.is_empty() {
        sh.hidden_rows_user = crate::xls_layout::hidden_rows(rows_hidden_by_default, &visible_rows, &hidden_rows);
    }
    sh.protection = sh
        .protection
        .take()
        .filter(|p| p.sheet || p.objects || p.scenarios);
    for note in note_state.flush() {
        sh.notes.insert(CellRef::new(note.r, note.c), note);
    }
    let (decoded_filter, filter_all_modeled) =
        crate::xls_autofilter::decode_sheet_autofilter(&stream[start..limit], filter_db_range);
    if let Some(f) = decoded_filter {
        sh.filter = Some(f);
    }
    if !filter_all_modeled {
        missing.insert("筛选条件");
    }
    let (decoded_cf, cf_all_modeled) =
        crate::xls_cf::decode_sheet_cf(&stream[start..limit], palette, theme_palette, formula_ctx);
    if !decoded_cf.blocks.is_empty() || decoded_cf.unknown_ext || decoded_cf.dxf_unsupported {
        sh.cf = decoded_cf;
    }
    if !cf_all_modeled {
        missing.insert("条件格式");
    }
    let (decoded_tables, tables_all_modeled) =
        crate::xls_table::decode_sheet_tables(&stream[start..limit], sh);
    if !decoded_tables.is_empty() {
        sh.tables = decoded_tables;
        // 与工作表级筛选一起绑定，匹配原有筛选时沿用其条件。
        for table in &mut sh.tables {
            if let Some(range) = table.filter_range()
                && table_arrows.contains(&table.range)
                && sh.filter.as_ref().is_none_or(|f| f.range != range)
            {
                table.filter = Some(Box::new(crate::sort_filter::Filter::new(
                    range.0, range.1, range.2, range.3,
                )));
            }
        }
        // 和结构编辑后的归属一致。只有一张表格且无独立工作表筛选时，
        // 筛选放在工作表主槽，避免插删行后复读时发生无意义的归属变化。
        if sh.filter.is_none() && let [table] = sh.tables.as_mut_slice() {
            sh.filter = table.filter.take().map(|f| *f);
        }
    }
    if !tables_all_modeled {
        missing.insert("表格对象");
    }
    sh.loading = false;
    sh.edited = false;

    Ok(SlotPassResult {
        missing,
        text_issues,
        formulas_complete,
        formula_issues,
        dirty_formulas,
        saw_uncalced,
        missing_cached_string,
        values_complete,
        calc_manual,
        uses_external_operand: formula_scratch.uses_external_operand,
        uses_addin_operand: formula_scratch.uses_addin_operand,
        is_active_sheet,
    })
}

/// 零分配结构化 BIFF8 流完整性校验（用于保存后原子落盘校验，避免整簿重建与公式解码）；
/// 对旧版 BIFF5 流回退到 `read_stream` 校验以保持兼容。
pub(crate) fn verify_biff8_stream(stream: &[u8]) -> Result<()> {
    if !is_biff8_workbook(stream) {
        let sheets = read_stream(stream)?;
        ensure!(!sheets.is_empty(), "文件里没有工作表");
        return Ok(());
    }
    ensure!(u16le(stream, 2).is_some_and(|len| len >= 4), "工作簿 BOF 不完整");

    let mut slots: Vec<(usize, bool)> = Vec::new();
    let mut saw_worksheet = false;
    let mut sst_count: Option<u32> = None;

    // Pass 1: Globals
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        let typ = u16le(stream, i).unwrap();
        let len = u16le(stream, i + 2).unwrap() as usize;
        if len > 8224 {
            bail!("保存产物 XLS 含超长 BIFF 记录（{len} > 8224 字节）");
        }
        let body_start = i + 4;
        let Some(body_end) = body_start.checked_add(len).filter(|&e| e <= stream.len()) else {
            bail!("保存产物 XLS BIFF 记录体被截断（偏移 {i}，长度 {len}）");
        };
        let body = &stream[body_start..body_end];
        match typ {
            EOF => {
                ensure!(len == 0, "工作簿全局 EOF 记录长度错误");
                break;
            }
            BOF if i != 0 => bail!("工作簿全局记录不完整"),
            BOUNDSHEET => {
                ensure!(body.len() >= 8, "工作表 BOUNDSHEET 不完整");
                let pos = u32le(body, 0).unwrap() as usize;
                let is_ws = body[5] == 0;
                if is_ws {
                    saw_worksheet = true;
                }
                slots.push((pos, is_ws));
            }
            SST => {
                ensure!(body.len() >= 8, "共享字符串表 SST 记录头截断");
                sst_count = u32le(body, 4);
                let mut p = body_end;
                while p + 4 <= stream.len() && u16le(stream, p) == Some(CONTINUE) {
                    let clen = u16le(stream, p + 2).unwrap() as usize;
                    if clen > 8224 {
                        bail!("保存产物 XLS 含超长 CONTINUE 记录（{clen} > 8224 字节）");
                    }
                    let next = p + 4 + clen;
                    if next > stream.len() {
                        bail!("保存产物 XLS CONTINUE 记录体被截断");
                    }
                    p = next;
                }
                i = p;
                continue;
            }
            _ => {}
        }
        i = body_end;
    }
    if u16le(stream, i) != Some(EOF) || u16le(stream, i + 2) != Some(0) {
        bail!("工作簿全局记录不完整");
    }
    ensure!(saw_worksheet, "BIFF8 工作簿没有普通工作表");
    let globals_end = i + 4;

    // Pass 2: Validate each substream framing, BOF/EOF pairing, and basic cell record lengths.
    slots.sort_by_key(|&(pos, _)| pos);
    for idx in 0..slots.len() {
        let (start, is_ws) = slots[idx];
        let limit = slots.get(idx + 1).map(|&(p, _)| p).unwrap_or(stream.len());
        check_sheet_bounds(start, limit, globals_end, stream.len())?;
        if is_ws {
            check_sheet_bof(stream, start, true)?;
        }
        let mut p = start;
        let mut depth = 0u32;
        let mut saw_eof = false;
        while p + 4 <= limit {
            let typ = u16le(stream, p).unwrap();
            let len = u16le(stream, p + 2).unwrap() as usize;
            if typ == 0 && len == 0 && stream[p..limit].iter().all(|&b| b == 0) {
                break;
            }
            if len > 8224 {
                bail!("保存产物 XLS 含超长 BIFF 记录（{len} > 8224 字节）");
            }
            let bs = p + 4;
            let Some(be) = bs.checked_add(len).filter(|&e| e <= limit) else {
                bail!("保存产物 XLS 工作表记录体被截断（偏移 {p}，长度 {len}）");
            };
            if typ == BOF {
                depth += 1;
            } else if typ == EOF {
                ensure!(len == 0, "工作表 EOF 记录长度错误");
                if depth > 1 {
                    depth -= 1;
                } else if depth == 1 {
                    saw_eof = true;
                    p = be;
                    break;
                }
            } else if is_ws && depth == 1 {
                let body = &stream[bs..be];
                match typ {
                    LABELSST => {
                        ensure!(body.len() >= 10, "LABELSST 记录截断");
                        if let Some(cnt) = sst_count {
                            let sidx = u32le(body, 6).unwrap();
                            ensure!(sidx < cnt, "LABELSST 索引越界（{sidx} >= {cnt}）");
                        }
                    }
                    MULRK => {
                        ensure!(body.len() >= 12 && (body.len() - 6) % 6 == 0, "MULRK 记录长度错误");
                    }
                    MULBLANK => {
                        ensure!(body.len() >= 8 && (body.len() - 6) % 2 == 0, "MULBLANK 记录长度错误");
                    }
                    NUMBER => ensure!(body.len() >= 14, "NUMBER 记录截断"),
                    RK => ensure!(body.len() >= 10, "RK 记录截断"),
                    BOOLERR => ensure!(body.len() >= 8, "BOOLERR 记录截断"),
                    BLANK => ensure!(body.len() >= 6, "BLANK 记录截断"),
                    FORMULA => ensure!(body.len() >= 22, "FORMULA 记录截断"),
                    _ => {}
                }
            }
            p = be;
        }
        if is_ws && !saw_eof {
            bail!("工作表子流截断或缺少 EOF");
        }
        // Validate any trailing records after the worksheet EOF (allowing zero padding).
        while p < limit {
            if stream[p..limit].iter().all(|&b| b == 0) {
                break;
            }
            if p + 4 > limit {
                bail!("保存产物 XLS BIFF 记录头被截断（偏移 {p}）");
            }
            let rlen = u16le(stream, p + 2).unwrap() as usize;
            if rlen > 8224 {
                bail!("保存产物 XLS 含超长 BIFF 记录（{rlen} > 8224 字节）");
            }
            if p + 4 + rlen > limit {
                bail!("保存产物 XLS BIFF 记录体被截断（偏移 {p}，长度 {rlen}）");
            }
            p += 4 + rlen;
        }
    }
    Ok(())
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

/// 增量写回复核专用：在全流边界校验的前提下仅深度解析被修改的工作表（`sheet_mask[wi] == true`），
/// 跳过未改动工作表的单元格与公式解码（调用方已通过 `actual == expected_stream` 及 `verify_biff8_stream` 证明其余工作表原样完整）。
pub(crate) fn load_biff_fast_stream_filtered(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    sheet_mask: Option<&[bool]>,
) -> Result<BiffLoadResult> {
    read_biff8_masked(path, stream, has_vba, None, false, sheet_mask)?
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
    read_biff8_masked(path, stream, has_vba, cancelled, false, None)
}

/// For staged saves, keep even ordinary run fonts so a user can explicitly
/// remove the last unmodeled attribute and still have the resulting FONT verified.
pub(crate) fn read_biff8_character_fonts(path: &Path, stream: &[u8]) -> Result<Workbook> {
    Ok(read_biff8_masked(path, stream, false, None, true, None)?
        .context("未找到 BIFF8 工作簿")?.workbook)
}

fn read_biff8_masked(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    cancelled: Option<&dyn Fn() -> bool>,
    retain_fonts: bool,
    sheet_mask: Option<&[bool]>,
) -> Result<Option<BiffLoadResult>> {
    if !is_biff8_workbook(stream) {
        return Ok(None);
    }
    ensure!(u16le(stream, 2).is_some_and(|len| len >= 4), "工作簿 BOF 不完整");

    let mut missing: BTreeSet<&'static str> = BTreeSet::new();
    let mut text_issues = BTreeSet::new();
    let mut style_builder = BiffStyleBuilder::new();
    let mut palette = crate::xls_style::DEFAULT_PALETTE;
    let mut theme_palette: Vec<[u8; 3]> = crate::style_theme::DEFAULT_THEME_PALETTE.to_vec();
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
    let mut window1_itab_cur: Option<usize> = None;
    let mut recalc_id_count = 0usize;
    let mut recalc_id_nonzero = false;

    let mut u16_scratch: Vec<u16> = Vec::with_capacity(256);
    let mut raw_names: Vec<(usize, Cow<'_, [u8]>)> = Vec::new();
    let mut ext_links: Vec<crate::xlinks::ExternalBook> = Vec::new();
    let mut cur_ext_link: Option<usize> = None;
    let mut cur_xct: Option<(usize, usize, usize)> = None;

    // ---- Pass 1: Workbook Globals (0 .. first EOF) ----
    if cancelled.is_some_and(|f| f()) {
        bail!("已取消打开");
    }
    let mut i = 0usize;
    let mut globals_records = 0usize;
    while i + 4 <= stream.len() {
        globals_records += 1;
        if (globals_records & (CANCEL_RECORD_STRIDE - 1)) == 0 && cancelled.is_some_and(|f| f()) {
            bail!("已取消打开");
        }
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
        } else if matches!(typ, 0x00EC | 0x005D) {
            missing.insert("图形、图表或嵌入对象");
        } else if typ == 0x001C {
            missing.insert("批注");
        } else if typ == NAME_REC {
            // Defer NAME_REC classification until Pass 1 finishes so Print_Area / Print_Titles
            // and _FilterDatabase can be decoded with full EXTERNSHEET/SUPBOOK/BOUNDSHEET context.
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
            WINDOW1 if body.len() >= 12 && window1_itab_cur.is_none() => {
                window1_itab_cur = u16le(body, 10).map(usize::from);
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
                cur_ext_link = None;
                cur_xct = None;
                let (sb, after) = parse_supbook_with_continuations(
                    stream,
                    body_start,
                    len,
                    &mut u16_scratch,
                );
                if let DecodedSupBook::External { file, sheets } = &sb
                    && !file.is_empty()
                    && file != " "
                {
                    let idx = ext_links.len();
                    ext_links.push(crate::xlinks::ExternalBook {
                        index: idx + 1,
                        part: String::new(),
                        target: file.clone(),
                        abs: None,
                        sheets: sheets.clone(),
                        defined_names: Vec::new(),
                        cache: crate::xlinks::ExternalCache::new(),
                        refreshed: false,
                    });
                    cur_ext_link = Some(idx);
                }
                formula_ctx.supbooks.push(sb);
                formula_ctx.extern_names.push(Vec::new());
                i = after;
                continue;
            }
            XCT_REC if body.len() >= 4 => {
                let ccrn = u16le(body, 0).unwrap() as i16;
                let itab = usize::from(u16le(body, 2).unwrap());
                cur_xct = if ccrn > 0 {
                    cur_ext_link.and_then(|bi| {
                        (itab < ext_links[bi].sheets.len()).then_some((bi, itab, ccrn as usize))
                    })
                } else {
                    None
                };
            }
            CRN_REC => {
                let (payload, after) = assemble_continued(stream, body_start, len);
                if let Some((bi, sheet_slot, rem)) = cur_xct {
                    decode_biff_crn_into_cache(
                        &payload,
                        sheet_slot,
                        &mut ext_links[bi].cache,
                        &mut u16_scratch,
                    );
                    cur_xct = (rem > 1).then_some((bi, sheet_slot, rem - 1));
                }
                i = after;
                continue;
            }
            EXTERNNAME => {
                if let Some(book) = cur_ext_link.and_then(|index| ext_links.get_mut(index))
                    && let Some(def) = crate::xls_formula::external_name_range(body, &book.sheets)
                {
                    book.defined_names.push(def);
                }
                if let Some(list) = formula_ctx.extern_names.last_mut() {
                    list.push(parse_externname(body).unwrap_or_default());
                }
            }
            EXTERNSHEET => {
                let (payload, after) = assemble_continued(stream, body_start, len);
                parse_externsheet(&payload, &mut formula_ctx.extern_sheets);
                i = after;
                continue;
            }
            NAME_REC => {
                let (payload, after) = assemble_continued(stream, body_start, len);
                let idx = formula_ctx.names.len();
                if let Some(dn) = parse_name_record(&payload) {
                    formula_ctx.names.push(dn);
                    raw_names.push((idx, payload));
                } else {
                    missing.insert("定义名称");
                    formula_ctx.names.push(crate::xls_formula::DecodedName {
                        name: String::new(),
                        is_builtin: false,
                        scope_sheet: 0,
                    });
                }
                i = after;
                continue;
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
            _ => {
                if typ == 0x0092 && body.len() >= 2 {
                    let ccv = u16le(body, 0).unwrap_or(0) as usize;
                    for k in 0..ccv {
                        let off = 2 + k * 4;
                        if off + 3 <= body.len() && 8 + k < palette.len() {
                            palette[8 + k] = [body[off], body[off + 1], body[off + 2]];
                        }
                    }
                } else if typ == crate::xls_layout::THEME {
                    if let Some(pal) =
                        crate::xls_layout::parse_biff_theme_palette(stream, body_start, len)
                    {
                        theme_palette = pal.clone();
                        style_builder.set_theme_palette(pal);
                    }
                }
                style_builder.feed_record(typ, body);
            }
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
    // Bind path owners, including the bare owner of a duplicate leaf, by SUPBOOK
    // order. A unique file name keeps the historical [file] expression, with or
    // without a folder: moving the workbook must not rename its references.
    if !ext_links.is_empty() {
        let mut leaf_count = HashMap::new();
        for book in &ext_links {
            *leaf_count.entry(book.file_name().to_lowercase()).or_insert(0usize) += 1;
        }
        let mut ext = ext_links.iter();
        for sb in &mut formula_ctx.supbooks {
            if let DecodedSupBook::External { file, .. } = sb
                && !file.is_empty() && file.as_str() != " "
                && let Some(book) = ext.next()
            {
                let leaf = book.file_name();
                if leaf_count[&leaf.to_lowercase()] > 1 || leaf.is_empty() || leaf.parse::<usize>().is_ok() {
                    *file = book.index.to_string();
                } else if file.contains(['/', '\\']) {
                    *file = leaf;
                }
            }
        }
    }
    wb.links = ext_links;

    let (xf_ids, resolved_fonts) = style_builder.finish_interned(&mut wb.styles);
    let mut sst_formats = HashMap::with_capacity(sst.formats.len());
    for (index, raw) in std::mem::take(&mut sst.formats) {
        if let Some(text) = sst.texts.get(index) {
            let format = TextFormat::read(text, &raw.runs, raw.extension, &mut text_fonts, &resolved_fonts, &mut text_issues, retain_fonts);
            sst_formats.insert(index, format);
        }
    }
    let bof_order_ws_idx: Vec<Option<usize>> = all_slots.iter().map(|s| s.ws_idx).collect();

    wb.sheets.clear();
    wb.sheets.reserve(ws_meta.len());
    for (name, vis) in ws_meta {
        let mut sh = Sheet::new_blank(name);
        sh.loading = true;
        sh.hidden = vis != SheetVisibility::Visible;
        sh.very_hidden = vis == SheetVisibility::VeryHidden;
        wb.sheets.push(sh);
    }

    // Decode built-in Print_Area / Print_Titles / _FilterDatabase and user-defined BIFF8 NAME
    // records. Modeled built-in print/filter names populate `Sheet.page` / `sheet_filter_ranges`
    // without leaking into `wb.names` or emitting a false `"定义名称"` diagnostic.
    let mut sheet_filter_ranges: Vec<Option<(u32, u32, u32, u32)>> = vec![None; wb.sheets.len()];
    if !raw_names.is_empty() {
        let mut name_scratch = DecodeScratch::new();
        for (name_ord, (idx, payload)) in raw_names.into_iter().enumerate() {
            if (name_ord & (CANCEL_RECORD_STRIDE - 1)) == (CANCEL_RECORD_STRIDE - 1)
                && cancelled.is_some_and(|f| f())
            {
                bail!("已取消打开");
            }
            if crate::xls_formula::is_passive_future_function_name(&payload) {
                continue;
            }
            if let Some(print_res) = crate::xls_print_names::decode_print_name(
                &payload,
                &formula_ctx.extern_sheets,
                &formula_ctx.supbooks,
                &bof_order_ws_idx,
            ) {
                match print_res {
                    Ok(crate::xls_print_names::DecodedPrintName::PrintArea { ws_idx, area }) => {
                        if wb.sheets[ws_idx].page.print_area.replace(area).is_some() {
                            missing.insert("定义名称");
                        }
                    }
                    Ok(crate::xls_print_names::DecodedPrintName::PrintTitles {
                        ws_idx,
                        rows,
                        cols,
                    }) => {
                        let dup_rows = rows
                            .is_some_and(|r| wb.sheets[ws_idx].page.title_rows.replace(r).is_some());
                        let dup_cols = cols
                            .is_some_and(|c| wb.sheets[ws_idx].page.title_cols.replace(c).is_some());
                        if dup_rows || dup_cols {
                            missing.insert("定义名称");
                        }
                    }
                    Err(()) => {
                        missing.insert("定义名称");
                    }
                }
                continue;
            }
            if let Some(af_res) = crate::xls_autofilter::decode_filter_database_name(
                &payload,
                &formula_ctx.extern_sheets,
                &formula_ctx.supbooks,
                &bof_order_ws_idx,
            ) {
                match af_res {
                    Ok((ws_idx, range)) => {
                        if sheet_filter_ranges[ws_idx].replace(range).is_some() {
                            missing.insert("筛选条件");
                        }
                    }
                    Err(()) => {
                        missing.insert("筛选条件");
                    }
                }
                continue;
            }

            missing.insert("定义名称");
            let Some(dn) = formula_ctx.names.get(idx) else {
                continue;
            };
            if dn.is_builtin
                || dn.name.is_empty()
                || dn.name.starts_with("_xlfn.")
                || dn.name.starts_with("_xlnm.")
                || payload.len() < 15
            {
                continue;
            }
            let flags = u16le(&payload, 0).unwrap_or(0);
            if flags & (0x0002 | 0x0004 | 0x0008 | 0x0020) != 0 {
                continue;
            }
            let cch = usize::from(payload[3]);
            let cce = u16le(&payload, 4).unwrap_or(0) as usize;
            if cce == 0 {
                continue;
            }
            let wide = (payload[14] & 1) != 0;
            let Some(name_bytes) = cch.checked_mul(if wide { 2 } else { 1 }) else {
                continue;
            };
            let rgce_start = 15 + name_bytes;
            let Some(rgce) = payload.get(rgce_start..rgce_start + cce) else {
                continue;
            };
            let rgcb = &payload[rgce_start + cce..];
            let scope = if dn.scope_sheet == 0 {
                None
            } else {
                match bof_order_ws_idx
                    .get(usize::from(dn.scope_sheet - 1))
                    .copied()
                    .flatten()
                {
                    Some(ws) => Some(ws),
                    None => continue,
                }
            };
            name_scratch.owner_sheet = scope.map(|si| wb.sheets[si].name.clone());
            if let Ok(decoded) =
                formula_ctx.decode_rgce(rgce, rgcb, (0, 0), None, &mut name_scratch)
            {
                let text = decoded.trim_start_matches('=');
                if !text.is_empty() {
                    if flags & 1 != 0 {
                        wb.mark_name_hidden(&dn.name, scope);
                    }
                    wb.names.push((dn.name.clone(), scope, text.to_owned()));
                }
            }
        }
    }

    // Sort all substreams by byte offset to determine exact end bounds for each substream.
    all_slots.sort_by_key(|s| s.bof_offset);

    // Pre-validate all substream bounds and check cancellation up front.
    let mut slot_bounds: Vec<(usize, usize, Option<usize>)> = Vec::with_capacity(all_slots.len());
    let mut ws_slot_count = 0usize;
    let mut total_ws_bytes = 0usize;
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
        let ws_idx = all_slots[slot_idx].ws_idx;
        if let Some(wi) = ws_idx
            && sheet_mask.is_none_or(|m| m.get(wi).copied().unwrap_or(true))
        {
            ws_slot_count += 1;
            total_ws_bytes += limit.saturating_sub(start);
        }
        slot_bounds.push((start, limit, ws_idx));
    }

    // Scan non-worksheet substreams (chart/macro) first for deterministic diagnostics.
    for &(start, limit, ws_idx) in &slot_bounds {
        if ws_idx.is_none() {
            if cancelled.is_some_and(|f| f()) {
                bail!("已取消打开");
            }
            let sub = &stream[..limit];
            scan_sheet_records(sub, start, false, cancelled, |typ, body| {
                if typ == RSTRING {
                    text_issues.insert("RSTRING 分段格式");
                } else if matches!(typ, DVAL | DV) {
                    missing.insert("数据验证");
                } else if matches!(typ, 0x00EC | 0x005D) {
                    missing.insert("图形、图表或嵌入对象");
                } else if typ == 0x001C {
                    missing.insert("批注");
                } else if let Some(item) = biff_unmodeled_feature(typ, body) {
                    missing.insert(item);
                }
            })?;
        }
    }

    // ---- Pass 2: Worksheet substream parsing (parallel when >= 2 worksheets & >= 64 KiB) ----
    let text_fonts_mutex = std::sync::Mutex::new(text_fonts);
    let mut slot_results: Vec<Option<SlotPassResult>> = (0..slot_bounds.len()).map(|_| None).collect();

    if ws_slot_count >= 2 && total_ws_bytes >= 64 * 1024 {
        if cancelled.is_some_and(|f| f()) {
            bail!("已取消打开");
        }
        let mut ws_tasks: Vec<(usize, usize, usize, usize, Sheet)> = Vec::with_capacity(ws_slot_count);
        let mut sheet_slots: Vec<Option<Sheet>> = wb.sheets.drain(..).map(Some).collect();
        for (slot_idx, &(start, limit, ws_idx)) in slot_bounds.iter().enumerate() {
            if let Some(wi) = ws_idx
                && sheet_mask.is_none_or(|m| m.get(wi).copied().unwrap_or(true))
                && let Some(sh) = sheet_slots[wi].take()
            {
                ws_tasks.push((slot_idx, start, limit, wi, sh));
            }
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(12)
            .min(ws_tasks.len());
        let next_task = std::sync::atomic::AtomicUsize::new(0);
        let task_slots: Vec<std::sync::Mutex<Option<(usize, usize, usize, usize, Sheet)>>> =
            ws_tasks.into_iter().map(|t| std::sync::Mutex::new(Some(t))).collect();
        let out_slots: Vec<std::sync::Mutex<Option<Result<(usize, usize, Sheet, SlotPassResult)>>>> =
            (0..task_slots.len()).map(|_| std::sync::Mutex::new(None)).collect();
        let cancel_bridge = cancelled.map(|_| ParallelCancelBridge::new(workers));

        std::thread::scope(|s| {
            for _ in 0..workers {
                let next_task = &next_task;
                let task_slots = &task_slots;
                let out_slots = &out_slots;
                let xf_ids = &xf_ids;
                let sst = &sst;
                let sst_formats = &sst_formats;
                let formula_ctx = &formula_ctx;
                let resolved_fonts = &resolved_fonts;
                let text_fonts_mutex = &text_fonts_mutex;
                let sheet_filter_ranges = &sheet_filter_ranges;
                let palette = &palette;
                let theme_palette = &theme_palette;
                let cancel_bridge = cancel_bridge.as_ref();
                s.spawn(move || {
                    let _worker_guard = cancel_bridge.map(CancelWorkerGuard);
                    let worker_cancel_fn = || cancel_bridge.is_some_and(ParallelCancelBridge::poll_from_worker);
                    let worker_cancel: Option<&dyn Fn() -> bool> =
                        cancel_bridge.map(|_| &worker_cancel_fn as &dyn Fn() -> bool);
                    loop {
                        if cancel_bridge.is_some_and(ParallelCancelBridge::poll_from_worker) {
                            break;
                        }
                        let ti = next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if ti >= task_slots.len() {
                            break;
                        }
                        let Some((slot_idx, start, limit, wi, mut sh)) =
                            task_slots[ti].lock().unwrap().take()
                        else {
                            continue;
                        };
                        let res = parse_biff_worksheet_slot(
                            &stream[..limit],
                            start,
                            limit,
                            wi,
                            &mut sh,
                            xf_ids,
                            sst,
                            sst_formats,
                            formula_ctx,
                            resolved_fonts,
                            text_fonts_mutex,
                            retain_fonts,
                            sheet_filter_ranges[wi],
                            palette,
                            theme_palette,
                            worker_cancel,
                        )
                        .map(|r| (slot_idx, wi, sh, r));
                        *out_slots[ti].lock().unwrap() = Some(res);
                    }
                });
            }
            if let (Some(bridge), Some(cancel_fn)) = (cancel_bridge.as_ref(), cancelled) {
                bridge.drive_on_main(cancel_fn);
            }
        });

        if cancel_bridge
            .as_ref()
            .is_some_and(ParallelCancelBridge::is_cancelled_fast)
            || cancelled.is_some_and(|f| f())
        {
            bail!("已取消打开");
        }

        let mut restored: Vec<Option<Sheet>> = sheet_slots
            .into_iter()
            .map(|opt| {
                opt.map(|mut sh| {
                    sh.loading = false;
                    sh
                })
            })
            .collect();
        for slot in out_slots {
            if let Some(res) = slot.into_inner().unwrap() {
                let (slot_idx, wi, sh, pass_res) = res?;
                restored[wi] = Some(sh);
                slot_results[slot_idx] = Some(pass_res);
            }
        }
        wb.sheets = restored.into_iter().flatten().collect();
    } else {
        for (slot_idx, &(start, limit, ws_idx)) in slot_bounds.iter().enumerate() {
            if cancelled.is_some_and(|f| f()) {
                bail!("已取消打开");
            }
            let Some(wi) = ws_idx else { continue };
            let sh = &mut wb.sheets[wi];
            if sheet_mask.is_some_and(|m| !m.get(wi).copied().unwrap_or(true)) {
                sh.loading = false;
                continue;
            }
            let pass_res = parse_biff_worksheet_slot(
                &stream[..limit],
                start,
                limit,
                wi,
                sh,
                &xf_ids,
                &sst,
                &sst_formats,
                &formula_ctx,
                &resolved_fonts,
                &text_fonts_mutex,
                retain_fonts,
                sheet_filter_ranges[wi],
                &palette,
                &theme_palette,
                cancelled,
            )?;
            slot_results[slot_idx] = Some(pass_res);
        }
    }

    let mut formulas_complete = true;
    let mut formula_issues: Vec<(String, u32, u32, String)> = Vec::new();
    let mut dirty_formulas: Vec<(usize, u32, u32)> = Vec::new();
    let mut saw_uncalced = false;
    let mut missing_cached_string = false;
    let mut values_complete = true;
    let mut uses_external_operand = false;
    let mut uses_addin_operand = false;
    let mut fallback_active_ws: Option<usize> = None;

    for (slot_idx, pass_res) in slot_results.into_iter().enumerate() {
        let Some(pass_res) = pass_res else { continue };
        missing.extend(pass_res.missing);
        text_issues.extend(pass_res.text_issues);
        formulas_complete &= pass_res.formulas_complete;
        formula_issues.extend(pass_res.formula_issues);
        dirty_formulas.extend(pass_res.dirty_formulas);
        saw_uncalced |= pass_res.saw_uncalced;
        missing_cached_string |= pass_res.missing_cached_string;
        values_complete &= pass_res.values_complete;
        uses_external_operand |= pass_res.uses_external_operand;
        uses_addin_operand |= pass_res.uses_addin_operand;
        if pass_res.is_active_sheet
            && fallback_active_ws.is_none()
            && let Some(wi) = slot_bounds.get(slot_idx).and_then(|s| s.2)
            && wb.sheets.get(wi).is_some_and(|s| !s.hidden)
        {
            fallback_active_ws = Some(wi);
        }
        if !saw_calcmode && let Some(cm) = pass_res.calc_manual {
            calc_manual = cm;
            saw_calcmode = true;
        }
    }

    apply_iteration_settings(stream, &mut wb);
    wb.active_sheet = window1_itab_cur
        .and_then(|bi| bof_order_ws_idx.get(bi).copied().flatten())
        .filter(|&wi| wb.sheets.get(wi).is_some_and(|s| !s.hidden))
        .or(fallback_active_ws);
    wb.calc_manual = calc_manual;
    // Separate filter-hidden rows from user-hidden rows while strictly preserving the on-disk
    // BIFF8 ROW.fDyZero union (`hidden_rows ∪ hidden_rows_user == disk_hidden`).
    for si in 0..wb.sheets.len() {
        let needs = wb.sheets[si].filters().any(|f| f.has_any_active())
            && !wb.sheets[si].hidden_rows_user.is_empty();
        if needs {
            let filtered = wb.filtered_rows_for_sheet(si);
            let sh = &mut wb.sheets[si];
            if !filtered.is_empty() {
                let inter = intersect_sorted_intervals(
                    sh.hidden_rows_user.intervals(),
                    filtered.intervals(),
                );
                if !inter.is_empty() {
                    sh.hidden_rows = crate::layout::HiddenIndices::from_intervals(inter);
                    let diff = subtract_sorted_intervals(
                        sh.hidden_rows_user.intervals(),
                        sh.hidden_rows.intervals(),
                    );
                    sh.hidden_rows_user = crate::layout::HiddenIndices::from_intervals(diff);
                }
            }
        }
    }
    crate::implicit_cells::mark_loaded(&mut wb, false);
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
    if cancelled.is_some_and(|f| f()) {
        bail!("已取消打开");
    }
    Ok(Some(BiffLoadResult {
        workbook: wb,
        text_complete,
        missing_features: missing.into_iter().collect(),
        formulas_complete,
        values_complete: values_complete && !missing_cached_string,
        uses_biff_external_operand: uses_external_operand,
        uses_biff_addin_operand: uses_addin_operand,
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
    apply_iteration_settings(stream, &mut wb);
    if date1904 {
        wb.date_system = crate::model::DateSystem::D1904;
    }
    wb.path = Some(path.to_path_buf());
    wb.sheets.clear();
    for sd in parsed {
        let mut sh = Sheet::new_blank(sd.name);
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

/// O(|a| + |b|) two-pointer intersection of sorted, disjoint inclusive `u32` intervals.
fn intersect_sorted_intervals(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (as_, ae) = a[i];
        let (bs, be) = b[j];
        if as_ > ae {
            i += 1;
            continue;
        }
        if bs > be {
            j += 1;
            continue;
        }
        let lo = as_.max(bs);
        let hi = ae.min(be);
        if lo <= hi {
            out.push((lo, hi));
        }
        if ae < be {
            i += 1;
        } else if be < ae {
            j += 1;
        } else {
            i += 1;
            j += 1;
        }
    }
    out
}

/// O(|a| + |b|) two-pointer difference (`a \ b`) of sorted, disjoint inclusive `u32` intervals.
fn subtract_sorted_intervals(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(a.len());
    let mut j = 0usize;
    for &(s, e) in a {
        if s > e {
            continue;
        }
        let mut cur = s;
        let mut exhausted = false;
        while j < b.len() && (b[j].0 > b[j].1 || b[j].1 < cur) {
            j += 1;
        }
        while j < b.len() && b[j].0 <= e {
            let (bs, be) = b[j];
            if bs > be {
                j += 1;
                continue;
            }
            if bs > cur {
                out.push((cur, bs - 1));
            }
            if be >= e {
                exhausted = true;
                // Keep `j` on this `b` interval in case it also overlaps subsequent `a` intervals.
                break;
            }
            // `be < e <= u32::MAX`, so `be + 1` cannot overflow.
            cur = be + 1;
            j += 1;
        }
        if !exhausted && cur <= e {
            out.push((cur, e));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{intersect_sorted_intervals, subtract_sorted_intervals};

    #[test]
    fn interval_sweep_edge_cases() {
        // Empty
        assert_eq!(intersect_sorted_intervals(&[], &[(1, 5)]), vec![]);
        assert_eq!(intersect_sorted_intervals(&[(1, 5)], &[]), vec![]);
        assert_eq!(subtract_sorted_intervals(&[], &[(1, 5)]), vec![]);
        assert_eq!(subtract_sorted_intervals(&[(1, 5)], &[]), vec![(1, 5)]);

        // Disjoint
        assert_eq!(
            intersect_sorted_intervals(&[(1, 2), (10, 12)], &[(3, 9), (13, 20)]),
            vec![]
        );
        assert_eq!(
            subtract_sorted_intervals(&[(1, 2), (10, 12)], &[(3, 9), (13, 20)]),
            vec![(1, 2), (10, 12)]
        );

        // Touching endpoints
        assert_eq!(
            intersect_sorted_intervals(&[(1, 5), (10, 15)], &[(5, 10)]),
            vec![(5, 5), (10, 10)]
        );
        assert_eq!(
            subtract_sorted_intervals(&[(1, 5), (10, 15)], &[(5, 10)]),
            vec![(1, 4), (11, 15)]
        );

        // Partial overlap & multi-cut
        assert_eq!(
            intersect_sorted_intervals(&[(1, 10)], &[(0, 2), (4, 5), (8, 12)]),
            vec![(1, 2), (4, 5), (8, 10)]
        );
        assert_eq!(
            subtract_sorted_intervals(&[(1, 10)], &[(0, 2), (4, 5), (8, 12)]),
            vec![(3, 3), (6, 7)]
        );

        // Full containment (single `b` spans multiple `a` intervals)
        assert_eq!(
            intersect_sorted_intervals(&[(1, 3), (5, 7), (12, 15)], &[(0, 10)]),
            vec![(1, 3), (5, 7)]
        );
        assert_eq!(
            subtract_sorted_intervals(&[(1, 3), (5, 7), (12, 15)], &[(0, 10)]),
            vec![(12, 15)]
        );

        // u32::MAX and 0 boundaries (no overflow/underflow)
        assert_eq!(
            intersect_sorted_intervals(
                &[(0, 0), (u32::MAX - 2, u32::MAX)],
                &[(0, 1), (u32::MAX, u32::MAX)]
            ),
            vec![(0, 0), (u32::MAX, u32::MAX)]
        );
        assert_eq!(
            subtract_sorted_intervals(
                &[(0, 5), (u32::MAX - 2, u32::MAX)],
                &[(0, 0), (5, 5), (u32::MAX, u32::MAX)]
            ),
            vec![(1, 4), (u32::MAX - 2, u32::MAX - 1)]
        );
    }

    #[test]
    fn interval_sweep_65535_alternating_rows_is_linear() {
        // 32,768 alternating single-row intervals (even rows vs even+odd overlap).
        let disk_hidden: Vec<(u32, u32)> = (0..=65_534u32).step_by(2).map(|r| (r, r)).collect();
        let filtered: Vec<(u32, u32)> = (0..=65_534u32)
            .step_by(2)
            .filter(|r| r % 4 == 0)
            .map(|r| (r, r))
            .collect();

        let t0 = std::time::Instant::now();
        let inter = intersect_sorted_intervals(&disk_hidden, &filtered);
        let diff = subtract_sorted_intervals(&disk_hidden, &inter);
        let elapsed = t0.elapsed();

        assert_eq!(inter.len(), 16_384);
        assert_eq!(diff.len(), 16_384);
        assert_eq!(inter.len() + diff.len(), disk_hidden.len());
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "O(N+M) interval sweep on 65,535 alternating rows took {elapsed:?} (expected < 500ms)"
        );
    }

    #[test]
    fn biff8_protection_unmodeled_diagnostics_and_isffec2_ignored() {
        use super::{biff_unmodeled_feature, try_load_biff8};
        use crate::xls_layout::{RANGEPROTECTION, SHEETPROTECTION};

        // 1. Modeled SHEETPROTECTION (0x0867, isf=2, valid perms) -> None
        let modeled_sp = crate::xls_layout::encode_sheet_protection(&crate::protection::ProtPerms::default());
        assert_eq!(biff_unmodeled_feature(SHEETPROTECTION, &modeled_sp), None);

        // 2. ISFFEC2 ignored-errors FeatHdr (0x0867, isf=3) -> None (not misparsed as protection)
        let mut isffec2 = vec![0u8; 23];
        isffec2[0..2].copy_from_slice(&SHEETPROTECTION.to_le_bytes());
        isffec2[12..14].copy_from_slice(&0x0003u16.to_le_bytes());
        assert_eq!(biff_unmodeled_feature(SHEETPROTECTION, &isffec2), None);

        // 3. Unmodeled SHEETPROTECTION with unknown high bit (0x0001_0000) -> diagnostic
        let mut unmodeled_sp = modeled_sp.clone();
        unmodeled_sp[19..23].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        assert_eq!(
            biff_unmodeled_feature(SHEETPROTECTION, &unmodeled_sp),
            Some("增强工作表保护")
        );

        // 4. Modeled RANGEPROTECTION (0x0868, isf=2, fSD=0) -> None
        let pr = crate::protection::ProtectedRange {
            title: "Editable".into(),
            security_descriptor: String::new(),
            sqref: vec![(0, 0, 2, 2)],
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: Some(0x1111),
        };
        let modeled_rp = crate::xls_layout::encode_range_protection(&pr).expect("encode range");
        assert_eq!(biff_unmodeled_feature(RANGEPROTECTION, &modeled_rp), None);

        // 5. Unmodeled RANGEPROTECTION with binary Windows security descriptor (fSD=1) -> diagnostic
        let mut unmodeled_rp = modeled_rp.clone();
        // Header(12) + isf(2) + reserved(5) + cref(2) + cbFeatData(4) + reserved(2) + 1*Ref8U(8) = 35;
        // FeatProtection: isf(2) + fSD(4) at offset 35+2..35+6
        unmodeled_rp[37..41].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            biff_unmodeled_feature(RANGEPROTECTION, &unmodeled_rp),
            Some("工作表受保护区域")
        );

        // 6. Verify try_load_biff8 surfaces the unmodeled warning in LoadDiag while keeping modeled data.
        let rec = |typ: u16, body: &[u8]| -> Vec<u8> {
            let mut v = Vec::with_capacity(4 + body.len());
            v.extend_from_slice(&typ.to_le_bytes());
            v.extend_from_slice(&(body.len() as u16).to_le_bytes());
            v.extend_from_slice(body);
            v
        };
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        let mut stream = Vec::new();
        stream.extend(rec(0x0809, &bof_g));
        let bs_patch = stream.len() + 4;
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(2);
        bs.push(0);
        bs.extend_from_slice(b"S1");
        stream.extend(rec(0x0085, &bs));
        stream.extend(rec(0x000A, &[]));
        let off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        stream.extend(rec(0x0809, &bof_s));
        stream.extend(rec(0x0012, &1u16.to_le_bytes())); // PROTECT = 1
        stream.extend(rec(SHEETPROTECTION, &isffec2)); // must be ignored
        stream.extend(rec(RANGEPROTECTION, &modeled_rp));
        stream.extend(rec(RANGEPROTECTION, &unmodeled_rp));
        stream.extend(rec(0x000A, &[]));

        let loaded = try_load_biff8(std::path::Path::new("prot_diag.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        assert!(
            !loaded.workbook.sheets[0].protected_ranges.is_empty(),
            "modeled range protection must be preserved"
        );
        assert!(
            loaded.missing_features.iter().any(|p| p.contains("工作表受保护区域")),
            "expected unmodeled range protection diagnostic, got {:?}",
            loaded.missing_features
        );
    }

    #[test]
    fn biff8_supbook_xct_crn_populates_external_links_and_survives_recalc() {
        use super::{CRN_REC, EXTERNSHEET, FORMULA, SUPBOOK, XCT_REC, try_load_biff8};
        use crate::model::Value;

        let rec = |typ: u16, body: &[u8]| -> Vec<u8> {
            let mut v = Vec::with_capacity(4 + body.len());
            v.extend_from_slice(&typ.to_le_bytes());
            v.extend_from_slice(&(body.len() as u16).to_le_bytes());
            v.extend_from_slice(body);
            v
        };
        let push_xl_str = |out: &mut Vec<u8>, s: &str| {
            out.extend_from_slice(&(s.len() as u16).to_le_bytes());
            out.push(0); // compressed 8-bit
            out.extend_from_slice(s.as_bytes());
        };

        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        let mut stream = Vec::new();
        stream.extend(rec(0x0809, &bof_g));

        // BOUNDSHEET "Local"
        let bs_patch = stream.len() + 4;
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(5);
        bs.push(0);
        bs.extend_from_slice(b"Local");
        stream.extend(rec(0x0085, &bs));

        // SUPBOOK #0: external workbook "rates.xls" with sheets ["Rates", "Meta"]
        let mut sb = Vec::new();
        sb.extend_from_slice(&2u16.to_le_bytes()); // ctab = 2
        push_xl_str(&mut sb, "\x01rates.xls");
        push_xl_str(&mut sb, "Rates");
        push_xl_str(&mut sb, "Meta");
        stream.extend(rec(SUPBOOK, &sb));

        // XCT (0x0059): ccrn = 1, itab = 0 ("Rates")
        let mut xct = Vec::new();
        xct.extend_from_slice(&1u16.to_le_bytes());
        xct.extend_from_slice(&0u16.to_le_bytes());
        stream.extend(rec(XCT_REC, &xct));

        // CRN (0x005A): row 0, cols 0..=4 -> Number(42.5), String("USD"), Bool(true), Err(#DIV/0!), Empty
        let mut crn = Vec::new();
        crn.push(4); // colLast = 4
        crn.push(0); // colFirst = 0
        crn.extend_from_slice(&0u16.to_le_bytes()); // rw = 0
        // col 0: SerNum 42.5
        crn.push(0x01);
        crn.extend_from_slice(&42.5f64.to_le_bytes());
        // col 1: SerStr "USD"
        crn.push(0x02);
        push_xl_str(&mut crn, "USD");
        // col 2: SerBool true
        crn.push(0x04);
        crn.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
        // col 3: SerErr #DIV/0! (0x07)
        crn.push(0x10);
        crn.extend_from_slice(&[0x07, 0, 0, 0, 0, 0, 0, 0]);
        // col 4: SerNil (empty)
        crn.push(0x00);
        crn.extend_from_slice(&[0u8; 8]);
        stream.extend(rec(CRN_REC, &crn));

        // EXTERNSHEET: 1 XTI pointing to supbook 0, sheet 0..=0 ("Rates")
        let mut xti = Vec::new();
        xti.extend_from_slice(&1u16.to_le_bytes()); // cXTI = 1
        xti.extend_from_slice(&0u16.to_le_bytes()); // iSupBook = 0
        xti.extend_from_slice(&0i16.to_le_bytes()); // itabFirst = 0
        xti.extend_from_slice(&0i16.to_le_bytes()); // itabLast = 0
        stream.extend(rec(EXTERNSHEET, &xti));
        stream.extend(rec(0x000A, &[])); // Globals EOF

        // Worksheet substream with formulas referencing '[rates.xls]Rates'!A1 * 2 and '[rates.xls]Rates'!B1
        let off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        stream.extend(rec(0x0809, &bof_s));

        let make_formula = |row: u16, col: u16, cached_num: f64, rgce: &[u8]| -> Vec<u8> {
            let mut f = Vec::new();
            f.extend_from_slice(&row.to_le_bytes());
            f.extend_from_slice(&col.to_le_bytes());
            f.extend_from_slice(&0u16.to_le_bytes()); // ixfe
            f.extend_from_slice(&cached_num.to_le_bytes()); // cached result
            f.extend_from_slice(&0u16.to_le_bytes()); // grbit
            f.extend_from_slice(&0u32.to_le_bytes()); // chn
            f.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
            f.extend_from_slice(rgce);
            rec(FORMULA, &f)
        };
        // A1: =[rates.xls]Rates!A1 * 2 -> PtgRef3d(0x5A, ixti=0, row=0, col=0) + PtgInt(0x1E, 2) + PtgMul(0x05)
        let rgce_mul = [0x5Au8, 0, 0, 0, 0, 0, 0, 0x1E, 2, 0, 0x05];
        stream.extend(make_formula(0, 0, 0.0, &rgce_mul));
        // A2: =[rates.xls]Rates!B1 -> PtgRef3d(0x5A, ixti=0, row=0, col=1)
        let rgce_str = [0x5Au8, 0, 0, 0, 0, 1, 0];
        stream.extend(make_formula(1, 0, 0.0, &rgce_str));
        stream.extend(rec(0x000A, &[]));

        let loaded = try_load_biff8(std::path::Path::new("ext_cache.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        let mut wb = loaded.workbook;
        assert_eq!(wb.links.len(), 1, "SUPBOOK must populate wb.links");
        assert_eq!(wb.links[0].target, "rates.xls");
        assert_eq!(wb.links[0].sheets, vec!["Rates", "Meta"]);
        assert_eq!(wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.5)));
        assert_eq!(wb.links[0].cache.get(&(0, 0, 1)), Some(&Value::Text("USD".into())));
        assert_eq!(wb.links[0].cache.get(&(0, 0, 2)), Some(&Value::Bool(true)));
        assert_eq!(wb.links[0].cache.get(&(0, 0, 3)), Some(&Value::Error(crate::formula::ErrKind::Div0)));
        assert_eq!(wb.links[0].cache.get(&(0, 0, 4)), Some(&Value::Empty));

        // Recalculating offline must use CRN cached values instead of turning formulas into #REF!
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(85.0));
        assert_eq!(wb.sheet(0).value(1, 0), Value::Text("USD".into()));
    }

    #[test]
    fn h13_h14_reads_continued_externsheet_and_mid_string_supbook() {
        use super::{CONTINUE, EXTERNSHEET, FORMULA, SUPBOOK, preflight_biff_stream, try_load_biff8, verify_biff8_stream};

        let rec = |typ: u16, body: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(4 + body.len());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
            out
        };
        let push_wide_xl_str = |buf: &mut Vec<u8>, s: &str| {
            let units: Vec<u16> = s.encode_utf16().collect();
            buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
            buf.push(1);
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        };

        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        let mut stream = Vec::new();
        stream.extend(rec(0x0809, &bof_g));

        // BOUNDSHEET "Local"
        let bs_patch = stream.len() + 4;
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(5);
        bs.push(0);
        bs.extend_from_slice(b"Local");
        stream.extend(rec(0x0085, &bs));

        // External SUPBOOK split MID-STRING across CONTINUE (with continuation grbit=1 byte)
        // plus a second sheet name in the CONTINUE record.
        let mut sb_head = Vec::new();
        sb_head.extend_from_slice(&2u16.to_le_bytes()); // ctab = 2
        push_wide_xl_str(&mut sb_head, "\x01台账.xls");
        // Sheet 0 = "第一季度明细" (6 UTF-16 units): write header + first 2 chars in SUPBOOK.
        let s0_units: Vec<u16> = "第一季度明细".encode_utf16().collect();
        sb_head.extend_from_slice(&(s0_units.len() as u16).to_le_bytes());
        sb_head.push(1);
        for &u in &s0_units[..2] {
            sb_head.extend_from_slice(&u.to_le_bytes());
        }
        stream.extend(rec(SUPBOOK, &sb_head));

        let mut sb_cont = Vec::new();
        sb_cont.push(1); // BIFF8 mid-string continuation flag (wide UTF-16LE)
        for &u in &s0_units[2..] {
            sb_cont.extend_from_slice(&u.to_le_bytes());
        }
        push_wide_xl_str(&mut sb_cont, "第二季度汇总");
        stream.extend(rec(CONTINUE, &sb_cont));

        // EXTERNSHEET split across CONTINUE: header + XTI #0 in EXTERNSHEET, XTI #1 in CONTINUE.
        let mut es_head = Vec::new();
        es_head.extend_from_slice(&2u16.to_le_bytes()); // cXTI = 2
        es_head.extend_from_slice(&0u16.to_le_bytes()); // supbook 0
        es_head.extend_from_slice(&0i16.to_le_bytes()); // sheet 0
        es_head.extend_from_slice(&0i16.to_le_bytes());
        stream.extend(rec(EXTERNSHEET, &es_head));

        let mut es_cont = Vec::new();
        es_cont.extend_from_slice(&0u16.to_le_bytes()); // supbook 0
        es_cont.extend_from_slice(&1i16.to_le_bytes()); // sheet 1
        es_cont.extend_from_slice(&1i16.to_le_bytes());
        stream.extend(rec(CONTINUE, &es_cont));

        stream.extend(rec(0x000A, &[])); // Globals EOF

        let off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&off.to_le_bytes());
        stream.extend(rec(0x0809, &bof_s));

        let make_formula = |row: u16, ixti: u16| -> Vec<u8> {
            let mut rgce = Vec::new();
            rgce.push(0x5A); // PtgRef3dV
            rgce.extend_from_slice(&ixti.to_le_bytes());
            rgce.extend_from_slice(&0u16.to_le_bytes()); // row 0
            rgce.extend_from_slice(&0u16.to_le_bytes()); // col 0 abs
            let mut f = Vec::new();
            f.extend_from_slice(&row.to_le_bytes());
            f.extend_from_slice(&0u16.to_le_bytes());
            f.extend_from_slice(&0u16.to_le_bytes());
            f.extend_from_slice(&0.0f64.to_le_bytes());
            f.extend_from_slice(&0u16.to_le_bytes());
            f.extend_from_slice(&0u32.to_le_bytes());
            f.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
            f.extend_from_slice(&rgce);
            rec(FORMULA, &f)
        };
        stream.extend(make_formula(0, 0));
        stream.extend(make_formula(1, 1));
        stream.extend(rec(0x000A, &[]));

        verify_biff8_stream(&stream).expect("verify_biff8_stream");
        let diag = preflight_biff_stream(&stream);
        assert!(diag.has_external_links);

        let loaded = try_load_biff8(std::path::Path::new("continued.xls"), &stream, false, None)
            .expect("try_load_biff8")
            .expect("valid BIFF8");
        assert!(loaded.formulas_complete);
        assert_eq!(loaded.workbook.links.len(), 1);
        assert_eq!(loaded.workbook.links[0].target, "台账.xls");
        assert_eq!(
            loaded.workbook.links[0].sheets,
            vec!["第一季度明细".to_string(), "第二季度汇总".to_string()]
        );
        assert_eq!(
            loaded.workbook.sheets[0].formula_of(0, 0),
            Some("='[台账.xls]第一季度明细'!$A$1")
        );
        assert_eq!(
            loaded.workbook.sheets[0].formula_of(1, 0),
            Some("='[台账.xls]第二季度汇总'!$A$1")
        );
    }
}
