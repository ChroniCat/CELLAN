//! 纯 Rust 零新增外部依赖的矢量 PDF 表格提取引擎（PDF 1.4–1.7+）。
//!
//! 核心能力：
//! 1. 完整结构解析：传统 `xref` 表、PDF 1.5+ `/Type /XRef` 流、`/Type /ObjStm` 压缩对象流、
//!    `/Prev` 增量更新与 `/XRefStm` 混合交叉引用；
//! 2. 流过滤器管线：`FlateDecode`（含 PNG Predictor 10–15 与 TIFF Predictor 2）、
//!    `ASCIIHexDecode`、`ASCII85Decode`、`RunLengthDecode`、`LZWDecode` 与多级过滤器链；
//! 3. 标准加密解密（R2–R4，RC4-40/128 与 AES-128-CBC）：自动尝试空用户口令（兼容银行/ERP 权限锁定 PDF），
//!    并支持传入显式打开口令，明确区分 `PasswordRequired` 与 `WrongPassword`；
//! 4. 页面树与内容流解释器：递归展开 `/Pages` 与 Form XObject（深度/环路保护），追踪图形状态栈、
//!    CTM、文字矩阵、字体宽度、多编码字体解码（`/ToUnicode` CMap + UTF-16BE 代理对、`Identity-H` 嵌入
//!    TrueType `cmap` 回退、`/WinAnsiEncoding`/`/MacRomanEncoding`/`/PDFDocEncoding`/`/Differences`、
//!    中文 CMap/GBK 回退）与矢量边框线（含 `m/l/re/S` 及薄填充矩形 `re f`）；
//! 5. 双策略表格重建：`GridLines`（有框线表 + 横向/纵向合并单元格识别）、`TextLayout`（无线/三线财务表）
//!    及逐页 `Auto` 自动路由；同时自动识别扫描图片页并提供光栅图提取（JPEG 原流或纯 Rust PNG 编码），
//!    便于界面一键转交多模态 AI 识别；
//! 6. 智能单元格类型推断：识别数值、千分位、货币、会计括号负数、百分比与 ISO/中文日期并附带原生
//!    Excel 格式串，同时严格保留前导零编码与 >=16 位长编号/证件号为文本。

use crate::formula::functions::date_to_serial_in;
use crate::merges::MergeRect;
mod fax_decode;

use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::sheet_split::SplitControl;
use crate::style::{Border, CellStyle, StyleTable};
use crate::wps_data::unique_sheet_name;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 单份 PDF 文件体积上限（64 MiB）。
pub const MAX_PDF_BYTES: usize = 64 * 1024 * 1024;
/// 单份 PDF 最大解析页数。
pub const MAX_PDF_PAGES: usize = 500;
/// 单张工作表最大行数。
pub const MAX_ROWS: u32 = crate::sync::MAX_ROWS;
/// 单张工作表最大列数。
pub const MAX_COLS: u32 = crate::sync::MAX_COLS;

const MAX_DECOMPRESSED_STREAM_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_DECOMPRESSED_BYTES: usize = 128 * 1024 * 1024;
const MAX_OBJECT_PARSE_DEPTH: usize = 64;
const MAX_FORM_DEPTH: usize = 16;
const MAX_PAGE_TREE_DEPTH: usize = 64;
const MAX_INDEXED_PAGES: usize = 10_000;
const MAX_XREF_CHAIN: usize = 64;
const MAX_PDF_OBJECTS: usize = 500_000;
const MAX_GRID_BOUNDARIES: usize = 4_096;
const MAX_IMAGE_PIXELS: usize = 40_000_000;
const MAX_BF_RANGE_SPAN: u32 = 65_536;
const MAX_FONT_MAP_ENTRIES: usize = 65_536;
const MAX_FORM_INVOCATIONS_PER_PAGE: usize = 4_096;
const MAX_OPERATORS_PER_PAGE: usize = 2_000_000;
/// Operands and operators together; bounds the lexing work of repeated forms.
const MAX_TOKENS_PER_PAGE: usize = 24_000_000;
/// No operator takes more than a few dozen operands. Anything longer is garbage data.
const MAX_PENDING_OPERANDS: usize = 1_024;
/// A single character code maps to a ligature or short word at most.
const MAX_CMAP_TARGET_BYTES: usize = 512;
const MAX_CMAP_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Text layout falls back to one column above this many cells.
const MAX_LAYOUT_CELLS: usize = 1_000_000;
/// Work limit for comparing horizontal with vertical ruling lines.
const MAX_LINE_COMPARISONS: usize = 100_000_000;

/// 后台解析/导入进度计数器。
#[derive(Debug, Default)]
pub struct PdfProgress {
    done: AtomicUsize,
    total: AtomicUsize,
}

impl PdfProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

/// PDF 导入错误类型（明确区分口令缺失、口令错误、取消与结构损坏）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfImportError {
    FileTooLarge { size: usize, max: usize },
    NotAPdf,
    PasswordRequired,
    WrongPassword,
    UnsupportedEncryption(String),
    CorruptStructure(String),
    Cancelled,
    EmptyResult(String),
    Io(String),
}

impl fmt::Display for PdfImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileTooLarge { size, max } => write!(
                f,
                "PDF 文件过大（{:.1} MB），当前上限为 {:.0} MB",
                *size as f64 / (1024.0 * 1024.0),
                *max as f64 / (1024.0 * 1024.0)
            ),
            Self::NotAPdf => write!(f, "该文件不是有效的 PDF 文档（缺少 %PDF- 文件头）"),
            Self::PasswordRequired => write!(f, "该 PDF 已设置打开密码，请输入密码后解锁解析"),
            Self::WrongPassword => write!(f, "PDF 打开密码不正确，请重试"),
            Self::UnsupportedEncryption(msg) => write!(f, "暂不支持此 PDF 加密方式：{msg}"),
            Self::CorruptStructure(msg) => write!(f, "PDF 结构解析失败：{msg}"),
            Self::Cancelled => write!(f, "已取消 PDF 导入"),
            Self::EmptyResult(msg) => write!(f, "{msg}"),
            Self::Io(msg) => write!(f, "读取 PDF 文件失败：{msg}"),
        }
    }
}

impl std::error::Error for PdfImportError {}

/// 表格识别策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdfTableMode {
    /// 逐页自动判定：检测到清晰框线网（>=2 行 × >=2 列）时按框线，否则按文字排版。
    #[default]
    Auto,
    /// 按矢量边框/表格线重建（支持横向/纵向合并单元格）。
    GridLines,
    /// 按文字基线聚行 + 水平投影/留白缝隙分列（适合无线/三线财务报表）。
    TextLayout,
}

/// 多页输出组织方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdfMultiPageMode {
    /// 多页纵向合并到同一张工作表。
    #[default]
    MergeIntoOneSheet,
    /// 每页生成独立工作表。
    SeparateSheetPerPage,
}

/// PDF 导入选项。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PdfImportOptions {
    pub mode: PdfTableMode,
    /// 页码范围（空串或 `"全部"` 表示所有页；如 `"1-3, 5"`）。
    pub page_range: String,
    pub multi_page: PdfMultiPageMode,
    /// 合并到一张表时自动跳过第 2 页起与首页相同的重复表头行。
    pub dedup_repeated_headers: bool,
    /// 智能识别数值、千分位、货币、百分比与日期（严格保留前导零与 >=16 位编号为文本）。
    pub smart_typing: bool,
    /// 可选打开口令。
    pub password: Option<String>,
    /// 目标工作表基准名（默认取 PDF 文件名去扩展名）。
    pub base_sheet_name: String,
}

impl Default for PdfImportOptions {
    fn default() -> Self {
        Self {
            mode: PdfTableMode::Auto,
            page_range: String::new(),
            multi_page: PdfMultiPageMode::MergeIntoOneSheet,
            dedup_repeated_headers: true,
            smart_typing: true,
            password: None,
            base_sheet_name: "PDF表格".into(),
        }
    }
}

/// 单页解析结果。
#[derive(Clone, Debug)]
pub struct ParsedPdfPage {
    pub page_index: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub rows: Vec<Vec<String>>,
    pub merges: Vec<MergeRect>,
    pub strategy_used: PdfTableMode,
    pub is_scanned: bool,
    pub text_char_count: usize,
    pub has_raster_image: bool,
}

/// 预览结果（供弹窗实时展示页数、扫描页告警与前 8×8 预览表）。
#[derive(Clone, Debug)]
pub struct PdfDocumentPreview {
    pub total_pages: usize,
    pub selected_pages: Vec<usize>,
    pub pages: Vec<ParsedPdfPage>,
    pub scanned_pages: Vec<usize>,
    /// 前 8 行 × 8 列的合并/首表文本预览。
    pub preview_rows: Vec<Vec<String>>,
    pub total_output_rows: usize,
    pub total_output_cols: usize,
    pub output_sheet_count: usize,
    pub skipped_repeated_header_rows: usize,
    pub warnings: Vec<String>,
}

/// 最终导入结果。
#[derive(Clone, Debug)]
pub struct PdfImportResult {
    pub sheets: Vec<Sheet>,
    pub styles: StyleTable,
    pub total_rows: usize,
    pub total_cols: usize,
    pub imported_pages: usize,
    pub scanned_pages: Vec<usize>,
    pub skipped_repeated_header_rows: usize,
}

/// 从扫描 PDF 页面提取出的可直传多模态 AI 的光栅图（JPEG 或 PNG）。
#[derive(Clone, Debug)]
pub struct ExtractedRasterImage {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
}

// ============================================================================
// 1. 页码范围解析
// ============================================================================

/// 解析 PDF 页码范围（支持空串 / `"全部"` / `"all"` / `"1-3, 5"`），返回 0 基有序去重页码列表。
pub fn parse_pdf_page_range(
    spec: &str,
    total_pages: usize,
) -> std::result::Result<Vec<usize>, PdfImportError> {
    Ok(selected_page_batch(spec, total_pages)?.0)
}

fn selected_page_batch(
    spec: &str,
    total_pages: usize,
) -> std::result::Result<(Vec<usize>, bool), PdfImportError> {
    if total_pages == 0 {
        return Err(PdfImportError::EmptyResult("PDF 文档不包含任何页面".into()));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty()
        || trimmed == "全部"
        || trimmed.eq_ignore_ascii_case("all")
        || trimmed == "*"
    {
        return Ok(((0..total_pages.min(MAX_PDF_PAGES)).collect(), total_pages > MAX_PDF_PAGES));
    }
    let pages = crate::print::parse_page_ranges(trimmed, total_pages);
    if pages.is_empty() {
        return Err(PdfImportError::EmptyResult(format!(
            "页码范围「{trimmed}」超出文档总页数（共 {total_pages} 页）或格式无效"
        )));
    }
    let overflow = pages.len() > MAX_PDF_PAGES;
    Ok((pages.into_iter().take(MAX_PDF_PAGES).collect(), overflow))
}

// ============================================================================
// 2. 低层 PDF 对象模型与字节级词法解析器
// ============================================================================

#[derive(Clone, Debug)]
enum PdfObj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<PdfObj>),
    Dict(HashMap<String, PdfObj>),
    Stream {
        dict: HashMap<String, PdfObj>,
        data: Vec<u8>,
    },
    Ref(u32, u16),
}

