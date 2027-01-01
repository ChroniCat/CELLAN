//! 从 Excel 粘贴：读剪贴板里的 HTML 表格，连格式和合并一起带过来。
//!
//! Windows 剪贴板上，Excel 会把一块区域同时放成多种格式：纯文本(TSV)、
//! HTML、以及几种二进制格式。TSV 只有值；HTML 里有 `colspan/rowspan` 和
//! 内联样式（粗体、底色、字色、对齐、边框），够我们把"看起来一样"还原出来。
//! 公式不在任何可直接读取的格式里，所以保持"值"的语义。
//!
//! 直接调 Win32：项目里没有 windows crate，也不该为了几十行 API 引一整套。

pub mod delayed;
pub mod shortcut;

use crate::clipboard::foreign::held;
use std::collections::HashMap;
#[cfg(windows)]
use std::ffi::c_void;

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    #[cfg(not(test))]
    fn GetClipboardSequenceNumber() -> u32;
}

static LAST_INTERNAL_CLIP_SEQ: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[cfg(all(not(windows), not(test)))]
static NON_WIN_CLIP_SEQ: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);

#[cfg(all(not(windows), not(test)))]
fn with_non_win_clipboard<R>(f: impl FnOnce(&mut arboard::Clipboard) -> Option<R>) -> Option<R> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cb = arboard::Clipboard::new().ok()?;
    f(&mut cb)
}

#[cfg(all(not(windows), not(test)))]
pub(crate) fn read_non_win_clipboard_text() -> Option<String> {
    with_non_win_clipboard(|cb| cb.get().text().ok())
}

/// O(1) Win32 clipboard sequence counter (`GetClipboardSequenceNumber`), zero `OpenClipboard` lock.
#[inline]
pub fn clipboard_sequence_number() -> u32 {
    #[cfg(test)]
    {
        crate::TEST_CLIP_GEN.with(|seq| seq.get() as u32)
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        GetClipboardSequenceNumber()
    }
    #[cfg(all(not(windows), not(test)))]
    {
        NON_WIN_CLIP_SEQ.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Record the current clipboard sequence number as owned by CELLAN's internal copy.
#[inline]
pub fn record_internal_clipboard_seq() {
    #[cfg(all(not(windows), not(test)))]
    let seq = NON_WIN_CLIP_SEQ
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        .wrapping_add(1)
        .max(1);
    #[cfg(any(windows, test))]
    let seq = clipboard_sequence_number();
    LAST_INTERNAL_CLIP_SEQ.store(seq, std::sync::atomic::Ordering::Release);
}

/// Returns `true` in O(1) when another process modified the system clipboard after CELLAN's last copy.
#[inline]
pub fn is_external_clipboard() -> bool {
    let cur = clipboard_sequence_number();
    let last = LAST_INTERNAL_CLIP_SEQ.load(std::sync::atomic::Ordering::Acquire);
    cur != 0 && cur != last
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
}

/// Window of the program that copied what is on the clipboard (0: none), and whether that is
/// another program than this one.
#[cfg(not(test))]
pub(crate) fn owner_window() -> (usize, bool) {
    #[cfg(windows)]
    unsafe {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetClipboardOwner() -> *mut c_void;
            fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
        }
        let owner = GetClipboardOwner();
        let mut pid = 0;
        let known = !owner.is_null() && GetWindowThreadProcessId(owner, &mut pid) != 0;
        (owner as usize, known && pid != std::process::id())
    }
    #[cfg(not(windows))]
    {
        (0, false)
    }
}

/// The picture on the clipboard as width, height and PNG data.
pub(crate) fn read_picture() -> Option<(u32, u32, Vec<u8>)> {
    if let Some(picture) = held(|copied| copied.picture()) {
        return picture;
    }
    let _wait = crate::slow_frame::Wait::Clipboard.begin();
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        let img = arboard::Clipboard::new().ok()?.get_image().ok()?;
        let (w, h) = (img.width as u32, img.height as u32);
        Some((w, h, crate::wps_menus::encode_rgba_png(w, h, img.bytes.as_ref())))
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalLock(mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(mem: *mut c_void) -> i32;
    fn GlobalSize(mem: *mut c_void) -> usize;
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalFree(mem: *mut c_void) -> *mut c_void;
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 剪贴板 HTML 导出上限：防止 Win+V / RDP / 退出落盘对超大选区做无上限稠密展开
pub const MAX_CLIPBOARD_HTML_EXPORT_CELLS: usize = 20_000;
pub const MAX_CLIPBOARD_HTML_EXPORT_BYTES: usize = 4 * 1024 * 1024;
/// CF_HTML 外层头/样式包装的额外探测余量，用于提前拦截超限剪贴板而不整块拷贝
#[cfg_attr(test, allow(dead_code))]
const CF_HTML_WRAPPER_ALLOWANCE: usize = 1024 * 1024;
/// 从 CF_HTML `<head>` 中保留给 CSS 类解析的 `<style>` 字节上限
const MAX_CF_HTML_HEAD_STYLE_BYTES: usize = 512 * 1024;
/// 解析 `<style>` 样式表的总量上限，防止组合选择器（`.c0, .c1, ... { ... }`）放大内存占用。
const MAX_CSS_RULE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CSS_CLASSES: usize = 16_384;
const MAX_CSS_RULE_REFS: usize = 65_536;
/// 单个单元格合并 class + inline 样式文本的字节上限，避免大量单元格重复拼接超大样式串。
const MAX_CELL_STYLE_BYTES: usize = 64 * 1024;

#[cfg(windows)]
pub(crate) const CLIPBOARD_OPEN_ATTEMPTS: u32 = 8;
#[cfg(windows)]
pub(crate) const CLIPBOARD_OPEN_DELAY: std::time::Duration = std::time::Duration::from_millis(15);

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn retry_open_loop(
    attempts: u32,
    mut try_open: impl FnMut(u32) -> bool,
    mut on_wait: impl FnMut(),
) -> bool {
    let attempts = attempts.max(1);
    for attempt in 0..attempts {
        if try_open(attempt) {
            return true;
        }
        if attempt + 1 < attempts {
            on_wait();
        }
    }
    false
}

#[cfg(windows)]
pub(crate) struct ClipboardOpenGuard;

#[cfg(windows)]
impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

#[cfg(windows)]
struct GlobalLockGuard(*mut c_void);

#[cfg(windows)]
impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }
}

/// Keep the clipboard open across the sequence checks and delayed rendering
/// of the formats needed by one paste request.
pub(crate) struct ReadBatch {
    #[cfg(windows)]
    _clip: ClipboardOpenGuard,
}

impl ReadBatch {
    pub(crate) fn open() -> Option<Self> {
        Some(Self {
            #[cfg(windows)]
            _clip: unsafe {
                open_clipboard_with_retry(
                    std::ptr::null_mut(), CLIPBOARD_OPEN_ATTEMPTS, CLIPBOARD_OPEN_DELAY,
                )?
            },
        })
    }
}

/// Retry `OpenClipboard(hwnd)` up to `attempts` times with `delay` between failed attempts,
/// returning an RAII guard that always calls `CloseClipboard()` on drop.
#[cfg(windows)]
pub(crate) unsafe fn open_clipboard_with_retry(
    hwnd: *mut c_void,
    attempts: u32,
    delay: std::time::Duration,
) -> Option<ClipboardOpenGuard> {
    let opened = retry_open_loop(
        attempts,
        |_| unsafe { OpenClipboard(hwnd) != 0 },
        || std::thread::sleep(delay),
    );
    opened.then_some(ClipboardOpenGuard)
}

#[inline]
fn find_bytes_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let n = needle_lower.len();
    if n == 0 {
        return Some(0);
    }
    if haystack.len() < n {
        return None;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let limit = haystack.len() - n;
    let mut i = 0usize;
    while i <= limit {
        let b = haystack[i];
        if (b == first || b == first_upper) && starts_with_ascii_ci(&haystack[i..], needle_lower) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_cf_html_bytes(raw: &[u8]) -> (&[u8], &[u8]) {
    let find_first = |h: &[u8], n: &[u8]| h.windows(n.len()).position(|w| w == n);
    let find_last = |h: &[u8], n: &[u8]| h.windows(n.len()).rposition(|w| w == n);
    match (
        find_first(raw, b"<!--StartFragment"),
        find_last(raw, b"<!--EndFragment"),
    ) {
        (Some(a), Some(b)) if b > a => (&raw[..a], &raw[a..b]),
        _ => (&[], raw),
    }
}

pub(crate) fn extract_html_fragment_bytes(raw: &[u8]) -> &[u8] {
    split_cf_html_bytes(raw).1
}

/// Extract bounded `<style>...</style>` blocks from CF_HTML `<head>` bytes preceding
/// `<!--StartFragment` so class-based Excel/WPS styles survive fragment slicing.
fn extract_style_blocks_bytes(prefix: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < prefix.len() && out.len() < max_bytes {
        let Some(rel_open) = find_bytes_ascii_ci(&prefix[pos..], b"<style") else {
            break;
        };
        let open = pos + rel_open;
        let after_name = open + b"<style".len();
        if after_name < prefix.len()
            && !matches!(
                prefix[after_name],
                b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'
            )
        {
            pos = after_name;
            continue;
        }
        let Some(rel_close) = find_bytes_ascii_ci(&prefix[after_name..], b"</style>") else {
            break;
        };
        let end = after_name + rel_close + b"</style>".len();
        let block = &prefix[open..end];
        if out.len().saturating_add(block.len()) > max_bytes {
            break;
        }
        out.extend_from_slice(block);
        pos = end;
    }
    out
}

/// Package raw CF_HTML bytes for downstream parsing: enforce `max_fragment_bytes` strictly on the
/// fragment payload while preserving bounded `<style>` blocks from `<head>` ahead of the markers.
fn package_cf_html_for_parse(raw: &[u8], max_fragment_bytes: usize) -> Result<Vec<u8>, HtmlLimitKind> {
    let (prefix, frag) = split_cf_html_bytes(raw);
    if frag.len() > max_fragment_bytes {
        return Err(HtmlLimitKind::InputBytes {
            actual: frag.len(),
            limit: max_fragment_bytes,
        });
    }
    let head_styles = extract_style_blocks_bytes(prefix, MAX_CF_HTML_HEAD_STYLE_BYTES);
    if head_styles.is_empty() {
        return Ok(frag.to_vec());
    }
    const END_MARKER: &[u8] = b"<!--EndFragment-->";
    let mut buf = Vec::with_capacity(head_styles.len() + frag.len() + END_MARKER.len());
    buf.extend_from_slice(&head_styles);
    buf.extend_from_slice(frag);
    buf.extend_from_slice(END_MARKER);
    Ok(buf)
}

/// 原始 `"HTML Format"` 剪贴板读取结果（先校验 `GlobalSize`/片段字节上限，超限时零拷贝直接拒绝）
#[derive(Clone)]
pub enum RawHtmlRead {
    Bytes(Vec<u8>),
    TooLarge(HtmlLimitKind),
}

/// 原始 `CF_UNICODETEXT` 剪贴板读取结果（先校验 `GlobalSize`，超限时零拷贝拒绝）
#[derive(Clone)]
pub enum RawTextRead {
    Utf16(Vec<u16>),
    TooLarge { actual_bytes: usize, limit_bytes: usize },
}

/// 读某个已注册格式的原始字节
#[cfg(all(windows, test))]
#[allow(dead_code)]
fn read_format(fmt: u32) -> Option<Vec<u8>> {
    if fmt == 0 {
        return None;
    }
    unsafe {
        let _clip = open_clipboard_with_retry(
            std::ptr::null_mut(),
            CLIPBOARD_OPEN_ATTEMPTS,
            CLIPBOARD_OPEN_DELAY,
        )?;
        let handle = GetClipboardData(fmt);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let _lock = GlobalLockGuard(handle);
        // GlobalSize 给的是分配大小，HTML Format 结尾有 \0，按字符串截断
        let size = GlobalSize(handle);
        let slice = std::slice::from_raw_parts(ptr, size);
        let len = slice.iter().position(|&b| b == 0).unwrap_or(size);
        Some(slice[..len].to_vec())
    }
}

#[cfg(all(windows, not(test)))]
fn read_html_format_checked(fmt: u32, max_bytes: usize, batch: Option<&ReadBatch>) -> Option<RawHtmlRead> {
    let _wait = crate::slow_frame::Wait::Clipboard.begin();
    if fmt == 0 {
        return None;
    }
    unsafe {
        let _clip = if batch.is_none() { Some(ReadBatch::open()?) } else { None };
        let handle = GetClipboardData(fmt);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let _lock = GlobalLockGuard(handle);
        let size = GlobalSize(handle);
        let slice = std::slice::from_raw_parts(ptr, size);
        // 在分配/拷贝 Vec 和 UTF-8 解码前先基于 GlobalSize 拦截超限 HTML
        let probe_limit = max_bytes.saturating_add(CF_HTML_WRAPPER_ALLOWANCE);
        if size > probe_limit && !slice[..probe_limit].contains(&0) {
            return Some(RawHtmlRead::TooLarge(HtmlLimitKind::InputBytes {
                actual: size,
                limit: max_bytes,
            }));
        }
        let len = slice.iter().position(|&b| b == 0).unwrap_or(size);
        let raw_slice = &slice[..len];
        match package_cf_html_for_parse(raw_slice, max_bytes) {
            Ok(buf) => Some(RawHtmlRead::Bytes(buf)),
            Err(limit) => Some(RawHtmlRead::TooLarge(limit)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OfficeCell {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub double_underline: bool,
    pub accounting_underline: bool,
    pub strike: bool,
    pub fill: Option<[u8; 3]>,
    pub color: Option<[u8; 3]>,
    /// 0 常规 1 左 2 中 3 右
    pub halign: u8,
    /// 0 下 1 中 2 上
    pub valign: u8,
    pub wrap: bool,
    pub colspan: u32,
    pub rowspan: u32,
    /// 有边框（整体简化回退色）
    pub border: Option<[u8; 3]>,
    /// 四边独立边框颜色：[Top, Bottom, Left, Right]
    pub borders: [Option<[u8; 3]>; 4],
    pub border_styles: [u8; 4],
    /// 公式（A1 形式、带 `=`）；来自 XML Spreadsheet 那条路径
    pub formula: Option<String>,
    /// 来源写明的类型：0 数字 1 文本 2 布尔 3 日期 4 错误；5 没有写明（网页表格）
    pub kind: u8,
    pub font: String,
    pub size: f32,
    pub num_format: String,
    /// 原始值（HTML 的 x:num/x:str），text 保留显示文本用于比对
    pub raw: Option<String>,
}

impl OfficeCell {
    /// 这一格的值，以及来源没有给数字格式时该补的格式。`target_format` 是目标格现有的数字格式。
    pub(crate) fn clip_value(
        &self,
        target_format: &str,
        sys: sheetcore::model::DateSystem,
    ) -> (sheetcore::Value, Option<String>) {
        use sheetcore::clipboard_xmlss::Kind;
        let kind = match self.kind {
            0 => Some(Kind::Number),
            1 => Some(Kind::Text),
            2 => Some(Kind::Bool),
            3 => Some(Kind::DateTime),
            4 => Some(Kind::Error),
            _ => None,
        };
        let format = if self.num_format.trim().is_empty() { target_format } else { &self.num_format };
        crate::clipboard::text::clip_value(kind, self.source_text(), format, self.formula.is_some(), sys)
    }

    /// 原始值优先于显示文本。
    pub(crate) fn source_text(&self) -> &str {
        self.raw.as_deref().unwrap_or(&self.text)
    }
}

#[derive(Clone, Debug, Default)]
pub struct OfficeBlock {
    pub rows: Vec<Vec<OfficeCell>>,
}

impl OfficeBlock {
    pub fn cols(&self) -> usize {
        self.rows.iter().map(|r| r.len()).max().unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() || self.cols() == 0
    }
}

/// 剪贴板里有没有东西可粘贴（Excel 的「粘贴」按钮灰化条件）。
///
/// 只看格式是否可用，不读数据；每 500ms 最多查一次，避免每帧开剪贴板。
pub fn has_pasteable() -> bool {
    #[cfg(test)]
    {
        return false;
    }
    #[cfg(not(test))]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
        let mut g = match CACHE.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some((t, v)) = *g {
            if t.elapsed() < Duration::from_millis(500) {
                return v;
            }
        }
        #[cfg(windows)]
        let ok = {
            const CF_UNICODETEXT: u32 = 13;
            let mut ok = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 };
            if !ok {
                unsafe {
                    let name = wide("XML Spreadsheet");
                    let fmt = RegisterClipboardFormatW(name.as_ptr());
                    ok = fmt != 0 && IsClipboardFormatAvailable(fmt) != 0;
                }
            }
            if !ok {
                unsafe {
                    let name = wide("HTML Format");
                    let fmt = RegisterClipboardFormatW(name.as_ptr());
                    ok = fmt != 0 && IsClipboardFormatAvailable(fmt) != 0;
                }
            }
            ok
        };
        #[cfg(not(windows))]
        let ok = with_non_win_clipboard(|cb| {
            Some(
                cb.get().text().is_ok_and(|t| !t.is_empty())
                    || cb.get().html().is_ok_and(|h| !h.is_empty()),
            )
        })
        .unwrap_or(false);
        *g = Some((Instant::now(), ok));
        ok
    }
}

pub fn has_xml_spreadsheet() -> bool {
    if let Some(has) = held(|copied| copied.has_xml()) {
        return has;
    }
    #[cfg(any(test, not(windows)))]
    {
        false
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let format = RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr());
        format != 0 && IsClipboardFormatAvailable(format) != 0
    }
}

pub fn has_html_format() -> bool {
    if let Some(has) = held(|copied| copied.has_html()) {
        return has;
    }
    #[cfg(test)]
    {
        false
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let format = RegisterClipboardFormatW(wide("HTML Format").as_ptr());
        format != 0 && IsClipboardFormatAvailable(format) != 0
    }
    #[cfg(all(not(windows), not(test)))]
    {
        with_non_win_clipboard(|cb| Some(cb.get().html().is_ok_and(|h| !h.trim().is_empty())))
            .unwrap_or(false)
    }
}

pub fn has_rich_table_format() -> bool {
    if let Some(has) = held(|copied| copied.has_xml() || copied.has_html()) {
        return has;
    }
    #[cfg(test)]
    {
        false
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let xml = RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr());
        if xml != 0 && IsClipboardFormatAvailable(xml) != 0 {
            return true;
        }
        let html = RegisterClipboardFormatW(wide("HTML Format").as_ptr());
        html != 0 && IsClipboardFormatAvailable(html) != 0
    }
    #[cfg(all(not(windows), not(test)))]
    {
        has_html_format()
    }
}

/// 剪贴板 HTML 解析触发的体量/单元格数上限
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HtmlLimitKind {
    InputBytes { actual: usize, limit: usize },
    CellCount { limit: usize },
    StyleBudget { actual: usize, limit: usize },
}

impl HtmlLimitKind {
    pub fn user_message(self) -> String {
        match self {
            Self::InputBytes { actual, limit } => format!(
                "剪贴板 HTML 数据过大（{:.1} MB，上限 {} MB），已中止粘贴以避免静默截断；请分批复制或改用「粘贴数值」(Ctrl+Shift+V)",
                actual as f64 / (1024.0 * 1024.0),
                limit / (1024 * 1024)
            ),
            Self::CellCount { limit } => format!(
                "剪贴板 HTML 单元格数量超过上限（最多 {} 格），已中止粘贴以避免静默截断；请分批复制或改用「粘贴数值」(Ctrl+Shift+V)",
                limit
            ),
            Self::StyleBudget { actual, limit } => format!(
                "剪贴板 HTML 样式规则展开超过上限（{actual}，上限 {limit}），已中止粘贴以避免过度内存占用；请分批复制或改用「粘贴数值」(Ctrl+Shift+V)",
            ),
        }
    }
}

pub enum RichClipboard {
    Block(OfficeBlock),
    Sparse(sheetcore::clipboard_xmlss::SparseBlock),
    HtmlTruncated(HtmlLimitKind),
}

pub enum XmlssRawParse {
    Sparse(sheetcore::clipboard_xmlss::SparseBlock),
    Block(OfficeBlock),
    ExplicitEmptyTable,
    NoTable,
}

pub fn parse_raw_xmlss_checked(raw: &[u8], values_only: bool) -> XmlssRawParse {
    let text = match std::str::from_utf8(raw) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(raw),
    };
    let xml = text.trim_end_matches('\0');
    if let Some(sparse) = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, values_only) {
        if sparse.rows > 0 && sparse.cols > 0 {
            return XmlssRawParse::Sparse(sparse);
        }
    }
    let parsed = sheetcore::clipboard_xmlss::parse(xml);
    if !parsed.is_empty() {
        return XmlssRawParse::Block(convert_block(parsed));
    }
    if contains_ascii_ci(xml, b"expandedrowcount=") {
        XmlssRawParse::ExplicitEmptyTable
    } else {
        XmlssRawParse::NoTable
    }
}

/// 单次读取系统剪贴板富格式：优先一次性读取 `"XML Spreadsheet"` 并直接走流式稀疏解析
///（不再二次读剪贴板、不再构建双份稠密矩阵、超阈值时不跌落慢速 `parse_html`）；
/// 仅当剪贴板不存在 XMLSS 时才读取 `"HTML Format"`。
pub fn read_rich_table() -> Option<RichClipboard> {
    read_rich_table_ext(false)
}

pub fn read_rich_table_ext(values_only: bool) -> Option<RichClipboard> {
    if let Some(raw) = read_raw_xmlss() {
        match parse_raw_xmlss_checked(&raw, values_only) {
            XmlssRawParse::Sparse(sparse) => return Some(RichClipboard::Sparse(sparse)),
            XmlssRawParse::Block(block) => return Some(RichClipboard::Block(block)),
            XmlssRawParse::ExplicitEmptyTable => return None,
            XmlssRawParse::NoTable => {}
        }
    }
    read_html_table().map(|res| match res {
        Ok(block) => RichClipboard::Block(block),
        Err(limit) => RichClipboard::HtmlTruncated(limit),
    })
}

/// Read raw `"XML Spreadsheet"` bytes once from the system clipboard so callers can invoke
/// zero-copy `sheetcore::clipboard_xmlss::parse_sparse_borrowed` / `apply_sparse_xmlss_to_sheet`.
pub fn read_raw_xmlss() -> Option<Vec<u8>> {
    read_raw_xmlss_in(None)
}

pub(crate) fn read_raw_xmlss_in(batch: Option<&ReadBatch>) -> Option<Vec<u8>> {
    #[cfg(any(test, not(windows)))]
    let _ = batch;
    if let Some(raw) = held(|copied| copied.raw_xml()) {
        return raw;
    }
    #[cfg(any(test, not(windows)))]
    {
        None
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let fmt = RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr());
        if fmt == 0 || IsClipboardFormatAvailable(fmt) == 0 {
            return None;
        }
        read_format_raw_in(fmt, batch)
    }
}

/// Read raw `CF_UNICODETEXT` UTF-16 code units with an early `GlobalSize` cap check before
/// copying or UTF-8 decoding gigantic clipboard text on the UI thread.
pub fn read_raw_unicode_text_checked(max_utf8_bytes: usize) -> Option<RawTextRead> {
    read_raw_unicode_text_checked_in(max_utf8_bytes, None)
}

pub(crate) fn read_raw_unicode_text_checked_in(max_utf8_bytes: usize, batch: Option<&ReadBatch>) -> Option<RawTextRead> {
    #[cfg(any(test, not(windows)))]
    let _ = batch;
    if let Some(text) = held(|copied| copied.raw_text()) {
        return text;
    }
    let _wait = crate::slow_frame::Wait::Clipboard.begin();
    #[cfg(test)]
    {
        let _ = max_utf8_bytes;
        None
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        const CF_UNICODETEXT: u32 = 13;
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        let _clip = if batch.is_none() { Some(ReadBatch::open()?) } else { None };
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let _lock = GlobalLockGuard(handle);
        let size = GlobalSize(handle);
        let max_utf16_bytes = max_utf8_bytes.saturating_mul(2);
        let probe_bytes = size.min(max_utf16_bytes.saturating_add(4));
        let slice = std::slice::from_raw_parts(ptr, probe_bytes);
        let mut nul_units = None;
        for (idx, chunk) in slice.chunks_exact(2).enumerate() {
            if chunk[0] == 0 && chunk[1] == 0 {
                nul_units = Some(idx);
                break;
            }
        }
        if let Some(units) = nul_units {
            let mut out = Vec::with_capacity(units);
            for chunk in slice[..units * 2].chunks_exact(2) {
                out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
            return (!out.is_empty()).then_some(RawTextRead::Utf16(out));
        }
        if size > max_utf16_bytes {
            return Some(RawTextRead::TooLarge {
                actual_bytes: size / 2,
                limit_bytes: max_utf8_bytes,
            });
        }
        let full = std::slice::from_raw_parts(ptr, size);
        let mut out = Vec::with_capacity(size / 2);
        for chunk in full.chunks_exact(2) {
            let u = u16::from_le_bytes([chunk[0], chunk[1]]);
            if u == 0 {
                break;
            }
            out.push(u);
        }
        (!out.is_empty()).then_some(RawTextRead::Utf16(out))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let text = read_non_win_clipboard_text()?;
        if text.is_empty() {
            return None;
        }
        if text.len() > max_utf8_bytes {
            return Some(RawTextRead::TooLarge {
                actual_bytes: text.len(),
                limit_bytes: max_utf8_bytes,
            });
        }
        Some(RawTextRead::Utf16(text.encode_utf16().collect()))
    }
}

/// Read raw `"HTML Format"` fragment bytes with early `GlobalSize` / byte-limit rejection
/// BEFORE copying or decoding >`MAX_HTML_INPUT_BYTES` payloads on the UI thread.
pub fn read_raw_html_checked() -> Option<RawHtmlRead> {
    read_raw_html_checked_in(None)
}

pub(crate) fn read_raw_html_checked_in(batch: Option<&ReadBatch>) -> Option<RawHtmlRead> {
    #[cfg(any(test, not(windows)))]
    let _ = batch;
    if let Some(raw) = held(|copied| copied.raw_html()) {
        return raw;
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let fmt = RegisterClipboardFormatW(wide("HTML Format").as_ptr());
        if fmt == 0 || IsClipboardFormatAvailable(fmt) == 0 {
            return None;
        }
        read_html_format_checked(fmt, MAX_HTML_INPUT_BYTES, batch)
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let html = with_non_win_clipboard(|cb| cb.get().html().ok())?;
        if html.is_empty() {
            return None;
        }
        let probe_limit = MAX_HTML_INPUT_BYTES.saturating_add(CF_HTML_WRAPPER_ALLOWANCE);
        if html.len() > probe_limit {
            return Some(RawHtmlRead::TooLarge(HtmlLimitKind::InputBytes {
                actual: html.len(),
                limit: MAX_HTML_INPUT_BYTES,
            }));
        }
        match package_cf_html_for_parse(html.as_bytes(), MAX_HTML_INPUT_BYTES) {
            Ok(buf) => Some(RawHtmlRead::Bytes(buf)),
            Err(limit) => Some(RawHtmlRead::TooLarge(limit)),
        }
    }
}

/// Parse raw `"HTML Format"` bytes (complete CF_HTML or pre-packaged `<style>` + fragment),
/// checking the fragment byte ceiling before UTF-8 lossy conversion so oversized payloads are
/// rejected without allocating a decoded `String`, while preserving bounded `<head><style>` rules.
pub fn parse_raw_html_checked(raw: &[u8]) -> Option<Result<OfficeBlock, HtmlLimitKind>> {
    let nul_trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    let (prefix, frag) = split_cf_html_bytes(nul_trimmed);
    if frag.len() > MAX_HTML_INPUT_BYTES {
        return Some(Err(HtmlLimitKind::InputBytes {
            actual: frag.len(),
            limit: MAX_HTML_INPUT_BYTES,
        }));
    }
    let head_styles = extract_style_blocks_bytes(prefix, MAX_CF_HTML_HEAD_STYLE_BYTES);
    let head_style_text = if head_styles.is_empty() {
        String::new()
    } else {
        match String::from_utf8(head_styles) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }
    };
    let text = match std::str::from_utf8(frag) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(frag),
    };
    match parse_html_checked_with_head_styles(&text, &head_style_text) {
        Ok(block) => (!block.is_empty()).then_some(Ok(block)),
        Err(limit) => Some(Err(limit)),
    }
}

fn read_html_table() -> Option<Result<OfficeBlock, HtmlLimitKind>> {
    match read_raw_html_checked()? {
        RawHtmlRead::TooLarge(limit) => Some(Err(limit)),
        RawHtmlRead::Bytes(raw) => parse_raw_html_checked(&raw),
    }
}

/// 读取超 50 万格或外部 Excel 整列（`ExpandedRowCount="1048576"`）的稀疏 XML Spreadsheet。
pub fn read_sparse_xmlss() -> Option<sheetcore::clipboard_xmlss::SparseBlock> {
    #[cfg(any(test, not(windows)))]
    {
        return None;
    }
    #[cfg(all(windows, not(test)))]
    unsafe {
        let name = wide("XML Spreadsheet");
        let fmt = RegisterClipboardFormatW(name.as_ptr());
        if fmt == 0 || IsClipboardFormatAvailable(fmt) == 0 {
            return None;
        }
        let raw = read_format_raw(fmt)?;
        let text = String::from_utf8_lossy(&raw);
        let xml = text.trim_end_matches('\0');
        sheetcore::clipboard_xmlss::parse_sparse(xml)
    }
}

/// 从系统剪贴板读 Excel 区域。
///
/// 优先 **XML Spreadsheet**：它带公式（R1C1）、值类型、字体名/字号/数字格式；
/// 没有这个格式（非 Excel 来源）才退回 HTML（带合并和底色，但没有公式）。
pub fn read_table() -> Option<OfficeBlock> {
    #[cfg(test)]
    {
        // 单测不读机器上的真实剪贴板；需要富格式时直接测 parse_html/convert_block。
        return None;
    }
    #[cfg(not(test))]
    {
        #[cfg(windows)]
        if let Some(b) = read_xmlss() {
            if !b.is_empty() {
                return Some(b);
            }
        }
        read_html_table().and_then(Result::ok)
    }
}

#[inline]
fn starts_with_ascii_ci(bytes: &[u8], needle_lower: &[u8]) -> bool {
    bytes.len() >= needle_lower.len()
        && bytes[..needle_lower.len()]
            .iter()
            .zip(needle_lower)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
}

#[inline]
fn find_ascii_ci(haystack: &str, needle_lower: &[u8]) -> Option<usize> {
    find_bytes_ascii_ci(haystack.as_bytes(), needle_lower)
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    find_ascii_ci(haystack, needle_lower).is_some()
}