impl PdfObj {
    fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Real(f) if f.is_finite() => Some(*f as i64),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::Real(f) if f.is_finite() => Some(*f),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            Self::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Str(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PdfObj]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_dict(&self) -> Option<&HashMap<String, PdfObj>> {
        match self {
            Self::Dict(d) | Self::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

#[inline]
fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

#[inline]
fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

struct PdfLexer<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PdfLexer<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos: pos.min(data.len()),
        }
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_pdf_ws(b) {
                self.pos += 1;
            } else if b == b'%' {
                self.pos += 1;
                while self.pos < self.data.len()
                    && self.data[self.pos] != b'\n'
                    && self.data[self.pos] != b'\r'
                {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws_and_comments();
        self.data.get(self.pos).copied()
    }

    fn read_keyword(&mut self) -> String {
        self.skip_ws_and_comments();
        let start = self.pos;
        while self.pos < self.data.len()
            && !is_pdf_ws(self.data[self.pos])
            && !is_pdf_delim(self.data[self.pos])
        {
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.data[start..self.pos]).into_owned()
    }

    fn read_name(&mut self) -> String {
        // Assumes current byte is '/'
        self.pos += 1;
        let mut out = Vec::new();
        while self.pos < self.data.len()
            && !is_pdf_ws(self.data[self.pos])
            && !is_pdf_delim(self.data[self.pos])
        {
            let b = self.data[self.pos];
            if b == b'#'
                && self.pos + 2 < self.data.len()
                && let (Some(hi), Some(lo)) = (
                    hex_val(self.data[self.pos + 1]),
                    hex_val(self.data[self.pos + 2]),
                )
            {
                out.push((hi << 4) | lo);
                self.pos += 3;
            } else {
                out.push(b);
                self.pos += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn read_literal_string(&mut self) -> Vec<u8> {
        // Assumes current byte is '('
        self.pos += 1;
        let mut out = Vec::new();
        let mut depth = 1usize;
        while self.pos < self.data.len() && depth > 0 {
            let b = self.data[self.pos];
            self.pos += 1;
            match b {
                b'(' => {
                    depth += 1;
                    out.push(b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth > 0 {
                        out.push(b')');
                    }
                }
                b'\\' => {
                    if self.pos >= self.data.len() {
                        break;
                    }
                    let esc = self.data[self.pos];
                    self.pos += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'(' => out.push(b'('),
                        b')' => out.push(b')'),
                        b'\\' => out.push(b'\\'),
                        b'\r' => {
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut val = (esc - b'0') as u16;
                            for _ in 0..2 {
                                if let Some(&d) = self.data.get(self.pos)
                                    && (b'0'..=b'7').contains(&d)
                                {
                                    val = (val << 3) | (d - b'0') as u16;
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                            out.push((val & 0xFF) as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'\r' => {
                    if self.data.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    out.push(b'\n');
                }
                other => out.push(other),
            }
        }
        out
    }

    fn read_hex_string(&mut self) -> Vec<u8> {
        // Assumes current byte is '<' (and not '<<')
        self.pos += 1;
        let mut out = Vec::new();
        let mut hi: Option<u8> = None;
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if b == b'>' {
                break;
            }
            if is_pdf_ws(b) {
                continue;
            }
            if let Some(n) = hex_val(b) {
                if let Some(h) = hi.take() {
                    out.push((h << 4) | n);
                } else {
                    hi = Some(n);
                }
            }
        }
        if let Some(h) = hi {
            out.push(h << 4);
        }
        out
    }

    fn parse_obj(&mut self, depth: usize) -> Option<PdfObj> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return None;
        }
        let b = self.peek()?;
        match b {
            b'/' => Some(PdfObj::Name(self.read_name())),
            b'(' => Some(PdfObj::Str(self.read_literal_string())),
            b'<' => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    self.pos += 2;
                    let mut map = HashMap::new();
                    loop {
                        let nb = self.peek()?;
                        if nb == b'>' && self.data.get(self.pos + 1) == Some(&b'>') {
                            self.pos += 2;
                            break;
                        }
                        if nb != b'/' {
                            // Recover from unexpected token inside dict
                            let _ = self.parse_obj(depth + 1)?;
                            continue;
                        }
                        let key = self.read_name();
                        let val = self.parse_obj(depth + 1)?;
                        map.insert(key, val);
                    }
                    Some(PdfObj::Dict(map))
                } else {
                    Some(PdfObj::Str(self.read_hex_string()))
                }
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    let nb = self.peek()?;
                    if nb == b']' {
                        self.pos += 1;
                        break;
                    }
                    if let Some(item) = self.parse_obj(depth + 1) {
                        items.push(item);
                    } else {
                        break;
                    }
                }
                Some(PdfObj::Array(items))
            }
            b']' | b'>' | b')' => None,
            _ => {
                let start = self.pos;
                let kw = self.read_keyword();
                if kw.is_empty() {
                    return None;
                }
                match kw.as_str() {
                    "null" => Some(PdfObj::Null),
                    "true" => Some(PdfObj::Bool(true)),
                    "false" => Some(PdfObj::Bool(false)),
                    _ => {
                        if let Ok(n) = kw.parse::<i64>() {
                            // Look ahead for indirect reference `obj gen R`
                            if n >= 0 {
                                let saved = self.pos;
                                let kw2 = self.read_keyword();
                                if let Ok(generation) = kw2.parse::<u16>() {
                                    let kw3 = self.read_keyword();
                                    if kw3 == "R" {
                                        return Some(PdfObj::Ref(n as u32, generation));
                                    }
                                }
                                self.pos = saved;
                            }
                            Some(PdfObj::Int(n))
                        } else if let Ok(f) = kw.parse::<f64>()
                            && f.is_finite()
                        {
                            Some(PdfObj::Real(f))
                        } else {
                            // Unknown bare token inside object context
                            let _ = start;
                            Some(PdfObj::Name(kw))
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// 3. 流过滤器（FlateDecode + PNG/TIFF Predictor、ASCIIHex、ASCII85、RunLength、LZW）
// ============================================================================

fn decode_flate(data: &[u8]) -> std::result::Result<Vec<u8>, PdfImportError> {
    let mut out = Vec::new();
    let mut decoder = flate2::read::ZlibDecoder::new(data).take((MAX_DECOMPRESSED_STREAM_BYTES + 1) as u64);
    if decoder.read_to_end(&mut out).is_ok() {
        if out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("流解压体积超过安全上限".into()));
        }
        return Ok(out);
    }
    // Fallback: some PDFs omit the 2-byte zlib header (raw deflate) or have trailing bytes.
    let mut raw_out = Vec::new();
    let mut raw_dec =
        flate2::read::DeflateDecoder::new(data).take((MAX_DECOMPRESSED_STREAM_BYTES + 1) as u64);
    if raw_dec.read_to_end(&mut raw_out).is_ok() && !raw_out.is_empty() {
        if raw_out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("流解压体积超过安全上限".into()));
        }
        return Ok(raw_out);
    }
    // Partial zlib fallback if stream had benign trailing bytes
    if !out.is_empty() {
        return Ok(out);
    }
    Err(PdfImportError::CorruptStructure("FlateDecode 解压失败".into()))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i32;
    let b = b as i32;
    let c = c as i32;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn apply_predictor(
    data: &[u8],
    predictor: i64,
    colors: usize,
    bpc: usize,
    columns: usize,
) -> std::result::Result<Vec<u8>, PdfImportError> {
    if data.len() > MAX_DECOMPRESSED_STREAM_BYTES {
        return Err(PdfImportError::CorruptStructure("预测器输入体积超限".into()));
    }
    if predictor <= 1 {
        return Ok(data.to_vec());
    }
    let colors = colors.clamp(1, 16);
    let bpc = bpc.clamp(1, 16);
    let columns = columns.max(1);
    let bits_per_pixel = colors.saturating_mul(bpc);
    let bpp = bits_per_pixel.div_ceil(8).max(1);
    let row_bytes = columns
        .checked_mul(bits_per_pixel)
        .and_then(|bits| bits.checked_add(7))
        .map(|bits| (bits / 8).max(1))
        .ok_or_else(|| PdfImportError::CorruptStructure("预测器行宽计算溢出".into()))?;
    if row_bytes > MAX_DECOMPRESSED_STREAM_BYTES {
        return Err(PdfImportError::CorruptStructure("预测器行宽超过安全上限".into()));
    }

    if predictor == 2 {
        // TIFF Predictor 2 (horizontal differencing)
        let mut out = data.to_vec();
        if bpc == 8 {
            for row in out.chunks_mut(row_bytes) {
                for i in bpp..row.len() {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
        }
        return Ok(out);
    }

    if (10..=15).contains(&predictor) {
        // PNG row predictors: each encoded row is (1 filter byte + row_bytes)
        let stride = row_bytes
            .checked_add(1)
            .ok_or_else(|| PdfImportError::CorruptStructure("预测器行步长溢出".into()))?;
        let mut out = Vec::with_capacity(data.len());
        let row_buf_len = row_bytes.min(data.len());
        let mut prev_row = vec![0u8; row_buf_len];
        let mut cur_row = vec![0u8; row_buf_len];
        let mut offset = 0usize;
        while offset < data.len() {
            let filter = data[offset];
            offset += 1;
            let avail = (data.len() - offset).min(row_bytes);
            if avail == 0 {
                break;
            }
            cur_row[..avail].fill(0);
            for i in 0..avail {
                let raw = data[offset + i];
                let left = if i >= bpp { cur_row[i - bpp] } else { 0 };
                let up = prev_row[i];
                let up_left = if i >= bpp { prev_row[i - bpp] } else { 0 };
                cur_row[i] = match filter {
                    0 => raw,
                    1 => raw.wrapping_add(left),
                    2 => raw.wrapping_add(up),
                    3 => raw.wrapping_add((((left as u16) + (up as u16)) / 2) as u8),
                    4 => raw.wrapping_add(paeth(left, up, up_left)),
                    _ => raw,
                };
            }
            out.extend_from_slice(&cur_row[..avail]);
            if out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
                return Err(PdfImportError::CorruptStructure("预测器还原体积超限".into()));
            }
            std::mem::swap(&mut prev_row, &mut cur_row);
            offset += avail;
            if stride == 0 {
                break;
            }
        }
        return Ok(out);
    }

    Ok(data.to_vec())
}

fn decode_ascii_hex(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut hi: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if is_pdf_ws(b) {
            continue;
        }
        if let Some(n) = hex_val(b) {
            if let Some(h) = hi.take() {
                out.push((h << 4) | n);
            } else {
                hi = Some(n);
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn decode_ascii85(data: &[u8]) -> std::result::Result<Vec<u8>, PdfImportError> {
    let mut out = Vec::with_capacity(data.len());
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if is_pdf_ws(b) {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && count == 0 {
            if out.len().saturating_add(4) > MAX_DECOMPRESSED_STREAM_BYTES {
                return Err(PdfImportError::CorruptStructure("ASCII85 解码超限".into()));
            }
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            continue;
        }
        group[count] = (b - b'!') as u32;
        count += 1;
        if count == 5 {
            let val: u64 = (((group[0] as u64 * 85 + group[1] as u64) * 85 + group[2] as u64) * 85
                + group[3] as u64)
                * 85
                + group[4] as u64;
            if val > u32::MAX as u64 {
                return Err(PdfImportError::CorruptStructure("ASCII85 数值溢出".into()));
            }
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
        }
        if out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("ASCII85 解码超限".into()));
        }
    }
    if count >= 2 {
        if out.len().saturating_add(count - 1) > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("ASCII85 解码超限".into()));
        }
        for slot in &mut group[count..5] {
            *slot = 84;
        }
        let val: u64 = (((group[0] as u64 * 85 + group[1] as u64) * 85 + group[2] as u64) * 85
            + group[3] as u64)
            * 85
            + group[4] as u64;
        let bytes = (val.min(u32::MAX as u64) as u32).to_be_bytes();
        out.extend_from_slice(&bytes[..count - 1]);
    }
    Ok(out)
}

fn decode_run_length(data: &[u8]) -> std::result::Result<Vec<u8>, PdfImportError> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0usize;
    while i < data.len() {
        let n = data[i];
        i += 1;
        if n == 128 {
            break;
        } else if n < 128 {
            let take = (n as usize) + 1;
            let end = (i + take).min(data.len());
            out.extend_from_slice(&data[i..end]);
            i = end;
        } else {
            let rep = 257usize - (n as usize);
            if i >= data.len() {
                break;
            }
            let val = data[i];
            i += 1;
            if out.len().saturating_add(rep) > MAX_DECOMPRESSED_STREAM_BYTES {
                return Err(PdfImportError::CorruptStructure("RunLength 解码超限".into()));
            }
            out.resize(out.len() + rep, val);
        }
        if out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("RunLength 解码超限".into()));
        }
    }
    Ok(out)
}

fn decode_lzw(data: &[u8], early_change: i64) -> std::result::Result<Vec<u8>, PdfImportError> {
    let early = if early_change == 0 { 0usize } else { 1usize };
    let mut bit_pos = 0usize;
    let total_bits = data.len() * 8;
    let read_bits = |pos: &mut usize, width: usize| -> Option<u16> {
        if *pos + width > total_bits {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..width {
            let byte = data[*pos >> 3];
            let bit = (byte >> (7 - (*pos & 7))) & 1;
            val = (val << 1) | bit as u32;
            *pos += 1;
        }
        Some(val as u16)
    };

    let mut table: Vec<Vec<u8>> = (0..=255u8).map(|b| vec![b]).collect();
    table.push(Vec::new()); // 256: Clear
    table.push(Vec::new()); // 257: EOD
    let mut code_size = 9usize;
    let mut prev: Option<Vec<u8>> = None;
    let mut out = Vec::new();

    while let Some(code) = read_bits(&mut bit_pos, code_size) {
        if code == 257 {
            break;
        }
        if code == 256 {
            table.truncate(258);
            code_size = 9;
            prev = None;
            continue;
        }
        let entry = if (code as usize) < table.len() {
            table[code as usize].clone()
        } else if (code as usize) == table.len()
            && let Some(p) = &prev
            && !p.is_empty()
        {
            let mut e = p.clone();
            e.push(p[0]);
            e
        } else {
            break;
        };
        out.extend_from_slice(&entry);
        if out.len() > MAX_DECOMPRESSED_STREAM_BYTES {
            return Err(PdfImportError::CorruptStructure("LZW 解码超限".into()));
        }
        if let Some(p) = &prev
            && table.len() < 4096
            && !entry.is_empty()
        {
            let mut next = p.clone();
            next.push(entry[0]);
            table.push(next);
            let next_len = table.len() + early;
            if next_len == 512 && code_size == 9 {
                code_size = 10;
            } else if next_len == 1024 && code_size == 10 {
                code_size = 11;
            } else if next_len == 2048 && code_size == 11 {
                code_size = 12;
            }
        }
        prev = Some(entry);
    }
    Ok(out)
}

// ============================================================================
// 4. PDF 标准加密（R2–R4：RC4-40/128 与 AES-128-CBC）
// ============================================================================

const PDF_PW_PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01,
    0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53,
    0x69, 0x7A,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CryptAlg {
    None,
    Rc4,
    Aes128,
}

#[derive(Clone, Debug)]
struct PdfSecurity {
    file_key: Vec<u8>,
    stream_alg: CryptAlg,
    string_alg: CryptAlg,
    encrypt_metadata: bool,
    encrypt_obj_num: Option<u32>,
}

fn rc4_crypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j = 0u8;
    for i in 0..256usize {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i = 0u8;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let k = s[s[i as usize].wrapping_add(s[j as usize]) as usize];
        out.push(b ^ k);
    }
    out
}

fn aes128_cbc_decrypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
    if key.len() != 16 || data.len() < 32 {
        return Vec::new();
    }
    let Ok(cipher) = aes::Aes128::new_from_slice(key) else {
        return Vec::new();
    };
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&data[0..16]);
    let ct = &data[16..];
    let n_blocks = ct.len() / 16;
    let mut out = Vec::with_capacity(n_blocks * 16);
    for b_idx in 0..n_blocks {
        let slice = &ct[b_idx * 16..(b_idx + 1) * 16];
        let mut block = Array::default();
        block.as_mut_slice().copy_from_slice(slice);
        cipher.decrypt_block(&mut block);
        let mut plain = [0u8; 16];
        for k in 0..16 {
            plain[k] = block[k] ^ prev[k];
        }
        out.extend_from_slice(&plain);
        prev.copy_from_slice(slice);
    }
    // Strip PKCS#7 padding if valid
    if let Some(&pad) = out.last() {
        let p = pad as usize;
        if (1..=16).contains(&p)
            && out.len() >= p
            && out[out.len() - p..].iter().all(|&b| b == pad)
        {
            out.truncate(out.len() - p);
        }
    }
    out
}

fn md5_hash(parts: &[&[u8]]) -> [u8; 16] {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn pad_pdf_password(pw: &str) -> [u8; 32] {
    let bytes = pw.as_bytes();
    let mut out = [0u8; 32];
    let take = bytes.len().min(32);
    out[..take].copy_from_slice(&bytes[..take]);
    if take < 32 {
        out[take..].copy_from_slice(&PDF_PW_PADDING[..32 - take]);
    }
    out
}

fn compute_r2_r4_file_key(
    pw: &str,
    o_val: &[u8],
    p_val: i32,
    id0: &[u8],
    r: i64,
    key_len: usize,
    encrypt_metadata: bool,
) -> Vec<u8> {
    let padded = pad_pdf_password(pw);
    let p_bytes = p_val.to_le_bytes();
    let meta_pad = [0xFFu8; 4];
    let mut digest = if r >= 4 && !encrypt_metadata {
        md5_hash(&[&padded, o_val, &p_bytes, id0, &meta_pad])
    } else {
        md5_hash(&[&padded, o_val, &p_bytes, id0])
    };
    if r >= 3 {
        for _ in 0..50 {
            digest = md5_hash(&[&digest[..key_len]]);
        }
    }
    digest[..key_len].to_vec()
}

fn verify_r2_r4_user_key(file_key: &[u8], u_val: &[u8], id0: &[u8], r: i64) -> bool {
    if r == 2 {
        if u_val.len() < 32 {
            return false;
        }
        let check = rc4_crypt(file_key, &PDF_PW_PADDING);
        check.as_slice() == &u_val[..32]
    } else {
        if u_val.len() < 16 {
            return false;
        }
        let mut buf = md5_hash(&[&PDF_PW_PADDING, id0]).to_vec();
        buf = rc4_crypt(file_key, &buf);
        for i in 1u8..=19 {
            let k: Vec<u8> = file_key.iter().map(|&b| b ^ i).collect();
            buf = rc4_crypt(&k, &buf);
        }
        buf[..16] == u_val[..16]
    }
}

impl PdfSecurity {
    fn object_key(&self, obj_num: u32, gen_num: u16, alg: CryptAlg) -> Vec<u8> {
        let ob = obj_num.to_le_bytes();
        let gb = gen_num.to_le_bytes();
        let digest = if alg == CryptAlg::Aes128 {
            md5_hash(&[&self.file_key, &ob[..3], &gb[..2], b"sAlT"])
        } else {
            md5_hash(&[&self.file_key, &ob[..3], &gb[..2]])
        };
        let len = (self.file_key.len() + 5).min(16);
        digest[..len].to_vec()
    }

    fn decrypt_bytes(&self, obj_num: u32, gen_num: u16, alg: CryptAlg, data: &[u8]) -> Vec<u8> {
        match alg {
            CryptAlg::None => data.to_vec(),
            CryptAlg::Rc4 => {
                let key = self.object_key(obj_num, gen_num, CryptAlg::Rc4);
                rc4_crypt(&key, data)
            }
            CryptAlg::Aes128 => {
                let key = self.object_key(obj_num, gen_num, CryptAlg::Aes128);
                aes128_cbc_decrypt(&key, data)
            }
        }
    }

    fn decrypt_obj(&self, obj_num: u32, gen_num: u16, obj: &mut PdfObj, is_metadata_stream: bool) {
        if self.encrypt_obj_num == Some(obj_num) {
            return;
        }
        match obj {
            PdfObj::Str(bytes) => {
                if self.string_alg != CryptAlg::None {
                    *bytes = self.decrypt_bytes(obj_num, gen_num, self.string_alg, bytes);
                }
            }
            PdfObj::Array(arr) => {
                for item in arr {
                    self.decrypt_obj(obj_num, gen_num, item, false);
                }
            }
            PdfObj::Dict(dict) => {
                for val in dict.values_mut() {
                    self.decrypt_obj(obj_num, gen_num, val, false);
                }
            }
            PdfObj::Stream { dict, data } => {
                let is_meta = is_metadata_stream
                    || dict.get("Type").and_then(PdfObj::as_name) == Some("Metadata");
                let is_xref = dict.get("Type").and_then(PdfObj::as_name) == Some("XRef");
                for val in dict.values_mut() {
                    self.decrypt_obj(obj_num, gen_num, val, false);
                }
                if !is_xref && !(is_meta && !self.encrypt_metadata) && self.stream_alg != CryptAlg::None
                {
                    *data = self.decrypt_bytes(obj_num, gen_num, self.stream_alg, data);
                }
            }
            _ => {}
        }
    }
}

// ============================================================================
// 5. PDF 文档解析器（XRef 表 / XRef 流 / ObjStm / Incremental /Prev）
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum XrefEntry {
    InUse { offset: usize },
    Compressed { objstm: u32, index: usize },
}

struct CachedObjStm {
    entries: Vec<(u32, usize)>,
    first: usize,
    data: Vec<u8>,
}

struct PdfDoc<'a> {
    bytes: &'a [u8],
    header_offset: usize,
    xref: HashMap<u32, XrefEntry>,
    trailer: HashMap<String, PdfObj>,
    security: Option<PdfSecurity>,
    objstm_cache: HashMap<u32, CachedObjStm>,
    resolving_objs: HashSet<u32>,
    loading_objstms: HashSet<u32>,
    total_decompressed: usize,
}

fn find_pdf_header(bytes: &[u8]) -> Option<usize> {
    let limit = bytes.len().min(1024);
    bytes[..limit].windows(5).position(|w| w == b"%PDF-")
}

fn find_last_startxref(bytes: &[u8]) -> Option<usize> {
    let tail_start = bytes.len().saturating_sub(65_536);
    let pos_in_slice = bytes[tail_start..]
        .windows(9)
        .rposition(|w| w == b"startxref")
        .map(|p| tail_start + p)
        .or_else(|| bytes.windows(9).rposition(|w| w == b"startxref"))?;
    let mut lex = PdfLexer::new(bytes, pos_in_slice + 9);
    let kw = lex.read_keyword();
    kw.parse::<usize>().ok()
}

fn read_be_uint(slice: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in slice {
        v = (v << 8) | b as u64;
    }
    v
}

impl<'a> PdfDoc<'a> {
    fn open(bytes: &'a [u8], password: Option<&str>) -> std::result::Result<Self, PdfImportError> {
        if bytes.len() > MAX_PDF_BYTES {
            return Err(PdfImportError::FileTooLarge {
                size: bytes.len(),
                max: MAX_PDF_BYTES,
            });
        }
        let header_offset = find_pdf_header(bytes).ok_or(PdfImportError::NotAPdf)?;
        let mut doc = Self {
            bytes,
            header_offset,
            xref: HashMap::new(),
            trailer: HashMap::new(),
            security: None,
            objstm_cache: HashMap::new(),
            resolving_objs: HashSet::new(),
            loading_objstms: HashSet::new(),
            total_decompressed: 0,
        };

        let startxref = find_last_startxref(bytes);
        let mut loaded_xref = false;
        if let Some(off) = startxref {
            loaded_xref = doc.load_xref_chain(off).is_ok() && !doc.xref.is_empty();
        }
        if !loaded_xref {
            doc.fallback_scan_objects()?;
        }

        // Set up encryption if /Encrypt is present in trailer
        if let Some(enc_ref) = doc.trailer.get("Encrypt").cloned() {
            let enc_obj_num = match enc_ref {
                PdfObj::Ref(n, _) => Some(n),
                _ => None,
            };
            let enc_obj = doc.resolve(&enc_ref, 0)?;
            let enc_dict = enc_obj
                .as_dict()
                .ok_or_else(|| PdfImportError::CorruptStructure("缺少加密字典".into()))?
                .clone();
            let sec = doc.init_security(&enc_dict, enc_obj_num, password)?;
            doc.security = Some(sec);
            // Clear any cached object streams that might have been read prior (none should be)
            doc.objstm_cache.clear();
        }

        Ok(doc)
    }

    fn load_xref_chain(&mut self, first_offset: usize) -> std::result::Result<(), PdfImportError> {
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        let mut freed: HashSet<u32> = HashSet::new();
        queue.push_back(first_offset);
        let mut steps = 0usize;

        while let Some(rel_off) = queue.pop_front() {
            if !visited.insert(rel_off) {
                continue;
            }
            steps += 1;
            if steps > MAX_XREF_CHAIN {
                return Err(PdfImportError::CorruptStructure("XRef 链过深或存在环路".into()));
            }
            let abs_off = self.header_offset.saturating_add(rel_off);
            if abs_off >= self.bytes.len() {
                continue;
            }
            let mut lex = PdfLexer::new(self.bytes, abs_off);
            lex.skip_ws_and_comments();
            if self.bytes[lex.pos..].starts_with(b"xref") {
                let trailer = self.parse_classic_xref(&mut lex, &mut freed)?;
                if let Some(xref_stm) = trailer.get("XRefStm").and_then(PdfObj::as_int)
                    && xref_stm >= 0
                {
                    queue.push_back(xref_stm as usize);
                }
                if let Some(prev) = trailer.get("Prev").and_then(PdfObj::as_int)
                    && prev >= 0
                {
                    queue.push_back(prev as usize);
                }
                for (k, v) in trailer {
                    self.trailer.entry(k).or_insert(v);
                }
            } else {
                // PDF 1.5+ Cross-Reference Stream indirect object
                let obj = self.parse_indirect_at(abs_off, false, 0, None)?;
                if let PdfObj::Stream { dict, data } = obj {
                    if dict.get("Type").and_then(PdfObj::as_name) != Some("XRef") {
                        return Err(PdfImportError::CorruptStructure("无效的 XRef 流对象".into()));
                    }
                    let decoded = self.decode_stream_bytes(&dict, &data, 0)?;
                    self.parse_xref_stream(&dict, &decoded, &mut freed)?;
                    if let Some(prev) = dict.get("Prev").and_then(PdfObj::as_int)
                        && prev >= 0
                    {
                        queue.push_back(prev as usize);
                    }
                    for (k, v) in dict {
                        self.trailer.entry(k).or_insert(v);
                    }
                }
            }
        }
        Ok(())
    }

    fn parse_classic_xref(
        &mut self,
        lex: &mut PdfLexer<'a>,
        freed: &mut HashSet<u32>,
    ) -> std::result::Result<HashMap<String, PdfObj>, PdfImportError> {
        let kw = lex.read_keyword();
        if kw != "xref" {
            return Err(PdfImportError::CorruptStructure("期望 xref 关键字".into()));
        }
        loop {
            lex.skip_ws_and_comments();
            if lex.pos >= lex.data.len() {
                break;
            }
            if lex.data[lex.pos..].starts_with(b"trailer") {
                let _ = lex.read_keyword();
                let obj = lex
                    .parse_obj(0)
                    .ok_or_else(|| PdfImportError::CorruptStructure("缺少 trailer 字典".into()))?;
                let dict = obj
                    .as_dict()
                    .ok_or_else(|| PdfImportError::CorruptStructure("trailer 不是字典".into()))?
                    .clone();
                return Ok(dict);
            }
            let first_s = lex.read_keyword();
            let count_s = lex.read_keyword();
            let Ok(first) = first_s.parse::<u32>() else {
                break;
            };
            let Ok(count) = count_s.parse::<u32>() else {
                break;
            };
            if (count as usize) > MAX_PDF_OBJECTS {
                return Err(PdfImportError::CorruptStructure("xref 表对象数量超限".into()));
            }
            for idx in 0..count {
                let off_s = lex.read_keyword();
                let gen_s = lex.read_keyword();
                let flag = lex.read_keyword();
                let obj_num = first.saturating_add(idx);
                if flag == "f" {
                    if !self.xref.contains_key(&obj_num) {
                        freed.insert(obj_num);
                    }
                } else if flag == "n"
                    && !freed.contains(&obj_num)
                    && let (Ok(off), Ok(_)) = (off_s.parse::<usize>(), gen_s.parse::<u16>())
                {
                    self.xref
                        .entry(obj_num)
                        .or_insert(XrefEntry::InUse { offset: off });
                }
            }
        }
        Err(PdfImportError::CorruptStructure("xref 缺少 trailer".into()))
    }

    fn parse_xref_stream(
        &mut self,
        dict: &HashMap<String, PdfObj>,
        decoded: &[u8],
        freed: &mut HashSet<u32>,
    ) -> std::result::Result<(), PdfImportError> {
        let size = dict
            .get("Size")
            .and_then(PdfObj::as_int)
            .unwrap_or(0)
            .max(0) as u32;
        let w_arr = dict
            .get("W")
            .and_then(PdfObj::as_array)
            .ok_or_else(|| PdfImportError::CorruptStructure("XRef 流缺少 /W".into()))?;
        if w_arr.len() < 3 {
            return Err(PdfImportError::CorruptStructure("XRef /W 长度不足".into()));
        }
        let w0 = w_arr[0].as_int().unwrap_or(0).clamp(0, 8) as usize;
        let w1 = w_arr[1].as_int().unwrap_or(0).clamp(0, 8) as usize;
        let w2 = w_arr[2].as_int().unwrap_or(0).clamp(0, 8) as usize;
        let row_len = w0 + w1 + w2;
        if row_len == 0 {
            return Err(PdfImportError::CorruptStructure("XRef /W 全为 0".into()));
        }

        let mut ranges: Vec<(u32, u32)> = Vec::new();
        if let Some(index_arr) = dict.get("Index").and_then(PdfObj::as_array) {
            for pair in index_arr.chunks_exact(2) {
                let start = pair[0].as_int().unwrap_or(0).max(0) as u32;
                let count = pair[1].as_int().unwrap_or(0).max(0) as u32;
                ranges.push((start, count));
            }
        } else {
            ranges.push((0, size));
        }

        let mut cursor = 0usize;
        let mut total_entries = 0usize;
        for (start, count) in ranges {
            for i in 0..count {
                total_entries += 1;
                if total_entries > MAX_PDF_OBJECTS || cursor + row_len > decoded.len() {
                    break;
                }
                let f0 = if w0 == 0 {
                    1
                } else {
                    read_be_uint(&decoded[cursor..cursor + w0])
                };
                let f1 = if w1 == 0 {
                    0
                } else {
                    read_be_uint(&decoded[cursor + w0..cursor + w0 + w1])
                };
                let f2 = if w2 == 0 {
                    0
                } else {
                    read_be_uint(&decoded[cursor + w0 + w1..cursor + row_len])
                };
                cursor += row_len;
                let obj_num = start.saturating_add(i);
                match f0 {
                    0 => {
                        if !self.xref.contains_key(&obj_num) {
                            freed.insert(obj_num);
                        }
                    }
                    1 if !freed.contains(&obj_num) => {
                        let _ = f2;
                        self.xref.entry(obj_num).or_insert(XrefEntry::InUse {
                            offset: f1 as usize,
                        });
                    }
                    2 if !freed.contains(&obj_num) => {
                        self.xref.entry(obj_num).or_insert(XrefEntry::Compressed {
                            objstm: f1 as u32,
                            index: f2 as usize,
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn fallback_scan_objects(&mut self) -> std::result::Result<(), PdfImportError> {
        let mut i = self.header_offset;
        while i < self.bytes.len() {
            if self.bytes[i].is_ascii_digit() {
                let line_start = i == 0 || matches!(self.bytes[i - 1], b'\n' | b'\r' | b' ');
                if line_start {
                    let mut lex = PdfLexer::new(self.bytes, i);
                    let k1 = lex.read_keyword();
                    let k2 = lex.read_keyword();
                    let k3 = lex.read_keyword();
                    if k3 == "obj"
                        && let (Ok(num), Ok(_)) = (k1.parse::<u32>(), k2.parse::<u16>())
                    {
                        self.xref.insert(
                            num,
                            XrefEntry::InUse {
                                offset: i.saturating_sub(self.header_offset),
                            },
                        );
                        i = lex.pos;
                        continue;
                    }
                }
            }
            if self.bytes[i..].starts_with(b"trailer") {
                let mut lex = PdfLexer::new(self.bytes, i + 7);
                if let Some(PdfObj::Dict(d)) = lex.parse_obj(0) {
                    for (k, v) in d {
                        self.trailer.entry(k).or_insert(v);
                    }
                }
            }
            i += 1;
        }
        if self.xref.is_empty() {
            return Err(PdfImportError::CorruptStructure("未找到任何有效 PDF 对象".into()));
        }
        Ok(())
    }

    fn init_security(
        &mut self,
        enc: &HashMap<String, PdfObj>,
        enc_obj_num: Option<u32>,
        password: Option<&str>,
    ) -> std::result::Result<PdfSecurity, PdfImportError> {
        let filter = enc
            .get("Filter")
            .and_then(PdfObj::as_name)
            .unwrap_or("Standard");
        if filter != "Standard" {
            return Err(PdfImportError::UnsupportedEncryption(format!(
                "非 Standard 加密处理器（/{filter}）"
            )));
        }
        let v = enc.get("V").and_then(PdfObj::as_int).unwrap_or(0);
        let r = enc.get("R").and_then(PdfObj::as_int).unwrap_or(2);
        if !(1..=4).contains(&v) || !(2..=4).contains(&r) {
            return Err(PdfImportError::UnsupportedEncryption(format!(
                "加密版本 V={v} R={r}（当前支持 Standard R2–R4）"
            )));
        }
        let o_val = enc
            .get("O")
            .and_then(PdfObj::as_bytes)
            .ok_or_else(|| PdfImportError::CorruptStructure("加密字典缺少 /O".into()))?;
        let u_val = enc
            .get("U")
            .and_then(PdfObj::as_bytes)
            .ok_or_else(|| PdfImportError::CorruptStructure("加密字典缺少 /U".into()))?;
        let p_val = enc.get("P").and_then(PdfObj::as_int).unwrap_or(0) as i32;
        let encrypt_metadata = enc
            .get("EncryptMetadata")
            .and_then(PdfObj::as_bool)
            .unwrap_or(true);

        let mut length_bits = enc
            .get("Length")
            .and_then(PdfObj::as_int)
            .unwrap_or(if v == 1 { 40 } else { 128 });
        let mut stream_alg = CryptAlg::Rc4;
        let mut string_alg = CryptAlg::Rc4;

        if v == 4 {
            let resolve_cf = |name: &str| -> (CryptAlg, Option<i64>) {
                if name == "Identity" {
                    return (CryptAlg::None, None);
                }
                let Some(cf_map) = enc.get("CF").and_then(PdfObj::as_dict) else {
                    return (CryptAlg::Rc4, None);
                };
                let Some(entry) = cf_map.get(name).and_then(PdfObj::as_dict) else {
                    return (CryptAlg::Rc4, None);
                };
                let cfm = entry.get("CFM").and_then(PdfObj::as_name).unwrap_or("V2");
                let len = entry.get("Length").and_then(PdfObj::as_int);
                let alg = match cfm {
                    "None" => CryptAlg::None,
                    "AESV2" => CryptAlg::Aes128,
                    _ => CryptAlg::Rc4,
                };
                (alg, len)
            };
            let stm_f = enc
                .get("StmF")
                .and_then(PdfObj::as_name)
                .unwrap_or("Identity");
            let str_f = enc
                .get("StrF")
                .and_then(PdfObj::as_name)
                .unwrap_or("Identity");
            let (sa, sl) = resolve_cf(stm_f);
            let (ta, tl) = resolve_cf(str_f);
            stream_alg = sa;
            string_alg = ta;
            if let Some(l) = sl.or(tl) {
                length_bits = if l <= 32 { l * 8 } else { l };
            }
        }
        let key_len = ((length_bits / 8) as usize).clamp(5, 16);

        let id0 = match self.trailer.get("ID").cloned() {
            Some(id_obj) => {
                let resolved = self.resolve(&id_obj, 0).unwrap_or(id_obj);
                resolved
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(PdfObj::as_bytes)
                    .map(|b| b.to_vec())
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };

        let try_pw = |pw: &str| -> Option<Vec<u8>> {
            let key = compute_r2_r4_file_key(pw, o_val, p_val, &id0, r, key_len, encrypt_metadata);
            if verify_r2_r4_user_key(&key, u_val, &id0, r) {
                Some(key)
            } else {
                None
            }
        };

        let file_key = match password {
            None => match try_pw("") {
                Some(k) => k,
                None => return Err(PdfImportError::PasswordRequired),
            },
            Some(pw) => match try_pw(pw) {
                Some(k) => k,
                None => return Err(PdfImportError::WrongPassword),
            },
        };

        Ok(PdfSecurity {
            file_key,
            stream_alg,
            string_alg,
            encrypt_metadata,
            encrypt_obj_num: enc_obj_num,
        })
    }

    fn parse_indirect_at(
        &mut self,
        abs_offset: usize,
        decrypt: bool,
        depth: usize,
        caller_obj_num: Option<u32>,
    ) -> std::result::Result<PdfObj, PdfImportError> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return Err(PdfImportError::CorruptStructure("间接对象解析层级过深".into()));
        }
        let mut lex = PdfLexer::new(self.bytes, abs_offset);
        let obj_num_s = lex.read_keyword();
        let gen_s = lex.read_keyword();
        let kw = lex.read_keyword();
        if kw != "obj" {
            return Err(PdfImportError::CorruptStructure(format!(
                "偏移 {abs_offset} 处期望 obj，实际为 {kw:?}"
            )));
        }
        let obj_num = obj_num_s.parse::<u32>().unwrap_or(0);
        let gen_num = gen_s.parse::<u16>().unwrap_or(0);
        let extra_guard = if obj_num != 0 && caller_obj_num != Some(obj_num) {
            if !self.resolving_objs.insert(obj_num) {
                return Err(PdfImportError::CorruptStructure("检测到循环间接对象引用".into()));
            }
            Some(obj_num)
        } else {
            None
        };

        let result = (|| -> std::result::Result<PdfObj, PdfImportError> {
            let mut obj = lex.parse_obj(0).unwrap_or(PdfObj::Null);

            // Check for stream following a Dict
            if let PdfObj::Dict(dict) = obj {
                let next_kw = lex.read_keyword();
                if next_kw == "stream" {
                    // Skip single EOL (\r\n or \n) right after "stream"
                    let mut s_start = lex.pos;
                    if self.bytes.get(s_start) == Some(&b'\r') {
                        s_start += 1;
                        if self.bytes.get(s_start) == Some(&b'\n') {
                            s_start += 1;
                        }
                    } else if self.bytes.get(s_start) == Some(&b'\n') {
                        s_start += 1;
                    }
                    let explicit_len = match dict.get("Length").cloned() {
                        Some(PdfObj::Int(n)) if n >= 0 => Some(n as usize),
                        // A damaged or cyclic length is recoverable: look for `endstream` below.
                        Some(PdfObj::Ref(ln, lg)) => self
                            .get_object_inner(ln, lg, depth + 1)
                            .ok()
                            .and_then(|o| o.as_int())
                            .filter(|&n| n >= 0)
                            .map(|n| n as usize),
                        _ => None,
                    };
                    let s_end = if let Some(len) = explicit_len
                        && s_start.saturating_add(len) <= self.bytes.len()
                    {
                        s_start + len
                    } else if let Some(rel) = self.bytes[s_start..]
                        .windows(9)
                        .position(|w| w == b"endstream")
                    {
                        let mut end = s_start + rel;
                        if end > s_start && self.bytes[end - 1] == b'\n' {
                            end -= 1;
                        }
                        if end > s_start && self.bytes[end - 1] == b'\r' {
                            end -= 1;
                        }
                        end
                    } else {
                        s_start
                    };
                    obj = PdfObj::Stream {
                        dict,
                        data: self.bytes[s_start..s_end].to_vec(),
                    };
                } else {
                    obj = PdfObj::Dict(dict);
                }
            }

            if decrypt && let Some(sec) = &self.security {
                sec.decrypt_obj(obj_num, gen_num, &mut obj, false);
            }
            Ok(obj)
        })();

        if let Some(g) = extra_guard {
            self.resolving_objs.remove(&g);
        }
        result
    }

    fn load_objstm(&mut self, objstm_num: u32, depth: usize) -> std::result::Result<(), PdfImportError> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return Err(PdfImportError::CorruptStructure("ObjStm 解析层级过深".into()));
        }
        if self.objstm_cache.contains_key(&objstm_num) {
            return Ok(());
        }
        if !self.loading_objstms.insert(objstm_num) {
            return Err(PdfImportError::CorruptStructure("检测到循环 ObjStm 引用".into()));
        }
        let res = (|| -> std::result::Result<(), PdfImportError> {
            let obj = self.get_object_inner(objstm_num, 0, depth + 1)?;
            let PdfObj::Stream { dict, data } = obj else {
                return Err(PdfImportError::CorruptStructure("ObjStm 不是流对象".into()));
            };
            let n = dict.get("N").and_then(PdfObj::as_int).unwrap_or(0).max(0) as usize;
            let first = dict
                .get("First")
                .and_then(PdfObj::as_int)
                .unwrap_or(0)
                .max(0) as usize;
            let decoded = self.decode_stream_bytes(&dict, &data, depth + 1)?;
            if first > decoded.len() {
                return Err(PdfImportError::CorruptStructure("ObjStm /First 越界".into()));
            }
            let mut lex = PdfLexer::new(&decoded[..first], 0);
            let mut entries = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                let num_s = lex.read_keyword();
                let off_s = lex.read_keyword();
                if let (Ok(num), Ok(off)) = (num_s.parse::<u32>(), off_s.parse::<usize>()) {
                    entries.push((num, off));
                } else {
                    break;
                }
            }
            self.objstm_cache.insert(
                objstm_num,
                CachedObjStm {
                    entries,
                    first,
                    data: decoded,
                },
            );
            Ok(())
        })();
        self.loading_objstms.remove(&objstm_num);
        res
    }

    fn get_object_inner(
        &mut self,
        obj_num: u32,
        _gen_num: u16,
        depth: usize,
    ) -> std::result::Result<PdfObj, PdfImportError> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return Err(PdfImportError::CorruptStructure("间接对象引用层级过深".into()));
        }
        let Some(&entry) = self.xref.get(&obj_num) else {
            return Ok(PdfObj::Null);
        };
        if !self.resolving_objs.insert(obj_num) {
            return Err(PdfImportError::CorruptStructure("检测到循环间接对象引用".into()));
        }
        let res = match entry {
            XrefEntry::InUse { offset } => {
                let abs = self.header_offset.saturating_add(offset);
                if abs >= self.bytes.len() {
                    Ok(PdfObj::Null)
                } else {
                    self.parse_indirect_at(abs, true, depth, Some(obj_num))
                }
            }
            XrefEntry::Compressed { objstm, index } => (|| -> std::result::Result<PdfObj, PdfImportError> {
                self.load_objstm(objstm, depth)?;
                let Some(stm) = self.objstm_cache.get(&objstm) else {
                    return Ok(PdfObj::Null);
                };
                let rel = stm
                    .entries
                    .get(index)
                    .filter(|(n, _)| *n == obj_num)
                    .or_else(|| stm.entries.iter().find(|(n, _)| *n == obj_num))
                    .map(|(_, off)| *off);
                let Some(rel_off) = rel else {
                    return Ok(PdfObj::Null);
                };
                let pos = stm.first.saturating_add(rel_off);
                if pos >= stm.data.len() {
                    return Ok(PdfObj::Null);
                }
                let mut lex = PdfLexer::new(&stm.data, pos);
                Ok(lex.parse_obj(0).unwrap_or(PdfObj::Null))
            })(),
        };
        self.resolving_objs.remove(&obj_num);
        res
    }

    fn resolve(
        &mut self,
        obj: &PdfObj,
        depth: usize,
    ) -> std::result::Result<PdfObj, PdfImportError> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return Err(PdfImportError::CorruptStructure("对象解析递归超限".into()));
        }
        match obj {
            PdfObj::Ref(n, g) => {
                let target = self.get_object_inner(*n, *g, depth + 1)?;
                if matches!(target, PdfObj::Ref(_, _)) {
                    self.resolve(&target, depth + 1)
                } else {
                    Ok(target)
                }
            }
            other => Ok(other.clone()),
        }
    }

    fn decode_stream_bytes(
        &mut self,
        dict: &HashMap<String, PdfObj>,
        raw: &[u8],
        depth: usize,
    ) -> std::result::Result<Vec<u8>, PdfImportError> {
        if depth > MAX_OBJECT_PARSE_DEPTH {
            return Err(PdfImportError::CorruptStructure("流过滤参数递归层级过深".into()));
        }
        let filters: Vec<String> = match dict.get("Filter").cloned() {
            None => Vec::new(),
            Some(f) => {
                let resolved = self.resolve(&f, depth + 1)?;
                match resolved {
                    PdfObj::Name(n) => vec![n],
                    PdfObj::Array(arr) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            if let PdfObj::Name(n) = self.resolve(&item, depth + 2)? {
                                out.push(n);
                            }
                        }
                        out
                    }
                    _ => Vec::new(),
                }
            }
        };

        let parms_list: Vec<Option<HashMap<String, PdfObj>>> =
            match dict.get("DecodeParms").cloned() {
                None => Vec::new(),
                Some(p) => {
                    let resolved = self.resolve(&p, depth + 1)?;
                    match resolved {
                        PdfObj::Dict(d) => vec![Some(d)],
                        PdfObj::Array(arr) => {
                            let mut out = Vec::with_capacity(arr.len());
                            for item in arr {
                                let r = self.resolve(&item, depth + 2)?;
                                out.push(r.as_dict().cloned());
                            }
                            out
                        }
                        _ => Vec::new(),
                    }
                }
            };

        let mut buf = raw.to_vec();
        if filters.is_empty() {
            self.total_decompressed = self.total_decompressed.saturating_add(buf.len());
            if self.total_decompressed > MAX_TOTAL_DECOMPRESSED_BYTES {
                return Err(PdfImportError::CorruptStructure("PDF 累计解压体积超过安全上限".into()));
            }
            return Ok(buf);
        }
        for (idx, flt) in filters.iter().enumerate() {
            let parms = parms_list.get(idx).and_then(|p| p.as_ref());
            buf = match flt.as_str() {
                "FlateDecode" | "Fl" => {
                    let inflated = decode_flate(&buf)?;
                    if let Some(p) = parms {
                        let pred = p.get("Predictor").and_then(PdfObj::as_int).unwrap_or(1);
                        let colors = p.get("Colors").and_then(PdfObj::as_int).unwrap_or(1).max(1) as usize;
                        let bpc = p
                            .get("BitsPerComponent")
                            .and_then(PdfObj::as_int)
                            .unwrap_or(8)
                            .max(1) as usize;
                        let cols = p.get("Columns").and_then(PdfObj::as_int).unwrap_or(1).max(1) as usize;
                        apply_predictor(&inflated, pred, colors, bpc, cols)?
                    } else {
                        inflated
                    }
                }
                "ASCIIHexDecode" | "AHx" => decode_ascii_hex(&buf),
                "ASCII85Decode" | "A85" => decode_ascii85(&buf)?,
                "RunLengthDecode" | "RL" => decode_run_length(&buf)?,
                "LZWDecode" | "LZW" => {
                    let ec = parms
                        .and_then(|p| p.get("EarlyChange"))
                        .and_then(PdfObj::as_int)
                        .unwrap_or(1);
                    let decoded = decode_lzw(&buf, ec)?;
                    if let Some(p) = parms {
                        let pred = p.get("Predictor").and_then(PdfObj::as_int).unwrap_or(1);
                        let colors = p.get("Colors").and_then(PdfObj::as_int).unwrap_or(1).max(1) as usize;
                        let bpc = p
                            .get("BitsPerComponent")
                            .and_then(PdfObj::as_int)
                            .unwrap_or(8)
                            .max(1) as usize;
                        let cols = p.get("Columns").and_then(PdfObj::as_int).unwrap_or(1).max(1) as usize;
                        apply_predictor(&decoded, pred, colors, bpc, cols)?
                    } else {
                        decoded
                    }
                }
                "CCITTFaxDecode" | "CCF" => fax_decode::group4(&buf, dict, parms)?,
                "DCTDecode" | "DCT" | "JPXDecode" => {
                    // Image compressed payloads stay untouched here.
                    self.total_decompressed = self.total_decompressed.saturating_add(buf.len());
                    if self.total_decompressed > MAX_TOTAL_DECOMPRESSED_BYTES {
                        return Err(PdfImportError::CorruptStructure("PDF 累计解压体积超过安全上限".into()));
                    }
                    return Ok(buf);
                }
                _ => {
                    self.total_decompressed = self.total_decompressed.saturating_add(buf.len());
                    if self.total_decompressed > MAX_TOTAL_DECOMPRESSED_BYTES {
                        return Err(PdfImportError::CorruptStructure("PDF 累计解压体积超过安全上限".into()));
                    }
                    return Ok(buf);
                }
            };
            self.total_decompressed = self.total_decompressed.saturating_add(buf.len());
            if self.total_decompressed > MAX_TOTAL_DECOMPRESSED_BYTES {
                return Err(PdfImportError::CorruptStructure("PDF 累计解压体积超过安全上限".into()));
            }
        }
        Ok(buf)
    }

    fn collect_pages(&mut self) -> std::result::Result<Vec<PageRef>, PdfImportError> {
        let root_ref = self
            .trailer
            .get("Root")
            .cloned()
            .ok_or_else(|| PdfImportError::CorruptStructure("缺少 /Root 目录对象".into()))?;
        let root = self.resolve(&root_ref, 0)?;
        let pages_ref = root
            .as_dict()
            .and_then(|d| d.get("Pages"))
            .cloned()
            .ok_or_else(|| PdfImportError::CorruptStructure("缺少 /Pages 页面树".into()))?;

        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let inherited = InheritedPageProps {
            media_box: [0.0, 0.0, 595.0, 842.0],
            crop_box: None,
            rotate: 0,
            resources: HashMap::new(),
        };
        self.walk_page_tree(&pages_ref, &inherited, 0, &mut visited, &mut out)?;
        Ok(out)
    }

    fn walk_page_tree(
        &mut self,
        node_ref: &PdfObj,
        inherited: &InheritedPageProps,
        depth: usize,
        visited: &mut HashSet<u32>,
        out: &mut Vec<PageRef>,
    ) -> std::result::Result<(), PdfImportError> {
        if depth > MAX_PAGE_TREE_DEPTH || out.len() >= MAX_INDEXED_PAGES {
            return Err(PdfImportError::CorruptStructure(format!(
                "页面层级过深或页数超过 {MAX_INDEXED_PAGES}，请拆分文档后再导入"
            )));
        }
        if let PdfObj::Ref(n, _) = node_ref
            && !visited.insert(*n)
        {
            return Ok(());
        }
        let node = self.resolve(node_ref, 0)?;
        let Some(dict) = node.as_dict().cloned() else {
            return Ok(());
        };

        let mut props = inherited.clone();
        if let Some(mb) = self.read_rect_field(&dict, "MediaBox") {
            props.media_box = mb;
        }
        if let Some(cb) = self.read_rect_field(&dict, "CropBox") {
            props.crop_box = Some(cb);
        }
        if let Some(rot) = dict.get("Rotate").and_then(PdfObj::as_int) {
            props.rotate = ((rot % 360) + 360) % 360;
        }
        if let Some(res_obj) = dict.get("Resources").cloned()
            && let Ok(res_resolved) = self.resolve(&res_obj, 0)
            && let Some(res_dict) = res_resolved.as_dict()
        {
            props.resources = merge_resource_dicts(&props.resources, res_dict);
        }

        let typ = dict.get("Type").and_then(PdfObj::as_name).unwrap_or("");
        if typ == "Pages" || dict.contains_key("Kids") {
            if let Some(kids_obj) = dict.get("Kids").cloned() {
                let kids_resolved = self.resolve(&kids_obj, 0)?;
                if let Some(kids) = kids_resolved.as_array() {
                    for kid in kids {
                        self.walk_page_tree(kid, &props, depth + 1, visited, out)?;
                    }
                }
            }
        } else if typ == "Page" || dict.contains_key("Contents") {
            out.push(PageRef {
                dict,
                props,
            });
        }
        Ok(())
    }

    fn read_rect_field(&mut self, dict: &HashMap<String, PdfObj>, key: &str) -> Option<[f64; 4]> {
        let obj = dict.get(key)?;
        let resolved = self.resolve(obj, 0).ok()?;
        let arr = resolved.as_array()?;
        if arr.len() < 4 {
            return None;
        }
        Some([
            arr[0].as_f64()?,
            arr[1].as_f64()?,
            arr[2].as_f64()?,
            arr[3].as_f64()?,
        ])
    }
}

#[derive(Clone)]
struct InheritedPageProps {
    media_box: [f64; 4],
    crop_box: Option<[f64; 4]>,
    rotate: i64,
    resources: HashMap<String, PdfObj>,
}

struct PageRef {
    dict: HashMap<String, PdfObj>,
    props: InheritedPageProps,
}

fn merge_resource_dicts(
    parent: &HashMap<String, PdfObj>,
    child: &HashMap<String, PdfObj>,
) -> HashMap<String, PdfObj> {
    let mut out = parent.clone();
    for (k, v) in child {
        out.insert(k.clone(), v.clone());
    }
    out
}

// ============================================================================
// 6. 字体与 CMap 解码器（/ToUnicode、TrueType cmap、Standard/WinAnsi/MacRoman/GBK）
// ============================================================================

/// Decode a CMap target, or `None` when it is implausibly long or the font's text budget is spent.
fn cmap_target(bytes: &[u8], used: &mut usize) -> Option<String> {
    if bytes.len() > MAX_CMAP_TARGET_BYTES || used.saturating_add(bytes.len()) > MAX_CMAP_TEXT_BYTES {
        return None;
    }
    *used += bytes.len();
    Some(decode_utf16be_bytes(bytes))
}

#[cfg(test)]
#[derive(Debug)]
struct CmapCopyProbe;

#[cfg(test)]
impl Clone for CmapCopyProbe {
    fn clone(&self) -> Self {
        crate::capacity::expansion_cost::add("pdf.map_copies", 1);
        Self
    }
}

#[derive(Clone, Debug)]
struct ToUnicodeCMap {
    #[cfg(test)]
    _copies: CmapCopyProbe,
    two_byte_only: bool,
    /// Codespace ranges: (byte_len, lo_code, hi_code)
    codespaces: Vec<(usize, u32, u32)>,
    /// Map `(byte_len, code)` -> Unicode string
    map: HashMap<(usize, u32), String>,
}

impl ToUnicodeCMap {
    fn parse(bytes: &[u8], ctl: &SplitControl) -> std::result::Result<Self, PdfImportError> {
        let mut codespaces = Vec::new();
        let mut map = HashMap::new();
        let mut lex = PdfLexer::new(bytes, 0);
        let mut tokens: Vec<CMapTok> = Vec::new();
        let mut lex_steps = 0usize;

        while let Some(b) = lex.peek() {
            lex_steps += 1;
            if lex_steps.is_multiple_of(4096) && ctl.is_cancelled() {
                return Err(PdfImportError::Cancelled);
            }
            match b {
                b'<' => {
                    if lex.data.get(lex.pos + 1) == Some(&b'<') {
                        let _ = lex.parse_obj(0);
                    } else {
                        tokens.push(CMapTok::Hex(lex.read_hex_string()));
                    }
                }
                b'[' => {
                    lex.pos += 1;
                    let mut arr = Vec::new();
                    while let Some(nb) = lex.peek() {
                        if nb == b']' {
                            lex.pos += 1;
                            break;
                        }
                        if nb == b'<' {
                            arr.push(lex.read_hex_string());
                        } else {
                            let _ = lex.read_keyword();
                        }
                    }
                    tokens.push(CMapTok::HexArray(arr));
                }
                b'(' => {
                    let _ = lex.read_literal_string();
                }
                b'/' => {
                    let _ = lex.read_name();
                }
                b']' | b'>' | b')' => {
                    lex.pos += 1;
                }
                _ => {
                    let kw = lex.read_keyword();
                    if kw.is_empty() {
                        lex.pos += 1;
                    } else {
                        tokens.push(CMapTok::Kw(kw));
                    }
                }
            }
        }

        let mut i = 0usize;
        let mut processed_entries = 0usize;
        let mut text_bytes = 0usize;
        while i < tokens.len() && processed_entries < MAX_FONT_MAP_ENTRIES {
            if let CMapTok::Kw(kw) = &tokens[i] {
                match kw.as_str() {
                    "begincodespacerange" => {
                        i += 1;
                        while i + 1 < tokens.len() {
                            if matches!(&tokens[i], CMapTok::Kw(k) if k == "endcodespacerange") {
                                break;
                            }
                            if let (CMapTok::Hex(lo), CMapTok::Hex(hi)) = (&tokens[i], &tokens[i + 1])
                                && !lo.is_empty()
                                && lo.len() == hi.len()
                                && lo.len() <= 4
                            {
                                if codespaces.len() < 4_096 {
                                    codespaces.push((
                                        lo.len(),
                                        read_be_uint(lo) as u32,
                                        read_be_uint(hi) as u32,
                                    ));
                                }
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                    }
                    "beginbfchar" => {
                        i += 1;
                        while i + 1 < tokens.len() && processed_entries < MAX_FONT_MAP_ENTRIES {
                            if matches!(&tokens[i], CMapTok::Kw(k) if k == "endbfchar") {
                                break;
                            }
                            if processed_entries.is_multiple_of(1024) && ctl.is_cancelled() {
                                return Err(PdfImportError::Cancelled);
                            }
                            if let (CMapTok::Hex(src), CMapTok::Hex(dst)) = (&tokens[i], &tokens[i + 1])
                                && !src.is_empty()
                                && src.len() <= 4
                            {
                                let code = read_be_uint(src) as u32;
                                if let Some(text) = cmap_target(dst, &mut text_bytes) {
                                    map.insert((src.len(), code), text);
                                }
                                processed_entries += 1;
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                    }
                    "beginbfrange" => {
                        i += 1;
                        while i + 2 < tokens.len() && processed_entries < MAX_FONT_MAP_ENTRIES {
                            if matches!(&tokens[i], CMapTok::Kw(k) if k == "endbfrange") {
                                break;
                            }
                            if let (CMapTok::Hex(lo_b), CMapTok::Hex(hi_b)) =
                                (&tokens[i], &tokens[i + 1])
                                && !lo_b.is_empty()
                                && lo_b.len() == hi_b.len()
                                && lo_b.len() <= 4
                            {
                                let len = lo_b.len();
                                let lo = read_be_uint(lo_b) as u32;
                                let hi = read_be_uint(hi_b) as u32;
                                if hi < lo {
                                    i += 3;
                                    continue;
                                }
                                let budget = MAX_FONT_MAP_ENTRIES.saturating_sub(processed_entries);
                                let span = hi.saturating_sub(lo).min(MAX_BF_RANGE_SPAN);
                                let max_steps = (span as usize).saturating_add(1).min(budget);
                                match &tokens[i + 2] {
                                    CMapTok::Hex(dst_start) => {
                                        let mut dst_buf = dst_start.clone();
                                        for step in 0..max_steps {
                                            if step.is_multiple_of(1024) && ctl.is_cancelled() {
                                                return Err(PdfImportError::Cancelled);
                                            }
                                            let Some(code) = lo.checked_add(step as u32) else {
                                                break;
                                            };
                                            let Some(text) = cmap_target(&dst_buf, &mut text_bytes)
                                            else {
                                                break;
                                            };
                                            map.insert((len, code), text);
                                            processed_entries += 1;
                                            increment_be_bytes(&mut dst_buf);
                                        }
                                        i += 3;
                                    }
                                    CMapTok::HexArray(arr) => {
                                        for (step, dst_bytes) in
                                            arr.iter().enumerate().take(max_steps)
                                        {
                                            if step.is_multiple_of(1024) && ctl.is_cancelled() {
                                                return Err(PdfImportError::Cancelled);
                                            }
                                            let Some(code) = lo.checked_add(step as u32) else {
                                                break;
                                            };
                                            if let Some(text) = cmap_target(dst_bytes, &mut text_bytes) {
                                                map.insert((len, code), text);
                                            }
                                            processed_entries += 1;
                                        }
                                        i += 3;
                                    }
                                    _ => i += 1,
                                }
                            } else {
                                i += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }

        let has_2byte = codespaces.iter().any(|&(l, _, _)| l == 2)
            || map.keys().any(|&(l, _)| {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("pdf.map_keys", 1);
                l == 2
            });
        let has_1byte = codespaces.iter().any(|&(l, _, _)| l == 1)
            || map.keys().any(|&(l, _)| {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("pdf.map_keys", 1);
                l == 1
            });

        Ok(Self {
            two_byte_only: has_2byte && !has_1byte,
            #[cfg(test)]
            _copies: CmapCopyProbe,
            codespaces,
            map,
        })
    }

    fn decode_with_codes(&self, raw: &[u8]) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < raw.len() {
            let mut matched = None;
            // UTF-16 的代理对以四字节作为一个源代码，不能提前按两个 CID 回退。
            let mut unmapped = None;
            for len in 1..=4 {
                if i + len > raw.len() {
                    continue;
                }
                let code = read_be_uint(&raw[i..i + len]) as u32;
                let in_cs = self.codespaces.is_empty()
                    || self
                        .codespaces
                        .iter()
                        .any(|&(cl, lo, hi)| cl == len && code >= lo && code <= hi);
                if !in_cs {
                    continue;
                }
                if let Some(s) = self.map.get(&(len, code)) {
                    matched = Some((len, code, s.clone()));
                    break;
                }
                if !self.codespaces.is_empty() || (len == 2 && self.two_byte_only) {
                    unmapped.get_or_insert((len, code));
                }
            }
            if let Some((len, code, s)) = matched {
                out.push((code, s));
                i += len;
            } else if let Some((len, code)) = unmapped.filter(|(len, _)| *len > 1) {
                let s = if len == 2 && self.two_byte_only {
                    char::from_u32(code).unwrap_or(' ').to_string()
                } else {
                    String::new()
                };
                out.push((code, s));
                i += len;
            } else {
                let b = raw[i];
                let ch = if (0x20..=0x7E).contains(&b) {
                    (b as char).to_string()
                } else {
                    String::new()
                };
                out.push((b as u32, ch));
                i += 1;
            }
        }
        out
    }
}

enum CMapTok {
    Kw(String),
    Hex(Vec<u8>),
    HexArray(Vec<Vec<u8>>),
}

fn increment_be_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut().rev() {
        let (next, carry) = b.overflowing_add(1);
        *b = next;
        if !carry {
            break;
        }
    }
}

fn decode_utf16be_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.len() == 1 {
        return char::from_u32(bytes[0] as u32)
            .map(|c| c.to_string())
            .unwrap_or_default();
    }
    let mut u16s = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        u16s.push(u16::from_be_bytes([pair[0], pair[1]]));
    }
    String::from_utf16_lossy(&u16s)
}

#[derive(Clone, Debug)]
enum FontEncodingMode {
    ToUnicode(ToUnicodeCMap),
    Utf16Be,
    Gbk,
    Big5,
    ShiftJis,
    EmbeddedTtfCmap {
        gid_to_char: HashMap<u16, char>,
        cid_to_gid: Option<Vec<u16>>,
        two_byte: bool,
    },
    SingleByte {
        table: [char; 256],
    },
}

#[derive(Clone, Debug)]
struct ResolvedFont {
    encoding: FontEncodingMode,
    /// Glyph/character advance widths in 1/1000 em units.
    widths: HashMap<u32, f64>,
    default_width: f64,
}

impl ResolvedFont {
    fn fallback() -> Self {
        Self {
            encoding: FontEncodingMode::SingleByte {
                table: win_ansi_table(),
            },
            widths: HashMap::new(),
            default_width: 550.0,
        }
    }

    fn decode_and_measure(&self, raw: &[u8]) -> (String, f64, usize) {
        // Returns (decoded_text, total_width_in_em_thousandths, space_count)
        // UTF-16BE BOM shortcut for raw Unicode strings
        if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
            let text = decode_utf16be_bytes(&raw[2..]);
            let w = estimate_string_width_thousandths(&text);
            let spaces = text.chars().filter(|&c| c == ' ').count();
            return (text, w, spaces);
        }

        match &self.encoding {
            FontEncodingMode::ToUnicode(cmap) => {
                let items = cmap.decode_with_codes(raw);
                let mut text = String::new();
                let mut total_w = 0.0f64;
                let mut spaces = 0usize;
                for (code, s) in items {
                    let w = self.widths.get(&code).copied().unwrap_or_else(|| {
                        if self.widths.is_empty() {
                            estimate_string_width_thousandths(&s)
                        } else {
                            self.default_width
                        }
                    });
                    if s == " " {
                        spaces += 1;
                    }
                    text.push_str(&s);
                    total_w += w;
                }
                (text, total_w, spaces)
            }
            FontEncodingMode::Utf16Be => {
                let text = decode_utf16be_bytes(raw);
                let mut total_w = 0.0f64;
                for pair in raw.chunks_exact(2) {
                    let cid = u16::from_be_bytes([pair[0], pair[1]]) as u32;
                    total_w += self.widths.get(&cid).copied().unwrap_or(self.default_width);
                }
                let spaces = text.chars().filter(|&c| c == ' ').count();
                (text, total_w, spaces)
            }
            FontEncodingMode::Gbk => {
                let (cow, _, _) = encoding_rs::GB18030.decode(raw);
                let text = cow.into_owned();
                let w = estimate_string_width_thousandths(&text);
                let spaces = text.chars().filter(|&c| c == ' ').count();
                (text, w, spaces)
            }
            FontEncodingMode::Big5 => {
                let (cow, _, _) = encoding_rs::BIG5.decode(raw);
                let text = cow.into_owned();
                let w = estimate_string_width_thousandths(&text);
                let spaces = text.chars().filter(|&c| c == ' ').count();
                (text, w, spaces)
            }
            FontEncodingMode::ShiftJis => {
                let (cow, _, _) = encoding_rs::SHIFT_JIS.decode(raw);
                let text = cow.into_owned();
                let w = estimate_string_width_thousandths(&text);
                let spaces = text.chars().filter(|&c| c == ' ').count();
                (text, w, spaces)
            }
            FontEncodingMode::EmbeddedTtfCmap {
                gid_to_char,
                cid_to_gid,
                two_byte,
            } => {
                let mut text = String::new();
                let mut total_w = 0.0f64;
                let mut spaces = 0usize;
                if *two_byte {
                    for pair in raw.chunks_exact(2) {
                        let cid = u16::from_be_bytes([pair[0], pair[1]]);
                        let gid = cid_to_gid
                            .as_ref()
                            .and_then(|m| m.get(cid as usize).copied())
                            .unwrap_or(cid);
                        let ch = gid_to_char.get(&gid).copied().unwrap_or(' ');
                        if ch == ' ' {
                            spaces += 1;
                        }
                        text.push(ch);
                        total_w += self
                            .widths
                            .get(&(cid as u32))
                            .copied()
                            .unwrap_or(self.default_width);
                    }
                } else {
                    for &b in raw {
                        let gid = cid_to_gid
                            .as_ref()
                            .and_then(|m| m.get(b as usize).copied())
                            .unwrap_or(b as u16);
                        let ch = gid_to_char.get(&gid).copied().unwrap_or(b as char);
                        if ch == ' ' {
                            spaces += 1;
                        }
                        text.push(ch);
                        total_w += self
                            .widths
                            .get(&(b as u32))
                            .copied()
                            .unwrap_or(self.default_width);
                    }
                }
                (text, total_w, spaces)
            }
            FontEncodingMode::SingleByte { table } => {
                let mut text = String::with_capacity(raw.len());
                let mut total_w = 0.0f64;
                let mut spaces = 0usize;
                for &b in raw {
                    let ch = table[b as usize];
                    if ch != '\0' {
                        if ch == ' ' {
                            spaces += 1;
                        }
                        text.push(ch);
                    }
                    total_w += self.widths.get(&(b as u32)).copied().unwrap_or_else(|| {
                        if ch == ' ' {
                            280.0
                        } else if is_wide_char(ch) {
                            1000.0
                        } else {
                            self.default_width
                        }
                    });
                }
                (text, total_w, spaces)
            }
        }
    }
}

fn is_wide_char(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x9FFF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFF01..=0xFF60).contains(&cp)
        || (0x20000..=0x2FA1F).contains(&cp)
}

fn estimate_string_width_thousandths(s: &str) -> f64 {
    s.chars()
        .map(|c| {
            if c == ' ' {
                280.0
            } else if is_wide_char(c) {
                1000.0
            } else {
                550.0
            }
        })
        .sum()
}

fn resolve_font(
    doc: &mut PdfDoc<'_>,
    font_obj: &PdfObj,
    ctl: &SplitControl,
) -> std::result::Result<ResolvedFont, PdfImportError> {
    let Ok(resolved) = doc.resolve(font_obj, 0) else {
        return Ok(ResolvedFont::fallback());
    };
    let Some(dict) = resolved.as_dict().cloned() else {
        return Ok(ResolvedFont::fallback());
    };
    let subtype = dict.get("Subtype").and_then(PdfObj::as_name).unwrap_or("");

    let mut widths = HashMap::new();
    let mut default_width = if subtype == "Type0" { 1000.0 } else { 550.0 };

    // 1. Parse widths (simple font /Widths + /FirstChar, or CIDFont /DW + /W)
    if subtype == "Type0" {
        if let Some(desc_obj) = dict.get("DescendantFonts").cloned()
            && let Ok(PdfObj::Array(arr)) = doc.resolve(&desc_obj, 0)
            && let Some(first) = arr.first()
            && let Ok(cid_font) = doc.resolve(first, 0)
            && let Some(cid_dict) = cid_font.as_dict().cloned()
        {
            if let Some(dw) = cid_dict.get("DW").and_then(PdfObj::as_f64) {
                default_width = dw;
            }
            if let Some(w_obj) = cid_dict.get("W").cloned()
                && let Ok(PdfObj::Array(w_arr)) = doc.resolve(&w_obj, 0)
            {
                parse_cid_widths(&w_arr, &mut widths, ctl)?;
            }
        }
    } else if let Some(w_obj) = dict.get("Widths").cloned()
        && let Ok(PdfObj::Array(w_arr)) = doc.resolve(&w_obj, 0)
    {
        let first_char = dict
            .get("FirstChar")
            .and_then(PdfObj::as_int)
            .unwrap_or(0)
            .clamp(0, i64::from(u32::MAX)) as u32;
        for (i, item) in w_arr.iter().enumerate().take(MAX_FONT_MAP_ENTRIES) {
            if let Some(w) = item.as_f64()
                && let Some(code) = first_char.checked_add(i as u32)
            {
                widths.insert(code, w);
            }
        }
    }

    // 2. /ToUnicode CMap (highest priority — handles CELLAN pdf.rs, Acrobat, Excel, WPS, Chrome, etc.)
    if let Some(tu_ref) = dict.get("ToUnicode").cloned()
        && let Ok(PdfObj::Stream {
            dict: tu_dict,
            data: tu_data,
        }) = doc.resolve(&tu_ref, 0)
        && let Ok(decoded) = doc.decode_stream_bytes(&tu_dict, &tu_data, 0)
    {
        let cmap = ToUnicodeCMap::parse(&decoded, ctl)?;
        if !cmap.map.is_empty() {
            return Ok(ResolvedFont {
                encoding: FontEncodingMode::ToUnicode(cmap),
                widths,
                default_width,
            });
        }
    }

    // 3. Type0 / CIDFont encoding heuristics + embedded TrueType cmap fallback
    if subtype == "Type0" {
        let enc_name = dict
            .get("Encoding")
            .and_then(PdfObj::as_name)
            .unwrap_or("Identity-H");
        if enc_name.contains("UTF16") || enc_name.contains("UCS2") {
            return Ok(ResolvedFont {
                encoding: FontEncodingMode::Utf16Be,
                widths,
                default_width,
            });
        }
        if enc_name.starts_with("GB") || enc_name.starts_with("UniGB") {
            return Ok(ResolvedFont {
                encoding: FontEncodingMode::Gbk,
                widths,
                default_width,
            });
        }
        if enc_name.starts_with("ETen")
            || enc_name.starts_with("B5")
            || enc_name.starts_with("CNS")
        {
            return Ok(ResolvedFont {
                encoding: FontEncodingMode::Big5,
                widths,
                default_width,
            });
        }
        if enc_name.contains("RKSJ") || enc_name.contains("JIS") {
            return Ok(ResolvedFont {
                encoding: FontEncodingMode::ShiftJis,
                widths,
                default_width,
            });
        }
        // Identity-H / Identity-V: try embedded TrueType FontFile2 cmap table!
        if let Some(enc_mode) = try_embedded_ttf_cmap(doc, &dict, ctl)? {
            return Ok(ResolvedFont {
                encoding: enc_mode,
                widths,
                default_width,
            });
        }
        return Ok(ResolvedFont {
            encoding: FontEncodingMode::Utf16Be,
            widths,
            default_width,
        });
    }

    // 4. Simple Font /Encoding (Name or Dict with /BaseEncoding + /Differences)
    let mut table = win_ansi_table();
    if let Some(enc_obj) = dict.get("Encoding").cloned()
        && let Ok(resolved_enc) = doc.resolve(&enc_obj, 0)
    {
        match resolved_enc {
            PdfObj::Name(name) => {
                table = base_encoding_table(&name);
            }
            PdfObj::Dict(enc_dict) => {
                if let Some(base) = enc_dict.get("BaseEncoding").and_then(PdfObj::as_name) {
                    table = base_encoding_table(base);
                }
                if let Some(diffs_obj) = enc_dict.get("Differences").cloned()
                    && let Ok(PdfObj::Array(diffs)) = doc.resolve(&diffs_obj, 0)
                {
                    let mut code = 0usize;
                    for item in diffs {
                        match item {
                            PdfObj::Int(n) if (0..=255).contains(&n) => code = n as usize,
                            PdfObj::Name(glyph) => {
                                if code < 256
                                    && let Some(ch) = glyph_name_to_char(&glyph)
                                {
                                    table[code] = ch;
                                }
                                code = code.saturating_add(1);
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ResolvedFont {
        encoding: FontEncodingMode::SingleByte { table },
        widths,
        default_width,
    })
}

fn parse_cid_widths(
    arr: &[PdfObj],
    widths: &mut HashMap<u32, f64>,
    ctl: &SplitControl,
) -> std::result::Result<(), PdfImportError> {
    let mut i = 0usize;
    let mut processed = 0usize;
    while i + 1 < arr.len() && processed < MAX_FONT_MAP_ENTRIES {
        let Some(first) = arr[i].as_int() else {
            i += 1;
            continue;
        };
        let first_u32 = u32::try_from(first).ok();
        match &arr[i + 1] {
            PdfObj::Array(sub) => {
                if let Some(base) = first_u32 {
                    for (offset, w) in sub.iter().enumerate() {
                        if processed >= MAX_FONT_MAP_ENTRIES {
                            return Ok(());
                        }
                        if processed.is_multiple_of(1024) && ctl.is_cancelled() {
                            return Err(PdfImportError::Cancelled);
                        }
                        processed += 1;
                        let Some(cid) = base.checked_add(offset as u32) else {
                            break;
                        };
                        if let Some(val) = w.as_f64() {
                            widths.insert(cid, val);
                        }
                    }
                }
                i += 2;
            }
            _ if i + 2 < arr.len() => {
                if let (Some(base), Some(last), Some(val)) =
                    (first_u32, arr[i + 1].as_int(), arr[i + 2].as_f64())
                    && last >= first
                {
                    let hi = last
                        .min(first.saturating_add(65_535))
                        .min(i64::from(u32::MAX)) as u32;
                    for cid in base..=hi {
                        if processed >= MAX_FONT_MAP_ENTRIES {
                            return Ok(());
                        }
                        if processed.is_multiple_of(1024) && ctl.is_cancelled() {
                            return Err(PdfImportError::Cancelled);
                        }
                        processed += 1;
                        widths.insert(cid, val);
                    }
                }
                i += 3;
            }
            _ => break,
        }
    }
    Ok(())
}

fn try_embedded_ttf_cmap(
    doc: &mut PdfDoc<'_>,
    type0_dict: &HashMap<String, PdfObj>,
    ctl: &SplitControl,
) -> std::result::Result<Option<FontEncodingMode>, PdfImportError> {
    let Some(desc_obj) = type0_dict.get("DescendantFonts").cloned() else {
        return Ok(None);
    };
    let Ok(PdfObj::Array(arr)) = doc.resolve(&desc_obj, 0) else {
        return Ok(None);
    };
    let Some(first) = arr.first() else {
        return Ok(None);
    };
    let Ok(cid_font) = doc.resolve(first, 0) else {
        return Ok(None);
    };
    let Some(cid_dict) = cid_font.as_dict().cloned() else {
        return Ok(None);
    };

    let cid_to_gid = match cid_dict.get("CIDToGIDMap").cloned() {
        Some(obj) => match doc.resolve(&obj, 0).ok() {
            Some(PdfObj::Stream { dict, data }) => doc.decode_stream_bytes(&dict, &data, 0).ok().map(|b| {
                b.chunks_exact(2)
                    .map(|p| u16::from_be_bytes([p[0], p[1]]))
                    .collect::<Vec<u16>>()
            }),
            _ => None,
        },
        None => None,
    };

    let Some(fd_ref) = cid_dict.get("FontDescriptor").cloned() else {
        return Ok(None);
    };
    let Ok(fd) = doc.resolve(&fd_ref, 0) else {
        return Ok(None);
    };
    let Some(ff2_ref) = fd.as_dict().and_then(|d| d.get("FontFile2")).cloned() else {
        return Ok(None);
    };
    let Ok(PdfObj::Stream { dict: ff_dict, data: ff_data }) = doc.resolve(&ff2_ref, 0) else {
        return Ok(None);
    };
    let Ok(ttf_bytes) = doc.decode_stream_bytes(&ff_dict, &ff_data, 0) else {
        return Ok(None);
    };
    let Some(gid_to_char) = parse_ttf_gid_to_char(&ttf_bytes, ctl)? else {
        return Ok(None);
    };
    if gid_to_char.is_empty() {
        return Ok(None);
    }
    Ok(Some(FontEncodingMode::EmbeddedTtfCmap {
        gid_to_char,
        cid_to_gid,
        two_byte: true,
    }))
}

fn parse_ttf_gid_to_char(
    data: &[u8],
    ctl: &SplitControl,
) -> std::result::Result<Option<HashMap<u16, char>>, PdfImportError> {
    if data.len() < 12 {
        return Ok(None);
    }
    let be16 = |off: usize| -> Option<u16> {
        let end = off.checked_add(2)?;
        let s = data.get(off..end)?;
        Some(u16::from_be_bytes([s[0], s[1]]))
    };
    let bei16 = |off: usize| -> Option<i16> {
        let end = off.checked_add(2)?;
        let s = data.get(off..end)?;
        Some(i16::from_be_bytes([s[0], s[1]]))
    };
    let be32 = |off: usize| -> Option<u32> {
        let end = off.checked_add(4)?;
        let s = data.get(off..end)?;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    let Some(n_tables) = be16(4).map(|v| v as usize) else {
        return Ok(None);
    };
    let mut cmap_off = None;
    for i in 0..n_tables {
        let Some(off) = i.checked_mul(16).and_then(|v| 12usize.checked_add(v)) else {
            break;
        };
        let Some(end) = off.checked_add(16) else {
            break;
        };
        if end > data.len() {
            break;
        }
        if &data[off..off + 4] == b"cmap" {
            cmap_off = be32(off + 8).map(|v| v as usize);
            break;
        }
    }
    let Some(cmap_off) = cmap_off else {
        return Ok(None);
    };
    let Some(n_sub) = cmap_off.checked_add(2).and_then(be16).map(|v| v as usize) else {
        return Ok(None);
    };
    let mut best = None;
    let mut best_score = 0;
    for i in 0..n_sub {
        let Some(rec) = cmap_off
            .checked_add(4)
            .and_then(|base| i.checked_mul(8).and_then(|v| base.checked_add(v)))
        else {
            break;
        };
        let (Some(platform), Some(encoding), Some(rel)) = (
            be16(rec),
            rec.checked_add(2).and_then(be16),
            rec.checked_add(4).and_then(be32),
        ) else {
            break;
        };
        let Some(sub) = cmap_off.checked_add(rel as usize) else {
            continue;
        };
        let Some(fmt) = be16(sub) else {
            continue;
        };
        let score = match (platform, encoding, fmt) {
            (3, 10, 12) => 5,
            (3, 1, 4) => 4,
            (0, _, 12) => 3,
            (0, _, 4) => 2,
            (_, _, 12) => 2,
            (_, _, 4) => 1,
            _ => 0,
        };
        if score > best_score {
            best_score = score;
            best = Some(sub);
        }
    }
    let Some(sub) = best else {
        return Ok(None);
    };
    let mut out = HashMap::new();
    let mut processed = 0usize;
    let Some(fmt) = be16(sub) else {
        return Ok(None);
    };
    match fmt {
        4 => {
            let Some(seg_x2) = sub.checked_add(6).and_then(be16).map(|v| v as usize) else {
                return Ok(None);
            };
            let seg = seg_x2 / 2;
            let (Some(end_base), Some(start_base), Some(delta_base), Some(range_base)) = (
                sub.checked_add(14),
                sub.checked_add(14)
                    .and_then(|v| v.checked_add(seg_x2))
                    .and_then(|v| v.checked_add(2)),
                sub.checked_add(14)
                    .and_then(|v| v.checked_add(seg_x2))
                    .and_then(|v| v.checked_add(2))
                    .and_then(|v| v.checked_add(seg_x2)),
                sub.checked_add(14)
                    .and_then(|v| v.checked_add(seg_x2))
                    .and_then(|v| v.checked_add(2))
                    .and_then(|v| v.checked_add(seg_x2))
                    .and_then(|v| v.checked_add(seg_x2)),
            ) else {
                return Ok(None);
            };
            'seg_loop: for i in 0..seg {
                if processed >= MAX_FONT_MAP_ENTRIES {
                    break;
                }
                if i.is_multiple_of(1024) && ctl.is_cancelled() {
                    return Err(PdfImportError::Cancelled);
                }
                let Some(idx2) = i.checked_mul(2) else {
                    break;
                };
                let (Some(end), Some(start), Some(delta), Some(ro)) = (
                    end_base.checked_add(idx2).and_then(be16).map(|v| v as u32),
                    start_base.checked_add(idx2).and_then(be16).map(|v| v as u32),
                    delta_base.checked_add(idx2).and_then(bei16),
                    range_base.checked_add(idx2).and_then(be16).map(|v| v as usize),
                ) else {
                    break;
                };
                if start == 0xFFFF || end < start {
                    continue;
                }
                let limit_end = end.min(start.saturating_add(0xFFFF));
                for c in start..=limit_end {
                    if processed >= MAX_FONT_MAP_ENTRIES {
                        break 'seg_loop;
                    }
                    if processed.is_multiple_of(1024) && ctl.is_cancelled() {
                        return Err(PdfImportError::Cancelled);
                    }
                    processed += 1;
                    let gid = if ro == 0 {
                        (c as i32).wrapping_add(delta as i32) as u16
                    } else {
                        let Some(addr) = range_base
                            .checked_add(idx2)
                            .and_then(|v| v.checked_add(ro))
                            .and_then(|v| v.checked_add((c - start) as usize * 2))
                        else {
                            continue;
                        };
                        let Some(g) = be16(addr) else { continue };
                        if g == 0 {
                            0
                        } else {
                            (g as i32).wrapping_add(delta as i32) as u16
                        }
                    };
                    if gid != 0
                        && let Some(ch) = char::from_u32(c)
                    {
                        out.entry(gid).or_insert(ch);
                    }
                }
            }
        }
        12 => {
            let Some(n_groups) = sub.checked_add(12).and_then(be32).map(|v| v as usize) else {
                return Ok(None);
            };
            let Some(groups_base) = sub.checked_add(16) else {
                return Ok(None);
            };
            let max_groups = data.len().saturating_sub(groups_base) / 12;
            'group_loop: for i in 0..n_groups.min(max_groups) {
                if processed >= MAX_FONT_MAP_ENTRIES {
                    break;
                }
                if i.is_multiple_of(1024) && ctl.is_cancelled() {
                    return Err(PdfImportError::Cancelled);
                }
                let Some(g) = i.checked_mul(12).and_then(|v| groups_base.checked_add(v)) else {
                    break;
                };
                let Some(start) = be32(g) else { break };
                let Some(end) = g.checked_add(4).and_then(be32) else { break };
                let Some(start_gid) = g.checked_add(8).and_then(be32) else { break };
                if end < start {
                    continue;
                }
                let limit_end = end.min(start.saturating_add(0xFFFF));
                for c in start..=limit_end {
                    if processed >= MAX_FONT_MAP_ENTRIES {
                        break 'group_loop;
                    }
                    if processed.is_multiple_of(1024) && ctl.is_cancelled() {
                        return Err(PdfImportError::Cancelled);
                    }
                    processed += 1;
                    let Some(gid) = start_gid.checked_add(c - start) else {
                        break;
                    };
                    if gid <= u16::MAX as u32
                        && let Some(ch) = char::from_u32(c)
                    {
                        out.entry(gid as u16).or_insert(ch);
                    }
                }
            }
        }
        _ => {}
    }
    Ok(Some(out))
}

fn base_encoding_table(name: &str) -> [char; 256] {
    match name {
        "MacRomanEncoding" => mac_roman_table(),
        "PDFDocEncoding" => pdf_doc_encoding_table(),
        "StandardEncoding" => standard_encoding_table(),
        _ => win_ansi_table(),
    }
}

fn win_ansi_table() -> [char; 256] {
    let mut tbl = ['\0'; 256];
    for i in 0..256u16 {
        let byte = [i as u8];
        let (cow, _, _) = encoding_rs::WINDOWS_1252.decode(&byte);
        tbl[i as usize] = cow.chars().next().unwrap_or(i as u8 as char);
    }
    tbl
}

fn mac_roman_table() -> [char; 256] {
    let mut tbl = ['\0'; 256];
    for i in 0..128usize {
        tbl[i] = i as u8 as char;
    }
    const HI: [char; 128] = [
        'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è',
        'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü',
        '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø',
        '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø',
        '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', '\u{00A0}', 'À', 'Ã', 'Õ', 'Œ', 'œ',
        '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ',
        '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó', 'Ô',
        '\u{F8FF}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛', 'ˇ',
    ];
    tbl[128..].copy_from_slice(&HI);
    tbl
}

fn pdf_doc_encoding_table() -> [char; 256] {
    let mut tbl = ['\0'; 256];
    for i in 0..256usize {
        tbl[i] = i as u8 as char;
    }
    const PATCH: [(usize, char); 33] = [
        (0x18, '˘'), (0x19, 'ˇ'), (0x1A, 'ˆ'), (0x1B, '˙'), (0x1C, '˝'), (0x1D, '˛'),
        (0x1E, '˚'), (0x1F, '˜'), (0x80, '•'), (0x81, '†'), (0x82, '‡'), (0x83, '…'),
        (0x84, '—'), (0x85, '–'), (0x86, 'ƒ'), (0x87, '⁄'), (0x88, '‹'), (0x89, '›'),
        (0x8A, '−'), (0x8B, '‰'), (0x8C, '„'), (0x8D, '“'), (0x8E, '”'), (0x8F, '‘'),
        (0x90, '’'), (0x91, '‚'), (0x92, '™'), (0x93, 'ﬁ'), (0x94, 'ﬂ'), (0x95, 'Ł'),
        (0x96, 'Œ'), (0x97, 'Š'), (0x98, 'Ÿ'),
    ];
    for (idx, ch) in PATCH {
        tbl[idx] = ch;
    }
    tbl[0x99] = 'Ž';
    tbl[0x9A] = 'ı';
    tbl[0x9B] = 'ł';
    tbl[0x9C] = 'œ';
    tbl[0x9D] = 'š';
    tbl[0x9E] = 'ž';
    tbl[0xA0] = '€';
    tbl
}

fn standard_encoding_table() -> [char; 256] {
    let mut tbl = ['\0'; 256];
    for i in 0x20..=0x7Eusize {
        tbl[i] = i as u8 as char;
    }
    tbl[0x27] = '’';
    tbl[0x60] = '‘';
    const HI: [(usize, char); 42] = [
        (0xA1, '¡'), (0xA2, '¢'), (0xA3, '£'), (0xA4, '⁄'), (0xA5, '¥'), (0xA6, 'ƒ'),
        (0xA7, '§'), (0xA8, '¤'), (0xA9, '\''), (0xAA, '“'), (0xAB, '«'), (0xAC, '‹'),
        (0xAD, '›'), (0xAE, 'ﬁ'), (0xAF, 'ﬂ'), (0xB1, '–'), (0xB2, '†'), (0xB3, '‡'),
        (0xB4, '·'), (0xB6, '¶'), (0xB7, '•'), (0xB8, '‚'), (0xB9, '„'), (0xBA, '”'),
        (0xBB, '»'), (0xBC, '…'), (0xBD, '‰'), (0xBF, '¿'), (0xD0, '—'), (0xE1, 'Æ'),
        (0xE3, 'ª'), (0xE8, 'Ł'), (0xE9, 'Ø'), (0xEA, 'Œ'), (0xEB, 'º'), (0xF1, 'æ'),
        (0xF5, 'ı'), (0xF8, 'ł'), (0xF9, 'ø'), (0xFA, 'œ'), (0xFB, 'ß'), (0xC1, '`'),
    ];
    for (idx, ch) in HI {
        tbl[idx] = ch;
    }
    tbl
}

fn glyph_name_to_char(name: &str) -> Option<char> {
    if name.len() == 1 {
        return name.chars().next();
    }
    if let Some(hex) = name.strip_prefix("uni")
        && hex.len() >= 4
        && let Ok(cp) = u32::from_str_radix(&hex[..4], 16)
    {
        return char::from_u32(cp);
    }
    if let Some(hex) = name.strip_prefix('u')
        && (4..=6).contains(&hex.len())
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(cp) = u32::from_str_radix(hex, 16)
    {
        return char::from_u32(cp);
    }
    Some(match name {
        "space" | "nbspace" => ' ',
        "exclam" => '!',
        "quotedbl" => '"',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "ampersand" => '&',
        "quotesingle" => '\'',
        "parenleft" => '(',
        "parenright" => ')',
        "asterisk" => '*',
        "plus" => '+',
        "comma" => ',',
        "hyphen" | "minus" => '-',
        "period" => '.',
        "slash" => '/',
        "zero" => '0',
        "one" => '1',
        "two" => '2',
        "three" => '3',
        "four" => '4',
        "five" => '5',
        "six" => '6',
        "seven" => '7',
        "eight" => '8',
        "nine" => '9',
        "colon" => ':',
        "semicolon" => ';',
        "less" => '<',
        "equal" => '=',
        "greater" => '>',
        "question" => '?',
        "at" => '@',
        "bracketleft" => '[',
        "backslash" => '\\',
        "bracketright" => ']',
        "asciicircum" => '^',
        "underscore" => '_',
        "grave" => '`',
        "braceleft" => '{',
        "bar" => '|',
        "braceright" => '}',
        "asciitilde" => '~',
        "yen" => '¥',
        "Euro" => '€',
        "sterling" => '£',
        "cent" => '¢',
        "endash" => '–',
        "emdash" => '—',
        "bullet" => '•',
        "ellipsis" => '…',
        "quotedblleft" => '“',
        "quotedblright" => '”',
        "quoteleft" => '‘',
        "quoteright" => '’',
        "multiply" => '×',
        "divide" => '÷',
        "plusminus" => '±',
        "degree" => '°',
        "percent_sign" => '%',
        _ => return None,
    })
}

// ============================================================================
// 7. 内容流解释器（图形状态栈、CTM、文本跨度、矢量边框线、光栅图探测）
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct Matrix([f64; 6]);

impl Matrix {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// `self * other` (row-vector PDF convention: applying `self` then `other`).
    #[inline]
    fn concat(self, other: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = other.0;
        let out = [
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ];
        if out.iter().all(|v| v.is_finite()) {
            Self(out)
        } else {
            Self::IDENTITY
        }
    }

    #[inline]
    fn translate(tx: f64, ty: f64) -> Self {
        if tx.is_finite() && ty.is_finite() {
            Self([1.0, 0.0, 0.0, 1.0, tx, ty])
        } else {
            Self::IDENTITY
        }
    }

    #[inline]
    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    clip: [f64; 4],
    font_name: String,
    font_size: f64,
    char_space: f64,
    word_space: f64,
    horiz_scale: f64,
    leading: f64,
    text_rise: f64,
}

impl GraphicsState {
    fn visible(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
        let [left, top, right, bottom] = self.clip;
        x0.max(left) < x1.min(right) && y0.max(top) < y1.min(bottom)
    }
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            clip: [f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY],
            font_name: String::new(),
            font_size: 10.0,
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale: 1.0,
            leading: 0.0,
            text_rise: 0.0,
        }
    }
}

#[derive(Clone, Debug)]
struct TextSpan {
    text: String,
    x0: f64,
    x1: f64,
    y_top: f64,
    y_bottom: f64,
    baseline_y: f64,
    font_size: f64,
    rotated: bool,
}

#[derive(Clone, Copy, Debug)]
struct HLine {
    y: f64,
    x0: f64,
    x1: f64,
}

#[derive(Clone, Copy, Debug)]
struct VLine {
    x: f64,
    y0: f64,
    y1: f64,
}

#[derive(Clone, Debug)]
struct ImagePlacement {
    obj: PdfObj,
    area_ratio: f64,
    width_px: u32,
    height_px: u32,
}

#[derive(Clone, Debug)]
enum PathSeg {
    Line((f64, f64), (f64, f64)),
    Rect(f64, f64, f64, f64),
}

struct PageExtractor {
    /// Page-level transform converting PDF bottom-up coords (after CropBox & Rotate) into top-down upright page coords.
    page_xform: Matrix,
    page_w: f64,
    page_h: f64,
    spans: Vec<TextSpan>,
    h_lines: Vec<HLine>,
    v_lines: Vec<VLine>,
    images: Vec<ImagePlacement>,
    form_invocations: usize,
    total_ops: usize,
    total_tokens: usize,
}

impl PageExtractor {
    fn new(box_rect: [f64; 4], rotate: i64) -> Self {
        let x0 = box_rect[0].min(box_rect[2]);
        let y0 = box_rect[1].min(box_rect[3]);
        let x1 = box_rect[0].max(box_rect[2]);
        let y1 = box_rect[1].max(box_rect[3]);
        let raw_w = (x1 - x0).max(1.0);
        let raw_h = (y1 - y0).max(1.0);

        // First shift origin to (x0, y0), then apply rotation and flip Y to top-down.
        let shift = Matrix::translate(-x0, -y0);
        let (page_w, page_h, orient) = match rotate {
            90 => (
                raw_h,
                raw_w,
                Matrix([0.0, 1.0, 1.0, 0.0, 0.0, 0.0]),
            ),
            180 => (
                raw_w,
                raw_h,
                Matrix([-1.0, 0.0, 0.0, 1.0, raw_w, 0.0]),
            ),
            270 => (
                raw_h,
                raw_w,
                Matrix([0.0, -1.0, -1.0, 0.0, raw_h, raw_w]),
            ),
            _ => (
                raw_w,
                raw_h,
                Matrix([1.0, 0.0, 0.0, -1.0, 0.0, raw_h]),
            ),
        };
        Self {
            page_xform: shift.concat(orient),
            page_w,
            page_h,
            spans: Vec::new(),
            h_lines: Vec::new(),
            v_lines: Vec::new(),
            images: Vec::new(),
            form_invocations: 0,
            total_ops: 0,
            total_tokens: 0,
        }
    }

    fn to_page(&self, ctm: Matrix, x: f64, y: f64) -> (f64, f64) {
        let (ux, uy) = ctm.apply(x, y);
        self.page_xform.apply(ux, uy)
    }

    fn intersect_clip(&self, parent: [f64; 4], ctm: Matrix, rect: [f64; 4]) -> [f64; 4] {
        let [x0, y0, x1, y1] = rect;
        let corners = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
            .map(|(x,y)| self.to_page(ctm, x, y));
        let xs = corners.map(|p| p.0);
        let ys = corners.map(|p| p.1);
        [
            parent[0].max(xs.into_iter().fold(f64::INFINITY, f64::min)),
            parent[1].max(ys.into_iter().fold(f64::INFINITY, f64::min)),
            parent[2].min(xs.into_iter().fold(f64::NEG_INFINITY, f64::max)),
            parent[3].min(ys.into_iter().fold(f64::NEG_INFINITY, f64::max)),
        ]
    }

    fn push_segment(&mut self, p0: (f64, f64), p1: (f64, f64)) {
        let dx = (p1.0 - p0.0).abs();
        let dy = (p1.1 - p0.1).abs();
        if dy <= 1.2 && dx >= 4.0 {
            let y = (p0.1 + p1.1) * 0.5;
            let (x0, x1) = if p0.0 <= p1.0 { (p0.0, p1.0) } else { (p1.0, p0.0) };
            self.h_lines.push(HLine { y, x0, x1 });
        } else if dx <= 1.2 && dy >= 4.0 {
            let x = (p0.0 + p1.0) * 0.5;
            let (y0, y1) = if p0.1 <= p1.1 { (p0.1, p1.1) } else { (p1.1, p0.1) };
            self.v_lines.push(VLine { x, y0, y1 });
        }
    }

    fn emit_path_stroke(&mut self, ctm: Matrix, path: &[PathSeg]) {
        for seg in path {
            match *seg {
                PathSeg::Line(a, b) => {
                    let p0 = self.to_page(ctm, a.0, a.1);
                    let p1 = self.to_page(ctm, b.0, b.1);
                    self.push_segment(p0, p1);
                }
                PathSeg::Rect(x, y, w, h) => {
                    let p00 = self.to_page(ctm, x, y);
                    let p10 = self.to_page(ctm, x + w, y);
                    let p11 = self.to_page(ctm, x + w, y + h);
                    let p01 = self.to_page(ctm, x, y + h);
                    self.push_segment(p00, p10);
                    self.push_segment(p10, p11);
                    self.push_segment(p11, p01);
                    self.push_segment(p01, p00);
                }
            }
        }
    }

    fn emit_path_fill(&mut self, ctm: Matrix, path: &[PathSeg]) {
        // Track thin filled rectangles (w <= 3pt or h <= 3pt) as horizontal/vertical grid lines!
        for seg in path {
            if let PathSeg::Rect(x, y, w, h) = *seg {
                let p00 = self.to_page(ctm, x, y);
                let p11 = self.to_page(ctm, x + w, y + h);
                let (rx0, rx1) = (p00.0.min(p11.0), p00.0.max(p11.0));
                let (ry0, ry1) = (p00.1.min(p11.1), p00.1.max(p11.1));
                let pw = rx1 - rx0;
                let ph = ry1 - ry0;
                if ph <= 3.0 && pw >= 4.0 {
                    self.h_lines.push(HLine {
                        y: (ry0 + ry1) * 0.5,
                        x0: rx0,
                        x1: rx1,
                    });
                } else if pw <= 3.0 && ph >= 4.0 {
                    self.v_lines.push(VLine {
                        x: (rx0 + rx1) * 0.5,
                        y0: ry0,
                        y1: ry1,
                    });
                }
            }
        }
        // Also detect 4-segment closed thin filled rectangles drawn via m/l/l/l/h f
        if path.len() == 4 && path.iter().all(|s| matches!(s, PathSeg::Line(_, _))) {
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for seg in path {
                if let PathSeg::Line(a, b) = *seg {
                    for pt in [self.to_page(ctm, a.0, a.1), self.to_page(ctm, b.0, b.1)] {
                        min_x = min_x.min(pt.0);
                        max_x = max_x.max(pt.0);
                        min_y = min_y.min(pt.1);
                        max_y = max_y.max(pt.1);
                    }
                }
            }
            let pw = max_x - min_x;
            let ph = max_y - min_y;
            if ph <= 3.0 && pw >= 4.0 {
                self.h_lines.push(HLine {
                    y: (min_y + max_y) * 0.5,
                    x0: min_x,
                    x1: max_x,
                });
            } else if pw <= 3.0 && ph >= 4.0 {
                self.v_lines.push(VLine {
                    x: (min_x + max_x) * 0.5,
                    y0: min_y,
                    y1: max_y,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn interpret_stream(
        &mut self,
        doc: &mut PdfDoc<'_>,
        stream_bytes: &[u8],
        resources: &HashMap<String, PdfObj>,
        init_ctm: Matrix,
        parent_clip: Option<[f64; 4]>,
        depth: usize,
        visited_forms: &mut HashSet<u32>,
        font_cache: &mut HashMap<String, ResolvedFont>,
        ctl: &SplitControl,
    ) -> std::result::Result<(), PdfImportError> {
        if depth > MAX_FORM_DEPTH {
            return Ok(());
        }
        // Pre-resolve Font resource dict for current scope
        let font_dict: HashMap<String, PdfObj> = resources
            .get("Font")
            .and_then(|o| doc.resolve(o, 0).ok())
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_default();
        let xobj_dict: HashMap<String, PdfObj> = resources
            .get("XObject")
            .and_then(|o| doc.resolve(o, 0).ok())
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_default();

        let mut gs = GraphicsState {
            ctm: init_ctm,
            clip: parent_clip.unwrap_or([0., 0., self.page_w, self.page_h]),
            ..Default::default()
        };
        let mut gs_stack: Vec<GraphicsState> = Vec::new();
        let mut tm = Matrix::IDENTITY;
        let mut tlm = Matrix::IDENTITY;
        let mut in_text = false;

        let mut path: Vec<PathSeg> = Vec::new();
        let mut cur_pt: Option<(f64, f64)> = None;
        let mut start_pt: Option<(f64, f64)> = None;

        let mut operands: Vec<PdfObj> = Vec::with_capacity(16);
        let mut lex = PdfLexer::new(stream_bytes, 0);

        while let Some(b) = lex.peek() {
            self.total_tokens = self.total_tokens.saturating_add(1);
            if self.total_tokens > MAX_TOKENS_PER_PAGE {
                return Err(PdfImportError::CorruptStructure(
                    "PDF 页面内容流数据量超过安全上限".into(),
                ));
            }
            if self.total_tokens.is_multiple_of(4096) && ctl.is_cancelled() {
                return Err(PdfImportError::Cancelled);
            }
            if operands.len() >= MAX_PENDING_OPERANDS {
                operands.clear();
            }
            if matches!(b, b'/' | b'(' | b'<' | b'[') {
                if let Some(obj) = lex.parse_obj(0) {
                    operands.push(obj);
                } else {
                    lex.pos += 1;
                }
                continue;
            }
            if b == b']' || b == b'>' || b == b')' {
                lex.pos += 1;
                continue;
            }
            let kw = lex.read_keyword();
            if kw.is_empty() {
                lex.pos += 1;
                continue;
            }
            // Check numeric/bool/null operands first
            if let Ok(n) = kw.parse::<i64>() {
                operands.push(PdfObj::Int(n));
                continue;
            }
            if let Ok(f) = kw.parse::<f64>()
                && f.is_finite()
            {
                operands.push(PdfObj::Real(f));
                continue;
            }
            match kw.as_str() {
                "true" => {
                    operands.push(PdfObj::Bool(true));
                    continue;
                }
                "false" => {
                    operands.push(PdfObj::Bool(false));
                    continue;
                }
                "null" => {
                    operands.push(PdfObj::Null);
                    continue;
                }
                "BI" => {
                    // Skip inline image until "EI"
                    if let Some(rel) = lex.data[lex.pos..].windows(3).position(|w| {
                        (is_pdf_ws(w[0]) && w[1] == b'E' && w[2] == b'I')
                            || (w[0] == b'E' && w[1] == b'I' && is_pdf_ws(w[2]))
                    }) {
                        lex.pos += rel + 3;
                    } else {
                        break;
                    }
                    operands.clear();
                    continue;
                }
                _ => {}
            }

            // Execute PDF graphics/text/path operator
            self.total_ops = self.total_ops.saturating_add(1);
            if self.total_ops > MAX_OPERATORS_PER_PAGE {
                return Err(PdfImportError::CorruptStructure(
                    "PDF 页面内容流算子数量超过安全上限".into(),
                ));
            }
            match kw.as_str() {
                "q" => {
                    if gs_stack.len() < 128 {
                        gs_stack.push(gs.clone());
                    }
                }
                "Q" => {
                    if let Some(prev) = gs_stack.pop() {
                        gs = prev;
                    }
                }
                "cm" if operands.len() >= 6 => {
                    let n = operands.len();
                    if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                        operands[n - 6].as_f64(),
                        operands[n - 5].as_f64(),
                        operands[n - 4].as_f64(),
                        operands[n - 3].as_f64(),
                        operands[n - 2].as_f64(),
                        operands[n - 1].as_f64(),
                    ) {
                        gs.ctm = Matrix([a, b, c, d, e, f]).concat(gs.ctm);
                    }
                }
                // --- Path construction ---
                "m" if operands.len() >= 2 => {
                    let n = operands.len();
                    if let (Some(x), Some(y)) = (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        cur_pt = Some((x, y));
                        start_pt = Some((x, y));
                    }
                }
                "l" if operands.len() >= 2 => {
                    let n = operands.len();
                    if let (Some(x), Some(y)) = (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        if let Some(prev) = cur_pt {
                            path.push(PathSeg::Line(prev, (x, y)));
                        }
                        cur_pt = Some((x, y));
                    }
                }
                "c" if operands.len() >= 6 => {
                    let n = operands.len();
                    if let (Some(x), Some(y)) = (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        cur_pt = Some((x, y));
                    }
                }
                "v" | "y" if operands.len() >= 4 => {
                    let n = operands.len();
                    if let (Some(x), Some(y)) = (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        cur_pt = Some((x, y));
                    }
                }
                "re" if operands.len() >= 4 => {
                    let n = operands.len();
                    if let (Some(x), Some(y), Some(w), Some(h)) = (
                        operands[n - 4].as_f64(),
                        operands[n - 3].as_f64(),
                        operands[n - 2].as_f64(),
                        operands[n - 1].as_f64(),
                    ) {
                        path.push(PathSeg::Rect(x, y, w, h));
                        cur_pt = Some((x, y));
                        start_pt = Some((x, y));
                    }
                }
                "h" => {
                    if let (Some(c), Some(s)) = (cur_pt, start_pt)
                        && ((c.0 - s.0).abs() > 0.01 || (c.1 - s.1).abs() > 0.01)
                    {
                        path.push(PathSeg::Line(c, s));
                        cur_pt = Some(s);
                    }
                }
                // --- Path painting ---
                "S" => {
                    self.emit_path_stroke(gs.ctm, &path);
                    path.clear();
                    cur_pt = None;
                    start_pt = None;
                }
                "s" => {
                    if let (Some(c), Some(s)) = (cur_pt, start_pt) {
                        path.push(PathSeg::Line(c, s));
                    }
                    self.emit_path_stroke(gs.ctm, &path);
                    path.clear();
                    cur_pt = None;
                    start_pt = None;
                }
                "f" | "F" | "f*" => {
                    self.emit_path_fill(gs.ctm, &path);
                    path.clear();
                    cur_pt = None;
                    start_pt = None;
                }
                "B" | "B*" | "b" | "b*" => {
                    if matches!(kw.as_str(), "b" | "b*")
                        && let (Some(c), Some(s)) = (cur_pt, start_pt)
                    {
                        path.push(PathSeg::Line(c, s));
                    }
                    self.emit_path_fill(gs.ctm, &path);
                    self.emit_path_stroke(gs.ctm, &path);
                    path.clear();
                    cur_pt = None;
                    start_pt = None;
                }
                "W" | "W*" => {
                    // 保守处理单矩形裁剪。路径仍留给后续绘制或 n，q/Q 复原父级裁剪区。
                    if let [PathSeg::Rect(x, y, w, h)] = path[..] {
                        gs.clip = self.intersect_clip(gs.clip, gs.ctm, [x, y, x + w, y + h]);
                    }
                }
                "n" => {
                    // End path without painting (used by `re W n` clipping rects — must NOT emit borders!).
                    path.clear();
                    cur_pt = None;
                    start_pt = None;
                }
                // --- Text state ---
                "BT" => {
                    in_text = true;
                    tm = Matrix::IDENTITY;
                    tlm = Matrix::IDENTITY;
                }
                "ET" => {
                    in_text = false;
                }
                "Tf" if operands.len() >= 2 => {
                    let n = operands.len();
                    if let Some(name) = operands[n - 2].as_name() {
                        gs.font_name = name.to_owned();
                    }
                    if let Some(sz) = operands[n - 1].as_f64() {
                        gs.font_size = sz.abs().max(0.1);
                    }
                }
                "Tc" if !operands.is_empty() => {
                    if let Some(v) = operands.last().and_then(PdfObj::as_f64) {
                        gs.char_space = v;
                    }
                }
                "Tw" if !operands.is_empty() => {
                    if let Some(v) = operands.last().and_then(PdfObj::as_f64) {
                        gs.word_space = v;
                    }
                }
                "Tz" if !operands.is_empty() => {
                    if let Some(v) = operands.last().and_then(PdfObj::as_f64) {
                        gs.horiz_scale = (v / 100.0).clamp(0.01, 10.0);
                    }
                }
                "TL" if !operands.is_empty() => {
                    if let Some(v) = operands.last().and_then(PdfObj::as_f64) {
                        gs.leading = v;
                    }
                }
                "Ts" if !operands.is_empty() => {
                    if let Some(v) = operands.last().and_then(PdfObj::as_f64) {
                        gs.text_rise = v;
                    }
                }
                "Tm" if operands.len() >= 6 => {
                    let n = operands.len();
                    if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                        operands[n - 6].as_f64(),
                        operands[n - 5].as_f64(),
                        operands[n - 4].as_f64(),
                        operands[n - 3].as_f64(),
                        operands[n - 2].as_f64(),
                        operands[n - 1].as_f64(),
                    ) {
                        tm = Matrix([a, b, c, d, e, f]);
                        tlm = tm;
                    }
                }
                "Td" if operands.len() >= 2 => {
                    let n = operands.len();
                    if let (Some(tx), Some(ty)) =
                        (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        tlm = Matrix::translate(tx, ty).concat(tlm);
                        tm = tlm;
                    }
                }
                "TD" if operands.len() >= 2 => {
                    let n = operands.len();
                    if let (Some(tx), Some(ty)) =
                        (operands[n - 2].as_f64(), operands[n - 1].as_f64())
                    {
                        gs.leading = -ty;
                        tlm = Matrix::translate(tx, ty).concat(tlm);
                        tm = tlm;
                    }
                }
                "T*" => {
                    tlm = Matrix::translate(0.0, -gs.leading).concat(tlm);
                    tm = tlm;
                }
                "Tj" if in_text && !operands.is_empty() => {
                    if let Some(raw) = operands.last().and_then(PdfObj::as_bytes) {
                        let font = lookup_font(doc, &font_dict, font_cache, &gs.font_name, ctl)?;
                        self.emit_text_run(&gs, &mut tm, font, raw);
                    }
                }
                "'" if in_text && !operands.is_empty() => {
                    tlm = Matrix::translate(0.0, -gs.leading).concat(tlm);
                    tm = tlm;
                    if let Some(raw) = operands.last().and_then(PdfObj::as_bytes) {
                        let font = lookup_font(doc, &font_dict, font_cache, &gs.font_name, ctl)?;
                        self.emit_text_run(&gs, &mut tm, font, raw);
                    }
                }
                "\"" if in_text && operands.len() >= 3 => {
                    let n = operands.len();
                    if let Some(tw) = operands[n - 3].as_f64() {
                        gs.word_space = tw;
                    }
                    if let Some(tc) = operands[n - 2].as_f64() {
                        gs.char_space = tc;
                    }
                    tlm = Matrix::translate(0.0, -gs.leading).concat(tlm);
                    tm = tlm;
                    if let Some(raw) = operands[n - 1].as_bytes() {
                        let font = lookup_font(doc, &font_dict, font_cache, &gs.font_name, ctl)?;
                        self.emit_text_run(&gs, &mut tm, font, raw);
                    }
                }
                "TJ" if in_text && !operands.is_empty() => {
                    if let Some(arr) = operands.last().and_then(PdfObj::as_array) {
                        let font = lookup_font(doc, &font_dict, font_cache, &gs.font_name, ctl)?;
                        self.emit_tj_array(&gs, &mut tm, font, arr);
                    }
                }
                // --- XObjects (Form recursion & Image detection) ---
                "Do" if !operands.is_empty() => {
                    if let Some(xname) = operands.last().and_then(PdfObj::as_name)
                        && let Some(xobj_ref) = xobj_dict.get(xname).cloned()
                    {
                        let obj_num = match xobj_ref {
                            PdfObj::Ref(n, _) => Some(n),
                            _ => None,
                        };
                        if let Ok(PdfObj::Stream {
                            dict: xdict,
                            data: xdata,
                        }) = doc.resolve(&xobj_ref, 0)
                        {
                            // Resolving copies the raw stream, so large objects cost more.
                            self.total_tokens = self.total_tokens.saturating_add(xdata.len() / 256);
                            if ctl.is_cancelled() {
                                return Err(PdfImportError::Cancelled);
                            }
                            let subtype =
                                xdict.get("Subtype").and_then(PdfObj::as_name).unwrap_or("");
                            if subtype == "Form" {
                                let not_cycle = obj_num.is_none_or(|n| visited_forms.insert(n));
                                if not_cycle {
                                    self.form_invocations = self.form_invocations.saturating_add(1);
                                    if self.form_invocations > MAX_FORM_INVOCATIONS_PER_PAGE {
                                        if let Some(n) = obj_num {
                                            visited_forms.remove(&n);
                                        }
                                        return Err(PdfImportError::CorruptStructure(
                                            "PDF 页面 Form XObject 嵌套展开次数超过安全上限".into(),
                                        ));
                                    }
                                    let form_matrix = xdict
                                        .get("Matrix")
                                        .and_then(PdfObj::as_array)
                                        .and_then(|a| {
                                            if a.len() == 6 {
                                                let vals = [
                                                    a[0].as_f64()?,
                                                    a[1].as_f64()?,
                                                    a[2].as_f64()?,
                                                    a[3].as_f64()?,
                                                    a[4].as_f64()?,
                                                    a[5].as_f64()?,
                                                ];
                                                vals.iter().all(|v| v.is_finite()).then_some(Matrix(vals))
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or(Matrix::IDENTITY);
                                    let form_ctm = form_matrix.concat(gs.ctm);
                                    let clip = xdict.get("BBox")
                                        .and_then(|o| doc.resolve(o, 0).ok())
                                        .and_then(|o| {
                                            let [l, b, r, t] = o.as_array()? else { return None };
                                            Some([l.as_f64()?, b.as_f64()?, r.as_f64()?, t.as_f64()?])
                                        })
                                        .map_or(gs.clip, |rect| self.intersect_clip(gs.clip, form_ctm, rect));
                                    let form_res = xdict
                                        .get("Resources")
                                        .and_then(|r| doc.resolve(r, 0).ok())
                                        .and_then(|r| r.as_dict().cloned())
                                        .map(|child| merge_resource_dicts(resources, &child))
                                        .unwrap_or_else(|| resources.clone());
                                    let decoded = match doc.decode_stream_bytes(&xdict, &xdata, 0) {
                                        Ok(decoded) => decoded,
                                        Err(e) => {
                                            if let Some(n) = obj_num {
                                                visited_forms.remove(&n);
                                            }
                                            // A damaged stamp or logo must not cost the whole document.
                                            // The document-wide size limit still applies.
                                            if doc.total_decompressed > MAX_TOTAL_DECOMPRESSED_BYTES {
                                                return Err(e);
                                            }
                                            operands.clear();
                                            continue;
                                        }
                                    };
                                    let mut sub_fonts = HashMap::new();
                                    let sub_res = self.interpret_stream(
                                        doc,
                                        &decoded,
                                        &form_res,
                                        form_ctm,
                                        Some(clip),
                                        depth + 1,
                                        visited_forms,
                                        &mut sub_fonts,
                                        ctl,
                                    );
                                    if let Some(n) = obj_num {
                                        visited_forms.remove(&n);
                                    }
                                    sub_res?;
                                }
                            } else if subtype == "Image" {
                                let w_px = xdict.get("Width").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
                                let h_px = xdict.get("Height").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
                                let p00 = self.to_page(gs.ctm, 0.0, 0.0);
                                let p10 = self.to_page(gs.ctm, 1.0, 0.0);
                                let p01 = self.to_page(gs.ctm, 0.0, 1.0);
                                let img_w = (p10.0 - p00.0).hypot(p10.1 - p00.1);
                                let img_h = (p01.0 - p00.0).hypot(p01.1 - p00.1);
                                let area_ratio =
                                    (img_w * img_h) / (self.page_w * self.page_h).max(1.0);
                                self.images.push(ImagePlacement {
                                    obj: xobj_ref,
                                    area_ratio,
                                    width_px: w_px,
                                    height_px: h_px,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
            operands.clear();
        }
        Ok(())
    }

    fn emit_text_run(
        &mut self,
        gs: &GraphicsState,
        tm: &mut Matrix,
        font: &ResolvedFont,
        raw: &[u8],
    ) {
        if raw.is_empty() {
            return;
        }
        let (text, width_1000, spaces) = font.decode_and_measure(raw);
        let char_count = text.chars().count();
        let tx = ((width_1000 / 1000.0) * gs.font_size
            + (char_count as f64) * gs.char_space
            + (spaces as f64) * gs.word_space)
            * gs.horiz_scale;

        let trm = Matrix([
            gs.font_size * gs.horiz_scale,
            0.0,
            0.0,
            gs.font_size,
            0.0,
            gs.text_rise,
        ])
        .concat(*tm)
        .concat(gs.ctm);

        let full = trm.concat(self.page_xform);
        let eff_size = full.0[0].hypot(full.0[1]).max(full.0[2].hypot(full.0[3])).max(1.0);
        // Check rotation of the baseline vector (a, b) in upright top-down coordinates
        let angle_deg = full.0[1].atan2(full.0[0]).to_degrees().abs();
        let rotated = angle_deg > 15.0 && (180.0 - angle_deg).abs() > 15.0;

        let p_start = self.to_page(tm.concat(gs.ctm), 0.0, gs.text_rise);
        let p_end = self.to_page(tm.concat(gs.ctm), tx, gs.text_rise);

        // Advance text matrix by tx
        *tm = Matrix::translate(tx, 0.0).concat(*tm);

        if text.trim().is_empty() {
            return;
        }
        let x0 = p_start.0.min(p_end.0);
        let x1 = p_start.0.max(p_end.0).max(x0 + eff_size * 0.35);
        let baseline_y = (p_start.1 + p_end.1) * 0.5;
        let y_top = baseline_y - eff_size * 0.80;
        let y_bottom = baseline_y + eff_size * 0.22;
        if !(x0.is_finite()
            && x1.is_finite()
            && y_top.is_finite()
            && y_bottom.is_finite()
            && baseline_y.is_finite()
            && eff_size.is_finite()
            && gs.visible(x0, y_top, x1, y_bottom))
        {
            return;
        }

        self.spans.push(TextSpan {
            text,
            x0,
            x1,
            y_top,
            y_bottom,
            baseline_y,
            font_size: eff_size,
            rotated,
        });
    }

    fn emit_tj_array(
        &mut self,
        gs: &GraphicsState,
        tm: &mut Matrix,
        font: &ResolvedFont,
        arr: &[PdfObj],
    ) {
        let mut buf_text = String::new();
        let mut run_start_x = 0.0f64;
        let mut run_end_x = 0.0f64;
        let mut run_baseline_y = 0.0f64;
        let mut run_size = gs.font_size;
        let mut run_rotated = false;
        let mut has_run = false;

        let flush = |spans: &mut Vec<TextSpan>,
                     buf_text: &mut String,
                     has_run: &mut bool,
                     run_start_x: f64,
                     run_end_x: f64,
                     run_baseline_y: f64,
                     run_size: f64,
                     rotated: bool| {
            if *has_run && !buf_text.trim().is_empty() {
                let x0 = run_start_x.min(run_end_x);
                let x1 = run_start_x.max(run_end_x).max(x0 + run_size * 0.35);
                let y_top = run_baseline_y - run_size * 0.80;
                let y_bottom = run_baseline_y + run_size * 0.22;
                if x0.is_finite()
                    && x1.is_finite()
                    && y_top.is_finite()
                    && y_bottom.is_finite()
                    && run_baseline_y.is_finite()
                    && run_size.is_finite()
                    && gs.visible(x0, y_top, x1, y_bottom)
                {
                    spans.push(TextSpan {
                        text: std::mem::take(buf_text),
                        x0,
                        x1,
                        y_top,
                        y_bottom,
                        baseline_y: run_baseline_y,
                        font_size: run_size,
                        rotated,
                    });
                } else {
                    buf_text.clear();
                }
            } else {
                buf_text.clear();
            }
            *has_run = false;
        };

        for item in arr {
            match item {
                PdfObj::Str(raw) => {
                    if raw.is_empty() {
                        continue;
                    }
                    let (text, width_1000, spaces) = font.decode_and_measure(raw);
                    let char_count = text.chars().count();
                    let tx = ((width_1000 / 1000.0) * gs.font_size
                        + (char_count as f64) * gs.char_space
                        + (spaces as f64) * gs.word_space)
                        * gs.horiz_scale;
                    let trm = Matrix([
                        gs.font_size * gs.horiz_scale,
                        0.0,
                        0.0,
                        gs.font_size,
                        0.0,
                        gs.text_rise,
                    ])
                    .concat(*tm)
                    .concat(gs.ctm)
                    .concat(self.page_xform);
                    let eff_size = trm.0[0].hypot(trm.0[1]).max(trm.0[2].hypot(trm.0[3])).max(1.0);
                    let angle_deg = trm.0[1].atan2(trm.0[0]).to_degrees().abs();
                    let rotated = angle_deg > 15.0 && (180.0 - angle_deg).abs() > 15.0;

                    let p_start = self.to_page(tm.concat(gs.ctm), 0.0, gs.text_rise);
                    let p_end = self.to_page(tm.concat(gs.ctm), tx, gs.text_rise);
                    *tm = Matrix::translate(tx, 0.0).concat(*tm);

                    if !has_run {
                        run_start_x = p_start.0;
                        run_end_x = p_end.0;
                        run_baseline_y = (p_start.1 + p_end.1) * 0.5;
                        run_size = eff_size;
                        run_rotated = rotated;
                        has_run = true;
                    } else {
                        run_end_x = p_end.0;
                    }
                    buf_text.push_str(&text);
                }
                PdfObj::Int(_) | PdfObj::Real(_) => {
                    if let Some(adj) = item.as_f64() {
                        // In PDF TJ, positive numbers move left, negative numbers move right!
                        let tx = (-adj / 1000.0) * gs.font_size * gs.horiz_scale;
                        *tm = Matrix::translate(tx, 0.0).concat(*tm);
                        if has_run {
                            if adj <= -650.0 || adj >= 650.0 {
                                // Large column jump: split into a new TextSpan!
                                flush(
                                    &mut self.spans,
                                    &mut buf_text,
                                    &mut has_run,
                                    run_start_x,
                                    run_end_x,
                                    run_baseline_y,
                                    run_size,
                                    run_rotated,
                                );
                            } else if adj <= -180.0 && !buf_text.ends_with(' ') {
                                buf_text.push(' ');
                                let p_cur = self.to_page(tm.concat(gs.ctm), 0.0, gs.text_rise);
                                run_end_x = p_cur.0;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        flush(
            &mut self.spans,
            &mut buf_text,
            &mut has_run,
            run_start_x,
            run_end_x,
            run_baseline_y,
            run_size,
            run_rotated,
        );
    }
}

fn lookup_font<'a>(
    doc: &mut PdfDoc<'_>,
    font_dict: &HashMap<String, PdfObj>,
    cache: &'a mut HashMap<String, ResolvedFont>,
    name: &str,
    ctl: &SplitControl,
) -> std::result::Result<&'a ResolvedFont, PdfImportError> {
    if !cache.contains_key(name) {
        let resolved = match font_dict.get(name) {
            Some(obj) => resolve_font(doc, obj, ctl)?,
            None => ResolvedFont::fallback(),
        };
        cache.insert(name.to_owned(), resolved);
    }
    Ok(&cache[name])
}

fn read_page_contents(
    doc: &mut PdfDoc<'_>,
    page_dict: &HashMap<String, PdfObj>,
) -> std::result::Result<Vec<u8>, PdfImportError> {
    let Some(contents_ref) = page_dict.get("Contents").cloned() else {
        return Ok(Vec::new());
    };
    let resolved = doc.resolve(&contents_ref, 0)?;
    match resolved {
        PdfObj::Stream { dict, data } => doc.decode_stream_bytes(&dict, &data, 0),
        PdfObj::Array(arr) => {
            let mut joined = Vec::new();
            for item in arr {
                if let Ok(PdfObj::Stream { dict, data }) = doc.resolve(&item, 0) {
                    let part = doc.decode_stream_bytes(&dict, &data, 0)?;
                    if !joined.is_empty() {
                        joined.push(b'\n');
                    }
                    joined.extend_from_slice(&part);
                }
            }
            Ok(joined)
        }
        _ => Ok(Vec::new()),
    }
}

// ============================================================================
// 8. 双策略表格重建（GridLines 有框线 + 合并格；TextLayout 无线/三线表）
// ============================================================================

#[derive(Clone, Debug)]
struct GridTableResult {
    rows: Vec<Vec<String>>,
    merges: Vec<MergeRect>,
    assigned_chars: usize,
}

fn snap_merge_h_lines(raw: &[HLine], tol: f64) -> Vec<HLine> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut sorted = raw.to_vec();
    sorted.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x0.total_cmp(&b.x0)));
    let mut groups: Vec<Vec<HLine>> = Vec::new();
    for seg in sorted {
        if let Some(last) = groups.last_mut()
            && (seg.y - last[0].y).abs() <= tol
        {
            last.push(seg);
        } else {
            groups.push(vec![seg]);
        }
    }
    let mut out = Vec::new();
    for mut g in groups {
        let mut w_sum = 0.0f64;
        let mut y_sum = 0.0f64;
        for s in &g {
            let len = (s.x1 - s.x0).max(1.0);
            w_sum += len;
            y_sum += s.y * len;
        }
        let y = y_sum / w_sum.max(1.0);
        g.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut cur_x0 = g[0].x0;
        let mut cur_x1 = g[0].x1;
        for s in g.iter().skip(1) {
            if s.x0 <= cur_x1 + 3.0 {
                cur_x1 = cur_x1.max(s.x1);
            } else {
                out.push(HLine {
                    y,
                    x0: cur_x0,
                    x1: cur_x1,
                });
                cur_x0 = s.x0;
                cur_x1 = s.x1;
            }
        }
        out.push(HLine {
            y,
            x0: cur_x0,
            x1: cur_x1,
        });
    }
    out
}

fn snap_merge_v_lines(raw: &[VLine], tol: f64) -> Vec<VLine> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut sorted = raw.to_vec();
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y0.total_cmp(&b.y0)));
    let mut groups: Vec<Vec<VLine>> = Vec::new();
    for seg in sorted {
        if let Some(last) = groups.last_mut()
            && (seg.x - last[0].x).abs() <= tol
        {
            last.push(seg);
        } else {
            groups.push(vec![seg]);
        }
    }
    let mut out = Vec::new();
    for mut g in groups {
        let mut w_sum = 0.0f64;
        let mut x_sum = 0.0f64;
        for s in &g {
            let len = (s.y1 - s.y0).max(1.0);
            w_sum += len;
            x_sum += s.x * len;
        }
        let x = x_sum / w_sum.max(1.0);
        g.sort_by(|a, b| a.y0.total_cmp(&b.y0));
        let mut cur_y0 = g[0].y0;
        let mut cur_y1 = g[0].y1;
        for s in g.iter().skip(1) {
            if s.y0 <= cur_y1 + 3.0 {
                cur_y1 = cur_y1.max(s.y1);
            } else {
                out.push(VLine {
                    x,
                    y0: cur_y0,
                    y1: cur_y1,
                });
                cur_y0 = s.y0;
                cur_y1 = s.y1;
            }
        }
        out.push(VLine {
            x,
            y0: cur_y0,
            y1: cur_y1,
        });
    }
    out
}

fn dedup_coords(mut vals: Vec<f64>, min_gap: f64) -> Vec<f64> {
    vals.sort_by(f64::total_cmp);
    let mut out: Vec<f64> = Vec::new();
    for v in vals {
        if let Some(last) = out.last_mut()
            && (v - *last).abs() < min_gap
        {
            *last = (*last + v) * 0.5;
        } else {
            out.push(v);
        }
    }
    out
}

fn has_vertical_wall(v_lines: &[VLine], x: f64, y0: f64, y1: f64, tol: f64) -> bool {
    let height = (y1 - y0).max(1.0);
    let mut covered = 0.0f64;
    for v in v_lines {
        if (v.x - x).abs() <= tol {
            let lo = v.y0.max(y0);
            let hi = v.y1.min(y1);
            if hi > lo {
                covered += hi - lo;
            }
        }
    }
    covered >= height * 0.45
}

fn has_horizontal_wall(h_lines: &[HLine], y: f64, x0: f64, x1: f64, tol: f64) -> bool {
    let width = (x1 - x0).max(1.0);
    let mut covered = 0.0f64;
    for h in h_lines {
        if (h.y - y).abs() <= tol {
            let lo = h.x0.max(x0);
            let hi = h.x1.min(x1);
            if hi > lo {
                covered += hi - lo;
            }
        }
    }
    covered >= width * 0.45
}

fn reconstruct_grid_lines(
    raw_h: &[HLine],
    raw_v: &[VLine],
    spans: &[TextSpan],
) -> Option<GridTableResult> {
    let h_lines = snap_merge_h_lines(raw_h, 2.2);
    let v_lines = snap_merge_v_lines(raw_v, 2.2);
    if h_lines.len() < 3
        || v_lines.len() < 3
        || h_lines.len().saturating_mul(v_lines.len()) > MAX_LINE_COMPARISONS
    {
        return None;
    }

    const INTERSECT_TOL: f64 = 3.5;
    // Keep lines that form part of a real grid (intersecting >= 2 perpendicular lines)
    let grid_h: Vec<HLine> = h_lines
        .iter()
        .copied()
        .filter(|h| {
            let hits = v_lines
                .iter()
                .filter(|v| {
                    v.x >= h.x0 - INTERSECT_TOL
                        && v.x <= h.x1 + INTERSECT_TOL
                        && h.y >= v.y0 - INTERSECT_TOL
                        && h.y <= v.y1 + INTERSECT_TOL
                })
                .count();
            hits >= 2
        })
        .collect();
    let grid_v: Vec<VLine> = v_lines
        .iter()
        .copied()
        .filter(|v| {
            let hits = grid_h
                .iter()
                .filter(|h| {
                    v.x >= h.x0 - INTERSECT_TOL
                        && v.x <= h.x1 + INTERSECT_TOL
                        && h.y >= v.y0 - INTERSECT_TOL
                        && h.y <= v.y1 + INTERSECT_TOL
                })
                .count();
            hits >= 2
        })
        .collect();

    if grid_h.len() < 3 || grid_v.len() < 3 {
        return None;
    }

    let xs = dedup_coords(grid_v.iter().map(|v| v.x).collect(), 4.5);
    let ys = dedup_coords(grid_h.iter().map(|h| h.y).collect(), 4.5);
    if xs.len() < 3 || ys.len() < 3 || xs.len() > MAX_GRID_BOUNDARIES || ys.len() > MAX_GRID_BOUNDARIES
    {
        return None;
    }

    let n_rows = ys.len() - 1;
    let n_cols = xs.len() - 1;
    let n_cells = n_rows.saturating_mul(n_cols);
    // Finding merged cells scans the ruling lines once per cell edge.
    if n_rows < 2
        || n_cols < 2
        || n_cells > 250_000
        || n_cells.saturating_mul(grid_h.len() + grid_v.len()) > MAX_LINE_COMPARISONS * 20
    {
        return None;
    }

    // Detect merged cells by BFS across missing internal horizontal/vertical dividing walls
    let mut visited = vec![vec![false; n_cols]; n_rows];
    let mut owner = vec![vec![(0usize, 0usize); n_cols]; n_rows];
    let mut merges: Vec<MergeRect> = Vec::new();

    for r0 in 0..n_rows {
        for c0 in 0..n_cols {
            if visited[r0][c0] {
                continue;
            }
            let mut comp = Vec::new();
            let mut queue = VecDeque::new();
            visited[r0][c0] = true;
            queue.push_back((r0, c0));
            let (mut min_r, mut max_r, mut min_c, mut max_c) = (r0, r0, c0, c0);
            while let Some((r, c)) = queue.pop_front() {
                comp.push((r, c));
                min_r = min_r.min(r);
                max_r = max_r.max(r);
                min_c = min_c.min(c);
                max_c = max_c.max(c);

                // Right neighbor (missing vertical wall at xs[c+1])
                if c + 1 < n_cols
                    && !visited[r][c + 1]
                    && !has_vertical_wall(&grid_v, xs[c + 1], ys[r], ys[r + 1], 3.0)
                {
                    visited[r][c + 1] = true;
                    queue.push_back((r, c + 1));
                }
                // Left neighbor
                if c > 0
                    && !visited[r][c - 1]
                    && !has_vertical_wall(&grid_v, xs[c], ys[r], ys[r + 1], 3.0)
                {
                    visited[r][c - 1] = true;
                    queue.push_back((r, c - 1));
                }
                // Bottom neighbor (missing horizontal wall at ys[r+1])
                if r + 1 < n_rows
                    && !visited[r + 1][c]
                    && !has_horizontal_wall(&grid_h, ys[r + 1], xs[c], xs[c + 1], 3.0)
                {
                    visited[r + 1][c] = true;
                    queue.push_back((r + 1, c));
                }
                // Top neighbor
                if r > 0
                    && !visited[r - 1][c]
                    && !has_horizontal_wall(&grid_h, ys[r], xs[c], xs[c + 1], 3.0)
                {
                    visited[r - 1][c] = true;
                    queue.push_back((r - 1, c));
                }
            }
            let expected_area = (max_r - min_r + 1) * (max_c - min_c + 1);
            if comp.len() == expected_area && (max_r > min_r || max_c > min_c) {
                for &(r, c) in &comp {
                    owner[r][c] = (min_r, min_c);
                }
                merges.push((min_r as u32, min_c as u32, max_r as u32, max_c as u32));
            } else {
                // Non-rectangular open area (e.g. partial outer frame): treat cells individually
                for &(r, c) in &comp {
                    owner[r][c] = (r, c);
                }
            }
        }
    }

    // Assign text spans into cells by center point
    let mut buckets: Vec<Vec<Vec<&TextSpan>>> = vec![vec![Vec::new(); n_cols]; n_rows];
    let mut assigned_chars = 0usize;
    let x_min = xs[0] - 2.5;
    let x_max = *xs.last().unwrap() + 2.5;
    let y_min = ys[0] - 2.5;
    let y_max = *ys.last().unwrap() + 2.5;

    for sp in spans {
        if sp.rotated {
            continue;
        }
        let cx = (sp.x0 + sp.x1) * 0.5;
        let cy = (sp.y_top + sp.y_bottom) * 0.5;
        if cx < x_min || cx > x_max || cy < y_min || cy > y_max {
            continue;
        }
        let c = find_band(&xs, cx).min(n_cols - 1);
        let r = find_band(&ys, cy).min(n_rows - 1);
        let (ar, ac) = owner[r][c];
        buckets[ar][ac].push(sp);
        assigned_chars += sp.text.chars().filter(|ch| !ch.is_whitespace()).count();
    }

    let mut rows = vec![vec![String::new(); n_cols]; n_rows];
    for r in 0..n_rows {
        for c in 0..n_cols {
            if !buckets[r][c].is_empty() {
                rows[r][c] = join_cell_spans(&buckets[r][c]);
            }
        }
    }

    let (rows, merges) = trim_empty_table(rows, merges);
    if rows.is_empty() {
        return None;
    }
    Some(GridTableResult {
        rows,
        merges,
        assigned_chars,
    })
}

fn find_band(coords: &[f64], val: f64) -> usize {
    let n_bands = coords.len().saturating_sub(1);
    if n_bands == 0 {
        return 0;
    }
    let idx = coords.partition_point(|&v| v <= val);
    idx.saturating_sub(1).min(n_bands - 1)
}

fn join_inline_fragments(fragments: &[&TextSpan]) -> String {
    let mut out = String::new();
    let mut prev_x1: Option<f64> = None;
    let mut prev_cjk = false;
    for sp in fragments {
        let piece = sp.text.as_str();
        if piece.is_empty() {
            continue;
        }
        let first_char = piece.chars().next().unwrap_or(' ');
        let cur_cjk = is_wide_char(first_char);
        if let Some(px1) = prev_x1 {
            let gap = sp.x0 - px1;
            let already_spaced = out.ends_with(char::is_whitespace) || first_char.is_whitespace();
            let space_thresh = if prev_cjk && cur_cjk {
                sp.font_size * 0.55
            } else {
                sp.font_size * 0.22
            };
            if !already_spaced && gap > space_thresh {
                out.push(' ');
            }
        }
        out.push_str(piece);
        prev_x1 = Some(sp.x1);
        prev_cjk = piece.chars().last().is_some_and(is_wide_char);
    }
    out.trim().to_owned()
}

fn join_cell_spans(spans: &[&TextSpan]) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&TextSpan> = spans.to_vec();
    sorted.sort_by(|a, b| {
        a.baseline_y
            .total_cmp(&b.baseline_y)
            .then(a.x0.total_cmp(&b.x0))
    });
    let mut lines: Vec<Vec<&TextSpan>> = Vec::new();
    for sp in sorted {
        if let Some(last_line) = lines.last_mut() {
            let ref_y = last_line[0].baseline_y;
            let tol = (last_line[0].font_size.max(sp.font_size) * 0.50).max(2.5);
            if (sp.baseline_y - ref_y).abs() <= tol {
                last_line.push(sp);
                continue;
            }
        }
        lines.push(vec![sp]);
    }
    let mut rendered_lines = Vec::with_capacity(lines.len());
    for mut line in lines {
        line.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let s = join_inline_fragments(&line);
        if !s.is_empty() {
            rendered_lines.push(s);
        }
    }
    rendered_lines.join("\n")
}

#[derive(Clone, Debug)]
struct RowToken {
    text: String,
    x0: f64,
    x1: f64,
    font_size: f64,
}

fn reconstruct_text_layout(
    spans: &[TextSpan],
    ctl: &SplitControl,
) -> std::result::Result<Vec<Vec<String>>, PdfImportError> {
    let mut active: Vec<&TextSpan> = spans.iter().filter(|s| !s.rotated).collect();
    if active.is_empty() {
        active = spans.iter().collect();
    }
    if active.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Cluster text spans into visual rows by baseline Y
    active.sort_by(|a, b| {
        a.baseline_y
            .total_cmp(&b.baseline_y)
            .then(a.x0.total_cmp(&b.x0))
    });
    let mut visual_rows: Vec<Vec<&TextSpan>> = Vec::new();
    // Running baseline sum and largest font of the last row.
    let (mut sum_y, mut max_sz) = (0.0f64, 0.0f64);
    for (i, sp) in active.into_iter().enumerate() {
        if i.is_multiple_of(4096) && ctl.is_cancelled() {
            return Err(PdfImportError::Cancelled);
        }
        if let Some(last) = visual_rows.last_mut() {
            let avg_y = sum_y / (last.len() as f64);
            let tol = (max_sz.max(sp.font_size) * 0.45).max(2.5);
            if (sp.baseline_y - avg_y).abs() <= tol {
                last.push(sp);
                sum_y += sp.baseline_y;
                max_sz = max_sz.max(sp.font_size);
                continue;
            }
        }
        visual_rows.push(vec![sp]);
        (sum_y, max_sz) = (sp.baseline_y, sp.font_size.max(0.0));
    }

    // 2. Within each row, merge closely-spaced spans into intra-column tokens
    let mut token_rows: Vec<Vec<RowToken>> = Vec::with_capacity(visual_rows.len());
    for mut row in visual_rows {
        row.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut tokens: Vec<RowToken> = Vec::new();
        let mut cur_frags: Vec<&TextSpan> = Vec::new();
        for sp in row {
            if let Some(&prev) = cur_frags.last() {
                let gap = sp.x0 - prev.x1;
                let ref_sz = prev.font_size.max(sp.font_size);
                // Column gutter is typically >= 0.85 * font_size (or >= 7pt).
                let merge_thresh = (ref_sz * 0.72).max(5.0);
                if gap <= merge_thresh {
                    cur_frags.push(sp);
                    continue;
                }
                let text = join_inline_fragments(&cur_frags);
                if !text.is_empty() {
                    let x0 = cur_frags.first().unwrap().x0;
                    let x1 = cur_frags.iter().map(|f| f.x1).fold(x0, f64::max);
                    let fsz = cur_frags.iter().map(|f| f.font_size).fold(0.0f64, f64::max);
                    tokens.push(RowToken {
                        text,
                        x0,
                        x1,
                        font_size: fsz,
                    });
                }
                cur_frags.clear();
            }
            cur_frags.push(sp);
        }
        if !cur_frags.is_empty() {
            let text = join_inline_fragments(&cur_frags);
            if !text.is_empty() {
                let x0 = cur_frags.first().unwrap().x0;
                let x1 = cur_frags.iter().map(|f| f.x1).fold(x0, f64::max);
                let fsz = cur_frags.iter().map(|f| f.font_size).fold(0.0f64, f64::max);
                tokens.push(RowToken {
                    text,
                    x0,
                    x1,
                    font_size: fsz,
                });
            }
        }
        if !tokens.is_empty() {
            token_rows.push(tokens);
        }
    }
    if token_rows.is_empty() {
        return Ok(Vec::new());
    }

    // 3. Discover global column bands using multi-token rows (excludes single-span banner titles!)
    let multi_rows: Vec<&Vec<RowToken>> = token_rows.iter().filter(|r| r.len() >= 2).collect();
    let sample_rows: Vec<&Vec<RowToken>> = if !multi_rows.is_empty() {
        multi_rows
    } else {
        token_rows.iter().collect()
    };

    let mut col_bands = discover_column_bands(&sample_rows);
    if token_rows.len().saturating_mul(col_bands.len()) > MAX_LAYOUT_CELLS {
        // Not a table. Keep the text, one line per row, instead of allocating a huge empty grid.
        col_bands.truncate(1);
    }
    let n_cols = col_bands.len().max(1);
    if ctl.is_cancelled() {
        return Err(PdfImportError::Cancelled);
    }

    // 4. Assign every row's tokens to column bands
    let mut out_rows: Vec<Vec<String>> = Vec::with_capacity(token_rows.len());
    for row in token_rows {
        let mut cells = vec![String::new(); n_cols];
        // Single-token wide banner title (spans multiple columns): place in column 0 cleanly
        if row.len() == 1 && n_cols > 1 {
            let tok = &row[0];
            let overlapped = col_bands
                .iter()
                .filter(|&&(bx0, bx1)| tok.x1 > bx0 && tok.x0 < bx1)
                .count();
            if overlapped >= 2 {
                cells[0] = tok.text.clone();
                out_rows.push(cells);
                continue;
            }
        }
        for tok in row {
            let col_idx = assign_token_to_band(&tok, &col_bands);
            if !cells[col_idx].is_empty() {
                let prev_cjk = cells[col_idx].chars().last().is_some_and(is_wide_char);
                let next_cjk = tok.text.chars().next().is_some_and(is_wide_char);
                if !(prev_cjk && next_cjk) {
                    cells[col_idx].push(' ');
                }
            }
            cells[col_idx].push_str(&tok.text);
        }
        out_rows.push(cells);
    }

    let (trimmed, _) = trim_empty_table(out_rows, Vec::new());
    Ok(trimmed)
}

fn discover_column_bands(rows: &[&Vec<RowToken>]) -> Vec<(f64, f64)> {
    // Primary method: X-interval union projection across multi-token rows (with 1pt inset).
    let mut intervals: Vec<(f64, f64)> = Vec::new();
    for row in rows {
        for tok in *row {
            if !tok.x0.is_finite() || !tok.x1.is_finite() {
                continue;
            }
            let inset = ((tok.x1 - tok.x0) * 0.04).min(1.0);
            intervals.push((tok.x0 + inset, (tok.x1 - inset).max(tok.x0 + 0.5)));
        }
    }
    if intervals.is_empty() {
        return vec![(0.0, 1000.0)];
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    // Merge overlapping intervals into column bands
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (x0, x1) in intervals {
        if let Some(last) = merged.last_mut()
            && x0 <= last.1 + 2.0
        {
            last.1 = last.1.max(x1);
        } else {
            merged.push((x0, x1));
        }
    }

    let max_tokens_in_row = rows.iter().map(|r| r.len()).max().unwrap_or(1);
    if merged.len() >= max_tokens_in_row || max_tokens_in_row <= 1 {
        return merged;
    }

    // Secondary refinement (handles right-aligned financial tables where a wide header/subtotal
    // bridges an otherwise consistent whitespace gutter between adjacent columns):
    // Find split X coordinates supported by intra-row gaps across rows.
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut gaps: Vec<(f64, f64)> = Vec::new();
    for row in rows {
        for tok in *row {
            if tok.x0.is_finite() && tok.x1.is_finite() {
                min_x = min_x.min(tok.x0);
                max_x = max_x.max(tok.x1);
            }
        }
        for pair in row.windows(2) {
            let g0 = pair[0].x1;
            let g1 = pair[1].x0;
            if !(g0.is_finite()
                && g1.is_finite()
                && pair[0].font_size.is_finite()
                && pair[1].font_size.is_finite())
            {
                continue;
            }
            let min_gap = (pair[0].font_size.max(pair[1].font_size) * 0.65).max(4.0);
            if g1 - g0 >= min_gap {
                gaps.push((g0, g1));
            }
        }
    }
    if gaps.is_empty() || !min_x.is_finite() || !max_x.is_finite() {
        return merged;
    }

    // Score integer-pt X positions inside gaps that do not slice through many tokens.
    // Validate bounds in f64/i64 before converting so extreme or infinite coordinates
    // can never overflow i32 into an OOM allocation or out-of-bounds index panic.
    const MAX_EXACT_COORD: f64 = 1e15;
    let lo_f = min_x.floor();
    let hi_f = max_x.ceil();
    if !lo_f.is_finite()
        || !hi_f.is_finite()
        || lo_f.abs() > MAX_EXACT_COORD
        || hi_f.abs() > MAX_EXACT_COORD
    {
        return merged;
    }
    let span_f = hi_f - lo_f;
    if !span_f.is_finite() || span_f <= 0.0 || span_f > 10_000.0 {
        return merged;
    }
    let x_lo = lo_f as i64;
    let x_hi = hi_f as i64;
    let Some(span_i) = x_hi.checked_sub(x_lo) else {
        return merged;
    };
    if !(1..=10_000).contains(&span_i) {
        return merged;
    }
    let width = (span_i + 1) as usize;
    let mut gap_votes = vec![0i32; width];
    let mut tok_cross = vec![0i32; width];
    for &(g0, g1) in &gaps {
        if !g0.is_finite() || !g1.is_finite() {
            continue;
        }
        let a = g0.ceil().clamp(lo_f, hi_f) as i64;
        let b = g1.floor().clamp(lo_f, hi_f) as i64;
        if a <= b {
            for x in a..=b {
                let idx = (x - x_lo) as usize;
                if idx < width {
                    gap_votes[idx] += 1;
                }
            }
        }
    }
    for row in rows {
        for tok in *row {
            if !tok.x0.is_finite() || !tok.x1.is_finite() {
                continue;
            }
            let a = (tok.x0 + 2.0).ceil().clamp(lo_f, hi_f) as i64;
            let b = (tok.x1 - 2.0).floor().clamp(lo_f, hi_f) as i64;
            if a <= b {
                for x in a..=b {
                    let idx = (x - x_lo) as usize;
                    if idx < width {
                        tok_cross[idx] += 1;
                    }
                }
            }
        }
    }

    // Greedily pick strong gutter peaks where gap_votes dominates tok_cross
    let n_rows = rows.len() as i32;
    let min_votes = (n_rows / 3).max(1);
    let mut cuts: Vec<f64> = Vec::new();
    let mut i = 0usize;
    while i < width {
        if gap_votes[i] >= min_votes && tok_cross[i] * 3 <= gap_votes[i] {
            let start = i;
            while i < width && gap_votes[i] >= min_votes && tok_cross[i] * 3 <= gap_votes[i] {
                i += 1;
            }
            // Pick center of peak region
            let best_score = (start..i)
                .map(|k| gap_votes[k] * 4 - tok_cross[k] * 6)
                .max()
                .unwrap_or(0);
            let best_positions: Vec<usize> = (start..i)
                .filter(|&k| gap_votes[k] * 4 - tok_cross[k] * 6 == best_score)
                .collect();
            let mid = best_positions[best_positions.len() / 2];
            cuts.push((x_lo + mid as i64) as f64);
        } else {
            i += 1;
        }
    }
    if cuts.is_empty() {
        return merged;
    }
    let mut bands = Vec::with_capacity(cuts.len() + 1);
    let mut prev = min_x;
    for cut in cuts {
        if cut > prev + 2.0 {
            bands.push((prev, cut));
            prev = cut;
        }
    }
    bands.push((prev, max_x.max(prev + 2.0)));
    bands
}

fn assign_token_to_band(tok: &RowToken, bands: &[(f64, f64)]) -> usize {
    let mut best_idx = 0usize;
    let mut best_overlap = -1.0f64;
    let tc = (tok.x0 + tok.x1) * 0.5;
    for (idx, &(bx0, bx1)) in bands.iter().enumerate() {
        let ov = (tok.x1.min(bx1) - tok.x0.max(bx0)).max(0.0);
        if ov > best_overlap {
            best_overlap = ov;
            best_idx = idx;
        }
    }
    if best_overlap > 0.0 {
        return best_idx;
    }
    // Nearest band center
    let mut best_dist = f64::INFINITY;
    for (idx, &(bx0, bx1)) in bands.iter().enumerate() {
        let bc = (bx0 + bx1) * 0.5;
        let d = (tc - bc).abs();
        if d < best_dist {
            best_dist = d;
            best_idx = idx;
        }
    }
    best_idx
}

fn trim_empty_table(
    mut rows: Vec<Vec<String>>,
    mut merges: Vec<MergeRect>,
) -> (Vec<Vec<String>>, Vec<MergeRect>) {
    let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if rows.is_empty() || n_cols == 0 {
        return (Vec::new(), Vec::new());
    }
    for row in &mut rows {
        row.resize(n_cols, String::new());
    }
    // Trim leading/trailing completely empty rows
    let mut r_start = 0usize;
    while r_start < rows.len() && rows[r_start].iter().all(|s| s.trim().is_empty()) {
        r_start += 1;
    }
    let mut r_end = rows.len();
    while r_end > r_start && rows[r_end - 1].iter().all(|s| s.trim().is_empty()) {
        r_end -= 1;
    }
    if r_start >= r_end {
        return (Vec::new(), Vec::new());
    }
    let mut c_start = 0usize;
    while c_start < n_cols
        && (r_start..r_end).all(|r| rows[r][c_start].trim().is_empty())
    {
        c_start += 1;
    }
    let mut c_end = n_cols;
    while c_end > c_start
        && (r_start..r_end).all(|r| rows[r][c_end - 1].trim().is_empty())
    {
        c_end -= 1;
    }
    if c_start >= c_end {
        return (Vec::new(), Vec::new());
    }
    let out_rows: Vec<Vec<String>> = rows[r_start..r_end]
        .iter()
        .map(|row| row[c_start..c_end].to_vec())
        .collect();
    let max_r = (r_end - r_start - 1) as u32;
    let max_c = (c_end - c_start - 1) as u32;
    merges.retain_mut(|m| {
        if m.2 < r_start as u32
            || m.0 >= r_end as u32
            || m.3 < c_start as u32
            || m.1 >= c_end as u32
        {
            return false;
        }
        m.0 = m.0.saturating_sub(r_start as u32);
        m.2 = (m.2.saturating_sub(r_start as u32)).min(max_r);
        m.1 = m.1.saturating_sub(c_start as u32);
        m.3 = (m.3.saturating_sub(c_start as u32)).min(max_c);
        m.2 > m.0 || m.3 > m.1
    });
    (out_rows, merges)
}

// ============================================================================
// 9. 扫描页光栅图提取与纯 Rust PNG 编码器
// ============================================================================

/// 提取 PDF 指定页（0 基）中最大的光栅图片，返回可直接传给多模态 AI 的 JPEG 或 PNG 字节。
pub fn extract_page_raster_image(
    pdf_bytes: &[u8],
    page_index: usize,
    password: Option<&str>,
) -> std::result::Result<ExtractedRasterImage, PdfImportError> {
    let mut doc = PdfDoc::open(pdf_bytes, password)?;
    let pages = doc.collect_pages()?;
    let page = pages.get(page_index).ok_or_else(|| {
        PdfImportError::EmptyResult(format!(
            "第 {} 页不存在（文档共 {} 页）",
            page_index + 1,
            pages.len()
        ))
    })?;
    let box_rect = page.props.crop_box.unwrap_or(page.props.media_box);
    let mut extractor = PageExtractor::new(box_rect, page.props.rotate);
    let content_bytes = read_page_contents(&mut doc, &page.dict)?;
    let mut visited_forms = HashSet::new();
    let mut font_cache = HashMap::new();
    let ctl = SplitControl::default();
    extractor.interpret_stream(
        &mut doc,
        &content_bytes,
        &page.props.resources,
        Matrix::IDENTITY,
        None,
        0,
        &mut visited_forms,
        &mut font_cache,
        &ctl,
    )?;

    // Also inspect direct page /Resources /XObject if page content stream omitted explicit placement size
    let mut best = extractor
        .images
        .into_iter()
        .max_by(|a, b| a.area_ratio.total_cmp(&b.area_ratio));
    if best.is_none()
        && let Some(xobjs_ref) = page.props.resources.get("XObject").cloned()
        && let Ok(PdfObj::Dict(xmap)) = doc.resolve(&xobjs_ref, 0)
    {
        for obj in xmap.values() {
            if let Ok(PdfObj::Stream { dict, .. }) = doc.resolve(obj, 0)
                && dict.get("Subtype").and_then(PdfObj::as_name) == Some("Image")
            {
                let w = dict.get("Width").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
                let h = dict.get("Height").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
                best = Some(ImagePlacement {
                    obj: obj.clone(),
                    area_ratio: 1.0,
                    width_px: w,
                    height_px: h,
                });
                break;
            }
        }
    }

    let placement = best.ok_or_else(|| {
        PdfImportError::EmptyResult(format!("第 {} 页未检测到可提取的光栅图片", page_index + 1))
    })?;
    let PdfObj::Stream { dict, data } = doc.resolve(&placement.obj, 0)? else {
        return Err(PdfImportError::CorruptStructure("图片 XObject 不是流对象".into()));
    };
    let width = dict.get("Width").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
    let height = dict.get("Height").and_then(PdfObj::as_int).unwrap_or(0).max(0) as u32;
    if width == 0 || height == 0 || (width as usize).saturating_mul(height as usize) > MAX_IMAGE_PIXELS
    {
        return Err(PdfImportError::CorruptStructure("图片分辨率无效或超过安全上限".into()));
    }

    // Check if the stream ends in DCTDecode (JPEG)
    let filter_names = extract_filter_names(&mut doc, &dict);
    if filter_names.last().map(String::as_str) == Some("DCTDecode")
        || filter_names.last().map(String::as_str) == Some("DCT")
    {
        // Decode any outer filters (like FlateDecode before DCTDecode), leaving JPEG bytes intact
        let jpeg_bytes = doc.decode_stream_bytes(&dict, &data, 0)?;
        return Ok(ExtractedRasterImage {
            bytes: jpeg_bytes,
            mime_type: "image/jpeg",
            width,
            height,
        });
    }

    // Otherwise decode uncompressed / FlateDecode bitmap and encode as standard PNG!
    let raw_pixels = doc.decode_stream_bytes(&dict, &data, 0)?;
    let bpc = dict
        .get("BitsPerComponent")
        .and_then(PdfObj::as_int)
        .unwrap_or(8) as u8;
    let cs_name = resolve_colorspace_name(&mut doc, dict.get("ColorSpace"));

    let (png_color_type, scanlines) = match (cs_name.as_str(), bpc) {
        ("DeviceGray", 8) => {
            let row_len = width as usize;
            let expected = row_len.saturating_mul(height as usize);
            if raw_pixels.len() < expected {
                return Err(PdfImportError::CorruptStructure("灰度图像像素长度不足".into()));
            }
            (0u8, build_png_scanlines(&raw_pixels[..expected], row_len))
        }
        ("DeviceGray", 1) => {
            let packed_row = (width as usize).div_ceil(8);
            if raw_pixels.len() < packed_row * height as usize {
                return Err(PdfImportError::CorruptStructure("黑白图像像素长度不足".into()));
            }
            let inverse = match dict.get("Decode").and_then(PdfObj::as_array) {
                None => false,
                Some([a, b]) if a.as_f64() == Some(0.) && b.as_f64() == Some(1.) => false,
                Some([a, b]) if a.as_f64() == Some(1.) && b.as_f64() == Some(0.) => true,
                _ => return Err(PdfImportError::CorruptStructure("不支持此黑白图像的色阶映射".into())),
            };
            let mut gray = Vec::with_capacity((width as usize) * (height as usize));
            for y in 0..height as usize {
                let row_off = y * packed_row;
                for x in 0..width as usize {
                    let byte = raw_pixels[row_off + (x >> 3)];
                    let bit = (byte >> (7 - (x & 7))) & 1;
                    gray.push(if (bit != 0) ^ inverse { 255 } else { 0 });
                }
            }
            (0u8, build_png_scanlines(&gray, width as usize))
        }
        ("DeviceCMYK", 8) => {
            let row_len = (width as usize).saturating_mul(4);
            let expected = row_len.saturating_mul(height as usize);
            if raw_pixels.len() < expected {
                return Err(PdfImportError::CorruptStructure("CMYK 图像像素长度不足".into()));
            }
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for cmyk in raw_pixels[..expected].chunks_exact(4) {
                let c = 255u16 - cmyk[0] as u16;
                let m = 255u16 - cmyk[1] as u16;
                let y = 255u16 - cmyk[2] as u16;
                let k = 255u16 - cmyk[3] as u16;
                rgb.push(((c * k) / 255) as u8);
                rgb.push(((m * k) / 255) as u8);
                rgb.push(((y * k) / 255) as u8);
            }
            (2u8, build_png_scanlines(&rgb, (width as usize) * 3))
        }
        (_, 8) => {
            // Default DeviceRGB (3 bytes per pixel)
            let row_len = (width as usize).saturating_mul(3);
            let expected = row_len.saturating_mul(height as usize);
            if raw_pixels.len() < expected {
                return Err(PdfImportError::CorruptStructure("RGB 图像像素长度不足".into()));
            }
            (2u8, build_png_scanlines(&raw_pixels[..expected], row_len))
        }
        _ => {
            return Err(PdfImportError::CorruptStructure(format!(
                "暂不支持的扫描图像色彩空间 {cs_name} ({bpc} bpc)"
            )));
        }
    };

    let png = encode_png(width, height, png_color_type, &scanlines)?;
    Ok(ExtractedRasterImage {
        bytes: png,
        mime_type: "image/png",
        width,
        height,
    })
}

fn extract_filter_names(doc: &mut PdfDoc<'_>, dict: &HashMap<String, PdfObj>) -> Vec<String> {
    let Some(f) = dict.get("Filter").cloned() else {
        return Vec::new();
    };
    let Ok(r) = doc.resolve(&f, 0) else {
        return Vec::new();
    };
    match r {
        PdfObj::Name(n) => vec![n],
        PdfObj::Array(arr) => arr
            .iter()
            .filter_map(|x| doc.resolve(x, 1).ok().and_then(|o| o.as_name().map(str::to_owned)))
            .collect(),
        _ => Vec::new(),
    }
}

fn resolve_colorspace_name(doc: &mut PdfDoc<'_>, cs: Option<&PdfObj>) -> String {
    let Some(cs_obj) = cs else {
        return "DeviceRGB".into();
    };
    let Ok(resolved) = doc.resolve(cs_obj, 0) else {
        return "DeviceRGB".into();
    };
    match resolved {
        PdfObj::Name(n) => n,
        PdfObj::Array(arr) => {
            if let Some(first) = arr.first()
                && let Ok(PdfObj::Name(n)) = doc.resolve(first, 1)
            {
                if n == "ICCBased"
                    && let Some(second) = arr.get(1)
                    && let Ok(PdfObj::Stream { dict, .. }) = doc.resolve(second, 1)
                {
                    return match dict.get("N").and_then(PdfObj::as_int).unwrap_or(3) {
                        1 => "DeviceGray".into(),
                        4 => "DeviceCMYK".into(),
                        _ => "DeviceRGB".into(),
                    };
                }
                return n;
            }
            "DeviceRGB".into()
        }
        _ => "DeviceRGB".into(),
    }
}

fn build_png_scanlines(pixels: &[u8], row_bytes: usize) -> Vec<u8> {
    let n_rows = pixels.len() / row_bytes.max(1);
    let mut out = Vec::with_capacity(pixels.len() + n_rows);
    for row in pixels.chunks_exact(row_bytes) {
        out.push(0u8); // Filter type 0: None
        out.extend_from_slice(row);
    }
    out
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn encode_png(
    width: u32,
    height: u32,
    color_type: u8,
    scanlines: &[u8],
) -> std::result::Result<Vec<u8>, PdfImportError> {
    use std::io::Write;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(scanlines)
        .map_err(|e| PdfImportError::CorruptStructure(format!("PNG 压缩失败：{e}")))?;
    let idat = enc
        .finish()
        .map_err(|e| PdfImportError::CorruptStructure(format!("PNG 压缩结束失败：{e}")))?;

    let mut out = Vec::with_capacity(64 + idat.len());
    out.extend_from_slice(b"\x89PNG\r\n\x1A\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = color_type; // 0 = Gray, 2 = RGB
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    push_png_chunk(&mut out, b"IDAT", &idat);
    push_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

// ============================================================================
// 10. 智能单元格类型解析（严格保留前导零与 >=16 位编号）
// ============================================================================

struct ParsedPdfCell {
    value: Value,
    format: Option<String>,
    wrap: bool,
}

fn is_preserved_code_or_long_id(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if crate::input_parse::is_leading_zero_code(trimmed)
        || crate::input_parse::is_long_digit_code(trimmed)
    {
        return true;
    }
    let body = trimmed.strip_prefix(['-', '+']).unwrap_or(trimmed);
    // 18-digit resident ID ending with X/x
    if body.len() == 18
        && body.as_bytes()[..17].iter().all(u8::is_ascii_digit)
        && matches!(body.as_bytes()[17], b'X' | b'x')
    {
        return true;
    }
    false
}

fn smart_parse_pdf_cell(raw: &str, smart_typing: bool, date_system: DateSystem) -> ParsedPdfCell {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedPdfCell {
            value: Value::Empty,
            format: None,
            wrap: false,
        };
    }
    let wrap = trimmed.contains('\n');
    if !smart_typing || wrap || is_preserved_code_or_long_id(trimmed) {
        return ParsedPdfCell {
            value: Value::text(trimmed),
            format: None,
            wrap,
        };
    }

    // 1. Explicit full dates (YYYY-MM-DD, YYYY/MM/DD, YYYY.MM.DD, YYYY年MM月DD日)
    if let Some((serial, fmt)) = parse_full_date(trimmed, date_system) {
        return ParsedPdfCell {
            value: Value::Number(serial),
            format: Some(fmt),
            wrap: false,
        };
    }

    // 2. Plain number (strictly finite, <= 15 significant integer digits)
    if let Some(n) = parse_plain_number(trimmed) {
        return ParsedPdfCell {
            value: Value::Number(n),
            format: None,
            wrap: false,
        };
    }

    // 3. Delegate grouped numbers, currency, percentages, accounting parens to CELLAN's input_parse
    //    (skipping ambiguous short M/D like "1/2" or "3-4" so ratios/codes don't turn into dates).
    if looks_like_numeric_literal(trimmed) {
        let parsed = crate::input_parse::parse_cell_input(trimmed, "", date_system);
        if matches!(parsed.value, Value::Number(_)) {
            return ParsedPdfCell {
                value: parsed.value,
                format: parsed.auto_format,
                wrap: false,
            };
        }
    }

    ParsedPdfCell {
        value: Value::text(trimmed),
        format: None,
        wrap: false,
    }
}

fn parse_plain_number(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 24 {
        return None;
    }
    let mut digits = 0usize;
    let mut has_dot = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'0'..=b'9' => digits += 1,
            b'+' | b'-' if i == 0 => {}
            b'.' if !has_dot => has_dot = true,
            _ => return None,
        }
    }
    if digits == 0 || digits > 15 {
        return None;
    }
    let n = s.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

fn looks_like_numeric_literal(s: &str) -> bool {
    if !s.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    // Reject dates/ratios with '/' or '-' in middle unless it's a leading sign or currency-neg
    let has_percent = s.ends_with('%') || s.ends_with("%)");
    let has_comma = s.contains(',');
    let has_paren = s.starts_with('(') && s.ends_with(')');
    let has_currency = s.contains(['¥', '￥', '$', '€', '£'])
        || s.starts_with("RMB")
        || s.starts_with("CNY")
        || s.starts_with("USD")
        || s.starts_with("HK$")
        || s.starts_with("US$");
    has_percent || has_comma || has_paren || has_currency
}

fn parse_full_date(s: &str, sys: DateSystem) -> Option<(f64, String)> {
    // Handle YYYY-MM-DD, YYYY/MM/DD, YYYY.MM.DD, YYYY年MM月DD日 (with optional HH:MM[:SS])
    let (date_part, time_part) = match s.split_once(' ') {
        Some((d, t)) if t.contains(':') => (d.trim(), Some(t.trim())),
        _ => (s, None),
    };
    let (y, m, d, base_fmt) = if let Some((y, m, d)) = parse_ymd(date_part, '-') {
        (y, m, d, "yyyy-mm-dd")
    } else if let Some((y, m, d)) = parse_ymd(date_part, '/') {
        (y, m, d, "yyyy/mm/dd")
    } else if let Some((y, m, d)) = parse_ymd(date_part, '.') {
        (y, m, d, "yyyy-mm-dd")
    } else if let Some((y, m, d)) = parse_cn_date(date_part) {
        (y, m, d, "yyyy\"年\"m\"月\"d\"日\"")
    } else {
        return None;
    };
    let serial = date_to_serial_in(sys, y, m, d)?;
    if let Some(tp) = time_part {
        let mut parts = tp.split(':');
        let h: u32 = parts.next()?.parse().ok()?;
        let mi: u32 = parts.next()?.parse().ok()?;
        let sec: u32 = parts.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
        if parts.next().is_some() || h >= 24 || mi >= 60 || sec >= 60 {
            return None;
        }
        let frac = (h * 3600 + mi * 60 + sec) as f64 / 86_400.0;
        let fmt = format!("{base_fmt} hh:mm:ss");
        return Some((serial + frac, fmt));
    }
    Some((serial, base_fmt.to_owned()))
}

fn parse_ymd(s: &str, sep: char) -> Option<(i32, u32, u32)> {
    let mut parts = s.split(sep);
    let ys = parts.next()?;
    let ms = parts.next()?;
    let ds = parts.next()?;
    if parts.next().is_some()
        || ys.len() != 4
        || !(1..=2).contains(&ms.len())
        || !(1..=2).contains(&ds.len())
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    if !(1900..=2200).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn parse_cn_date(s: &str) -> Option<(i32, u32, u32)> {
    let (ys, rest) = s.split_once('年')?;
    let (ms, rest) = rest.split_once('月')?;
    let ds = rest.strip_suffix('日').or_else(|| rest.strip_suffix('号'))?;
    if ys.len() != 4
        || !(1..=2).contains(&ms.len())
        || !(1..=2).contains(&ds.len())
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    if !(1900..=2200).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

// ============================================================================
// 11. 高层编排：多页解析、重复表头去重、预览与工作表/工作簿构建
// ============================================================================

fn parse_selected_pages(
    pdf_bytes: &[u8],
    options: &PdfImportOptions,
    ctl: &SplitControl,
    progress: Option<&PdfProgress>,
) -> std::result::Result<(usize, Vec<usize>, Vec<ParsedPdfPage>), PdfImportError> {
    if ctl.is_cancelled() {
        return Err(PdfImportError::Cancelled);
    }
    let mut doc = PdfDoc::open(pdf_bytes, options.password.as_deref())?;
    let page_refs = doc.collect_pages()?;
    let total_pages = page_refs.len();
    let selected = parse_pdf_page_range(&options.page_range, total_pages)?;
    if let Some(p) = progress {
        p.begin(selected.len());
    }

    let mut parsed_pages = Vec::with_capacity(selected.len());
    for &pi in &selected {
        if ctl.is_cancelled() {
            return Err(PdfImportError::Cancelled);
        }
        let page_ref = &page_refs[pi];
        let box_rect = page_ref.props.crop_box.unwrap_or(page_ref.props.media_box);
        let mut extractor = PageExtractor::new(box_rect, page_ref.props.rotate);
        let content = read_page_contents(&mut doc, &page_ref.dict)?;
        let mut visited_forms = HashSet::new();
        let mut font_cache = HashMap::new();
        extractor.interpret_stream(
            &mut doc,
            &content,
            &page_ref.props.resources,
            Matrix::IDENTITY,
            None,
            0,
            &mut visited_forms,
            &mut font_cache,
            ctl,
        )?;

        let text_char_count: usize = extractor
            .spans
            .iter()
            .filter(|s| !s.rotated)
            .map(|s| s.text.chars().filter(|c| !c.is_whitespace()).count())
            .sum();
        let has_large_raster = extractor
            .images
            .iter()
            .any(|im| im.area_ratio >= 0.25 || (im.width_px >= 200 && im.height_px >= 200));
        let is_scanned = text_char_count < 20 && has_large_raster;

        let (rows, merges, strategy_used) = match options.mode {
            PdfTableMode::GridLines => {
                if let Some(grid) =
                    reconstruct_grid_lines(&extractor.h_lines, &extractor.v_lines, &extractor.spans)
                {
                    (grid.rows, grid.merges, PdfTableMode::GridLines)
                } else {
                    (Vec::new(), Vec::new(), PdfTableMode::GridLines)
                }
            }
            PdfTableMode::TextLayout => (
                reconstruct_text_layout(&extractor.spans, ctl)?,
                Vec::new(),
                PdfTableMode::TextLayout,
            ),
            PdfTableMode::Auto => {
                if let Some(grid) =
                    reconstruct_grid_lines(&extractor.h_lines, &extractor.v_lines, &extractor.spans)
                    && grid.rows.len() >= 2
                    && grid.rows.first().map_or(0, Vec::len) >= 2
                    && (text_char_count == 0 || grid.assigned_chars * 10 >= text_char_count * 4)
                {
                    (grid.rows, grid.merges, PdfTableMode::GridLines)
                } else {
                    (
                        reconstruct_text_layout(&extractor.spans, ctl)?,
                        Vec::new(),
                        PdfTableMode::TextLayout,
                    )
                }
            }
        };

        parsed_pages.push(ParsedPdfPage {
            page_index: pi,
            width_pt: extractor.page_w,
            height_pt: extractor.page_h,
            rows,
            merges,
            strategy_used,
            is_scanned,
            text_char_count,
            has_raster_image: !extractor.images.is_empty(),
        });
        if let Some(p) = progress {
            p.step();
        }
    }

    Ok((total_pages, selected, parsed_pages))
}

fn normalized_row_sig(row: &[String]) -> Vec<String> {
    row.iter()
        .map(|cell| cell.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn row_non_empty_count(row: &[String]) -> usize {
    row.iter().filter(|c| !c.trim().is_empty()).count()
}

/// A page contributes a borrowed suffix of its rows. An absent trailing
/// column is different from a parsed blank cell whose borders must survive.
#[derive(Default)]
struct PageGrid<'a> {
    pages: Vec<(&'a ParsedPdfPage, usize)>,
    height: usize,
    width: usize,
    skipped_headers: usize,
}

impl PageGrid<'_> {
    fn rows(&self) -> impl Iterator<Item = &Vec<String>> {
        self.pages.iter().flat_map(|(p, start)| &p.rows[*start..])
    }

    fn preview(&self) -> Vec<Vec<String>> {
        self.rows().take(8).map(|row| {
            let cells = &row[..row.len().min(8)];
            #[cfg(test)]
            crate::capacity::expansion_cost::add("pdf.source_copies", cells.len());
            cells.to_vec()
        }).collect()
    }

    fn merged_ranges(&self) -> Vec<MergeRect> {
        let mut result = Vec::new();
        let mut base = 0;
        for &(page, first) in &self.pages {
            for &(r1, c1, r2, c2) in &page.merges {
                if (r1 as usize) >= first && (r2 as usize) < page.rows.len() {
                    let first = first as u32;
                    result.push((base + (r1 - first), c1, base + (r2 - first), c2));
                }
            }
            base += (page.rows.len() - first) as u32;
        }
        result
    }
}

fn merge_pages_into_single_grid(
    pages: &[ParsedPdfPage],
    dedup_repeated_headers: bool,
) -> std::result::Result<PageGrid<'_>, PdfImportError> {
    let mut grid = PageGrid::default();
    let mut first_header_sig: Option<Vec<String>> = None;
    let mut first_second_sig: Option<Vec<String>> = None;

    for page in pages {
        if page.rows.is_empty() {
            continue;
        }
        let mut start_row = 0usize;
        if let Some(ref hdr1) = first_header_sig {
            if dedup_repeated_headers {
                let p0 = normalized_row_sig(&page.rows[0]);
                if row_non_empty_count(&page.rows[0]) >= 2 && p0 == *hdr1 {
                    start_row = 1;
                    if let Some(ref hdr2) = first_second_sig
                        && page.rows.len() > 1
                        && row_non_empty_count(&page.rows[1]) >= 2
                        && normalized_row_sig(&page.rows[1]) == *hdr2
                    {
                        start_row = 2;
                    }
                }
            }
        } else {
            if dedup_repeated_headers && row_non_empty_count(&page.rows[0]) >= 2 {
                first_header_sig = Some(normalized_row_sig(&page.rows[0]));
                if page.rows.len() > 1
                    && page.merges.iter().any(|m| m.0 == 0 && m.2 >= 1)
                    && row_non_empty_count(&page.rows[1]) >= 2
                {
                    first_second_sig = Some(normalized_row_sig(&page.rows[1]));
                }
            }
        }

        let kept = &page.rows[start_row..];
        grid.height = crate::capacity::checked_total(grid.height, kept.len(), 1, MAX_ROWS as usize)
            .ok_or_else(|| PdfImportError::EmptyResult(
                "合并后的行数超出工作表上限，请按页分表或减少页数".into(),
            ))?;
        grid.width = grid.width.max(kept.iter().map(Vec::len).max().unwrap_or_default());
        if grid.width > MAX_COLS as usize {
            return Err(PdfImportError::EmptyResult("PDF 表格列数超出工作表上限".into()));
        }
        grid.skipped_headers += start_row;
        grid.pages.push((page, start_row));
    }
    Ok(grid)
}

/// 预览 PDF 解析结果（返回页数、扫描页信息、输出规模与前 8 行 × 8 列样例）。
pub fn inspect_pdf(
    pdf_bytes: &[u8],
    options: &PdfImportOptions,
    ctl: &SplitControl,
) -> std::result::Result<PdfDocumentPreview, PdfImportError> {
    let (total_pages, selected_pages, pages) = parse_selected_pages(pdf_bytes, options, ctl, None)?;
    let scanned_pages: Vec<usize> = pages
        .iter()
        .filter(|p| p.is_scanned)
        .map(|p| p.page_index)
        .collect();
    let mut warnings = Vec::new();
    if total_pages > MAX_PDF_PAGES && selected_page_batch(&options.page_range, total_pages)?.1 {
        warnings.push(format!(
            "文档共 {total_pages} 页，所选范围超过单次上限，仅导入所选的前 {MAX_PDF_PAGES} 页。请分批导入其余页面"
        ));
    }

    let (preview_rows, total_output_rows, total_output_cols, output_sheet_count, skipped) =
        match options.multi_page {
            PdfMultiPageMode::MergeIntoOneSheet => {
                let grid = merge_pages_into_single_grid(&pages, options.dedup_repeated_headers)?;
                (grid.preview(), grid.height, grid.width, usize::from(grid.height > 0), grid.skipped_headers)
            }
            PdfMultiPageMode::SeparateSheetPerPage => {
                let (mut preview, mut rows, mut cols, mut sheets) = (Vec::new(), 0, 0, 0);
                for page in pages.iter().filter(|p| !p.rows.is_empty()) {
                    let grid = merge_pages_into_single_grid(std::slice::from_ref(page), false)?;
                    if sheets == 0 {
                        preview = grid.preview();
                    }
                    rows += grid.height;
                    cols = cols.max(grid.width);
                    sheets += 1;
                }
                (preview, rows, cols, sheets, 0)
            }
        };
    if ctl.is_cancelled() {
        return Err(PdfImportError::Cancelled);
    }

    Ok(PdfDocumentPreview {
        total_pages,
        selected_pages,
        pages,
        scanned_pages,
        preview_rows,
        total_output_rows,
        total_output_cols,
        output_sheet_count,
        skipped_repeated_header_rows: skipped,
        warnings,
    })
}

fn build_styled_sheet(
    name: &str,
    grid: &PageGrid<'_>,
    smart_typing: bool,
    date_system: DateSystem,
    styles: &mut StyleTable,
    ctl: &SplitControl,
) -> std::result::Result<Sheet, PdfImportError> {
    let mut sheet = Sheet::new_blank(name);
    let n_cols = grid.width;
    let merges = grid.merged_ranges();
    let thin = Border {
        style: 1,
        color: [209, 213, 219],
    };
    let cell_borders = [thin, thin, thin, thin];

    let header_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([241, 245, 249]),
        border: cell_borders,
        valign: 2,
        ..Default::default()
    });
    let header_wrap_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([241, 245, 249]),
        border: cell_borders,
        valign: 2,
        wrap: true,
        ..Default::default()
    });
    let body_plain_sid = styles.intern(CellStyle {
        border: cell_borders,
        valign: 2,
        ..Default::default()
    });
    let body_wrap_sid = styles.intern(CellStyle {
        border: cell_borders,
        valign: 2,
        wrap: true,
        ..Default::default()
    });
    let mut fmt_style_cache: HashMap<(String, bool), u16> = HashMap::new();
    let mut col_max_units = vec![6.0f32; n_cols];

    for (r_idx, row) in grid.rows().enumerate() {
        if ctl.is_cancelled() {
            return Err(PdfImportError::Cancelled);
        }
        let r = r_idx as u32;
        let is_header = r == 0;
        let mut max_lines = 1usize;
        #[cfg(test)]
        crate::capacity::expansion_cost::add("pdf.import_slots", row.len());
        for (c_idx, raw) in row.iter().enumerate() {
            let c = c_idx as u32;
            let parsed = if is_header {
                let t = raw.trim();
                ParsedPdfCell {
                    value: if t.is_empty() {
                        Value::Empty
                    } else {
                        Value::text(t)
                    },
                    format: None,
                    wrap: t.contains('\n'),
                }
            } else {
                smart_parse_pdf_cell(raw, smart_typing, date_system)
            };

            if !matches!(parsed.value, Value::Empty) {
                sheet.set(
                    r,
                    c,
                    Cell {
                        value: parsed.value,
                        formula: None,
                    },
                );
            }

            let sid = if is_header {
                if parsed.wrap {
                    header_wrap_sid
                } else {
                    header_sid
                }
            } else if let Some(fmt) = parsed.format {
                let key = (fmt.clone(), parsed.wrap);
                *fmt_style_cache.entry(key).or_insert_with(|| {
                    styles.intern(CellStyle {
                        border: cell_borders,
                        valign: 2,
                        wrap: parsed.wrap,
                        format: fmt,
                        ..Default::default()
                    })
                })
            } else if parsed.wrap {
                body_wrap_sid
            } else {
                body_plain_sid
            };
            sheet.set_style(r, c, sid);

            // Track column width estimate from longest line in the cell
            if !raw.trim().is_empty() {
                let lines: Vec<&str> = raw.trim().lines().collect();
                max_lines = max_lines.max(lines.len());
                // Skip wide merged header cells from inflating column 0 width excessively
                let is_h_merged = merges
                    .iter()
                    .any(|m| m.0 <= r && r <= m.2 && m.1 <= c && c <= m.3 && m.3 > m.1);
                if !is_h_merged {
                    for line in lines {
                        let units: f32 = line
                            .chars()
                            .map(|ch| if is_wide_char(ch) { 2.0_f32 } else { 1.0_f32 })
                            .sum();
                        col_max_units[c_idx] = col_max_units[c_idx].max(units);
                    }
                }
            }
        }
        if max_lines > 1 {
            let h = ((max_lines as f32) * 18.0_f32 + 6.0_f32).min(180.0_f32);
            sheet.rows.set(r, h);
        } else if is_header {
            sheet.rows.set(r, 24.0_f32);
        }
    }

    for (c_idx, units) in col_max_units.into_iter().enumerate() {
        let px = (units * 8.2_f32 + 18.0_f32).clamp(64.0_f32, 340.0_f32);
        sheet.cols.set(c_idx as u32, px);
    }

    if !merges.is_empty() {
        let valid: Vec<MergeRect> = merges
            .iter()
            .copied()
            .filter(|&(r1, c1, r2, c2)| {
                (r2 as usize) < grid.height && (c2 as usize) < n_cols && (r2 > r1 || c2 > c1)
            })
            .collect();
        if !valid.is_empty() {
            sheet.merges_dirty = sheet.merges.merge_ranges(valid);
        }
    }
    sheet.layout_dirty = true;
    Ok(sheet)
}

/// 将内存中的 PDF 字节解析并构建为一组带样式与合并单元格的 `Sheet`。
pub fn import_pdf_to_sheets(
    pdf_bytes: &[u8],
    options: &PdfImportOptions,
    date_system: DateSystem,
    ctl: &SplitControl,
    progress: Option<&PdfProgress>,
) -> std::result::Result<PdfImportResult, PdfImportError> {
    let (_total_pages, _selected, pages) =
        parse_selected_pages(pdf_bytes, options, ctl, progress)?;
    let scanned_pages: Vec<usize> = pages
        .iter()
        .filter(|p| p.is_scanned)
        .map(|p| p.page_index)
        .collect();

    let base_name = if options.base_sheet_name.trim().is_empty() {
        "PDF表格"
    } else {
        options.base_sheet_name.trim()
    };

    let mut styles = StyleTable::new();
    let mut taken = HashSet::new();
    let mut sheets = Vec::new();
    let mut total_rows = 0usize;
    let mut total_cols = 0usize;
    let mut imported_pages = 0usize;
    let mut skipped_headers = 0usize;

    match options.multi_page {
        PdfMultiPageMode::MergeIntoOneSheet => {
            imported_pages = pages.iter().filter(|p| !p.rows.is_empty()).count();
            let grid = merge_pages_into_single_grid(&pages, options.dedup_repeated_headers)?;
            skipped_headers = grid.skipped_headers;
            if grid.height == 0 {
                let msg = if !scanned_pages.is_empty() {
                    "所选页面均为扫描图片页，无法直接提取矢量文本，请点击「一键转交多模态 AI 识别」"
                } else {
                    "所选 PDF 页面中未识别到可导入的表格内容"
                };
                return Err(PdfImportError::EmptyResult(msg.into()));
            }
            total_rows = grid.height;
            total_cols = grid.width;
            let name = unique_sheet_name(base_name, &mut taken);
            sheets.push(build_styled_sheet(
                &name,
                &grid,
                options.smart_typing,
                date_system,
                &mut styles,
                ctl,
            )?);
        }
        PdfMultiPageMode::SeparateSheetPerPage => {
            for page in &pages {
                if ctl.is_cancelled() {
                    return Err(PdfImportError::Cancelled);
                }
                if page.rows.is_empty() {
                    continue;
                }
                imported_pages += 1;
                let grid = merge_pages_into_single_grid(std::slice::from_ref(page), false)?;
                total_rows += grid.height;
                total_cols = total_cols.max(grid.width);
                let raw_name = format!("{base_name}-P{}", page.page_index + 1);
                let name = unique_sheet_name(&raw_name, &mut taken);
                sheets.push(build_styled_sheet(
                    &name,
                    &grid,
                    options.smart_typing,
                    date_system,
                    &mut styles,
                    ctl,
                )?);
            }
            if sheets.is_empty() {
                let msg = if !scanned_pages.is_empty() {
                    "所选页面均为扫描图片页，无法直接提取矢量文本，请点击「一键转交多模态 AI 识别」"
                } else {
                    "所选 PDF 页面中未识别到可导入的表格内容"
                };
                return Err(PdfImportError::EmptyResult(msg.into()));
            }
        }
    }

    Ok(PdfImportResult {
        sheets,
        styles,
        total_rows,
        total_cols,
        imported_pages,
        scanned_pages,
        skipped_repeated_header_rows: skipped_headers,
    })
}

/// 从磁盘路径读取 PDF（受 64 MiB 体积上限保护）并导入为工作表。
pub fn import_pdf_file(
    path: &Path,
    options: &PdfImportOptions,
    date_system: DateSystem,
    ctl: &SplitControl,
    progress: Option<&PdfProgress>,
) -> std::result::Result<PdfImportResult, PdfImportError> {
    let meta = std::fs::metadata(path).map_err(|e| PdfImportError::Io(e.to_string()))?;
    if meta.len() as usize > MAX_PDF_BYTES {
        return Err(PdfImportError::FileTooLarge {
            size: meta.len() as usize,
            max: MAX_PDF_BYTES,
        });
    }
    let bytes = std::fs::read(path).map_err(|e| PdfImportError::Io(e.to_string()))?;
    let mut opts = options.clone();
    if opts.base_sheet_name.trim().is_empty() {
        opts.base_sheet_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF表格")
            .to_owned();
    }
    import_pdf_to_sheets(&bytes, &opts, date_system, ctl, progress)
}

/// 将导入结果封装为全新未保存的工作簿（供「新建工作簿」输出模式使用）。
pub fn build_detached_workbook(result: PdfImportResult, date_system: DateSystem) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.dirty = true;
    wb.date_system = date_system;
    wb.styles = result.styles;
    wb.sheets = result.sheets;
    wb
}

// ============================================================================
// 12. 单元测试
// ============================================================================

#[cfg(test)]
mod m5p2a_pdf;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{Doc, Font, PdfImage};
    use crate::style::format_cell_display;
    use std::io::Write;

    #[test]
    fn mixed_width_pages_import_only_source_slots_and_copy_only_a_preview_window() {
        use crate::capacity::expansion_cost::observe;
        let page = |rows: usize, cols: usize| {
            (0..rows)
                .flat_map(|r| {
                    (0..cols)
                        .map(move |c| format!("BT /F1 9 Tf {} {} Td (12) Tj ET\n", 30 + c * 38, 790 - r * 22))
                })
                .collect::<String>()
        };
        let mut extra = Vec::new();
        for (width, wide_first) in [(2, true), (12, true), (12, false)] {
            let (wide, slim) = (page(2, width), page(12, 2));
            let bytes = build_synthetic_pdf(
                &if wide_first { [wide, slim.clone(), slim] } else { [slim.clone(), slim, wide] },
                &[],
            );
            for mode in [PdfMultiPageMode::SeparateSheetPerPage, PdfMultiPageMode::MergeIntoOneSheet] {
                let opts =
                    PdfImportOptions { multi_page: mode, dedup_repeated_headers: false, ..Default::default() };
                let stopped = SplitControl::default();
                stopped.cancel();
                assert!(matches!(
                    import_pdf_to_sheets(&bytes, &opts, DateSystem::D1900, &stopped, None),
                    Err(PdfImportError::Cancelled)
                ));
                let ctl = SplitControl::default();
                let (preview, p) = observe(None, || inspect_pdf(&bytes, &opts, &ctl).unwrap());
                let (out, i) = observe(None, || {
                    import_pdf_to_sheets(&bytes, &opts, DateSystem::D1900, &ctl, None).unwrap()
                });
                let expected_sheets = if mode == PdfMultiPageMode::MergeIntoOneSheet { 1 } else { 3 };
                let slots: usize = preview.pages.iter().flat_map(|p| &p.rows).map(Vec::len).sum();
                assert_eq!(slots, 2 * width + 48);
                assert_eq!(preview.output_sheet_count, expected_sheets);
                assert_eq!((preview.total_output_rows, preview.total_output_cols), (26, width));
                assert_eq!((out.total_rows, out.total_cols, out.sheets.len()), (26, width, expected_sheets));
                assert_eq!(preview.preview_rows.len(), if expected_sheets == 3 && wide_first { 2 } else { 8 });
                assert_eq!(preview.preview_rows[0][0], "12");
                assert!(preview.preview_rows.iter().all(|row| row.len() <= 8));
                let styles: usize = out.sheets.iter().map(|s| s.styles.len()).sum();
                let copied = p.get("pdf.source_copies");
                let visible: usize = preview.preview_rows.iter().map(Vec::len).sum();
                let visited = i.get("pdf.import_slots");
                eprintln!(
                    "mode={mode:?} width={width} wide_first={wide_first} original={slots} visited={visited} styles={styles} preview_source_copies={copied} visible={visible}"
                );
                let empty_padding = if expected_sheets == 1 && width > 2 {
                    let r = if wide_first { 2 } else { 0 };
                    let real_r = if wide_first { 0 } else { 24 };
                    assert_ne!(out.sheets[0].style_of(real_r, 11), 0);
                    assert_ne!(out.sheets[0].style_of(r, 1), 0);
                    assert_eq!(out.sheets[0].value(r, 11), Value::Empty);
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("mixed.xlsx");
                    let wb = build_detached_workbook(out, DateSystem::D1900);
                    crate::xlsx::save(&path, &wb).unwrap();
                    let again = crate::xlsx::load(&path).unwrap();
                    assert_ne!(again.sheets[0].style_of(real_r, 11), 0);
                    assert_eq!(again.sheets[0].value(r, 1), wb.sheets[0].value(r, 1));
                    wb.sheets[0].style_of(r, 11) == 0 && again.sheets[0].style_of(r, 11) == 0
                } else {
                    true
                };
                // 统计的是将解析结果二次复制到临时预览网格的槽位，保留解析页本身不计。
                if styles != slots || !empty_padding || copied > 64 || copied != visible || visited != slots {
                    extra.push((mode, width, wide_first, slots, styles, copied, visible, visited));
                }
            }
        }
        assert!(extra.is_empty(), "{extra:?}");
    }

    #[test]
    fn repeated_two_row_headers_keep_real_blank_borders_and_rebase_later_merges() {
        let page = |i: usize| ParsedPdfPage {
            page_index: i,
            width_pt: 595.0,
            height_pt: 842.0,
            is_scanned: false,
            text_char_count: 16,
            strategy_used: PdfTableMode::Auto,
            has_raster_image: false,
            rows: vec![
                vec!["科目".into(), "本期".into(), "上期".into()],
                vec![String::new(), "元".into(), "元".into()],
                vec![format!("产品{i}"), "123".into(), String::new()],
                vec![String::new(), "456".into(), String::new()],
            ],
            merges: vec![(0, 0, 1, 0), (2, 0, 3, 0)],
        };
        let pages = [page(0), page(1)];
        let raw = merge_pages_into_single_grid(&pages, false).unwrap();
        assert_eq!((raw.height, raw.merged_ranges().len(), raw.skipped_headers), (8, 4, 0));
        let grid = merge_pages_into_single_grid(&pages, true).unwrap();
        assert_eq!((grid.height, grid.skipped_headers), (6, 2));
        assert_eq!(grid.merged_ranges(), [(0, 0, 1, 0), (2, 0, 3, 0), (4, 0, 5, 0)]);
        let mut styles = StyleTable::new();
        let out =
            build_styled_sheet("合并", &grid, true, DateSystem::D1900, &mut styles, &SplitControl::default())
                .unwrap();
        assert_eq!(out.value(4, 0), Value::text("产品1"));
        assert_eq!(out.value(5, 1), Value::Number(456.0));
        assert_eq!(out.value(5, 2), Value::Empty);
        assert_ne!(out.style_of(5, 2), 0);
        assert_eq!(out.merges.len(), 3);
    }

    fn load_embedded_noto_font() -> Font {
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts/subset");
        Font::load(&fonts_dir.join("NotoSansSC-Regular.subset.ttf")).unwrap()
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// 构造一个简明合法的 PDF 1.4 字节流（内置 Helvetica /WinAnsiEncoding，方便构造各类合成测试）。
    fn build_synthetic_pdf(pages_content: &[String], extra_objs: &[(usize, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets: Vec<(usize, usize)> = Vec::new();

        let push_obj = |out: &mut Vec<u8>, offsets: &mut Vec<(usize, usize)>, id: usize, body: &[u8]| {
            offsets.push((id, out.len()));
            let _ = write!(out, "{id} 0 obj\n");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };

        let n = pages_content.len();
        let page_ids: Vec<usize> = (0..n).map(|i| 4 + i * 2).collect();
        let kids: String = page_ids
            .iter()
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<_>>()
            .join(" ");

        push_obj(&mut out, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push_obj(
            &mut out,
            &mut offsets,
            2,
            format!("<< /Type /Pages /Count {n} /Kids [{kids}] >>").as_bytes(),
        );
        push_obj(
            &mut out,
            &mut offsets,
            3,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
        );

        for (i, content) in pages_content.iter().enumerate() {
            let pid = page_ids[i];
            let cid = pid + 1;
            let xobj_part = if extra_objs.is_empty() {
                String::new()
            } else {
                let refs: Vec<String> = extra_objs
                    .iter()
                    .enumerate()
                    .map(|(k, (id, _))| format!("/Im{k} {id} 0 R"))
                    .collect();
                format!(" /XObject << {} >>", refs.join(" "))
            };
            push_obj(
                &mut out,
                &mut offsets,
                pid,
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >>{xobj_part} >> /Contents {cid} 0 R >>"
                )
                .as_bytes(),
            );
            let stream = format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            );
            push_obj(&mut out, &mut offsets, cid, stream.as_bytes());
        }

        for (id, body) in extra_objs {
            push_obj(&mut out, &mut offsets, *id, body);
        }

        let max_id = offsets.iter().map(|(id, _)| *id).max().unwrap_or(0);
        let mut table = vec![None; max_id + 1];
        for (id, off) in offsets {
            table[id] = Some(off);
        }
        let xref_pos = out.len();
        let _ = writeln!(out, "xref\n0 {}", max_id + 1);
        out.extend_from_slice(b"0000000000 65535 f \n");
        for off in table.into_iter().skip(1) {
            if let Some(o) = off {
                let _ = writeln!(out, "{o:010} 00000 n ");
            } else {
                out.extend_from_slice(b"0000000000 65535 f \n");
            }
        }
        let _ = write!(
            out,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            max_id + 1
        );
        out
    }

    #[test]
    fn roundtrip_sheetcore_generated_cjk_bordered_pdf() {
        let font = load_embedded_noto_font();
        let mut doc = Doc::new(font);
        doc.add_page(595.0, 842.0);

        let cols = [40.0_f32, 160.0, 290.0, 420.0, 540.0];
        let rows_y = [780.0_f32, 756.0, 732.0, 708.0, 684.0];

        // Draw crisp grid borders
        for &y in &rows_y {
            doc.page_mut().line(cols[0], y, cols[4], y, 0.8, [80, 80, 80]);
        }
        for &x in &cols {
            doc.page_mut().line(x, rows_y[4], x, rows_y[0], 0.8, [80, 80, 80]);
        }

        let data = [
            ["编号", "部门", "金额", "日期"],
            ["00123", "财务部", "¥1,234.56", "2026-12-23"],
            ["00456", "研发中心", "2,500.00", "2026年12月24日"],
            ["6222021234567890", "合计", "12.5%", "2026/12/25"],
        ];
        for (r, row) in data.iter().enumerate() {
            let baseline = rows_y[r + 1] + 7.0;
            for (c, &text) in row.iter().enumerate() {
                doc.draw_text_auto(
                    cols[c] + 6.0,
                    baseline,
                    10.0,
                    text,
                    [0, 0, 0],
                    r == 0,
                    false,
                    0.0,
                    1.0,
                );
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("cellan_roundtrip.pdf");
        doc.write(&pdf_path).unwrap();
        let bytes = std::fs::read(&pdf_path).unwrap();

        let ctl = SplitControl::default();
        let opts = PdfImportOptions::default();
        let preview = inspect_pdf(&bytes, &opts, &ctl).unwrap();
        assert_eq!(preview.total_pages, 1);
        assert_eq!(preview.pages[0].strategy_used, PdfTableMode::GridLines);
        assert!(!preview.pages[0].is_scanned);

        let res = import_pdf_to_sheets(&bytes, &opts, DateSystem::D1900, &ctl, None).unwrap();
        assert_eq!(res.sheets.len(), 1);
        let sh = &res.sheets[0];
        assert_eq!(sh.value(0, 0), Value::text("编号"));
        assert_eq!(sh.value(0, 1), Value::text("部门"));
        assert_eq!(sh.value(0, 2), Value::text("金额"));
        assert_eq!(sh.value(0, 3), Value::text("日期"));

        // Leading-zero code and 16-digit card number MUST remain Value::Text!
        assert_eq!(sh.value(1, 0), Value::text("00123"));
        assert_eq!(sh.value(1, 1), Value::text("财务部"));
        assert_eq!(sh.value(1, 2), Value::Number(1234.56));
        assert_eq!(
            format_cell_display(sh, &res.styles, DateSystem::D1900, 1, 3),
            "2026-12-23"
        );

        assert_eq!(sh.value(2, 0), Value::text("00456"));
        assert_eq!(sh.value(2, 1), Value::text("研发中心"));
        assert_eq!(sh.value(2, 2), Value::Number(2500.0));
        assert_eq!(
            format_cell_display(sh, &res.styles, DateSystem::D1900, 2, 3),
            "2026年12月24日"
        );

        assert_eq!(sh.value(3, 0), Value::text("6222021234567890"));
        assert_eq!(sh.value(3, 1), Value::text("合计"));
        assert_eq!(sh.value(3, 2), Value::Number(0.125));
        assert_eq!(
            format_cell_display(sh, &res.styles, DateSystem::D1900, 3, 3),
            "2026/12/25"
        );
    }

    #[test]
    fn parses_pdf15_xref_stream_with_png_predictor_and_compressed_objstm() {
        // Construct a genuine PDF 1.5 file where Catalog(1), Pages(2), Font(3) live inside
        // compressed ObjStm(6), Page(4) & Contents(5) are normal objects, and XRef(7) is a
        // /Type /XRef stream compressed with FlateDecode + PNG Up Predictor 12!
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n");

        // Obj 4: Page
        let off_4 = out.len();
        out.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        );

        // Obj 5: Contents (compressed FlateDecode)
        let content_raw = b"BT /F1 12 Tf 1 0 0 1 50 750 Tm (Item) Tj 1 0 0 1 200 750 Tm (Amount) Tj ET\nBT /F1 12 Tf 1 0 0 1 50 725 Tm (Cloud) Tj 1 0 0 1 200 725 Tm (980.50) Tj ET\n";
        let content_zlib = zlib_compress(content_raw);
        let off_5 = out.len();
        let _ = write!(
            out,
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content_zlib.len()
        );
        out.extend_from_slice(&content_zlib);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        // Obj 6: /Type /ObjStm containing objects 1 (Catalog), 2 (Pages), 3 (Font)
        let obj1 = b"<< /Type /Catalog /Pages 2 0 R >> ";
        let obj2 = b"<< /Type /Pages /Count 1 /Kids [4 0 R] >> ";
        let obj3 = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>";
        let header = format!("1 0 2 {} 3 {} ", obj1.len(), obj1.len() + obj2.len());
        let first = header.len();
        let mut stm_plain = header.into_bytes();
        stm_plain.extend_from_slice(obj1);
        stm_plain.extend_from_slice(obj2);
        stm_plain.extend_from_slice(obj3);
        let stm_zlib = zlib_compress(&stm_plain);
        let off_6 = out.len();
        let _ = write!(
            out,
            "6 0 obj\n<< /Type /ObjStm /N 3 /First {first} /Length {} /Filter /FlateDecode >>\nstream\n",
            stm_zlib.len()
        );
        out.extend_from_slice(&stm_zlib);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        // Obj 7: /Type /XRef stream with /W [1 3 1], /Columns 5, /Predictor 12 (PNG Up)
        let off_7 = out.len();
        let raw_entries: [[u8; 5]; 8] = [
            [0, 0, 0, 0, 255], // 0: free
            [2, 0, 0, 6, 0],   // 1: compressed in ObjStm 6, idx 0
            [2, 0, 0, 6, 1],   // 2: compressed in ObjStm 6, idx 1
            [2, 0, 0, 6, 2],   // 3: compressed in ObjStm 6, idx 2
            [1, (off_4 >> 16) as u8, (off_4 >> 8) as u8, off_4 as u8, 0],
            [1, (off_5 >> 16) as u8, (off_5 >> 8) as u8, off_5 as u8, 0],
            [1, (off_6 >> 16) as u8, (off_6 >> 8) as u8, off_6 as u8, 0],
            [1, (off_7 >> 16) as u8, (off_7 >> 8) as u8, off_7 as u8, 0],
        ];
        // Apply PNG Up filter (filter byte 2 per row)
        let mut predicted = Vec::with_capacity(8 * 6);
        let mut prev = [0u8; 5];
        for row in &raw_entries {
            predicted.push(2u8); // PNG Up
            for k in 0..5 {
                predicted.push(row[k].wrapping_sub(prev[k]));
            }
            prev = *row;
        }
        let xref_zlib = zlib_compress(&predicted);
        let _ = write!(
            out,
            "7 0 obj\n<< /Type /XRef /Size 8 /Root 1 0 R /W [1 3 1] /Filter /FlateDecode /DecodeParms << /Columns 5 /Predictor 12 >> /Length {} >>\nstream\n",
            xref_zlib.len()
        );
        out.extend_from_slice(&xref_zlib);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        let _ = write!(out, "startxref\n{off_7}\n%%EOF\n");

        let ctl = SplitControl::default();
        let res = import_pdf_to_sheets(&out, &PdfImportOptions::default(), DateSystem::D1900, &ctl, None)
            .unwrap();
        let sh = &res.sheets[0];
        assert_eq!(sh.value(0, 0), Value::text("Item"));
        assert_eq!(sh.value(0, 1), Value::text("Amount"));
        assert_eq!(sh.value(1, 0), Value::text("Cloud"));
        assert_eq!(sh.value(1, 1), Value::Number(980.5));
    }

    #[test]
    fn grid_lines_detects_horizontal_and_vertical_merged_cells() {
        // 3 rows × 3 cols grid (x: 50, 150, 250, 350; y: 700, 670, 640, 610)
        // - Row 0 cols 1..=2 horizontally merged (no vertical wall at x=250 for y in 670..700)
        // - Col 0 rows 1..=2 vertically merged (no horizontal wall at y=640 for x in 50..150)
        let mut ops = String::new();
        // Outer border
        ops.push_str("50 610 300 90 re S\n");
        // Internal horizontal line at y=670 (full width)
        ops.push_str("50 670 m 350 670 l S\n");
        // Internal horizontal line at y=640 ONLY from x=150 to x=350 (col 0 vertically merged!)
        ops.push_str("150 640 m 350 640 l S\n");
        // Internal vertical line at x=150 (full height)
        ops.push_str("150 610 m 150 700 l S\n");
        // Internal vertical line at x=250 ONLY from y=610 to y=670 (row 0 cols 1..2 horizontally merged!)
        ops.push_str("250 610 m 250 670 l S\n");
        // Text in cells
        ops.push_str("BT /F1 10 Tf 1 0 0 1 70 682 Tm (Group) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 220 682 Tm (Metrics) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 70 638 Tm (East) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 170 652 Tm (Q1) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 270 652 Tm (100) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 170 622 Tm (Q2) Tj ET\n");
        ops.push_str("BT /F1 10 Tf 1 0 0 1 270 622 Tm (200) Tj ET\n");

        let pdf = build_synthetic_pdf(&[ops], &[]);
        let ctl = SplitControl::default();
        let res = import_pdf_to_sheets(&pdf, &PdfImportOptions::default(), DateSystem::D1900, &ctl, None)
            .unwrap();
        let sh = &res.sheets[0];
        assert_eq!(sh.merges.at(0, 1), Some((0, 1, 0, 2)), "horizontal header merge");
        assert_eq!(sh.merges.at(1, 0), Some((1, 0, 2, 0)), "vertical col-0 merge");
        assert_eq!(sh.value(0, 1), Value::text("Metrics"));
        assert_eq!(sh.value(1, 0), Value::text("East"));
        assert_eq!(sh.value(1, 2), Value::Number(100.0));
        assert_eq!(sh.value(2, 2), Value::Number(200.0));
    }

    #[test]
    fn unruled_three_line_financial_table_reconstructs_right_aligned_columns() {
        // Classic 3-line financial statement (only top/header/bottom rules, ZERO vertical lines!)
        let mut ops = String::new();
        ops.push_str("40 760 m 520 760 l S\n");
        ops.push_str("40 735 m 520 735 l S\n");
        ops.push_str("40 650 m 520 650 l S\n");
        // Header + 3 rows with right-aligned financial figures
        let rows = [
            (743, "Account", "Opening", "Closing", "Change"),
            (715, "Cash", "10,000.00", "12,500.50", "25.0%"),
            (690, "Receivable", "5,200.00", "4,800.00", "-7.7%"),
            (665, "Total", "15,200.00", "17,300.50", "13.8%"),
        ];
        for (y, c0, c1, c2, c3) in rows {
            ops.push_str(&format!(
                "BT /F1 10 Tf 1 0 0 1 45 {y} Tm ({c0}) Tj 1 0 0 1 220 {y} Tm ({c1}) Tj 1 0 0 1 340 {y} Tm ({c2}) Tj 1 0 0 1 460 {y} Tm ({c3}) Tj ET\n"
            ));
        }

        let pdf = build_synthetic_pdf(&[ops], &[]);
        let ctl = SplitControl::default();
        let preview = inspect_pdf(&pdf, &PdfImportOptions::default(), &ctl).unwrap();
        assert_eq!(preview.pages[0].strategy_used, PdfTableMode::TextLayout);
        assert_eq!(preview.total_output_rows, 4);
        assert_eq!(preview.total_output_cols, 4);

        let res = import_pdf_to_sheets(&pdf, &PdfImportOptions::default(), DateSystem::D1900, &ctl, None)
            .unwrap();
        let sh = &res.sheets[0];
        assert_eq!(sh.value(1, 0), Value::text("Cash"));
        assert_eq!(sh.value(1, 1), Value::Number(10_000.0));
        assert_eq!(sh.value(1, 2), Value::Number(12_500.5));
        assert_eq!(sh.value(1, 3), Value::Number(0.25));
        assert_eq!(sh.value(3, 0), Value::text("Total"));
        assert_eq!(sh.value(3, 2), Value::Number(17_300.5));
    }

    #[test]
    fn multipage_repeated_header_deduplication_and_separate_sheets() {
        let page1 = "\
            BT /F1 10 Tf 1 0 0 1 50 750 Tm (Code) Tj 1 0 0 1 200 750 Tm (Value) Tj ET\n\
            BT /F1 10 Tf 1 0 0 1 50 725 Tm (0001) Tj 1 0 0 1 200 725 Tm (100) Tj ET\n";
        let page2 = "\
            BT /F1 10 Tf 1 0 0 1 50 750 Tm (Code) Tj 1 0 0 1 200 750 Tm (Value) Tj ET\n\
            BT /F1 10 Tf 1 0 0 1 50 725 Tm (0002) Tj 1 0 0 1 200 725 Tm (200) Tj ET\n";
        let pdf = build_synthetic_pdf(&[page1.into(), page2.into()], &[]);
        let ctl = SplitControl::default();

        // 1. Merge into one sheet with header dedup ON -> 3 rows (header + 0001 + 0002)
        let opts_merge = PdfImportOptions {
            multi_page: PdfMultiPageMode::MergeIntoOneSheet,
            dedup_repeated_headers: true,
            ..Default::default()
        };
        let merged = import_pdf_to_sheets(&pdf, &opts_merge, DateSystem::D1900, &ctl, None).unwrap();
        assert_eq!(merged.sheets.len(), 1);
        assert_eq!(merged.skipped_repeated_header_rows, 1);
        assert_eq!(merged.total_rows, 3);
        assert_eq!(merged.sheets[0].value(1, 0), Value::text("0001"));
        assert_eq!(merged.sheets[0].value(2, 0), Value::text("0002"));
        assert_eq!(merged.sheets[0].value(2, 1), Value::Number(200.0));

        // 2. Separate sheet per page -> 2 sheets
        let opts_sep = PdfImportOptions {
            multi_page: PdfMultiPageMode::SeparateSheetPerPage,
            ..Default::default()
        };
        let sep = import_pdf_to_sheets(&pdf, &opts_sep, DateSystem::D1900, &ctl, None).unwrap();
        assert_eq!(sep.sheets.len(), 2);
        assert_eq!(sep.sheets[0].value(1, 0), Value::text("0001"));
        assert_eq!(sep.sheets[1].value(1, 0), Value::text("0002"));
    }

    #[test]
    fn scanned_jpeg_page_detection_and_raster_image_extraction() {
        let font = load_embedded_noto_font();
        let mut doc = Doc::new(font);
        let fake_jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9];
        doc.add_image(PdfImage {
            name: "Scan0".into(),
            width: 800,
            height: 1100,
            colors: 3,
            dct: true,
            data: fake_jpeg.clone(),
        });
        doc.add_page(595.0, 842.0);
        doc.page_mut().image("Scan0", 10.0, 10.0, 575.0, 822.0);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scanned.pdf");
        doc.write(&path).unwrap();
        let pdf_bytes = std::fs::read(&path).unwrap();

        let ctl = SplitControl::default();
        let preview = inspect_pdf(&pdf_bytes, &PdfImportOptions::default(), &ctl).unwrap();
        assert_eq!(preview.scanned_pages, vec![0]);
        assert!(preview.pages[0].is_scanned);
        assert!(preview.pages[0].has_raster_image);

        let extracted = extract_page_raster_image(&pdf_bytes, 0, None).unwrap();
        assert_eq!(extracted.mime_type, "image/jpeg");
        assert_eq!(extracted.bytes, fake_jpeg);
        assert_eq!((extracted.width, extracted.height), (800, 1100));
    }

    #[test]
    fn scanned_flate_rgb_image_encodes_valid_png_header() {
        let font = load_embedded_noto_font();
        let mut doc = Doc::new(font);
        // 4x4 RGB bitmap (FlateDecode)
        let raw_rgb = vec![128u8; 4 * 4 * 3];
        let packed = zlib_compress(&raw_rgb);
        doc.add_image(PdfImage {
            name: "Bmp0".into(),
            width: 4,
            height: 4,
            colors: 3,
            dct: false,
            data: packed,
        });
        doc.add_page(595.0, 842.0);
        doc.page_mut().image("Bmp0", 0.0, 0.0, 595.0, 842.0);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scanned_flate.pdf");
        doc.write(&path).unwrap();
        let pdf_bytes = std::fs::read(&path).unwrap();

        let extracted = extract_page_raster_image(&pdf_bytes, 0, None).unwrap();
        assert_eq!(extracted.mime_type, "image/png");
        assert!(extracted.bytes.starts_with(b"\x89PNG\r\n\x1A\n"));
        assert_eq!((extracted.width, extracted.height), (4, 4));
    }

    #[test]
    fn standard_r3_encryption_handles_password_required_wrong_and_valid_password() {
        // Build a Standard R3 (RC4-128) encrypted PDF with user password "secret"
        let id0 = b"CELLAN_TEST_ID_0";
        let o_val = [0x42u8; 32];
        let p_val: i32 = -4;
        let user_pw = "secret";
        let key = compute_r2_r4_file_key(user_pw, &o_val, p_val, id0, 3, 16, true);
        let mut u_buf = md5_hash(&[&PDF_PW_PADDING, id0]).to_vec();
        u_buf = rc4_crypt(&key, &u_buf);
        for i in 1u8..=19 {
            let k: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
            u_buf = rc4_crypt(&k, &u_buf);
        }
        u_buf.resize(32, 0);

        // Encrypt content stream for object 5 gen 0
        let sec = PdfSecurity {
            file_key: key.clone(),
            stream_alg: CryptAlg::Rc4,
            string_alg: CryptAlg::Rc4,
            encrypt_metadata: true,
            encrypt_obj_num: Some(6),
        };
        let plain_content = b"BT /F1 12 Tf 1 0 0 1 50 750 Tm (SecretCol) Tj 1 0 0 1 200 750 Tm (999) Tj ET\n";
        let enc_content = sec.decrypt_bytes(5, 0, CryptAlg::Rc4, plain_content);

        let to_hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02X}")).collect() };
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        let mut push = |id: usize, body: &[u8]| {
            offs.push((id, out.len()));
            let _ = write!(out, "{id} 0 obj\n");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };
        push(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push(2, b"<< /Type /Pages /Count 1 /Kids [4 0 R] >>");
        push(3, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>");
        push(4, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>");
        let mut obj5 = format!("<< /Length {} >>\nstream\n", enc_content.len()).into_bytes();
        obj5.extend_from_slice(&enc_content);
        obj5.extend_from_slice(b"\nendstream");
        push(5, &obj5);
        let enc_dict = format!(
            "<< /Filter /Standard /V 2 /R 3 /Length 128 /P {p_val} /O <{}> /U <{}> >>",
            to_hex(&o_val),
            to_hex(&u_buf)
        );
        push(6, enc_dict.as_bytes());
        let xref_pos = out.len();
        out.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
        for (_, off) in offs {
            let _ = writeln!(out, "{off:010} 00000 n ");
        }
        let _ = write!(
            out,
            "trailer\n<< /Size 7 /Root 1 0 R /Encrypt 6 0 R /ID [<{}> <{}>] >>\nstartxref\n{xref_pos}\n%%EOF\n",
            to_hex(id0),
            to_hex(id0)
        );

        let ctl = SplitControl::default();
        // 1. No password -> PasswordRequired
        let err1 = inspect_pdf(&out, &PdfImportOptions::default(), &ctl).unwrap_err();
        assert_eq!(err1, PdfImportError::PasswordRequired);

        // 2. Wrong password -> WrongPassword
        let err2 = inspect_pdf(
            &out,
            &PdfImportOptions {
                password: Some("wrong".into()),
                ..Default::default()
            },
            &ctl,
        )
        .unwrap_err();
        assert_eq!(err2, PdfImportError::WrongPassword);

        // 3. Correct password -> decrypts cleanly!
        let res = import_pdf_to_sheets(
            &out,
            &PdfImportOptions {
                password: Some("secret".into()),
                ..Default::default()
            },
            DateSystem::D1900,
            &ctl,
            None,
        )
        .unwrap();
        assert_eq!(res.sheets[0].value(0, 0), Value::text("SecretCol"));
        assert_eq!(res.sheets[0].value(0, 1), Value::text("999")); // row 0 treated as header text
    }

    #[test]
    fn smart_typing_preserves_leading_zeros_and_16_digit_ids_while_parsing_currency_and_dates() {
        let p_lead = smart_parse_pdf_cell("00123", true, DateSystem::D1900);
        assert_eq!(p_lead.value, Value::text("00123"));

        let p_card = smart_parse_pdf_cell("6222021234567890123", true, DateSystem::D1900);
        assert_eq!(p_card.value, Value::text("6222021234567890123"));

        let p_id18 = smart_parse_pdf_cell("11010119900101123X", true, DateSystem::D1900);
        assert_eq!(p_id18.value, Value::text("11010119900101123X"));

        let p_rmb = smart_parse_pdf_cell("¥1,234.56", true, DateSystem::D1900);
        assert_eq!(p_rmb.value, Value::Number(1234.56));
        assert!(p_rmb.format.as_deref().unwrap_or("").contains('#'));

        let p_usd = smart_parse_pdf_cell("$100.00", true, DateSystem::D1900);
        assert_eq!(p_usd.value, Value::Number(100.0));

        let p_pct = smart_parse_pdf_cell("12.5%", true, DateSystem::D1900);
        assert_eq!(p_pct.value, Value::Number(0.125));

        let p_date = smart_parse_pdf_cell("2026年12月23日", true, DateSystem::D1900);
        assert!(matches!(p_date.value, Value::Number(n) if n > 46_000.0));
        assert_eq!(p_date.format.as_deref(), Some("yyyy\"年\"m\"月\"d\"日\""));

        // smart_typing = false keeps everything as Text
        let p_raw = smart_parse_pdf_cell("1,234.56", false, DateSystem::D1900);
        assert_eq!(p_raw.value, Value::text("1,234.56"));
    }

    #[test]
    fn stream_filters_decode_ascii_hex_ascii85_run_length_and_tiff_predictor() {
        assert_eq!(decode_ascii_hex(b"48 65 6C 6C 6F>"), b"Hello");
        assert_eq!(decode_ascii85(b"87cURD]j7BEbo80~>").unwrap(), b"Hello world!");
        // RunLength: 2 literal bytes (1, 'A', 'B'), repeat 'C' 3 times (254 = 257-3, 'C'), EOD 128
        assert_eq!(
            decode_run_length(&[1, b'A', b'B', 254, b'C', 128]).unwrap(),
            b"ABCCC"
        );
        // TIFF Predictor 2 (horizontal differencing, 1 color, 8 bpc, 4 cols): [10, 5, 3, 2] -> [10, 15, 18, 20]
        assert_eq!(
            apply_predictor(&[10, 5, 3, 2], 2, 1, 8, 4).unwrap(),
            vec![10, 15, 18, 20]
        );
    }

    #[test]
    fn permission_locked_empty_user_password_and_thin_filled_rect_grid_work_transparently() {
        // Empty user password (common on bank/ERP PDFs) with thin filled rectangles (`re f`) as grid borders!
        let id0 = b"BANK_ERP_PDF_001";
        let o_val = [0x99u8; 32];
        let p_val: i32 = -44; // copy/print restricted
        let key = compute_r2_r4_file_key("", &o_val, p_val, id0, 3, 16, true);
        let mut u_buf = md5_hash(&[&PDF_PW_PADDING, id0]).to_vec();
        u_buf = rc4_crypt(&key, &u_buf);
        for i in 1u8..=19 {
            let k: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
            u_buf = rc4_crypt(&k, &u_buf);
        }
        u_buf.resize(32, 0);

        let sec = PdfSecurity {
            file_key: key,
            stream_alg: CryptAlg::Rc4,
            string_alg: CryptAlg::Rc4,
            encrypt_metadata: true,
            encrypt_obj_num: Some(6),
        };
        // Thin filled rectangles (h = 1.0pt and w = 1.0pt) forming a 2x2 grid
        let plain_ops = "\
            50 750 200 1 re f\n\
            50 725 200 1 re f\n\
            50 700 200 1 re f\n\
            50 700 1 51 re f\n\
            150 700 1 51 re f\n\
            250 700 1 51 re f\n\
            BT /F1 10 Tf 1 0 0 1 60 733 Tm (Acct) Tj 1 0 0 1 160 733 Tm (Bal) Tj ET\n\
            BT /F1 10 Tf 1 0 0 1 60 708 Tm (007) Tj 1 0 0 1 160 708 Tm (500.00) Tj ET\n";
        let enc_ops = sec.decrypt_bytes(5, 0, CryptAlg::Rc4, plain_ops.as_bytes());
        let to_hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02X}")).collect() };

        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        let mut push = |id: usize, body: &[u8]| {
            offs.push((id, out.len()));
            let _ = write!(out, "{id} 0 obj\n");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };
        push(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push(2, b"<< /Type /Pages /Count 1 /Kids [4 0 R] >>");
        push(3, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>");
        push(4, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>");
        let mut obj5 = format!("<< /Length {} >>\nstream\n", enc_ops.len()).into_bytes();
        obj5.extend_from_slice(&enc_ops);
        obj5.extend_from_slice(b"\nendstream");
        push(5, &obj5);
        push(
            6,
            format!(
                "<< /Filter /Standard /V 2 /R 3 /Length 128 /P {p_val} /O <{}> /U <{}> >>",
                to_hex(&o_val),
                to_hex(&u_buf)
            )
            .as_bytes(),
        );
        let xref_pos = out.len();
        out.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
        for (_, off) in offs {
            let _ = writeln!(out, "{off:010} 00000 n ");
        }
        let _ = write!(
            out,
            "trailer\n<< /Size 7 /Root 1 0 R /Encrypt 6 0 R /ID [<{}> <{}>] >>\nstartxref\n{xref_pos}\n%%EOF\n",
            to_hex(id0),
            to_hex(id0)
        );

        let ctl = SplitControl::default();
        let preview = inspect_pdf(&out, &PdfImportOptions::default(), &ctl).unwrap();
        assert_eq!(preview.pages[0].strategy_used, PdfTableMode::GridLines);
        let res = import_pdf_to_sheets(&out, &PdfImportOptions::default(), DateSystem::D1900, &ctl, None)
            .unwrap();
        assert_eq!(res.sheets[0].value(1, 0), Value::text("007"));
        assert_eq!(res.sheets[0].value(1, 1), Value::Number(500.0));
    }

    #[test]
    fn form_xobject_recursion_extracts_text_and_blocks_cycles() {
        // Form XObject 6 draws a row AND tries to recursively invoke itself (/Im0 Do) — cycle guard must stop it!
        let form_body = "BT /F1 10 Tf 1 0 0 1 50 750 Tm (FormA) Tj 1 0 0 1 200 750 Tm (42) Tj ET\n/Im0 Do\n";
        let mut form_obj = format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> /XObject << /Im0 6 0 R >> >> /Length {} >>\nstream\n",
            form_body.len()
        )
        .into_bytes();
        form_obj.extend_from_slice(form_body.as_bytes());
        form_obj.extend_from_slice(b"\nendstream");

        let page_ops = "/Im0 Do\nBT /F1 10 Tf 1 0 0 1 50 725 Tm (RowB) Tj 1 0 0 1 200 725 Tm (84) Tj ET\n";
        let pdf = build_synthetic_pdf(&[page_ops.into()], &[(6, form_obj)]);
        let ctl = SplitControl::default();
        let res = import_pdf_to_sheets(&pdf, &PdfImportOptions::default(), DateSystem::D1900, &ctl, None)
            .unwrap();
        let sh = &res.sheets[0];
        assert_eq!(sh.value(0, 0), Value::text("FormA"));
        assert_eq!(sh.value(1, 0), Value::text("RowB"));
        assert_eq!(sh.value(1, 1), Value::Number(84.0));
    }

    #[test]
    fn c4_cyclic_length_and_objstm_filter_return_corrupt_structure_without_stack_overflow() {
        // 1) Self-cyclic /Length on Catalog / Content stream
        let self_cycle_pdf = b"%PDF-1.4\n\
1 0 obj\n<< /Length 1 0 R >>\nstream\nhi\nendstream\nendobj\n\
trailer\n<< /Root 1 0 R >>\n%%EOF\n";
        let ctl = SplitControl::default();
        let err = inspect_pdf(self_cycle_pdf, &PdfImportOptions::default(), &ctl).unwrap_err();
        assert!(
            matches!(err, PdfImportError::CorruptStructure(_)),
            "expected CorruptStructure for self-cyclic /Length, got {err:?}"
        );

        // 2) Mutual cyclic /Length (obj 5 <-> obj 6) on page content stream
        let mutual_pdf = b"%PDF-1.4\n\
1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] >>\nendobj\n\
3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 5 0 R >>\nendobj\n\
5 0 obj\n<< /Length 6 0 R >>\nstream\nBT ET\nendstream\nendobj\n\
6 0 obj\n<< /Length 5 0 R >>\nstream\nBT ET\nendstream\nendobj\n\
trailer\n<< /Root 1 0 R >>\n%%EOF\n";
        // The cycle is cut and the stream is recovered from `endstream`, as for any damaged length.
        inspect_pdf(mutual_pdf, &PdfImportOptions::default(), &ctl).expect("cyclic /Length recovers");

        // 3) ObjStm 5 whose /Filter references compressed obj 6 stored inside ObjStm 5 itself!
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n");
        let off_5 = out.len();
        out.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 2 /First 10 /Filter 6 0 R /Length 4 >>\nstream\n1234\nendstream\nendobj\n",
        );
        // XRef stream 7 maps obj 1 -> compressed(objstm=5, idx=0) and obj 6 -> compressed(objstm=5, idx=1)
        let off_7 = out.len();
        let entries: [[u8; 4]; 8] = [
            [0, 0, 0, 255],
            [2, 0, 5, 0], // obj 1 in ObjStm 5
            [0, 0, 0, 255],
            [0, 0, 0, 255],
            [0, 0, 0, 255],
            [1, (off_5 >> 8) as u8, off_5 as u8, 0],
            [2, 0, 5, 1], // obj 6 in ObjStm 5 (/Filter target!)
            [1, (off_7 >> 8) as u8, off_7 as u8, 0],
        ];
        let xref_data: Vec<u8> = entries.into_iter().flatten().collect();
        let _ = write!(
            out,
            "7 0 obj\n<< /Type /XRef /Size 8 /Root 1 0 R /W [1 2 1] /Length {} >>\nstream\n",
            xref_data.len()
        );
        out.extend_from_slice(&xref_data);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        let _ = write!(out, "startxref\n{off_7}\n%%EOF\n");

        let err_objstm = inspect_pdf(&out, &PdfImportOptions::default(), &ctl).unwrap_err();
        assert!(
            matches!(err_objstm, PdfImportError::CorruptStructure(_)),
            "expected CorruptStructure for cyclic ObjStm /Filter, got {err_objstm:?}"
        );
    }

    #[test]
    fn c5_predictor_rejects_huge_columns_and_stride_overflow_without_oom() {
        // Direct unit checks
        let err1 = apply_predictor(&[2, 1, 2], 12, 16, 16, 2_147_483_647).unwrap_err();
        assert!(matches!(err1, PdfImportError::CorruptStructure(_)));

        let err2 = apply_predictor(&[2, 1], 12, 16, 16, usize::MAX).unwrap_err();
        assert!(matches!(err2, PdfImportError::CorruptStructure(_)));

        let err3 = apply_predictor(&[0, 1], 12, 1, 8, MAX_DECOMPRESSED_STREAM_BYTES + 1).unwrap_err();
        assert!(matches!(err3, PdfImportError::CorruptStructure(_)));

        // End-to-end synthetic PDF with 2-byte Flate stream + huge /DecodeParms /Columns
        let tiny_zlib = zlib_compress(&[2, 0x41]);
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        let mut push = |id: usize, body: &[u8]| {
            offs.push((id, out.len()));
            let _ = write!(out, "{id} 0 obj\n");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };
        push(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push(2, b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>");
        push(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R >>");
        let mut stm = format!(
            "<< /Length {} /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 2147483647 /Colors 16 /BitsPerComponent 16 >> >>\nstream\n",
            tiny_zlib.len()
        )
        .into_bytes();
        stm.extend_from_slice(&tiny_zlib);
        stm.extend_from_slice(b"\nendstream");
        push(4, &stm);
        let xref_pos = out.len();
        out.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        for (_, off) in offs {
            let _ = writeln!(out, "{off:010} 00000 n ");
        }
        let _ = write!(
            out,
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n"
        );

        let ctl = SplitControl::default();
        let err = inspect_pdf(&out, &PdfImportOptions::default(), &ctl).unwrap_err();
        assert!(
            matches!(err, PdfImportError::CorruptStructure(_)),
            "expected CorruptStructure for huge predictor /Columns, got {err:?}"
        );
    }

    #[test]
    fn c6_matrix_overflow_and_extreme_coords_do_not_panic_or_oom_in_discover_column_bands() {
        // Matrix::concat overflow to +/-Inf must recover safely to finite Matrix::IDENTITY
        let huge = Matrix([1e200, 0.0, 0.0, 1e200, 1e200, 1e200]);
        let prod = huge.concat(huge);
        assert!(prod.0.iter().all(|v| v.is_finite()));

        // discover_column_bands with extreme signed-i32-wrapping span (-1.5e9..1.5e9) and +/-Inf/NaN
        let make_tok = |text: &str, x0: f64, x1: f64| RowToken {
            text: text.to_owned(),
            x0,
            x1,
            font_size: 10.0,
        };
        let r0 = vec![
            make_tok("WideHeader", -1.5e9, 1.5e9),
        ];
        let r1 = vec![
            make_tok("Left", -1.5e9, -1.499_999_9e9),
            make_tok("Right", 1.499_999_9e9, 1.5e9),
        ];
        let bands = discover_column_bands(&[&r0, &r1]);
        assert!(!bands.is_empty());

        let r_inf0 = vec![make_tok("InfWide", f64::NEG_INFINITY, f64::INFINITY)];
        let r_inf1 = vec![
            make_tok("A", f64::NEG_INFINITY, 0.0),
            make_tok("B", 100.0, f64::INFINITY),
        ];
        let _ = discover_column_bands(&[&r_inf0, &r_inf1]);

        let r_nan = vec![make_tok("NaN", f64::NAN, 10.0), make_tok("C", 50.0, 80.0)];
        let _ = discover_column_bands(&[&r_nan]);

        // End-to-end synthetic PDF with extreme Tm translations entering TextLayout
        let ops = "\
            BT /F1 10 Tf 1 0 0 1 -1500000000 750 Tm (A) Tj 1 0 0 1 1500000000 750 Tm (B) Tj ET\n\
            BT /F1 10 Tf 1 0 0 1 -1500000000 730 Tm (C) Tj 1 0 0 1 1500000000 730 Tm (D) Tj ET\n";
        let pdf = build_synthetic_pdf(&[ops.into()], &[]);
        let ctl = SplitControl::default();
        let preview = inspect_pdf(&pdf, &PdfImportOptions::default(), &ctl).unwrap();
        assert_eq!(preview.total_pages, 1);
    }

    #[test]
    fn damaged_form_is_skipped_and_page_text_survives() {
        let bad = b"<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Filter /FlateDecode /Length 4 >>\nstream\n\x07\x07\x07\x07\nendstream".to_vec();
        let page = "/Im0 Do\nBT /F1 10 Tf 1 0 0 1 50 750 Tm (Kept) Tj ET\n".to_owned();
        let pdf = build_synthetic_pdf(&[page], &[(10, bad)]);
        let mut doc = PdfDoc::open(&pdf, None).unwrap();
        let form = doc.get_object_inner(10, 0, 0).unwrap();
        let PdfObj::Stream { dict, data } = form else { panic!("form stream") };
        assert!(doc.decode_stream_bytes(&dict, &data, 0).is_err(), "the form must really be damaged");
        let (_, _, pages) =
            parse_selected_pages(&pdf, &PdfImportOptions::default(), &SplitControl::default(), None)
                .unwrap();
        assert!(pages[0].rows.iter().flatten().any(|t| t.contains("Kept")), "{:?}", pages[0].rows);
    }

    #[test]
    fn hostile_layout_and_font_maps_stay_bounded() {
        let ctl = SplitControl::default();
        // Every row starts at its own x position: rows x columns would need 36 million cells.
        let spans: Vec<TextSpan> = (0..6_000)
            .map(|i| {
                let (x, y) = (f64::from(i) * 60.0, f64::from(i) * 20.0);
                TextSpan {
                    text: "a".into(),
                    x0: x,
                    x1: x + 5.0,
                    y_top: y,
                    y_bottom: y + 10.0,
                    baseline_y: y + 8.0,
                    font_size: 10.0,
                    rotated: false,
                }
            })
            .collect();
        let rows = reconstruct_text_layout(&spans, &ctl).unwrap();
        assert!(rows.len() * rows.first().map_or(0, Vec::len) <= MAX_LAYOUT_CELLS);
        assert_eq!(rows.iter().flatten().map(|t| t.matches('a').count()).sum::<usize>(), 6_000);
        let cancelled = SplitControl::default();
        cancelled.cancel();
        assert_eq!(
            reconstruct_text_layout(&spans, &cancelled).unwrap_err(),
            PdfImportError::Cancelled
        );

        // One long target repeated for 65,536 codes would expand to gigabytes.
        let target = "0041".repeat(20_000);
        let cmap = format!("begincmap\n1 beginbfrange\n<0000> <FFFF> <{target}>\nendbfrange\nendcmap\n");
        let map = ToUnicodeCMap::parse(cmap.as_bytes(), &ctl).unwrap().map;
        assert!(map.values().map(String::len).sum::<usize>() <= MAX_CMAP_TEXT_BYTES);
    }

    #[test]
    fn h17_ascii85_z_cap_cmap_cid_ttf_overflow_and_form_dag_budget() {
        let ctl = SplitControl::default();

        // 1) ASCII85 'z' bomb must respect MAX_DECOMPRESSED_STREAM_BYTES
        let z_bomb = vec![b'z'; (MAX_DECOMPRESSED_STREAM_BYTES / 4) + 2];
        let err_a85 = decode_ascii85(&z_bomb).unwrap_err();
        assert!(matches!(err_a85, PdfImportError::CorruptStructure(_)));

        // 2) ToUnicodeCMap cumulative entry cap, u32::MAX edge, and cancellation
        let mut cmap_src = String::from("begincmap\n10 beginbfrange\n");
        for _ in 0..8 {
            cmap_src.push_str("<0000> <FFFF> <0000>\n");
        }
        cmap_src.push_str("<FFFFFFFE> <FFFFFFFF> <0041>\n");
        cmap_src.push_str("endbfrange\nendcmap\n");
        let parsed_cmap = ToUnicodeCMap::parse(cmap_src.as_bytes(), &ctl).unwrap();
        assert!(parsed_cmap.map.len() <= MAX_FONT_MAP_ENTRIES);

        let cancel_ctl = SplitControl::default();
        cancel_ctl.cancel();
        let mut big_cmap = String::from("begincmap\n1 beginbfrange\n<0000> <FFFF> <0000>\nendbfrange\nendcmap\n");
        for _ in 0..5000 {
            big_cmap.push_str(" x ");
        }
        assert_eq!(
            ToUnicodeCMap::parse(big_cmap.as_bytes(), &cancel_ctl).unwrap_err(),
            PdfImportError::Cancelled
        );

        // 3) parse_cid_widths i64::MAX overflow guard, cumulative cap, and cancellation
        let mut widths = HashMap::new();
        let mut cid_arr = vec![
            PdfObj::Int(i64::MAX),
            PdfObj::Int(i64::MAX),
            PdfObj::Real(500.0),
            PdfObj::Int(u32::MAX as i64),
            PdfObj::Int(u32::MAX as i64),
            PdfObj::Real(600.0),
        ];
        for _ in 0..8 {
            cid_arr.push(PdfObj::Int(0));
            cid_arr.push(PdfObj::Int(65_535));
            cid_arr.push(PdfObj::Real(750.0));
        }
        parse_cid_widths(&cid_arr, &mut widths, &ctl).unwrap();
        assert!(widths.len() <= MAX_FONT_MAP_ENTRIES);
        assert_eq!(widths.get(&u32::MAX), Some(&600.0));

        let mut cancel_widths = HashMap::new();
        assert_eq!(
            parse_cid_widths(&cid_arr, &mut cancel_widths, &cancel_ctl).unwrap_err(),
            PdfImportError::Cancelled
        );

        // 4) parse_ttf_gid_to_char Format 12 overflow (`start = u32::MAX - 4`, `start_gid = u32::MAX - 1`) & cap
        let mut ttf = Vec::new();
        // SFNT header: 1 table ("cmap")
        ttf.extend_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        // Table record at offset 12: tag "cmap", checksum 0, offset 28, length 0
        ttf.extend_from_slice(b"cmap");
        ttf.extend_from_slice(&0u32.to_be_bytes());
        ttf.extend_from_slice(&28u32.to_be_bytes());
        ttf.extend_from_slice(&0u32.to_be_bytes());
        // cmap header at offset 28: version 0, n_sub 1
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&1u16.to_be_bytes());
        // subtable record: platform 3, encoding 10, rel offset 12 (sub = 40)
        ttf.extend_from_slice(&3u16.to_be_bytes());
        ttf.extend_from_slice(&10u16.to_be_bytes());
        ttf.extend_from_slice(&12u32.to_be_bytes());
        // Format 12 subtable at offset 40: format 12, reserved 0, length 0, lang 0, n_groups = 6
        ttf.extend_from_slice(&12u16.to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&0u32.to_be_bytes());
        ttf.extend_from_slice(&0u32.to_be_bytes());
        ttf.extend_from_slice(&6u32.to_be_bytes());
        // Group 0: near u32::MAX overflow test!
        ttf.extend_from_slice(&(u32::MAX - 4).to_be_bytes());
        ttf.extend_from_slice(&u32::MAX.to_be_bytes());
        ttf.extend_from_slice(&(u32::MAX - 1).to_be_bytes());
        // Groups 1..6: huge 65536-wide ranges -> must cap at MAX_FONT_MAP_ENTRIES without hanging
        for k in 0u32..5 {
            ttf.extend_from_slice(&(0x0041 + k * 100).to_be_bytes());
            ttf.extend_from_slice(&(0x0041 + k * 100 + 65_535).to_be_bytes());
            ttf.extend_from_slice(&1u32.to_be_bytes());
        }
        let gid_map = parse_ttf_gid_to_char(&ttf, &ctl).unwrap().unwrap();
        assert!(gid_map.len() <= MAX_FONT_MAP_ENTRIES);
        assert_eq!(
            parse_ttf_gid_to_char(&ttf, &cancel_ctl).unwrap_err(),
            PdfImportError::Cancelled
        );

        // 5) Uncompressed Form XObject exponential DAG billion-laughs bomb (4^10 > 1,000,000 calls)
        let mut extra_objs: Vec<(usize, Vec<u8>)> = Vec::new();
        // Base obj 10..=19: obj k invokes obj (k+1) 4 times; obj 19 draws 1 text span
        for level in 0..10usize {
            let id = 10 + level;
            let body = if level == 9 {
                "BT /F1 10 Tf 1 0 0 1 50 750 Tm (Leaf) Tj ET\n".to_owned()
            } else {
                "/Sub Do /Sub Do /Sub Do /Sub Do\n".to_owned()
            };
            let res_part = if level == 9 {
                "/Resources << /Font << /F1 3 0 R >> >>".to_owned()
            } else {
                format!(
                    "/Resources << /Font << /F1 3 0 R >> /XObject << /Sub {} 0 R >> >>",
                    id + 1
                )
            };
            let form = format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 595 842] {res_part} /Length {} >>\nstream\n{body}\nendstream",
                body.len()
            );
            extra_objs.push((id, form.into_bytes()));
        }
        let dag_pdf = build_synthetic_pdf(&["/Im0 Do\n".to_owned()], &extra_objs);
        let err_dag = inspect_pdf(&dag_pdf, &PdfImportOptions::default(), &ctl).unwrap_err();
        assert!(
            matches!(err_dag, PdfImportError::CorruptStructure(_)),
            "expected CorruptStructure for Form XObject DAG bomb, got {err_dag:?}"
        );
    }
}