/// Find the closing `>` of an HTML opening tag starting at `start`, respecting quoted attributes.
fn find_html_tag_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Scan a balanced `{ ... }` block starting at `open_brace` (`css.as_bytes()[open_brace] == b'{'`),
/// respecting nested braces, CSS comments `/* ... */`, and quoted strings with backslash escapes.
/// Returns the byte offset of the matching `}`.
fn scan_balanced_css_block(css: &str, open_brace: usize) -> Option<usize> {
    let b = css.as_bytes();
    let mut i = open_brace + 1;
    let mut depth = 1usize;
    let mut quote: u8 = 0;
    while i < b.len() {
        let ch = b[i];
        if quote != 0 {
            if ch == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if ch == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        if ch == b'"' || ch == b'\'' {
            quote = ch;
            i += 1;
            continue;
        }
        if ch == b'{' {
            depth += 1;
        } else if ch == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn is_css_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80
}

/// Extract `.class` names from a single comma-separated selector part (e.g. `.xl65`, `td.xl65`,
/// `table td.xl65.bold`) without scanning declaration bodies.
fn extract_selector_classes(part: &str, out: &mut Vec<String>) {
    // Take the rightmost compound selector after combinators (whitespace, `>`, `+`, `~`).
    let mut compound = part.trim();
    if let Some((pos, ch)) = compound
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace() || matches!(c, '>' | '+' | '~'))
    {
        compound = &compound[pos + ch.len_utf8()..];
    }
    let bytes = compound.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && is_css_ident_byte(bytes[end]) {
                end += 1;
            }
            if end > start {
                if let Some(name) = compound.get(start..end) {
                    out.push(name.to_ascii_lowercase());
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// 共享规则对象的 CSS 类样式表：每条规则正文只保存一份，组合选择器里的多个类名按索引共享，
/// 并在登记前统一校验规则字节、类总数与类-规则引用总数上限。
#[derive(Default)]
struct CssClassStyles {
    rules: Vec<std::sync::Arc<str>>,
    classes: HashMap<String, Vec<usize>>,
    rule_bytes: usize,
    rule_refs: usize,
}

impl CssClassStyles {
    fn add_rule(&mut self, decls: &str, class_names: &[String]) -> Result<(), HtmlLimitKind> {
        if decls.is_empty() || class_names.is_empty() {
            return Ok(());
        }
        let mut seen_in_rule: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(class_names.len());
        let mut unique_names: Vec<&str> = Vec::with_capacity(class_names.len());
        for name in class_names {
            if seen_in_rule.insert(name.as_str()) {
                unique_names.push(name.as_str());
            }
        }
        if unique_names.is_empty() {
            return Ok(());
        }
        let next_rule_bytes = self.rule_bytes.saturating_add(decls.len());
        if next_rule_bytes > MAX_CSS_RULE_BYTES {
            return Err(HtmlLimitKind::StyleBudget {
                actual: next_rule_bytes,
                limit: MAX_CSS_RULE_BYTES,
            });
        }
        let added_classes = unique_names
            .iter()
            .filter(|&&name| !self.classes.contains_key(name))
            .count();
        let next_classes = self.classes.len().saturating_add(added_classes);
        if next_classes > MAX_CSS_CLASSES {
            return Err(HtmlLimitKind::StyleBudget {
                actual: next_classes,
                limit: MAX_CSS_CLASSES,
            });
        }
        let next_refs = self.rule_refs.saturating_add(unique_names.len());
        if next_refs > MAX_CSS_RULE_REFS {
            return Err(HtmlLimitKind::StyleBudget {
                actual: next_refs,
                limit: MAX_CSS_RULE_REFS,
            });
        }
        let rule_idx = self.rules.len();
        self.rules.push(std::sync::Arc::from(decls));
        self.rule_bytes = next_rule_bytes;
        self.rule_refs = next_refs;
        for name in unique_names {
            self.classes
                .entry(name.to_owned())
                .or_default()
                .push(rule_idx);
        }
        Ok(())
    }

    fn append_class_styles(&self, class_attr: &str, out: &mut String) {
        for name in class_attr.split_whitespace() {
            let Some(indices) = self.classes.get(&name.to_ascii_lowercase()) else {
                continue;
            };
            for &idx in indices {
                if let Some(decls) = self.rules.get(idx) {
                    if out.len().saturating_add(decls.len()).saturating_add(1)
                        > MAX_CELL_STYLE_BYTES
                    {
                        return;
                    }
                    out.push(';');
                    out.push_str(decls);
                }
            }
        }
    }

    #[cfg(test)]
    fn stored_decl_bytes(&self) -> usize {
        self.rule_bytes
    }
}

fn parse_css_rules_into(css: &str, map: &mut CssClassStyles) -> Result<(), HtmlLimitKind> {
    let b = css.as_bytes();
    let mut i = 0usize;
    let mut selector = String::new();
    let mut classes = Vec::new();
    while i < b.len() {
        // Skip HTML comment wrappers Excel/WPS emit inside `<style><!-- ... --></style>`
        if b[i..].starts_with(b"<!--") {
            i += 4;
            continue;
        }
        if b[i..].starts_with(b"-->") {
            i += 3;
            continue;
        }
        // Skip CSS comments `/* ... */`
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        // Quoted strings inside top-level at-rules (e.g. `@charset "utf-8";`)
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if let Some(s) = css.get(start..i) {
                selector.push_str(s);
            }
            continue;
        }
        if b[i] == b';' || b[i] == b'}' {
            // End of top-level at-rule statement (`@charset ...;`) or stray brace
            selector.clear();
            i += 1;
            continue;
        }
        if b[i] == b'{' {
            let Some(close) = scan_balanced_css_block(css, i) else {
                break;
            };
            let decls = css[i + 1..close].trim();
            let sel = selector.trim();
            if !sel.is_empty() && !sel.starts_with('@') && !decls.is_empty() {
                classes.clear();
                for part in sel.split(',') {
                    extract_selector_classes(part, &mut classes);
                }
                map.add_rule(decls, &classes)?;
            }
            selector.clear();
            i = close + 1;
            continue;
        }
        // Copy a UTF-8 safe chunk up to the next syntax-significant ASCII byte
        let start = i;
        i += 1;
        while i < b.len()
            && !matches!(
                b[i],
                b'{' | b'}' | b';' | b'/' | b'"' | b'\'' | b'<' | b'-'
            )
        {
            i += 1;
        }
        if let Some(chunk) = css.get(start..i) {
            selector.push_str(chunk);
        }
    }
    Ok(())
}

/// 解析 `<style>...</style>` 中的顶层 `selector { declarations }` 规则并合并到共享类映射表。
fn parse_style_classes_into(html: &str, map: &mut CssClassStyles) -> Result<(), HtmlLimitKind> {
    let bytes = html.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_a) = find_bytes_ascii_ci(&bytes[pos..], b"<style") else {
            break;
        };
        let open = pos + rel_a;
        let after_name = open + b"<style".len();
        if after_name < bytes.len()
            && !matches!(
                bytes[after_name],
                b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'
            )
        {
            pos = after_name;
            continue;
        }
        let Some(tag_close) = find_html_tag_close(bytes, after_name) else {
            break;
        };
        let body_start = tag_close + 1;
        let Some(rel_end) = find_bytes_ascii_ci(&bytes[body_start..], b"</style") else {
            break;
        };
        let body_end = body_start + rel_end;
        if let Some(css) = html.get(body_start..body_end) {
            parse_css_rules_into(css, map)?;
        }
        pos = find_html_tag_close(bytes, body_end + b"</style".len())
            .map_or(bytes.len(), |gt| gt + 1);
    }
    Ok(())
}

fn parse_style_classes(html: &str) -> Result<CssClassStyles, HtmlLimitKind> {
    let mut map = CssClassStyles::default();
    parse_style_classes_into(html, &mut map)?;
    Ok(map)
}

/// CSS 声明里的原始值：`mso-number-format:"yyyy\\-mm\\-dd"` → `yyyy-mm-dd`
fn style_value(style: &str, prop: &str) -> Option<String> {
    let mut start = 0;
    let mut quote = None;
    let mut escape = false;
    let mut value = None;
    for (i, c) in style.char_indices().chain(std::iter::once((style.len(), ';'))) {
        if escape {
            escape = false;
        } else if c == '\\' {
            escape = true;
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() {
            if matches!(c, '"' | '\'') {
                quote = Some(c);
            } else if matches!(c, ';' | '}') {
                if let Some((name, text)) = style[start..i].split_once(':')
                    && name.trim().eq_ignore_ascii_case(prop) && !text.trim().is_empty()
                {
                    value = Some(text);
                }
                start = i + 1;
            }
        }
    }
    let value = value?;
    let value = value.trim().trim_matches(['"', '\'']).replace('\\', "");
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// 解码 HTML 数字实体（WPS 会把中文写成 `&#31532;`）。
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let mut ent = String::new();
        while let Some(&n) = chars.peek() {
            if n == ';' || ent.len() > 12 {
                break;
            }
            ent.push(n);
            chars.next();
        }
        if chars.peek() == Some(&';') {
            chars.next();
            let decoded = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = ent.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match ent.as_str() {
                    "nbsp" => Some(' '),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "amp" => Some('&'),
                    _ => None,
                }
            };
            if let Some(ch) = decoded {
                out.push(ch);
            } else {
                out.push('&');
                out.push_str(&ent);
                out.push(';');
            }
        } else {
            out.push('&');
            out.push_str(&ent);
        }
    }
    out
}

/// 剪贴板 HTML 最大输入字节上限（32 MiB）与单元格解析上限（200,000 格）
pub const MAX_HTML_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_HTML_CELLS: usize = 200_000;

/// 在 `slice` 中查找最近的单元格结束边界（`</td`、`</th` 或下一个 `<td`/`<th`/`<tr`/`</tr`/`</table`）。
/// 返回 `(boundary_offset, advance_bytes)`：闭合标签跳过至 `>` 之后，隐式结束标签停在其 `<` 处。
fn find_html_cell_end(slice: &str) -> (usize, usize) {
    let b = slice.as_bytes();
    let mut pos = 0usize;
    while pos < b.len() {
        let Some(rel) = b[pos..].iter().position(|&ch| ch == b'<') else {
            return (b.len(), 0);
        };
        let at = pos + rel;
        let rest = &b[at..];
        if starts_with_ascii_ci(rest, b"</td") || starts_with_ascii_ci(rest, b"</th") {
            let adv = rest
                .iter()
                .position(|&ch| ch == b'>')
                .map(|p| p + 1)
                .unwrap_or(rest.len());
            return (at, adv);
        }
        if starts_with_ascii_ci(rest, b"<td")
            || starts_with_ascii_ci(rest, b"<th")
            || starts_with_ascii_ci(rest, b"<tr")
            || starts_with_ascii_ci(rest, b"</tr")
            || starts_with_ascii_ci(rest, b"</table")
        {
            return (at, 0);
        }
        pos = at + 1;
    }
    (b.len(), 0)
}

/// 显式带上限检查的 HTML 表格解析：超过 `MAX_HTML_INPUT_BYTES` 或 `MAX_HTML_CELLS` 时返回 `Err(HtmlLimitKind)`，
/// 绝不静默截断为残缺表格。
pub fn parse_html_checked(html: &str) -> Result<OfficeBlock, HtmlLimitKind> {
    parse_html_checked_with_head_styles(html, "")
}

fn parse_html_checked_with_head_styles(
    html: &str,
    head_styles: &str,
) -> Result<OfficeBlock, HtmlLimitKind> {
    if html.len() > MAX_HTML_INPUT_BYTES {
        return Err(HtmlLimitKind::InputBytes {
            actual: html.len(),
            limit: MAX_HTML_INPUT_BYTES,
        });
    }
    let mut block = OfficeBlock::default();
    let mut classes = if head_styles.is_empty() {
        CssClassStyles::default()
    } else {
        parse_style_classes(head_styles)?
    };
    parse_style_classes_into(html, &mut classes)?;
    let mut row: Vec<OfficeCell> = Vec::new();
    let mut total_cells = 0usize;
    // 以已有 TD 行数定位连续的空 TR。整行被 rowspan 占满时，TR 仍然推进一行。
    // 裁掉首尾占位后才展开，纯空表和任意长的首尾空段不分配逐行容器。
    let mut empty_tr_runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel;
        let rest = &bytes[i..];
        if starts_with_ascii_ci(rest, b"<tr") {
            if !row.is_empty() {
                block.rows.push(std::mem::take(&mut row));
            } else if !block.rows.is_empty() {
                let at = block.rows.len();
                if let Some((prev, count)) = empty_tr_runs.last_mut() && *prev == at {
                    *count += 1;
                } else {
                    empty_tr_runs.push((at, 1));
                }
            }
            i += 3;
        } else if starts_with_ascii_ci(rest, b"<td") || starts_with_ascii_ci(rest, b"<th") {
            let Some(tag_end) = find_html_tag_close(bytes, i) else {
                break;
            };
            let Some(attrs) = html.get(i..tag_end) else {
                break;
            };
            let body_start = tag_end + 1;
            let Some(tail) = html.get(body_start..) else {
                break;
            };
            if total_cells >= MAX_HTML_CELLS {
                return Err(HtmlLimitKind::CellCount {
                    limit: MAX_HTML_CELLS,
                });
            }
            let (end_rel, adv) = find_html_cell_end(tail);
            let inner = tail.get(..end_rel).unwrap_or("");
            row.push(parse_cell(attrs, inner, &classes));
            total_cells += 1;
            i = (body_start + end_rel + adv).min(bytes.len());
        } else if starts_with_ascii_ci(rest, b"</table") {
            break;
        } else {
            i += 1;
        }
    }
    if !row.is_empty() {
        block.rows.push(row);
    }
    // 仅裁掉首尾全空行（Excel/WPS HTML 常见首尾占位行），完整保留选区中间空行
    let row_blank = |r: &Vec<OfficeCell>| {
        r.iter()
            .all(|c| c.text.is_empty() && c.fill.is_none() && c.border.is_none() && c.borders.iter().all(|b| b.is_none()))
    };
    let lead_blank = block.rows.iter().take_while(|r| row_blank(r)).count();
    if lead_blank > 0 {
        block.rows.drain(..lead_blank);
    }
    while block.rows.last().is_some_and(row_blank) {
        block.rows.pop();
    }
    let end = lead_blank + block.rows.len();
    empty_tr_runs.retain(|&(at, _)| at > lead_blank && at < end);
    if !empty_tr_runs.is_empty() {
        // 真实 TD/TH 数仍按原上限独立计量，行容器也不超过原先最多可保留的行数。
        let height = empty_tr_runs.iter().try_fold(block.rows.len(), |used, &(_, n)| {
            sheetcore::capacity::checked_total(used, n, 1, MAX_HTML_CELLS)
        }).ok_or(HtmlLimitKind::CellCount { limit: MAX_HTML_CELLS })?;
        let mut rows = Vec::with_capacity(height);
        let mut source = block.rows.into_iter();
        let mut prev = lead_blank;
        for (at, count) in empty_tr_runs {
            rows.extend(source.by_ref().take(at - prev));
            rows.resize_with(rows.len() + count, Vec::new);
            prev = at;
        }
        rows.extend(source);
        block.rows = rows;
    }
    Ok(block)
}

#[cfg(test)]
pub fn parse_html(html: &str) -> OfficeBlock {
    parse_html_checked(html).unwrap_or_default()
}

fn css_border_color(style: &str, prop: &str) -> Option<Option<[u8; 3]>> {
    let v = style_value(style, prop)?;
    let low = v.trim().to_ascii_lowercase();
    if low.is_empty() || low.starts_with("none") || low.starts_with("0px") || low == "0" {
        return Some(None);
    }
    for tok in low.split_whitespace() {
        if let Some(rgb) = parse_css_color_token(tok) {
            return Some(Some(rgb));
        }
    }
    Some(Some([0, 0, 0]))
}

fn parse_hex_color_safe(hex: &str, allow_short3: bool) -> Option<[u8; 3]> {
    let hex = hex.trim();
    let b = hex.as_bytes();
    if b.len() >= 6 && b[..6].iter().all(u8::is_ascii_hexdigit) {
        let r = u8::from_str_radix(hex.get(0..2)?, 16).ok()?;
        let g = u8::from_str_radix(hex.get(2..4)?, 16).ok()?;
        let b_val = u8::from_str_radix(hex.get(4..6)?, 16).ok()?;
        return Some([r, g, b_val]);
    }
    if allow_short3 && b.len() == 3 && b.iter().all(u8::is_ascii_hexdigit) {
        let r = u8::from_str_radix(hex.get(0..1)?, 16).ok()? * 17;
        let g = u8::from_str_radix(hex.get(1..2)?, 16).ok()? * 17;
        let b_val = u8::from_str_radix(hex.get(2..3)?, 16).ok()? * 17;
        return Some([r, g, b_val]);
    }
    None
}

fn parse_css_color_token(v: &str) -> Option<[u8; 3]> {
    if let Some(hex) = v.strip_prefix('#') {
        if let Some(rgb) = parse_hex_color_safe(hex, true) {
            return Some(rgb);
        }
    }
    match v {
        "red" => Some([255, 0, 0]),
        "black" | "windowtext" => Some([0, 0, 0]),
        "white" => Some([255, 255, 255]),
        "yellow" => Some([255, 255, 0]),
        "green" => Some([0, 128, 0]),
        "blue" => Some([0, 0, 255]),
        "gray" | "grey" => Some([128, 128, 128]),
        _ => None,
    }
}

fn parse_cell(attrs: &str, inner: &str, classes: &CssClassStyles) -> OfficeCell {
    let mut cell = OfficeCell { colspan: 1, rowspan: 1, ..Default::default() };
    if let Some(v) = attr_value(attrs, b"colspan").and_then(|s| s.parse::<u32>().ok()) {
        cell.colspan = v.max(1);
    }
    if let Some(v) = attr_value(attrs, b"rowspan").and_then(|s| s.parse::<u32>().ok()) {
        cell.rowspan = v.max(1);
    }
    let inline = attr_value(attrs, b"style").unwrap_or_default();
    let mut style = String::new();
    if let Some(class) = attr_value(attrs, b"class") {
        classes.append_class_styles(&class, &mut style);
    }
    style.push(';');
    style.push_str(&inline);
    let style = style.to_ascii_lowercase();
    cell.bold = style.contains("font-weight:700")
        || style.contains("font-weight:bold")
        || style.contains("font-weight: 700")
        || style.contains("font-weight: bold");
    cell.italic = style.contains("font-style:italic") || style.contains("font-style: italic");
    cell.underline = style.contains("text-decoration:underline") || style.contains("text-decoration: underline");
    cell.strike = style.contains("line-through");
    cell.fill = style_color(&style, "background-color").or_else(|| style_color(&style, "background"));
    cell.color = style_color(&style, "color");
    cell.halign = if style.contains("text-align:center") || style.contains("text-align: center") {
        2
    } else if style.contains("text-align:right") || style.contains("text-align: right") {
        3
    } else if style.contains("text-align:left") || style.contains("text-align: left") {
        1
    } else {
        0
    };
    cell.valign = if style.contains("vertical-align:top") || style.contains("vertical-align: top") {
        2
    } else if style.contains("vertical-align:middle") || style.contains("vertical-align: middle") {
        1
    } else {
        0
    };
    cell.wrap = style.contains("white-space:normal")
        || style.contains("white-space: normal")
        || style.contains("white-space:pre-wrap")
        || style.contains("white-space: pre-wrap");
    if let Some(Some(bc)) = css_border_color(&style, "border") {
        cell.borders = [Some(bc); 4];
        cell.border = Some(bc);
    }
    for (idx, prop) in [(0, "border-top"), (1, "border-bottom"), (2, "border-left"), (3, "border-right")] {
        if let Some(side) = css_border_color(&style, prop) {
            cell.borders[idx] = side;
            if let Some(c) = side {
                cell.border.get_or_insert(c);
            }
        }
    }
    if cell.borders.iter().all(|b| b.is_none())
        && style.contains("border")
        && !style.contains("border:none")
        && !style.contains("border: none")
    {
        cell.border = Some(style_color(&style, "border-color").unwrap_or([0, 0, 0]));
    }
    if let Some(nf) = style_value(&style, "mso-number-format") {
        cell.num_format = nf;
    }
    // 只有带值的 `x:num="…"` 和 `x:str` 写明了类型；普通网页没有这两个属性，要按文字识别。
    if let Some(v) = attr_value(attrs, b"x:num").filter(|v| !v.trim().is_empty()) {
        cell.raw = Some(clean_text(&v));
        cell.kind = 0;
    } else if contains_ascii_ci(attrs, b"x:str") {
        cell.raw = Some(clean_text(inner));
        cell.kind = 1;
    } else {
        cell.kind = 5;
    }
    cell.text = clean_text(inner);
    cell
}

fn attr_value(attrs: &str, name_lower: &[u8]) -> Option<String> {
    let hb = attrs.as_bytes();
    let n = name_lower.len();
    if hb.len() <= n {
        return None;
    }
    let mut at = None;
    for i in 0..=(hb.len() - n - 1) {
        if hb[i + n] == b'=' && starts_with_ascii_ci(&hb[i..], name_lower) {
            at = Some(i);
            break;
        }
    }
    let at = at?;
    let rest = &attrs[at + n + 1..];
    let rest = rest.trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        Some(stripped[..stripped.find('"')?].to_string())
    } else if let Some(stripped) = rest.strip_prefix('\'') {
        Some(stripped[..stripped.find('\'')?].to_string())
    } else {
        Some(rest.split_whitespace().next()?.to_string())
    }
}

/// style 串里取颜色：支持 #rrggbb / rgb(r,g,b) / 命名色少数几种
fn style_color(style: &str, prop: &str) -> Option<[u8; 3]> {
    let value = style_value(style, prop)?;
    let v = value.trim();
    if let Some(hex) = v.strip_prefix('#') {
        if let Some(rgb) = parse_hex_color_safe(hex, false) {
            return Some(rgb);
        }
    }
    if let Some(inner) = v.strip_prefix("rgb(") {
        let nums: Vec<u8> = inner
            .trim_end_matches(')')
            .split(',')
            .filter_map(|x| x.trim().parse().ok())
            .collect();
        if nums.len() == 3 {
            return Some([nums[0], nums[1], nums[2]]);
        }
    }
    match v {
        "red" => Some([255, 0, 0]),
        "black" => Some([0, 0, 0]),
        "white" => Some([255, 255, 255]),
        "yellow" => Some([255, 255, 0]),
        "green" => Some([0, 128, 0]),
        "blue" => Some([0, 0, 255]),
        _ => None,
    }
}

/// 去掉标签、还原实体、合并空白
fn clean_text(inner: &str) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            depth += 1;
            // <br> 当换行
            let mut tag = String::new();
            while let Some(&n) = chars.peek() {
                tag.push(n);
                chars.next();
                if n == '>' {
                    break;
                }
            }
            if tag.to_lowercase().starts_with("br") {
                out.push('\n');
            }
            depth -= 1;
            continue;
        }
        if depth == 0 {
            out.push(c);
        }
    }
    let unescaped = decode_entities(&out);
    unescaped.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_excel_html_table() {
        let html = r#"<table>
            <tr><td style="font-weight:700;background-color:#FFFF00" colspan="2">合计</td><td>3</td></tr>
            <tr><td>甲</td><td>1</td><td style="text-align:right;color:#FF0000">2</td></tr>
        </table>"#;
        let b = parse_html(html);
        assert_eq!(b.rows.len(), 2);
        assert_eq!(b.rows[0][0].text, "合计");
        assert!(b.rows[0][0].bold, "粗体要认出来");
        assert_eq!(b.rows[0][0].fill, Some([255, 255, 0]), "#FFFF00 → 黄底");
        assert_eq!(b.rows[0][0].colspan, 2, "合并列");
        assert_eq!(b.rows[1][2].halign, 3, "右对齐");
        assert_eq!(b.rows[1][2].color, Some([255, 0, 0]));
    }

    #[test]
    fn parses_wps_class_styles_and_numeric_entities() {
        let html = r#"<html><head><style>
.et2 {font-weight:700; mso-number-format:'yyyy\-mm\-dd'; background:#FFFF00;}
</style></head><body><table>
<tr><td class=et2 x:num='46024'>2026-01-02</td></tr>
<tr><td x:str>&#31532;&#19968;&#34892;<br>&#31532;&#20108;&#34892;</td></tr>
</table></body></html>"#;
        let b = parse_html(html);
        assert!(b.rows[0][0].bold, "class 里的粗体");
        assert_eq!(b.rows[0][0].fill, Some([255, 255, 0]), "class 里的底色");
        assert_eq!(b.rows[0][0].num_format, "yyyy-mm-dd");
        assert_eq!(b.rows[0][0].raw.as_deref(), Some("46024"));
        assert_eq!(b.rows[1][0].text, "第一行\n第二行", "数字实体 + <br>");
        assert_eq!(b.rows[1][0].raw.as_deref(), Some("第一行\n第二行"));
    }

    #[test]
    fn entities_and_breaks() {
        let b = parse_html("<table><tr><td>a&amp;b<br>c</td></tr></table>");
        assert_eq!(b.rows[0][0].text, "a&b\nc");
    }

    #[test]
    fn ignores_empty_rows() {
        let b = parse_html("<table><tr><td></td></tr><tr><td>x</td></tr></table>");
        assert_eq!(b.rows.len(), 1, "全空行应被丢弃");
    }

    #[test]
    fn xmlss_formula_uses_r1c1_for_excel_paste() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell { value: sheetcore::Value::Number(5.0), formula: None },
        );
        wb.sheets[0].set(
            0,
            1,
            sheetcore::Cell { value: sheetcore::Value::Number(10.0), formula: Some("=A1*2".into()) },
        );
        let xml = build_xmlss(&wb, 0, (0, 0, 0, 1), &|_| "k".to_string());
        assert!(
            xml.contains(r#"ss:Formula="=RC[-1]*2""#),
            "XML Spreadsheet 必须写 R1C1 公式，Excel 才会按公式粘贴: {xml}"
        );
        assert!(!xml.contains(r#"ss:Formula="=A1*2""#), "不能写 A1 公式");
    }

    #[test]
    fn rgb_notation() {
        assert_eq!(style_color("background-color:rgb(1,2,3)", "background-color"), Some([1, 2, 3]));
    }
}

/// 读 "XML Spreadsheet"（Excel 复制时总会放一份），解析成我们的块
#[cfg(all(windows, not(test)))]
fn read_xmlss() -> Option<OfficeBlock> {
    unsafe {
        let name = wide("XML Spreadsheet");
        let fmt = RegisterClipboardFormatW(name.as_ptr());
        if fmt == 0 || IsClipboardFormatAvailable(fmt) == 0 {
            return None;
        }
        let raw = read_format_raw(fmt)?;
        let text = String::from_utf8_lossy(&raw);
        let xml = text.trim_end_matches('\0');
        let parsed = sheetcore::clipboard_xmlss::parse(xml);
        if parsed.is_empty() {
            return None;
        }
        Some(convert_block(parsed))
    }
}

pub(crate) fn convert_block(b: sheetcore::clipboard_xmlss::Block) -> OfficeBlock {
    use sheetcore::clipboard_xmlss::Kind;
    let mut rows = Vec::with_capacity(b.rows.len());
    for row in b.rows {
        let mut out = Vec::with_capacity(row.len());
        for c in row {
            let kind = match c.kind {
                Kind::Number => 0,
                Kind::Text => 1,
                Kind::Bool => 2,
                Kind::DateTime => 3,
                // 4 = 错误值（不能被当成数字 0，否则粘进来变成 0）
                Kind::Error => 4,
            };
            out.push(OfficeCell {
                text: c.text,
                bold: c.style.bold,
                italic: c.style.italic,
                underline: c.style.underline,
                double_underline: c.style.double_underline,
                accounting_underline: c.style.accounting_underline,
                strike: c.style.strike,
                fill: c.style.fill,
                color: c.style.color,
                halign: c.style.halign,
                valign: c.style.valign,
                wrap: c.style.wrap,
                colspan: c.colspan.max(1),
                rowspan: c.rowspan.max(1),
                border: c.style.border,
                borders: c.style.borders,
                border_styles: c.style.border_styles,
                formula: c.formula,
                kind,
                font: c.style.font,
                size: c.style.size,
                num_format: c.style.num_format,
                raw: None,
            });
        }
        rows.push(out);
    }
    OfficeBlock { rows }
}

/// 读整块内存（二进制格式不能按 NUL 截断）
#[cfg(windows)]
fn read_format_raw(fmt: u32) -> Option<Vec<u8>> {
    read_format_raw_in(fmt, None)
}

#[cfg(windows)]
fn read_format_raw_in(fmt: u32, batch: Option<&ReadBatch>) -> Option<Vec<u8>> {
    #[cfg(any(test, not(windows)))]
    let _ = batch;
    let _wait = crate::slow_frame::Wait::Clipboard.begin();
    if fmt == 0 {
        return None;
    }
    unsafe {
        let _clip = if batch.is_none() { Some(ReadBatch::open()?) } else { None };
        let handle = GetClipboardData(fmt);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let _lock = GlobalLockGuard(handle);
        let size = GlobalSize(handle);
        Some(std::slice::from_raw_parts(ptr, size).to_vec())
    }
}

// ---------------------------------------------------------------------------
// 写出：让 Excel/WPS 粘贴时也能拿到公式、数字格式和日期类型
// ---------------------------------------------------------------------------

#[inline]
fn write_u64_010(dst: &mut [u8; 10], mut v: usize) {
    for i in (0..10).rev() {
        dst[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
}

/// `CF_HTML` 头：Excel/WPS 都按这四个偏移切片段，偏移是**字节**数（UTF-8）。
/// 单缓冲一次性预分配构造，消除中间 `String` 与 `format!` 二次整块拷贝；
/// 末尾附加 NUL 字节防止外部 Win32 客户端按 C 字符串扫描越界，`EndHTML` 按规范不含 NUL。
#[cfg_attr(all(not(windows), not(test)), allow(dead_code))]
fn cf_html(fragment: &str) -> Vec<u8> {
    const HEAD_TPL: &[u8] = b"Version:1.0\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    const DOC_HEAD: &[u8] = b"<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\"></head><body>";
    const MARKER_S: &[u8] = b"<!--StartFragment-->";
    const MARKER_E: &[u8] = b"<!--EndFragment-->";
    const DOC_TAIL: &[u8] = b"</body></html>";

    let head_len = HEAD_TPL.len();
    let sf = head_len + DOC_HEAD.len() + MARKER_S.len();
    let ef = sf + fragment.len();
    let end = ef + MARKER_E.len() + DOC_TAIL.len();

    let mut out = Vec::with_capacity(end + 1);
    out.extend_from_slice(HEAD_TPL);
    write_u64_010((&mut out[23..33]).try_into().unwrap(), head_len);
    write_u64_010((&mut out[43..53]).try_into().unwrap(), end);
    write_u64_010((&mut out[69..79]).try_into().unwrap(), sf);
    write_u64_010((&mut out[93..103]).try_into().unwrap(), ef);
    out.extend_from_slice(DOC_HEAD);
    out.extend_from_slice(MARKER_S);
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(MARKER_E);
    out.extend_from_slice(DOC_TAIL);
    out.push(0);
    debug_assert_eq!(out.len(), end + 1, "CF_HTML 偏移算错");
    out
}
#[cfg(windows)]
fn alloc_global(bytes: &[u8]) -> *mut c_void {
    const GHND: u32 = 0x0002 | 0x0040; // GMEM_MOVEABLE | GMEM_ZEROINIT
    unsafe {
        let h = GlobalAlloc(GHND, bytes.len().max(1));
        if h.is_null() {
            return h;
        }
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            GlobalFree(h);
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        GlobalUnlock(h);
        h
    }
}

/// 一次写入三种格式：XML Spreadsheet（公式/类型/格式）、HTML（底色/合并）、纯文本。
///
/// Windows 直接走 Win32 三种格式同一时刻落到剪贴板上；非 Windows 平台通过 arboard
/// 将 HTML 表格与纯文本（TSV）原子写入系统剪贴板（如 macOS `NSPasteboard`）。
pub fn write_office_clipboard(xmlss: &str, html: &str, text: &str) -> bool {
    if cfg!(test) { return false; }
    write_office_clipboard_native(xmlss, html, text)
}

#[cfg(not(windows))]
#[cfg_attr(test, allow(dead_code))]
fn write_office_clipboard_native(_xmlss: &str, html: &str, text: &str) -> bool {
    #[cfg(test)]
    {
        let _ = (html, text);
        false
    }
    #[cfg(not(test))]
    {
        let ok = with_non_win_clipboard(|cb| {
            let res = if !html.is_empty() {
                cb.set_html(html, Some(text))
            } else {
                cb.set_text(text)
            };
            res.ok()
        })
        .is_some();
        if ok {
            record_internal_clipboard_seq();
        }
        ok
    }
}

#[cfg(windows)]
fn with_empty_clipboard(write: impl FnOnce() -> bool) -> bool {
    use windows_sys::Win32::UI::{Input::KeyboardAndMouse::GetActiveWindow, WindowsAndMessaging::*};
    // EmptyClipboard with a null opener leaves no owner for SetClipboardData.
    // Background copies (including private-desktop tests) use a message-only
    // window for the duration of the write.
    struct TemporaryWindow(*mut c_void);
    impl Drop for TemporaryWindow {
        fn drop(&mut self) {
            if !self.0.is_null() { unsafe { DestroyWindow(self.0); } }
        }
    }
    let mut temporary = TemporaryWindow(std::ptr::null_mut());
    let mut window = unsafe { GetActiveWindow() };
    if window.is_null() {
        window = unsafe { CreateWindowExW(0, wide("STATIC").as_ptr(), std::ptr::null(), 0,
            0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null()) };
        if window.is_null() { return false; }
        temporary.0 = window;
    }
    unsafe {
        // 别的进程/本进程的 arboard 实例可能正开着剪贴板：重试几次再放弃。
        let Some(_close) =
            open_clipboard_with_retry(window, CLIPBOARD_OPEN_ATTEMPTS, CLIPBOARD_OPEN_DELAY)
        else {
            if std::env::var("SC_CLIP_LOG").is_ok() {
                eprintln!("[clip] OpenClipboard 失败，错误 {}", std::io::Error::last_os_error());
            }
            return false;
        };
        EmptyClipboard() != 0 && write()
    }
}

#[cfg(windows)]
fn put_clipboard_format(fmt: u32, bytes: &[u8]) -> bool {
    let h = alloc_global(bytes);
    if h.is_null() {
        return false;
    }
    unsafe {
        if SetClipboardData(fmt, h).is_null() {
            GlobalFree(h);
            return false;
        }
    }
    true // 成功时系统接管 h。
}

/// 为资源管理器/Finder 复制一条文件引用。仅处理路径，不打开文件或查询共享盘。
pub(crate) fn copy_file_reference(path: &std::path::Path) -> bool {
    !cfg!(test) && copy_file_reference_native(path)
}

#[cfg(not(windows))]
#[cfg_attr(test, allow(dead_code))]
fn copy_file_reference_native(path: &std::path::Path) -> bool {
    #[cfg(test)]
    {
        let _ = path;
        false
    }
    #[cfg(not(test))]
    {
        let Some(raw) = path.to_str() else {
            return false;
        };
        if !path.is_absolute()
            || path.file_name().is_none()
            || raw.contains('\0')
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
        {
            return false;
        }
        with_non_win_clipboard(|cb| cb.set().file_list(&[path]).ok()).is_some()
    }
}

#[cfg(windows)]
fn file_drop_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    path.to_str()?;
    let clean = crate::recent::display_path(path);
    let path = std::path::Path::new(&clean);
    if !path.is_absolute() || path.file_name().is_none() || clean.encode_utf16().count() >= 32767 {
        return None;
    }
    // 拒绝设备路径、备用数据流和内嵌 NUL，防止一个记录被解释为多个文件。
    let parts = clean.split('\\').skip(if clean.starts_with(r"\\") { 2 } else { 1 });
    for part in parts {
        let base = part.split('.').next()?.trim_end().to_ascii_uppercase();
        if part.is_empty() || part.ends_with([' ', '.'])
            || part.chars().any(|ch| ch.is_control() || matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            || matches!(base.as_str(), "CON" | "NUL" | "PRN" | "AUX")
            || matches!(base.as_bytes(), [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9'])
        {
            return None;
        }
    }
    // DROPFILES 的五个 32 位字段依次为 pFiles、pt.x/y、fNC、fWide。
    let mut data = Vec::with_capacity(20 + (clean.len() + 2) * 2);
    for field in [20u32, 0, 0, 0, 1] {
        data.extend_from_slice(&field.to_le_bytes());
    }
    for unit in clean.encode_utf16().chain([0, 0]) {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    Some(data)
}

#[cfg(windows)]
fn copy_file_reference_native(path: &std::path::Path) -> bool {
    const CF_HDROP: u32 = 15;
    const DROPEFFECT_COPY: u32 = 1;
    let Some(bytes) = file_drop_bytes(path) else { return false };
    let effect = unsafe { RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()) };
    effect != 0 && with_empty_clipboard(|| {
        put_clipboard_format(effect, &DROPEFFECT_COPY.to_le_bytes())
            && put_clipboard_format(CF_HDROP, &bytes)
    })
}

#[cfg(all(windows, test))]
#[test]
fn file_reference_hdrop_encodes_one_absolute_path_and_copy_only() {
    use std::path::Path;
    use std::ptr::null;
    use windows_sys::Win32::System::StationsAndDesktops::*;

    const CHILD: &str = "CELLAN_PRIVATE_FILE_CLIPBOARD_TEST";
    const TEST: &str = "office_clipboard::file_reference_hdrop_encodes_one_absolute_path_and_copy_only";
    if std::env::var_os(CHILD).is_none() || !std::env::args().any(|arg| arg == TEST) {
        let _env = crate::test_env::TestEnv::new("file-clipboard");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    // 仅在独立子进程和私有窗口站中读写 Win32 剪贴板。
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    let name = wide(&format!("CellanFileClipTest{}", std::process::id()));
    unsafe {
        let station = CreateWindowStationW(name.as_ptr(), 0, MAXIMUM_ALLOWED, null());
        assert!(!station.is_null());
        assert_ne!(SetProcessWindowStation(station), 0);
        let desktop = CreateDesktopW(wide("Default").as_ptr(), null(), null(), 0, MAXIMUM_ALLOWED, null());
        assert!(!desktop.is_null());
        assert_ne!(SetThreadDesktop(desktop), 0);
    }
    let mut reader = arboard::Clipboard::new().unwrap();
    assert!(write_office_clipboard_native("<Workbook/>", "<table/>", "old text"));
    assert_eq!(reader.get_text().unwrap(), "old text");
    for (raw, expected) in [
        (r"\\?\C:\部门 1\📊 预算.xlsx", r"C:\部门 1\📊 预算.xlsx"),
        (r"\\?\UNC\server\share\报表.xls", r"\\server\share\报表.xls"),
        (r"\\server\share\年度 合计.xlsx", r"\\server\share\年度 合计.xlsx"),
    ] {
        let bytes = file_drop_bytes(Path::new(raw)).unwrap();
        assert_eq!(&bytes[0..4], &20u32.to_le_bytes());
        assert_eq!(&bytes[4..16], &[0; 12]);
        assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
        assert_eq!(bytes.len(), 20 + 2 * (expected.encode_utf16().count() + 2));
        assert!(bytes.ends_with(&[0; 4]));
        assert!(copy_file_reference_native(Path::new(raw)));
        assert_eq!(reader.get().file_list().unwrap(), [Path::new(expected).to_owned()]);
        assert!(reader.get_text().is_err());
        let effect = unsafe { RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()) };
        assert_eq!(&read_format_raw(effect).unwrap()[..4], &1u32.to_le_bytes());
    }
    for invalid in [
        "", r"report.xlsx", r"C:report.xlsx", r"C:\", r"\\server\share", r"\\.\pipe\name",
        r"C:\NUL.xlsx", r"C:\folder\", r"C:\..\book.xls", r"C:\*.xls", r"C:\book.xls:stream",
        "D:\\a.xls\0D:\\b.xls",
    ] {
        assert!(!copy_file_reference_native(Path::new(invalid)), "{invalid:?}");
    }
    assert_eq!(reader.get().file_list().unwrap(), [Path::new(r"\\server\share\年度 合计.xlsx").to_owned()]);
}

#[cfg(windows)]
fn write_office_clipboard_native(xmlss: &str, html: &str, text: &str) -> bool {
    let mut xmlss_bytes = xmlss.as_bytes().to_vec();
    xmlss_bytes.push(0);
    let mut text_utf16: Vec<u8> = Vec::with_capacity(text.len() * 2 + 2);
    for u in text.encode_utf16() {
        text_utf16.extend_from_slice(&u.to_le_bytes());
    }
    text_utf16.extend_from_slice(&[0, 0]);
    let has_formula = xmlss.contains("ss:Formula=");
    let include_html = !has_formula && !html.is_empty();
    let html_bytes = if include_html { cf_html(html) } else { Vec::new() };
    let include_text = true;

    const CF_UNICODETEXT: u32 = 13;
    with_empty_clipboard(|| unsafe {
        let mut ok = true;
        let xml_fmt = RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr());
        if xml_fmt != 0 {
            ok &= put_clipboard_format(xml_fmt, &xmlss_bytes);
        }
        let html_fmt = RegisterClipboardFormatW(wide("HTML Format").as_ptr());
        if include_html && html_fmt != 0 {
            ok &= put_clipboard_format(html_fmt, &html_bytes);
        }
        if include_text {
            ok &= put_clipboard_format(CF_UNICODETEXT, &text_utf16);
        }
        if ok {
            record_internal_clipboard_seq();
        }
        ok
    })
}

#[cfg(test)]
#[test]
fn xmlss_accounting_underlines_survive_dense_filtered_and_sparse_pastes() {
    use sheetcore::clipboard_xmlss::{parse, parse_sparse};
    use sheetcore::{Cell, Workbook, Value, style::CellStyle};
    let _env = crate::test_env::TestEnv::new("xmlss-accounting-underlines");
    let mut wb = Workbook::new_blank();
    let weights = [(false, false), (true, true), (true, false), (false, true)];
    for (col, &(double, accounting)) in weights.iter().enumerate() {
        let id = wb.styles.intern(CellStyle {
            underline: true, double_underline: double, accounting_underline: accounting,
            ..Default::default()
        });
        wb.sheets[0].set(0, col as u32, Cell { value: Value::Number(1.0), formula: None });
        wb.sheets[0].set_style(0, col as u32, id);
    }
    let rect = (0, 0, 0, 3);
    let ctx = eframe::egui::Context::default();
    for xml in [selection_xmlss(&wb, 0, rect), selection_xmlss_filtered(&wb, 0, rect, &[0])] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        assert!(app.paste_office_block(&convert_block(parse(&xml))));
        for (col, &(double, accounting)) in weights.iter().enumerate() {
            let s = app.wb.styles.get(app.wb.sheets[0].style_of(0, col as u32));
            assert_eq!((s.underline, s.double_underline, s.accounting_underline), (true, double, accounting));
        }
    }
    let xml = sparse_column_xmlss(&wb, 0, (0, 0, 1_048_575, 3)).unwrap();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    assert!(app.paste_sparse_xmlss(&parse_sparse(&xml).unwrap()));
    for (col, &(double, accounting)) in weights.iter().enumerate() {
        let s = app.wb.styles.get(app.wb.sheets[0].style_of(0, col as u32));
        assert_eq!((s.underline, s.double_underline, s.accounting_underline), (true, double, accounting));
    }
}

/// 把选区写成 XML Spreadsheet 文本（公式转 R1C1，日期写 DateTime 含毫秒精度，完整输出对齐/换行/四边独立边框/文本保前导零）。
pub fn selection_xmlss(wb: &sheetcore::Workbook, si: usize, rect: (u32, u32, u32, u32)) -> String {
    build_xmlss_rows(wb, si, rect, None, &|st| {
        format!(
            "{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{:?}|{}",
            st.font, st.size, st.bold, st.italic, sheetcore::clipboard_xmlss::underline_attribute(st), st.strikethrough,
            st.color, st.fill, st.halign, st.valign, st.wrap, st.border, st.format
        )
    })
}

/// 把筛选态可见行压紧写成稀疏 XML Spreadsheet 文本（保留公式、样式、数字格式与前导零）。
pub fn selection_xmlss_filtered(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    visible_rows: &[u32],
) -> String {
    build_xmlss_rows(wb, si, rect, Some(visible_rows), &|st| {
        format!(
            "{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{:?}|{}",
            st.font, st.size, st.bold, st.italic, sheetcore::clipboard_xmlss::underline_attribute(st), st.strikethrough,
            st.color, st.fill, st.halign, st.valign, st.wrap, st.border, st.format
        )
    })
}

pub(crate) use sheetcore::clipboard_xmlss::sparse_column_xmlss;

#[cfg(test)]
pub fn build_xmlss(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    style_key: &dyn Fn(&sheetcore::style::CellStyle) -> String,
) -> String {
    build_xmlss_rows(wb, si, rect, None, style_key)
}

pub fn build_xmlss_rows(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<&[u32]>,
    style_key: &dyn Fn(&sheetcore::style::CellStyle) -> String,
) -> String {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;
    let (r1, c1, r2, c2) = rect;
    let sh = wb.sheet(si);
    let mut ids: BTreeMap<(String, Option<u16>), usize> = BTreeMap::new();
    let mut style_xml = String::new();
    let mut style_ids: HashMap<u16, usize> = HashMap::new();
    let merges: Vec<_> = if visible_rows.is_some() {
        Vec::new()
    } else {
        sh.merges
            .iter()
            .copied()
            .filter(|&(a, b, c, d)| a >= r1 && b >= c1 && c <= r2 && d <= c2)
            .collect()
    };
    let mut merge_index = sheetcore::merges::MergeIndex::default();
    merge_index.refresh(&merges);

    let mut style_idx_of = |style: u16, ids: &mut BTreeMap<(String, Option<u16>), usize>| -> usize {
        if let Some(&idx) = style_ids.get(&style) {
            return idx;
        }
        let st = wb.styles.get(style);
        // Imported patterns can differ solely in StyleTable's parallel metadata.
        let patterned = st.fill_pattern.is_some() || wb.styles.pattern_of(style).is_some();
        let key = (style_key(st), patterned.then_some(style));
        let idx = if let Some(&i) = ids.get(&key) {
            i
        } else {
            let i = ids.len();
            ids.insert(key, i);
            let font = if st.font.is_empty() { "等线" } else { st.font.as_str() };
            let size = if st.size > 0.0 { st.size } else { 11.0 };
            let bold = if st.bold { " ss:Bold=\"1\"" } else { "" };
            let italic = if st.italic { " ss:Italic=\"1\"" } else { "" };
            let underline = sheetcore::clipboard_xmlss::underline_attribute(st);
            let strike = if st.strikethrough { " ss:StrikeThrough=\"1\"" } else { "" };
            let halign = match st.halign {
                1 => " ss:Horizontal=\"Left\"",
                2 => " ss:Horizontal=\"Center\"",
                3 => " ss:Horizontal=\"Right\"",
                _ => "",
            };
            let valign = match st.valign {
                1 => "Top",
                3 => "Bottom",
                _ => "Center",
            };
            let wrap = if st.wrap { " ss:WrapText=\"1\"" } else { "" };
            let c = st.color;
            let _ = write!(
                style_xml,
                "<Style ss:ID=\"sc{i}\"><Alignment{halign} ss:Vertical=\"{valign}\"{wrap}/>"
            );
            // 四边独立边框：CellStyle.border 顺序为 [Left, Right, Top, Bottom]
            if st.border.iter().any(|b| b.style != 0) {
                style_xml.push_str("<Borders>");
                for (pos_name, side) in [
                    ("Left", st.border[0]),
                    ("Right", st.border[1]),
                    ("Top", st.border[2]),
                    ("Bottom", st.border[3]),
                ] {
                    if side.style != 0 {
                        let (line_style, weight) =
                            sheetcore::clipboard_xmlss::xmlss_border_style(side.style);
                        let _ = write!(
                            style_xml,
                            "<Border ss:Position=\"{pos_name}\" ss:LineStyle=\"{line_style}\" ss:Weight=\"{weight}\" ss:Color=\"#{:02X}{:02X}{:02X}\"/>",
                            side.color[0], side.color[1], side.color[2]
                        );
                    }
                }
                style_xml.push_str("</Borders>");
            }
            style_xml.push_str("<Font ss:FontName=\"");
            xml_escape_into(&mut style_xml, font);
            let _ = write!(
                style_xml,
                "\" ss:Size=\"{size}\"{bold}{italic}{underline}{strike} ss:Color=\"#{:02X}{:02X}{:02X}\"/>",
                c[0], c[1], c[2]
            );
            sheetcore::clipboard_xmlss::write_interior(&mut style_xml, &wb.styles, style);
            if !st.format.trim().is_empty() {
                style_xml.push_str("<NumberFormat ss:Format=\"");
                xml_escape_into(&mut style_xml, &st.format);
                style_xml.push_str("\"/>");
            }
            style_xml.push_str("</Style>");
            i
        };
        style_ids.insert(style, idx);
        idx
    };

    // Only formats that show a day are written as DateTime. Times and durations stay numbers,
    // because a day would move them by 1,462 days between the 1900 and the 1904 date system.
    let mut date_style_cache: HashMap<u16, bool> = HashMap::new();
    let mut is_date_style = |style: u16| -> bool {
        *date_style_cache.entry(style).or_insert_with(|| {
            sheetcore::style::is_calendar_format(&wb.styles.get(style).format)
        })
    };

    let mut col_style_map: HashMap<u32, u16> = HashMap::new();
    for sp in sh.col_styles.spans_in_range(c1, c2) {
        if sp.style_id != 0 {
            for c in sp.start..=sp.end {
                col_style_map.insert(c, sp.style_id);
            }
        }
    }
    let mut col_xml = String::new();
    if !col_style_map.is_empty() {
        let mut styled_cols: Vec<(u32, u16)> = col_style_map.iter().map(|(&c, &s)| (c, s)).collect();
        styled_cols.sort_unstable_by_key(|&(c, _)| c);
        for (c, sid) in styled_cols {
            let sid_idx = style_idx_of(sid, &mut ids);
            let _ = write!(
                col_xml,
                "<Column ss:Index=\"{}\" ss:StyleID=\"sc{sid_idx}\"/>",
                c - c1 + 1
            );
        }
    }
    let wide_cols = (c2 - c1) >= 64;
    let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
    let mut sparse_row_cols: Option<HashMap<u32, Vec<u32>>> = if wide_cols {
        Some(HashMap::new())
    } else {
        None
    };
    let mut styled_empty_row_runs: Vec<(u32, u32, usize)> = Vec::new();
    let sparse_active_rows: Option<BTreeSet<u32>> = if area > 8_192 || wide_cols {
        let mut set = BTreeSet::new();
        for (key, _) in sh.iter_rect_views(rect) {
            set.insert(key.row);
            if let Some(rc) = sparse_row_cols.as_mut() {
                rc.entry(key.row).or_default().push(key.col);
            }
        }
        for (key, sid) in sh.styles.iter_rect(rect) {
            // Also retain explicit `sid == 0` overrides inside styled columns/rows so clearing an
            // inherited style on a specific cell round-trips as `Default`.
            if sid != 0
                || col_style_map.contains_key(&key.col)
                || sh.row_styles.contains_key(&key.row)
            {
                set.insert(key.row);
                if let Some(rc) = sparse_row_cols.as_mut() {
                    rc.entry(key.row).or_default().push(key.col);
                }
            }
        }
        for &(a, b, _, _) in &merges {
            set.insert(a);
            if let Some(rc) = sparse_row_cols.as_mut() {
                rc.entry(a).or_default().push(b);
            }
        }
        // Iterate compressed `AxisStyles` spans intersected with `r1..=r2` rather than expanding
        // million-row spans one key at a time into `BTreeSet`.
        if let Some(rows) = visible_rows {
            if sh.row_styles.intersects_range(r1, r2) {
                for &r in rows {
                    if r >= r1 && r <= r2 && sh.row_styles.get(&r).copied().unwrap_or(0) != 0 {
                        set.insert(r);
                    }
                }
            }
        } else {
            for sp in sh.row_styles.spans_in_range(r1, r2) {
                if sp.style_id == 0 {
                    continue;
                }
                let mut cur = sp.start;
                let mut sid_idx: Option<usize> = None;
                for &occ_r in set.range(sp.start..=sp.end) {
                    if cur < occ_r {
                        let resolved = *sid_idx.get_or_insert_with(|| style_idx_of(sp.style_id, &mut ids));
                        styled_empty_row_runs.push((cur, occ_r - 1, resolved));
                    }
                    cur = occ_r.saturating_add(1);
                    if cur > sp.end {
                        break;
                    }
                }
                if cur <= sp.end {
                    let resolved = *sid_idx.get_or_insert_with(|| style_idx_of(sp.style_id, &mut ids));
                    styled_empty_row_runs.push((cur, sp.end, resolved));
                }
            }
        }
        if let Some(rc) = sparse_row_cols.as_mut() {
            for cols_v in rc.values_mut() {
                cols_v.sort_unstable();
                cols_v.dedup();
            }
        }
        Some(set)
    } else {
        None
    };

    let est_rows = match (&visible_rows, &sparse_active_rows) {
        (Some(v), _) => v.len(),
        (None, Some(s)) => s.len().saturating_add(styled_empty_row_runs.len()),
        (None, None) => (r2 - r1 + 1) as usize,
    };
    let mut body = String::with_capacity(est_rows.saturating_mul(64).clamp(1024, 8 * 1024 * 1024));
    let mut expected_out_row: usize = 0;

    fn write_styled_empty_row_run(
        body: &mut String,
        expected_out_row: &mut usize,
        r1: u32,
        run_lo: u32,
        run_hi: u32,
        sid_idx: usize,
    ) {
        use std::fmt::Write as _;
        let out_row = (run_lo - r1) as usize;
        let span = run_hi - run_lo;
        body.push_str("<Row");
        if out_row != *expected_out_row {
            let _ = write!(body, " ss:Index=\"{}\"", out_row + 1);
        }
        if span > 0 {
            let _ = write!(body, " ss:Span=\"{span}\"");
        }
        let _ = write!(body, " ss:StyleID=\"sc{sid_idx}\"/>");
        *expected_out_row = (run_hi - r1) as usize + 1;
    }

    let is_sparse_mode = sparse_active_rows.is_some();
    let mut emit_one_row = |out_row: usize, r: u32, body: &mut String, expected_out_row: &mut usize| {
        if let Some(ref active) = sparse_active_rows {
            if !active.contains(&r) {
                return;
            }
        }
        let mut row_started = false;
        let mut expected_col = c1;
        let row_sid = sh.row_styles.get(&r).copied().unwrap_or(0);
        let has_row_style = row_sid != 0;
        let row_sid_idx = has_row_style.then(|| style_idx_of(row_sid, &mut ids));
        let row_sparse_cols = sparse_row_cols.as_ref().and_then(|m| m.get(&r));
        let mut emit_col = |c: u32| {
            let merge = merge_index.at(r, c);
            if merge.is_some_and(|(a, b, _, _)| (r, c) != (a, b)) {
                return;
            }
            let view_opt = sh.get_view(r, c);
            let col_sid = col_style_map.get(&c).copied().unwrap_or(0);
            let explicit_sid = sh.explicit_style_of(r, c);
            let style = sh.style_of(r, c);
            let formula_opt = (!wb.is_formula_hidden(si, r, c))
                .then(|| view_opt.as_ref().and_then(|v| v.formula()))
                .flatten();
            let val_cow = view_opt.as_ref().map(|v| v.value());
            let has_formula = formula_opt.is_some();
            let has_value = val_cow
                .as_deref()
                .is_some_and(|v| !matches!(v, sheetcore::Value::Empty));
            // Blank cells that purely inherit their `<Column ss:StyleID="..."/>` (or sparse `<Row ss:StyleID="..."/>`)
            // default need no per-row `<Cell/>` emission; explicit overrides (including `Some(0)` clearing
            // an inherited style back to Default) are still emitted.
            let inherits_col_only = if is_sparse_mode && wide_cols && has_row_style {
                style == row_sid && explicit_sid.is_none()
            } else {
                style == col_sid && explicit_sid.is_none() && !has_row_style
            };
            if !has_formula && !has_value && merge.is_none() && inherits_col_only {
                return;
            }
            if !row_started {
                body.push_str("<Row");
                if out_row != *expected_out_row {
                    let _ = write!(body, " ss:Index=\"{}\"", out_row + 1);
                }
                if let Some(ridx) = row_sid_idx {
                    let _ = write!(body, " ss:StyleID=\"sc{ridx}\"");
                }
                body.push('>');
                row_started = true;
            }
            body.push_str("<Cell");
            if c != expected_col {
                let _ = write!(body, " ss:Index=\"{}\"", c - c1 + 1);
            }
            if style == 0 && (col_sid != 0 || has_row_style) {
                body.push_str(" ss:StyleID=\"Default\"");
            } else {
                let sid_idx = style_idx_of(style, &mut ids);
                let _ = write!(body, " ss:StyleID=\"sc{sid_idx}\"");
            }
            let mut span_cols = 1u32;
            if let Some((a, b, cc, dd)) = merge {
                if dd > b {
                    let across = dd - b;
                    span_cols = across + 1;
                    let _ = write!(body, " ss:MergeAcross=\"{across}\"");
                }
                if cc > a {
                    let _ = write!(body, " ss:MergeDown=\"{}\"", cc - a);
                }
            }
            expected_col = c + span_cols;

            if let Some(f) = formula_opt {
                let prepared = sheetcore::clipboard_xmlss::prepare_formula_for_xmlss(wb, f);
                let r1c1 = sheetcore::clipboard_xmlss::a1_to_r1c1(prepared.as_ref(), r, c);
                body.push_str(" ss:Formula=\"");
                xml_escape_into(body, &r1c1);
                body.push('"');
            }

            match val_cow.as_deref() {
                None | Some(sheetcore::Value::Empty) => {
                    body.push_str("/>");
                }
                Some(sheetcore::Value::Text(t)) if t.is_empty() => {
                    body.push_str("/>");
                }
                Some(sheetcore::Value::Text(t)) => {
                    body.push_str("><Data ss:Type=\"String\">");
                    xml_escape_into(body, t);
                    body.push_str("</Data></Cell>");
                }
                Some(sheetcore::Value::Number(n)) => {
                    if !n.is_finite() {
                        body.push_str("><Data ss:Type=\"Error\">#NUM!</Data></Cell>");
                    } else {
                        let push_num = |b: &mut String, val: f64| {
                            b.push_str("><Data ss:Type=\"Number\">");
                            let val = if val == 0.0 { 0.0 } else { val };
                            let iv = val as i64;
                            if (iv as f64) == val && iv.unsigned_abs() < 10_000_000_000_000_000 {
                                let _ = std::fmt::Write::write_fmt(b, format_args!("{iv}"));
                            } else {
                                // SAFETY: `serde_json::to_writer` appends valid ASCII decimal bytes for finite f64.
                                let _ = serde_json::to_writer(unsafe { b.as_mut_vec() }, &val);
                            }
                            b.push_str("</Data></Cell>");
                        };
                        if is_date_style(style) {
                            if let Some(iso) = sheetcore::clipboard_xmlss::serial_to_iso(wb.date_system, *n) {
                                let _ = write!(
                                    body,
                                    "><Data ss:Type=\"DateTime\">{iso}</Data></Cell>"
                                );
                            } else {
                                push_num(body, *n);
                            }
                        } else {
                            push_num(body, *n);
                        }
                    }
                }
                Some(sheetcore::Value::Bool(b)) => {
                    body.push_str(if *b {
                        "><Data ss:Type=\"Boolean\">1</Data></Cell>"
                    } else {
                        "><Data ss:Type=\"Boolean\">0</Data></Cell>"
                    });
                }
                Some(sheetcore::Value::Error(e)) => {
                    body.push_str("><Data ss:Type=\"Error\">");
                    xml_escape_into(body, e.text());
                    body.push_str("</Data></Cell>");
                }
            }
        };
        if let Some(cols_v) = row_sparse_cols {
            for &c in cols_v {
                emit_col(c);
            }
        } else if !wide_cols {
            for c in c1..=c2 {
                emit_col(c);
            }
        }
        if row_started {
            body.push_str("</Row>");
            *expected_out_row = out_row + 1;
        } else if let Some(ridx) = row_sid_idx {
            body.push_str("<Row");
            if out_row != *expected_out_row {
                let _ = write!(body, " ss:Index=\"{}\"", out_row + 1);
            }
            let _ = write!(body, " ss:StyleID=\"sc{ridx}\"/>");
            *expected_out_row = out_row + 1;
        }
    };

    let out_row_count = if let Some(rows) = visible_rows {
        for (out_row, &r) in rows.iter().enumerate() {
            emit_one_row(out_row, r, &mut body, &mut expected_out_row);
        }
        rows.len()
    } else if let Some(ref active) = sparse_active_rows {
        let mut run_idx = 0usize;
        for &r in active {
            while run_idx < styled_empty_row_runs.len() && styled_empty_row_runs[run_idx].0 < r {
                let (lo, hi, sid_idx) = styled_empty_row_runs[run_idx];
                write_styled_empty_row_run(&mut body, &mut expected_out_row, r1, lo, hi, sid_idx);
                run_idx += 1;
            }
            emit_one_row((r - r1) as usize, r, &mut body, &mut expected_out_row);
        }
        while run_idx < styled_empty_row_runs.len() {
            let (lo, hi, sid_idx) = styled_empty_row_runs[run_idx];
            write_styled_empty_row_run(&mut body, &mut expected_out_row, r1, lo, hi, sid_idx);
            run_idx += 1;
        }
        (r2 - r1 + 1) as usize
    } else {
        for r in r1..=r2 {
            emit_one_row((r - r1) as usize, r, &mut body, &mut expected_out_row);
        }
        (r2 - r1 + 1) as usize
    };

    let cols = c2 - c1 + 1;
    let rows = out_row_count;
    let mut out = String::with_capacity(512 + style_xml.len() + col_xml.len() + body.len());
    out.push_str(
        "<?xml version=\"1.0\"?>\n\
<?mso-application progid=\"Excel.Sheet\"?>\n\
<Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\"\n\
 xmlns:o=\"urn:schemas-microsoft-com:office:office\"\n\
 xmlns:x=\"urn:schemas-microsoft-com:office:excel\"\n\
 xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\"\n\
 xmlns:html=\"http://www.w3.org/TR/REC-html40\">\n",
    );
    if wb.date_system.is_1904() {
        out.push_str(
            "<ExcelWorkbook xmlns=\"urn:schemas-microsoft-com:office:excel\"><Date1904/></ExcelWorkbook>\n",
        );
    }
    out.push_str(
        "<Styles><Style ss:ID=\"Default\" ss:Name=\"Normal\"><Alignment ss:Vertical=\"Center\"/><Borders/><Font ss:FontName=\"等线\" ss:Size=\"11\"/><Interior/><NumberFormat/><Protection/></Style>",
    );
    out.push_str(&style_xml);
    out.push_str("</Styles>\n<Worksheet ss:Name=\"");
    xml_escape_into(&mut out, &sh.name);
    let _ = write!(
        out,
        "\"><Table ss:ExpandedColumnCount=\"{cols}\" ss:ExpandedRowCount=\"{rows}\">"
    );
    out.push_str(&col_xml);
    out.push_str(&body);
    out.push_str("</Table></Worksheet>\n</Workbook>");
    out
}

fn xml_escape_into(out: &mut String, s: &str) {
    sheetcore::clipboard_xmlss::escape_xmlss_into(out, s);
}

#[allow(dead_code)]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    xml_escape_into(&mut out, s);
    out
}

#[cfg(test)]
mod audit_regression_tests {
    use super::*;

    #[test]
    fn html_utf8_unclosed_tag_and_non_ascii_hex_color_never_panic() {
        let block = parse_html("<table><tr><td style=\"color:#中文颜色;border:1px solid #红绿蓝\">值</td><td 中文");
        assert_eq!(block.rows.len(), 1);
        assert_eq!(block.rows[0].len(), 1);
        assert_eq!(block.rows[0][0].text, "值");
        assert_eq!(block.rows[0][0].color, None);
    }

    #[test]
    fn html_th_td_mismatch_and_omitted_close_tags_parse_linearly() {
        let block = parse_html("<table><tr><th>头1</td><td>值1</th></tr><tr><td>A<td>B<td>C</table>");
        assert_eq!(block.rows.len(), 2);
        assert_eq!(block.rows[0].len(), 2);
        assert_eq!(block.rows[0][0].text, "头1");
        assert_eq!(block.rows[0][1].text, "值1");
        assert_eq!(block.rows[1].len(), 3);
        assert_eq!(block.rows[1][0].text, "A");
        assert_eq!(block.rows[1][1].text, "B");
        assert_eq!(block.rows[1][2].text, "C");

        // Many cells with omitted </td> must complete in linear time (previously O(n^2))
        let mut many = String::from("<table><tr>");
        for i in 0..4000 {
            many.push_str(&format!("<td>{i}"));
        }
        many.push_str("</tr></table>");
        let t0 = std::time::Instant::now();
        let big = parse_html(&many);
        assert!(t0.elapsed().as_millis() < 500, "omitted close tags took {:?}", t0.elapsed());
        assert_eq!(big.rows.len(), 1);
        assert_eq!(big.rows[0].len(), 4000);
    }

    #[test]
    fn issue_11_parse_html_checked_rejects_cell_count_and_byte_overflow_without_silent_truncation() {
        // 1) 刚好 200,000 格允许通过（4000 行 x 50 列）
        let row50: String = "<tr>".to_string() + &"<td>1</td>".repeat(50) + "</tr>";
        let mut exact = String::with_capacity(row50.len() * 4000 + 32);
        exact.push_str("<table>");
        for _ in 0..4000 {
            exact.push_str(&row50);
        }
        exact.push_str("</table>");
        let ok = parse_html_checked(&exact).expect("exactly MAX_HTML_CELLS must succeed");
        assert_eq!(ok.rows.len(), 4000);
        assert_eq!(ok.rows[0].len(), 50);
        assert_eq!(ok.rows[3999].len(), 50);

        // 2) 200,001 格（第 4001 行第 1 格 / 或跨行中途越界）必须明确报错，绝不静默截断
        let mut over_one = String::with_capacity(exact.len() + 32);
        over_one.push_str(&exact[..exact.len() - "</table>".len()]);
        over_one.push_str("<tr><td>extra</td></tr></table>");
        assert_eq!(
            parse_html_checked(&over_one).unwrap_err(),
            HtmlLimitKind::CellCount {
                limit: MAX_HTML_CELLS
            }
        );
        // parse_html 兼容入口也不得返回被静默截断的残表
        assert!(parse_html(&over_one).is_empty());

        // 3) 5000 行 x 50 列（250,000 格，报告复现用例）必须返回 CellCount 超限错误
        let mut five_k = String::with_capacity(row50.len() * 5000 + 32);
        five_k.push_str("<table>");
        for _ in 0..5000 {
            five_k.push_str(&row50);
        }
        five_k.push_str("</table>");
        assert_eq!(
            parse_html_checked(&five_k).unwrap_err(),
            HtmlLimitKind::CellCount {
                limit: MAX_HTML_CELLS
            }
        );

        // 4) 超过 32 MiB 输入字节上限必须返回 InputBytes 超限错误
        let mut oversized = String::with_capacity(MAX_HTML_INPUT_BYTES + 64);
        oversized.push_str("<table><tr><td>");
        oversized.push_str(&"a".repeat(MAX_HTML_INPUT_BYTES));
        oversized.push_str("</td></tr></table>");
        let actual_len = oversized.len();
        assert_eq!(
            parse_html_checked(&oversized).unwrap_err(),
            HtmlLimitKind::InputBytes {
                actual: actual_len,
                limit: MAX_HTML_INPUT_BYTES
            }
        );
        assert!(parse_html(&oversized).is_empty());
    }

    #[test]
    fn perf_4b_xmlss_col_styles_preserves_sparse_fast_path_and_roundtrips_overrides() {
        let _env = crate::test_env::TestEnv::new("xmlss-col-styles-sparse");
        let mut src_wb = sheetcore::Workbook::new_blank();
        let yellow_bold = src_wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([255, 242, 204]),
            ..Default::default()
        });
        let blue_italic = src_wb.styles.intern(sheetcore::style::CellStyle {
            italic: true,
            fill: Some([217, 225, 242]),
            ..Default::default()
        });
        let italic_no_fill = src_wb.styles.intern(sheetcore::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        {
            let sh = &mut src_wb.sheets[0];
            sh.set_col_style(1, yellow_bold);
            sh.set_col_style(3, blue_italic);
            sh.set(0, 1, sheetcore::Cell { value: sheetcore::Value::Text("Header".into()), formula: None });
            // Explicit Default (style 0) override on both non-empty and blank cells inside styled col 1.
            sh.set(25_000, 1, sheetcore::Cell { value: sheetcore::Value::Text("DefaultOverride".into()), formula: None });
            sh.set_style(25_000, 1, 0);
            sh.set_style(25_001, 1, 0);
            // Explicit style with NO fill inside styled col 1.
            sh.set(49_999, 1, sheetcore::Cell { value: sheetcore::Value::Number(42.0), formula: None });
            sh.set_style(49_999, 1, italic_no_fill);
            sh.set(10_000, 3, sheetcore::Cell { value: sheetcore::Value::Text("ColD".into()), formula: None });
        }

        let xml = selection_xmlss(&src_wb, 0, (0, 0, 49_999, 4));
        assert!(xml.contains("<Column ss:Index=\"2\""), "must emit <Column> for styled col 1: {xml}");
        assert!(xml.contains("<Column ss:Index=\"4\""), "must emit <Column> for styled col 3: {xml}");
        let row_tags = xml.matches("<Row").count();
        assert!(
            row_tags <= 10,
            "sparse fast path must remain active with col_styles; got {row_tags} <Row> tags (len={})",
            xml.len()
        );
        assert!(xml.len() < 16_384, "sparse XMLSS must stay compact, len={}", xml.len());

        let sparse = sheetcore::clipboard_xmlss::parse_sparse(&xml).expect("parse sparse XMLSS");
        assert_eq!(sparse.rows, 50_000);
        assert_eq!(sparse.cols, 5);
        assert_eq!(sparse.col_styles.len(), 2);
        assert!(sparse.cells.len() <= 10, "sparse cells len={}", sparse.cells.len());

        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.sel = (1, 1); // B2
        app.sel_end = app.sel;
        assert!(app.paste_sparse_xmlss(&sparse), "status={}", app.status);

        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(1, 2), sheetcore::Value::Text("Header".into()));
            let st_header = app.wb.styles.get(sh.style_of(1, 2));
            assert!(st_header.bold && st_header.fill == Some([255, 242, 204]));

            // Empty middle row inside pasted rect inherits <Column> style.
            let st_mid = app.wb.styles.get(sh.style_of(12_345, 2));
            assert!(st_mid.bold && st_mid.fill == Some([255, 242, 204]));

            // Explicit Default overrides must clear fill/bold on both text and blank cells.
            assert_eq!(sh.value(25_001, 2), sheetcore::Value::Text("DefaultOverride".into()));
            let st_def_txt = app.wb.styles.get(sh.style_of(25_001, 2));
            assert!(!st_def_txt.bold && st_def_txt.fill.is_none());
            let st_def_blank = app.wb.styles.get(sh.style_of(25_002, 2));
            assert!(!st_def_blank.bold && st_def_blank.fill.is_none());

            // Explicit italic-no-fill override must NOT inherit col 1's yellow fill.
            assert_eq!(sh.value(50_000, 2), sheetcore::Value::Number(42.0));
            let st_italic = app.wb.styles.get(sh.style_of(50_000, 2));
            assert!(st_italic.italic && !st_italic.bold && st_italic.fill.is_none());

            // Unstyled col and rows outside pasted rect stay unstyled.
            assert_eq!(sh.style_of(12_345, 1), 0);
            assert_eq!(sh.style_of(50_001, 2), 0);

            // Second styled column propagates cleanly.
            assert_eq!(sh.value(10_001, 4), sheetcore::Value::Text("ColD".into()));
            let st_col4 = app.wb.styles.get(sh.style_of(20_000, 4));
            assert!(st_col4.italic && st_col4.fill == Some([217, 225, 242]));
        }

        // Undo restores all cells & styles cleanly.
        app.do_undo(false);
        assert!(app.wb.sheet(0).get(1, 2).is_none());
        assert_eq!(app.wb.sheet(0).style_of(12_345, 2), 0);
        assert_eq!(app.wb.sheet(0).style_of(20_000, 4), 0);

        // Full-column XMLSS with col_styles pastes directly into target col_styles and undoes cleanly.
        let full_xml = sparse_column_xmlss(&src_wb, 0, (0, 0, 1_048_575, 2)).expect("full col xmlss");
        let full_sparse = sheetcore::clipboard_xmlss::parse_sparse(&full_xml).expect("parse full col");
        assert!(full_sparse.full_columns);
        app.sel = (0, 5); // F1
        app.sel_end = app.sel;
        assert!(app.paste_sparse_xmlss(&full_sparse), "status={}", app.status);
        {
            let sh = app.wb.sheet(0);
            let st_deep = app.wb.styles.get(sh.style_of(900_000, 6));
            assert!(st_deep.bold && st_deep.fill == Some([255, 242, 204]));
            let st_override = app.wb.styles.get(sh.style_of(25_000, 6));
            assert!(!st_override.bold && st_override.fill.is_none());
        }
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).style_of(900_000, 6), 0);
    }

    #[test]
    fn perf_4c_parse_raw_html_checked_rejects_oversized_bytes_before_utf8_decode() {
        let prefix = b"Version:0.9\r\n<!--StartFragment--><table><tr><td>";
        let suffix = b"</td></tr></table><!--EndFragment-->";
        let payload_len = MAX_HTML_INPUT_BYTES + 128;
        let mut raw = Vec::with_capacity(prefix.len() + payload_len + suffix.len());
        raw.extend_from_slice(prefix);
        // Invalid UTF-8 bytes verify we reject BEFORE String::from_utf8_lossy runs.
        raw.resize(prefix.len() + payload_len, 0xFF);
        raw.extend_from_slice(suffix);

        let t0 = std::time::Instant::now();
        let res = parse_raw_html_checked(&raw);
        let elapsed = t0.elapsed();
        assert!(
            matches!(
                res,
                Some(Err(HtmlLimitKind::InputBytes { limit, .. })) if limit == MAX_HTML_INPUT_BYTES
            ),
            "expected InputBytes rejection, got {res:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "early byte rejection should avoid decoding >32 MiB invalid UTF-8, took {elapsed:?}"
        );
    }

    #[test]
    fn h4_cf_html_appends_nul_preserving_end_html_and_alloc_global_zero_initializes() {
        let frag = "<table><tr><td>中文123</td></tr></table>";
        let bytes = cf_html(frag);
        assert_eq!(bytes.last(), Some(&0), "CF_HTML buffer must end with NUL");
        let without_nul = &bytes[..bytes.len() - 1];
        assert!(
            !without_nul.contains(&0),
            "CF_HTML payload before trailing NUL must not contain interior NULs"
        );
        let text = std::str::from_utf8(without_nul).expect("valid UTF-8");
        let parse_hdr = |key: &str| -> usize {
            let pos = text.find(key).expect(key);
            text[pos + key.len()..pos + key.len() + 10].parse().unwrap()
        };
        let start_html = parse_hdr("StartHTML:");
        let end_html = parse_hdr("EndHTML:");
        let start_frag = parse_hdr("StartFragment:");
        let end_frag = parse_hdr("EndFragment:");
        assert_eq!(end_html, without_nul.len(), "EndHTML must exclude trailing NUL per spec");
        assert!(text[start_html..end_html].starts_with("<html>"));
        assert!(text[start_html..end_html].ends_with("</body></html>"));
        assert_eq!(&text[start_frag..end_frag], frag);

        #[cfg(windows)]
        unsafe {
            // Empty slice allocates 1 zero-initialized byte via GHND (GMEM_MOVEABLE | GMEM_ZEROINIT).
            let h_empty = alloc_global(&[]);
            assert!(!h_empty.is_null());
            let sz_empty = GlobalSize(h_empty);
            assert!(sz_empty >= 1);
            let ptr_empty = GlobalLock(h_empty) as *const u8;
            assert!(!ptr_empty.is_null());
            assert_eq!(*ptr_empty, 0, "empty alloc_global byte must be zero-initialized");
            GlobalUnlock(h_empty);
            GlobalFree(h_empty);

            // Non-empty slice has all trailing allocator slack bytes zeroed.
            let h = alloc_global(b"abc");
            assert!(!h.is_null());
            let sz = GlobalSize(h);
            assert!(sz >= 3);
            let ptr = GlobalLock(h) as *const u8;
            assert!(!ptr.is_null());
            let mem = std::slice::from_raw_parts(ptr, sz);
            assert_eq!(&mem[..3], b"abc");
            assert!(
                mem[3..].iter().all(|&b| b == 0),
                "trailing heap slack after alloc_global must be zero-initialized"
            );
            GlobalUnlock(h);
            GlobalFree(h);
        }
    }

    #[test]
    fn h5_cf_html_preserves_head_styles_and_parses_classes_after_decimals() {
        let cf = concat!(
            "Version:1.0\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000620\r\n",
            "StartFragment:0000000460\r\n",
            "EndFragment:0000000590\r\n",
            "<html><head><style type=\"text/css\">\r\n",
            "<!--table { mso-displayed-decimal-separator:\"\\.\"; }\r\n",
            "@page { margin:.75in .7in; }\r\n",
            "td { font-size:11.0pt; border-width:0.5pt; /* .fake { color:#00FF00; } */ }\r\n",
            "table\u{3000}.xl65 { font-weight:700; mso-number-format:\"yyyy-mm-dd\"; background-color:#FFFF00; }\r\n",
            "td\u{00A0}.xl66, .xl67 { color:#FF0000; font-style:italic; }\r\n",
            "-->\r\n",
            "</style></head><body><table><tr><td>OUTSIDE</td></tr></table>",
            "<!--StartFragment--><table>",
            "<tr><td class=\"xl65\" x:num=\"45292\">2024-01-01</td>",
            "<td class=\"xl66\">甲</td><td class=\"xl67\">乙</td></tr>",
            "</table><!--EndFragment--></body></html>\0"
        );

        // 1) Direct parse_raw_html_checked on full CF_HTML payload
        let blk = parse_raw_html_checked(cf.as_bytes())
            .expect("should parse")
            .expect("should not hit limit");
        assert_eq!(blk.rows.len(), 1, "only fragment table should be parsed, not header table");
        assert_eq!(blk.rows[0].len(), 3);
        let c0 = &blk.rows[0][0];
        assert_eq!(c0.text, "2024-01-01");
        assert!(c0.bold, ".xl65 bold must not be swallowed by td {{ font-size:11.0pt; }}");
        assert_eq!(c0.num_format, "yyyy-mm-dd");
        assert_eq!(c0.fill, Some([255, 255, 0]));
        assert_eq!(c0.raw.as_deref(), Some("45292"));
        assert_eq!(blk.rows[0][1].color, Some([255, 0, 0]));
        assert!(blk.rows[0][1].italic);
        assert_eq!(blk.rows[0][2].color, Some([255, 0, 0]));
        assert!(blk.rows[0][2].italic);

        // 2) Packaged Win32 read_html_format_checked buffer preserves <head><style> and keeps
        // extract_html_fragment_bytes() scoped strictly to the fragment.
        let packaged = package_cf_html_for_parse(cf.trim_end_matches('\0').as_bytes(), MAX_HTML_INPUT_BYTES)
            .expect("package_cf_html_for_parse");
        let frag_only = extract_html_fragment_bytes(&packaged);
        assert!(!frag_only.windows(b"<style".len()).any(|w| w == b"<style"));
        assert!(!frag_only.windows(b"OUTSIDE".len()).any(|w| w == b"OUTSIDE"));
        let blk2 = parse_raw_html_checked(&packaged)
            .expect("should parse packaged")
            .expect("no limit");
        assert_eq!(blk2.rows.len(), 1);
        assert!(blk2.rows[0][0].bold);
        assert_eq!(blk2.rows[0][0].num_format, "yyyy-mm-dd");
        assert_eq!(blk2.rows[0][1].color, Some([255, 0, 0]));
        assert_eq!(blk2.rows[0][2].color, Some([255, 0, 0]));
    }

    #[test]
    fn h12_build_xmlss_rows_escapes_controls_whitespace_and_strips_illegal_xml_chars() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].name = "S1\0\u{FFFE}\u{FFFF}\x01".into();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("a\tb\nc\rd\0\x01\u{FFFE}\u{FFFF}".into()),
                formula: Some("=\"x\ny\tz\"\0".into()),
            },
        );
        let xml = selection_xmlss(&wb, 0, (0, 0, 0, 0));
        assert!(!xml.contains('\0'), "XMLSS must never contain raw NUL: {xml}");
        assert!(!xml.contains("&#0;"), "XMLSS must never emit illegal &#0;: {xml}");
        assert!(!xml.contains('\u{FFFE}') && !xml.contains('\u{FFFF}'));
        assert!(!xml.contains('\x01'), "XMLSS must strip illegal C0 controls: {xml}");
        assert!(
            xml.contains("a&#9;b&#10;c&#13;d"),
            "tab/LF/CR must be entity-escaped so XML attribute/text normalization preserves them: {xml}"
        );
        assert!(
            xml.contains("ss:Formula=\"=&quot;x&#10;y&#9;z&quot;\""),
            "multiline/tab formula literals must preserve whitespace via entities: {xml}"
        );
        let parsed = sheetcore::clipboard_xmlss::parse_sparse(&xml)
            .expect("escaped XMLSS must parse cleanly");
        assert_eq!(parsed.cells[0].text, "a\tb\nc\rd");
        assert_eq!(parsed.cells[0].r1c1_formula.as_deref(), Some("=\"x\ny\tz\""));
    }

    #[test]
    fn m5_retry_open_loop_retries_with_exact_attempt_and_wait_counts() {
        let mut tries = 0u32;
        let mut waits = 0u32;
        assert!(retry_open_loop(
            8,
            |_| {
                tries += 1;
                true
            },
            || waits += 1
        ));
        assert_eq!((tries, waits), (1, 0));

        let (mut tries, mut waits) = (0u32, 0u32);
        assert!(retry_open_loop(
            8,
            |attempt| {
                tries += 1;
                attempt == 3
            },
            || waits += 1
        ));
        assert_eq!((tries, waits), (4, 3));

        let (mut tries, mut waits) = (0u32, 0u32);
        assert!(!retry_open_loop(
            8,
            |_| {
                tries += 1;
                false
            },
            || waits += 1
        ));
        assert_eq!((tries, waits), (8, 7));

        let (mut tries, mut waits) = (0u32, 0u32);
        assert!(!retry_open_loop(
            0,
            |_| {
                tries += 1;
                false
            },
            || waits += 1
        ));
        assert_eq!((tries, waits), (1, 0));
    }

    #[test]
    fn m16_build_xmlss_rows_maps_all_border_styles_via_core_truth_source() {
        let mut wb = sheetcore::Workbook::new_blank();
        let cases: &[(u8, &str, u8)] = &[
            (1, "Continuous", 1), // thin
            (2, "Continuous", 2), // medium
            (3, "Continuous", 3), // thick
            (4, "Double", 3),     // double (was wrongly Dash/1)
            (5, "Dash", 1),       // dashed (was wrongly Dot/1)
            (6, "Dot", 1),        // dotted (was wrongly Double/3)
            (7, "Continuous", 0), // hair
            (8, "DashDot", 1),    // dashDot
            (10, "Dash", 2),      // mediumDashed
            (13, "SlantDashDot", 2),
        ];
        for (col, &(style_id, line, weight)) in cases.iter().enumerate() {
            let mut st = sheetcore::style::CellStyle::default();
            st.border[3] = sheetcore::style::Border {
                style: style_id,
                color: [0x11, 0x22, 0x33],
            };
            let sid = wb.styles.intern(st);
            wb.sheets[0].set(
                0,
                col as u32,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(f64::from(style_id)),
                    formula: None,
                },
            );
            wb.sheets[0].set_style(0, col as u32, sid);
            let xml = selection_xmlss(&wb, 0, (0, col as u32, 0, col as u32));
            let expected = format!(
                "<Border ss:Position=\"Bottom\" ss:LineStyle=\"{line}\" ss:Weight=\"{weight}\" ss:Color=\"#112233\"/>"
            );
            assert!(
                xml.contains(&expected),
                "border style {style_id} expected {expected} in {xml}"
            );
        }
    }

    #[test]
    fn m17_build_xmlss_rows_exports_chinese_dot_time_dates_date1904_and_non_finite_error() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.date_system = sheetcore::model::DateSystem::D1904;
        let cn_fmt = wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy年m月d日".into(),
            ..Default::default()
        });
        let dot_fmt = wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy.mm.dd".into(),
            ..Default::default()
        });
        let time_fmt = wb.styles.intern(sheetcore::style::CellStyle {
            format: "hh:mm:ss".into(),
            ..Default::default()
        });
        // 2024-01-01 in D1904 is serial 43830.0
        wb.sheets[0].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(43830.0), formula: None });
        wb.sheets[0].set_style(0, 0, cn_fmt);
        wb.sheets[0].set(0, 1, sheetcore::Cell { value: sheetcore::Value::Number(43830.0), formula: None });
        wb.sheets[0].set_style(0, 1, dot_fmt);
        wb.sheets[0].set(0, 2, sheetcore::Cell { value: sheetcore::Value::Number(0.5), formula: None });
        wb.sheets[0].set_style(0, 2, time_fmt);
        // Non-finite numbers must emit #NUM! Error rather than `null`.
        wb.sheets[0].set(1, 0, sheetcore::Cell { value: sheetcore::Value::Number(f64::NAN), formula: None });
        wb.sheets[0].set(1, 1, sheetcore::Cell { value: sheetcore::Value::Number(f64::INFINITY), formula: None });
        wb.sheets[0].set(1, 2, sheetcore::Cell { value: sheetcore::Value::Number(f64::NEG_INFINITY), formula: None });

        let xml = selection_xmlss(&wb, 0, (0, 0, 1, 2));
        assert!(
            xml.contains("<ExcelWorkbook xmlns=\"urn:schemas-microsoft-com:office:excel\"><Date1904/></ExcelWorkbook>"),
            "D1904 workbook must emit <Date1904/>: {xml}"
        );
        assert!(
            xml.matches("ss:Type=\"DateTime\">2024-01-01T00:00:00.000</Data>").count() == 2,
            "Chinese and dot date formats must export as DateTime: {xml}"
        );
        assert!(
            xml.contains("ss:Type=\"Number\">0.5</Data>") && !xml.contains("1904-01-01T"),
            "a time must stay a number: {xml}"
        );
        assert!(
            !xml.contains(">null<"),
            "non-finite numbers must never serialize as JSON null: {xml}"
        );
        assert_eq!(
            xml.matches("<Data ss:Type=\"Error\">#NUM!</Data>").count(),
            3,
            "NaN/+inf/-inf must each export as #NUM! Error: {xml}"
        );
        let parsed = sheetcore::clipboard_xmlss::parse_sparse(&xml).expect("parse D1904 XMLSS");
        assert!(parsed.date1904);
    }

    #[test]
    fn m18_build_xmlss_rows_million_row_style_span_emits_compact_runs_without_expanding() {
        let mut wb = sheetcore::Workbook::new_blank();
        let bold_sid = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            // Install a million-row compressed span in `row_styles`.
            sh.row_styles.set_range(0, 999_999, bold_sid);
            sh.set(
                50,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(42.0),
                    formula: None,
                },
            );
        }

        // 1) Large selection intersecting the million-row span stays compact & fast.
        let t0 = std::time::Instant::now();
        let xml = selection_xmlss(&wb, 0, (0, 0, 500_000, 3));
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "million-row row_styles export took {:?}",
            t0.elapsed()
        );
        assert!(
            xml.len() < 8_192,
            "million-row row_styles must emit compact <Row ss:Span=.../> runs, got {} bytes",
            xml.len()
        );
        assert!(
            xml.contains("ss:Span=\"49\""),
            "empty styled run before occupied row 50 should emit ss:Span=49: {xml}"
        );
        assert!(
            xml.contains("ss:Span=\"499949\""),
            "empty styled run after occupied row 50 should emit ss:Span=499949: {xml}"
        );
        let parsed = sheetcore::clipboard_xmlss::parse_sparse(&xml)
            .expect("compact row_styles XMLSS must parse cleanly");
        assert_eq!(parsed.rows, 500_001);
        assert_eq!(parsed.cols, 4);
        assert!(parsed.cells.len() <= 4, "only row 50 should emit cells, got {}", parsed.cells.len());
        let val_cell = parsed
            .cells
            .iter()
            .find(|c| (c.row, c.col) == (50, 1))
            .expect("occupied cell (50, 1) present");
        assert_eq!(val_cell.text, "42");

        // 2) Filtered selection inside a million-row span also skips expanding the span.
        let t1 = std::time::Instant::now();
        let filt_xml = selection_xmlss_filtered(&wb, 0, (0, 0, 500_000, 3), &[0, 50]);
        assert!(
            t1.elapsed() < std::time::Duration::from_millis(500),
            "filtered million-row row_styles export took {:?}",
            t1.elapsed()
        );
        assert!(filt_xml.len() < 4_096);
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;

    #[test]
    fn m5p3b_494_grouped_css_selectors_share_rules_without_amplification() {
        let _env = crate::test_env::TestEnv::new("m5p3b-494-css-shared");
        let decl = "font-weight:700;color:#FF0000;background-color:#FFFF00;text-align:right;vertical-align:middle;white-space:normal;";
        let selectors = (0..64)
            .map(|i| format!(".c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let override_decl = "color:#008000;";
        let html = format!(
            "<html><head><style>{selectors}{{{decl}}}.c1{{{override_decl}}}</style></head><body><table><tr><td class=\"c0\">A</td><td class=\"c1\">B</td><td class=\"c0 c1\" style=\"color:#0000FF\">C</td></tr></table></body></html>"
        );

        let block = parse_html_checked(&html).expect("valid grouped CSS table must parse");
        assert_eq!(block.rows.len(), 1);
        assert_eq!(block.rows[0].len(), 3);
        assert!(block.rows[0][0].bold);
        assert_eq!(block.rows[0][0].color, Some([255, 0, 0]));
        assert_eq!(block.rows[0][0].fill, Some([255, 255, 0]));
        assert!(block.rows[0][1].bold);
        assert_eq!(block.rows[0][1].color, Some([0, 128, 0]), "later class override must win");
        assert_eq!(block.rows[0][1].fill, Some([255, 255, 0]));
        assert!(block.rows[0][2].bold);
        assert_eq!(block.rows[0][2].color, Some([0, 0, 255]), "inline style must override class");

        let classes = parse_style_classes(&html).expect("valid grouped CSS must fit budget");
        let stored_decl_bytes = classes.stored_decl_bytes();
        assert!(
            stored_decl_bytes <= (decl.len() + override_decl.len()) * 2,
            "grouped selector must share rule declarations instead of duplicating per class: stored={stored_decl_bytes}, rule_total={}",
            decl.len() + override_decl.len()
        );
    }

    #[test]
    fn m5p3b_494_css_style_budget_rejects_excessive_selector_expansion() {
        let _env = crate::test_env::TestEnv::new("m5p3b-494-css-budget");
        let selectors = (0..400)
            .map(|i| format!(".k{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let rule = format!("{selectors}{{font-weight:700;color:#FF0000;background:#FFFF00;}}\n");
        let mut html = String::with_capacity(rule.len() * 200 + 128);
        html.push_str("<html><head><style>");
        for _ in 0..200 {
            html.push_str(&rule);
        }
        html.push_str("</style></head><body><table><tr><td class=\"k0\">1</td></tr></table></body></html>");
        assert!(html.len() < MAX_HTML_INPUT_BYTES, "test input must sit below raw HTML byte cap");

        let res = parse_html_checked(&html);
        assert!(
            res.is_err(),
            "excessive CSS selector expansion ({} raw bytes, 80,000 class-rule bindings) must be rejected by CSS budget",
            html.len()
        );
    }
}
