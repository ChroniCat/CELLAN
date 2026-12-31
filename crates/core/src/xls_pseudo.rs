//! Pseudo-`.xls` sniffer & compatibility importer (HTML `<table>` / SpreadsheetML 2003 XML / TSV / CSV).
//!
//! Many Chinese ERP, banking, tax, OA, and web export tools write HTML tables,
//! SpreadsheetML 2003 XML, or tab/comma-delimited text with a `.xls` extension.
//!
//! Safety contracts:
//! 1. Strictly triggers ONLY when a `.xls` file does NOT begin with CFB (`D0 CF 11 E0`)
//!    or ZIP (`PK\x03\x04` / `PK\x05\x06` / `PK\x07\x08`) magic bytes.
//! 2. Strictly rejects corrupted binary / random binary blobs so they never silently
//!    misparse as TSV/CSV.
//! 3. Sets `LoadDiag` (`fatal: true`) and `wb.load_incomplete = true` so users can
//!    view, edit, copy, and Save As `.xlsx` or genuine BIFF8 `.xls`, while blind
//!    in-place `Ctrl+S` overwrite of the original pseudo-`.xls` file is blocked.

#[path = "xls_pseudo_mhtml.rs"]
mod mhtml;
#[path = "xls_pseudo_tables.rs"]
mod tables;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook};
use crate::style::{Border, BorderSide, CellStyle, normalize_font};
use crate::xlsx::{LOAD_CANCELLED_ERR, LoadControl, LoadDiag};

/// Upper bound on raw pseudo-`.xls` input size (64 MiB).
const MAX_PSEUDO_XLS_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on populated cells imported from a single pseudo-`.xls` workbook.
const MAX_PSEUDO_CELLS: usize = crate::undo::MAX_DENSE_RECT_KEYS;
/// Upper bound on a single HTML `rowspan` to guard against DoS markup.
const MAX_HTML_ROWSPAN: u32 = 10_000;

/// Detected real format of a pseudo-`.xls` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PseudoXlsKind {
    SpreadsheetMl2003,
    HtmlTable,
    WebArchive,
    Tsv,
    Csv,
}

impl PseudoXlsKind {
    fn diag_what(self) -> &'static str {
        match self {
            Self::SpreadsheetMl2003 => "伪 XLS 兼容导入：SpreadsheetML 2003 XML（伪 .xls）",
            Self::HtmlTable => "伪 XLS 兼容导入：HTML 表格（伪 .xls）",
            Self::WebArchive => "伪 XLS 兼容导入：单个文件网页 MHTML（伪 .xls）",
            Self::Tsv => "伪 XLS 兼容导入：制表符文本（伪 .xls）",
            Self::Csv => "伪 XLS 兼容导入：CSV 文本（伪 .xls）",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::SpreadsheetMl2003 => "SpreadsheetML 2003 XML",
            Self::HtmlTable => "HTML 表格",
            Self::WebArchive => "单个文件网页 (MHTML)",
            Self::Tsv => "制表符分隔文本 (TSV)",
            Self::Csv => "分隔符文本 (CSV)",
        }
    }
}

#[inline]
fn check_load_cancelled(ctrl: Option<&LoadControl>) -> Result<()> {
    if ctrl.is_some_and(LoadControl::is_cancelled) {
        bail!(LOAD_CANCELLED_ERR);
    }
    Ok(())
}

/// Inspect `path` and, if it is a non-CFB / non-ZIP `.xls` file containing
/// SpreadsheetML 2003 XML, an HTML `<table>`, or tabular TSV/CSV text, import it
/// into a `Workbook` with a fatal `LoadDiag` guarding the original file against
/// accidental overwrite.
///
/// Returns `Ok(None)` for real CFB `.xls`, renamed ZIP/OOXML `.xls`, non-`.xls`
/// extensions, empty files, and unrecognized/binary garbage.
#[allow(dead_code)]
pub(crate) fn try_load_pseudo_xls(path: &Path) -> Result<Option<(Workbook, LoadDiag)>> {
    try_load_pseudo_xls_with_control(path, None)
}

/// Cancellation-aware variant of [`try_load_pseudo_xls`].
pub(crate) fn try_load_pseudo_xls_with_control(
    path: &Path,
    ctrl: Option<Arc<LoadControl>>,
) -> Result<Option<(Workbook, LoadDiag)>> {
    check_load_cancelled(ctrl.as_deref())?;
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xls"))
    {
        return Ok(None);
    }
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let mut head = [0u8; 16];
    let n = file.read(&mut head)?;
    if n == 0 || is_excluded_binary_magic(&head[..n]) {
        return Ok(None);
    }
    check_load_cancelled(ctrl.as_deref())?;

    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len > MAX_PSEUDO_XLS_BYTES as u64 {
        // Peek first 8 KiB: only emit an explicit size error if this genuinely looks like
        // a pseudo-`.xls` text export; otherwise leave unknown oversized binary alone.
        let mut probe = vec![0u8; (8 * 1024).min(file_len as usize)];
        probe[..n].copy_from_slice(&head[..n]);
        let mut filled = n;
        while filled < probe.len() {
            match file.read(&mut probe[filled..])? {
                0 => break,
                k => filled += k,
            }
        }
        probe.truncate(filled);
        if let Some(dec) = decode_text_bytes(&probe)
            && (looks_like_xmlss(&dec.text) || looks_like_html_table(&dec.text))
        {
            bail!(
                "伪 .xls 文件过大（{:.1} MB，超过 {} MB 上限），无法安全兼容导入",
                file_len as f64 / (1024.0 * 1024.0),
                MAX_PSEUDO_XLS_BYTES / (1024 * 1024)
            );
        }
        return Ok(None);
    }

    let mut bytes = Vec::with_capacity((file_len as usize).min(MAX_PSEUDO_XLS_BYTES));
    bytes.extend_from_slice(&head[..n]);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        check_load_cancelled(ctrl.as_deref())?;
        let k = file.read(&mut chunk)?;
        if k == 0 {
            break;
        }
        if bytes.len().saturating_add(k) > MAX_PSEUDO_XLS_BYTES {
            bail!(
                "伪 .xls 文件过大（超过 {} MB 上限），无法安全兼容导入",
                MAX_PSEUDO_XLS_BYTES / (1024 * 1024)
            );
        }
        bytes.extend_from_slice(&chunk[..k]);
    }

    let stem = path.file_stem().and_then(|s| s.to_str());
    let Some((mut wb, diag)) =
        try_parse_pseudo_xls_bytes_with_control(&bytes, stem, ctrl.as_deref())?
    else {
        return Ok(None);
    };
    wb.path = Some(path.to_path_buf());
    wb.load_incomplete = diag.has_fatal();
    wb.biff8_source = None;
    wb.office_source = None;
    Ok(Some((wb, diag)))
}

/// Pure in-memory sniffer & parser for pseudo-`.xls` bytes.
#[allow(dead_code)]
pub(crate) fn try_parse_pseudo_xls_bytes(
    bytes: &[u8],
    file_stem: Option<&str>,
) -> Result<Option<(Workbook, LoadDiag)>> {
    try_parse_pseudo_xls_bytes_with_control(bytes, file_stem, None)
}

fn try_parse_pseudo_xls_bytes_with_control(
    bytes: &[u8],
    file_stem: Option<&str>,
    ctrl: Option<&LoadControl>,
) -> Result<Option<(Workbook, LoadDiag)>> {
    check_load_cancelled(ctrl)?;
    if bytes.is_empty() || is_excluded_binary_magic(bytes) {
        return Ok(None);
    }
    if bytes.len() > MAX_PSEUDO_XLS_BYTES {
        bail!(
            "伪 .xls 文件过大（超过 {} MB 上限），无法安全兼容导入",
            MAX_PSEUDO_XLS_BYTES / (1024 * 1024)
        );
    }

    if let Some((archive, missing)) = mhtml::read(bytes) {
        return Ok(parse_web_archive(&archive, file_stem, ctrl)?.map(|wb| {
            let (wb, mut diag) =
                finalize_pseudo_wb(wb, PseudoXlsKind::WebArchive, &archive.encoding_name, archive.damaged);
            if !missing.is_empty() {
                let names = missing.join("」「");
                let (what, detail) = if archive.pages.iter().all(|page| page.name.is_none()) {
                    ("工作表名称无法对应", format!("文件里找不到「{names}」各自对应的页面，已按页面顺序全部导入，请核对每张表是哪一份数据。"))
                } else {
                    ("部分工作表没有内容", format!("文件里找不到「{names}」对应的唯一页面，这些工作表的数据没有导入。请在原程序里重新导出，或另存为 .xlsx 后再打开。"))
                };
                diag.push(None, "Workbook", what, detail, false);
            }
            (wb, diag)
        }));
    }

    let Some(decoded) = decode_text_bytes(bytes) else {
        return Ok(None);
    };
    check_load_cancelled(ctrl)?;
    if has_disallowed_binary_signature(&decoded.text, false, ctrl)? {
        return Ok(None);
    }

    // 1. SpreadsheetML 2003 XML
    if looks_like_xmlss(&decoded.text) {
        if let Some(wb) = parse_xmlss_workbook(&decoded.text, ctrl)? {
            return Ok(Some(finalize_pseudo_wb(
                wb,
                PseudoXlsKind::SpreadsheetMl2003,
                &decoded.encoding_name,
                decoded.damaged,
            )));
        }
    }

    // 2. HTML <table>
    if looks_like_html_table(&decoded.text) {
        if let Some(wb) = parse_html_workbook(&decoded.text, file_stem, ctrl)? {
            return Ok(Some(finalize_pseudo_wb(
                wb,
                PseudoXlsKind::HtmlTable,
                &decoded.encoding_name,
                decoded.damaged,
            )));
        }
    }

    // 3. Tab / Comma / Semicolon delimited text (strict anti-binary & tabular gates)
    if !has_disallowed_binary_signature(&decoded.text, true, ctrl)? {
        if let Some((wb, kind)) = try_parse_delimited_workbook(&decoded.text, file_stem, ctrl)? {
            return Ok(Some(finalize_pseudo_wb(wb, kind, &decoded.encoding_name, decoded.damaged)));
        }
    }

    Ok(None)
}

fn finalize_pseudo_wb(
    mut wb: Workbook,
    kind: PseudoXlsKind,
    encoding_name: &str,
    damaged: usize,
) -> (Workbook, LoadDiag) {
    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new_blank("Sheet1"));
    }
    for sh in &mut wb.sheets {
        sh.loading = false;
        sh.edited = false;
    }
    let mut diag = LoadDiag::default();
    diag.push(
        None,
        "Workbook",
        kind.diag_what(),
        format!(
            "该文件扩展名为 .xls，实际格式为 {}（编码：{}）。已按伪 .xls 兼容模式导入，可查看、编辑与另存为标准 .xlsx 或 .xls；为保护原件，禁止直接覆盖保存。",
            kind.label(),
            encoding_name
        ),
        true,
    );
    if damaged > 0 {
        diag.push(
            None,
            "Workbook",
            "部分文字已损坏",
            format!("文件里有 {damaged} 处字节无法识别，对应的文字已丢失或显示为“\u{fffd}”，请与原系统核对。"),
            false,
        );
    }
    wb.load_incomplete = diag.has_fatal();
    wb.biff8_source = None;
    wb.office_source = None;
    (wb, diag)
}

// ============================================================================
// Binary magic exclusion & encoding detection
// ============================================================================

/// Reject real CFB (`.xls` / OLE2), ZIP (`.xlsx` / `.xlsb` / `.ods`), and common
/// non-spreadsheet binary formats before attempting any text decoding.
fn is_excluded_binary_magic(bytes: &[u8]) -> bool {
    // CFB / OLE2 (genuine BIFF8 or encrypted Office container — even if truncated/corrupt)
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return true;
    }
    // ZIP archive (OOXML .xlsx / .xlsm / .xlsb / .ods renamed to .xls)
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return true;
    }
    // Other common binary containers / executables / images / archives / raw BIFF2-5 BOF
    const OTHER_MAGICS: &[&[u8]] = &[
        b"%PDF-",
        b"\x89PNG\r\n\x1A\n",
        b"\xFF\xD8\xFF",
        b"GIF87a",
        b"GIF89a",
        b"\x1F\x8B\x08",
        b"Rar!\x1A\x07",
        b"7z\xBC\xAF\x27\x1C",
        b"\x7FELF",
        b"BZh",
        b"\xFD7zXZ\x00",
        b"{\\rtf",
        // Standalone raw BIFF2/3/4/5 BOF records
        &[0x09, 0x00, 0x04, 0x00],
        &[0x09, 0x02, 0x06, 0x00],
        &[0x09, 0x04, 0x06, 0x00],
        &[0x09, 0x08, 0x08, 0x00],
        &[0x09, 0x08, 0x10, 0x00],
    ];
    OTHER_MAGICS.iter().any(|m| bytes.starts_with(m))
}

struct DecodedText {
    text: String,
    encoding_name: String,
    /// Places that could not be decoded, shown as U+FFFD or left out.
    damaged: usize,
}

impl DecodedText {
    fn new(text: Cow<'_, str>, bad: bool, name: &str) -> Self {
        let damaged = if bad { text.matches('\u{FFFD}').count().max(1) } else { 0 };
        Self { text: text.into_owned(), encoding_name: name.into(), damaged }
    }
}

fn decode_text_bytes(bytes: &[u8]) -> Option<DecodedText> {
    decode_text_bytes_as(bytes, None)
}

/// `outer` is a charset named outside the text itself, as in a mail header.
fn decode_text_bytes_as(
    bytes: &[u8],
    outer: Option<&'static encoding_rs::Encoding>,
) -> Option<DecodedText> {
    if bytes.is_empty() {
        return None;
    }
    // UTF-16 with a BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        // Guard against UTF-32LE BOM (`FF FE 00 00`)
        if rest.starts_with(&[0x00, 0x00]) {
            return None;
        }
        let (text, bad) = encoding_rs::UTF_16LE.decode_without_bom_handling(rest);
        return Some(DecodedText::new(text, bad, "UTF-16LE"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (text, bad) = encoding_rs::UTF_16BE.decode_without_bom_handling(rest);
        return Some(DecodedText::new(text, bad, "UTF-16BE"));
    }
    let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let bytes = if bom { &bytes[3..] } else { bytes };

    let nuls = bytes.iter().filter(|&&b| b == 0).count();
    if nuls > 0 {
        if let Some(le) = detect_bomless_utf16(bytes) {
            let (enc, name) = if le {
                (encoding_rs::UTF_16LE, "UTF-16LE")
            } else {
                (encoding_rs::UTF_16BE, "UTF-16BE")
            };
            let (text, bad) = enc.decode_without_bom_handling(bytes);
            if !bad && !text.contains('\0') {
                return Some(DecodedText::new(text, false, name));
            }
        }
        // A few stray NUL bytes are left out, as Excel does. More of them mean binary data.
        if nuls * 200 > bytes.len() {
            return None;
        }
        let clean: Vec<u8> = bytes.iter().copied().filter(|&b| b != 0).collect();
        let mut text = decode_text_bytes_as(&clean, outer)?;
        text.damaged += nuls;
        return Some(text);
    }

    if bom && let Ok(text) = std::str::from_utf8(bytes) {
        return Some(DecodedText::new(Cow::Borrowed(text), false, "UTF-8 (BOM)"));
    }
    let declared = outer.or_else(|| sniff_declared_charset(&bytes[..bytes.len().min(4096)]));
    // Real UTF-8 is recognised whatever the header says: exporters often leave a stale
    // `<meta charset="gb2312">`. A few damaged bytes must not turn the rest into garbage.
    let gb = |enc| enc == encoding_rs::GB18030 || enc == encoding_rs::GBK;
    if declared.is_none_or(|enc| enc == encoding_rs::UTF_8 || gb(enc)) && !bytes.is_ascii() {
        let (mut valid, mut cjk, mut broken) = (0usize, false, 0usize);
        for chunk in bytes.utf8_chunks() {
            for c in chunk.valid().chars().filter(|c| !c.is_ascii()) {
                valid += 1;
                cjk |= ('\u{4E00}'..='\u{9FFF}').contains(&c);
            }
            broken += usize::from(!chunk.invalid().is_empty());
        }
        let utf8 = if broken == 0 {
            cjk || !declared.is_some_and(gb)
        } else {
            // GBK text decodes as UTF-8 only by chance.
            cjk && valid > broken * 8
        };
        if utf8 {
            let name = if bom { "UTF-8 (BOM)" } else { "UTF-8" };
            return Some(DecodedText::new(String::from_utf8_lossy(bytes), broken > 0, name));
        }
    }
    let enc = declared
        .filter(|&enc| enc != encoding_rs::UTF_8 || bytes.is_ascii())
        .unwrap_or(if bytes.is_ascii() { encoding_rs::UTF_8 } else { encoding_rs::GB18030 });
    let (text, _, bad) = enc.decode(bytes);
    let name = if bom && enc == encoding_rs::UTF_8 { "UTF-8 (BOM)" } else { enc.name() };
    Some(DecodedText::new(text, bad, name))
}

/// Detect BOM-less UTF-16LE (`Some(true)`) or UTF-16BE (`Some(false)`).
fn detect_bomless_utf16(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 8 || bytes.len() % 2 != 0 {
        return None;
    }
    let sample_len = bytes.len().min(512) & !1;
    let sample = &bytes[..sample_len];
    let pairs = sample_len / 2;
    let mut even_nul = 0usize;
    let mut odd_nul = 0usize;
    let mut ascii_le = 0usize;
    let mut ascii_be = 0usize;
    for chunk in sample.chunks_exact(2) {
        if chunk[0] == 0 {
            even_nul += 1;
        }
        if chunk[1] == 0 {
            odd_nul += 1;
        }
        if chunk[1] == 0 && (matches!(chunk[0], b'\t' | b'\n' | b'\r') || (0x20..=0x7E).contains(&chunk[0])) {
            ascii_le += 1;
        }
        if chunk[0] == 0 && (matches!(chunk[1], b'\t' | b'\n' | b'\r') || (0x20..=0x7E).contains(&chunk[1])) {
            ascii_be += 1;
        }
    }
    if odd_nul * 100 >= pairs * 25 && even_nul == 0 && ascii_le * 100 >= pairs * 25 {
        return Some(true);
    }
    if even_nul * 100 >= pairs * 25 && odd_nul == 0 && ascii_be * 100 >= pairs * 25 {
        return Some(false);
    }
    None
}

/// Extract charset label from raw ASCII header bytes (`<?xml ... encoding="..." ?>`
/// or `<meta charset="...">` / `<meta http-equiv="Content-Type" content="...; charset=...">`).
fn sniff_declared_charset(head: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    // Replace non-ASCII bytes with spaces so case-insensitive ASCII search stays safe.
    let ascii: String = head
        .iter()
        .map(|&b| if b.is_ascii() { b as char } else { ' ' })
        .collect();
    let lower = ascii.to_ascii_lowercase();

    // 1. XML prolog: <?xml ... encoding="gbk" ?>
    if let Some(xml_start) = lower.find("<?xml") {
        let rest = &lower[xml_start..];
        let end = rest.find("?>").unwrap_or(rest.len().min(256));
        let prolog = &rest[..end];
        if let Some(enc_pos) = prolog.find("encoding") {
            let after = prolog[enc_pos + 8..].trim_start();
            if let Some(after_eq) = after.strip_prefix('=') {
                if let Some(label) = extract_attr_token(after_eq.trim_start()) {
                    if let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes()) {
                        return Some(enc);
                    }
                }
            }
        }
    }

    // 2. HTML <meta ... charset=...>
    let mut scan = 0usize;
    while let Some(rel) = lower[scan..].find("<meta") {
        let pos = scan + rel;
        let rest = &lower[pos..];
        let tag_end = rest.find('>').unwrap_or(rest.len().min(512));
        let tag = &rest[..tag_end];
        if let Some(cs_pos) = tag.find("charset") {
            let after = tag[cs_pos + 7..].trim_start();
            if let Some(after_eq) = after.strip_prefix('=') {
                if let Some(label) = extract_charset_token(after_eq.trim_start()) {
                    if let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes()) {
                        return Some(enc);
                    }
                }
            }
        }
        scan = pos + 5;
    }

    None
}

fn extract_attr_token(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(rest[..end].trim())
    } else if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        Some(rest[..end].trim())
    } else {
        let end = s
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/' | '?'))
            .unwrap_or(s.len());
        let tok = s[..end].trim();
        (!tok.is_empty()).then_some(tok)
    }
}

fn extract_charset_token(s: &str) -> Option<&str> {
    let s = s.trim_start_matches(['"', '\'', ' ']);
    let end = s
        .find(|c: char| {
            c.is_ascii_whitespace() || matches!(c, '"' | '\'' | ';' | '>' | '/')
        })
        .unwrap_or(s.len());
    let tok = s[..end].trim();
    (!tok.is_empty()).then_some(tok)
}

/// Reject texts containing NULs or unacceptable control-character density.
/// Plain text (`strict`, used for TSV/CSV) may only have the odd damaged byte.
fn has_disallowed_binary_signature(
    text: &str,
    strict: bool,
    ctrl: Option<&LoadControl>,
) -> Result<bool> {
    let mut bad_ctrl = 0usize;
    let mut rep_chars = 0usize;
    let mut checked = 0usize;
    for ch in text.chars() {
        if checked & 8191 == 0 {
            check_load_cancelled(ctrl)?;
        }
        let code = ch as u32;
        if code == 0 {
            return Ok(true);
        }
        if (code < 0x20 && !matches!(ch, '\t' | '\n' | '\r')) || code == 0x7F {
            bad_ctrl += 1;
        } else if ch == '\u{FFFD}' {
            rep_chars += 1;
        }
        checked += 1;
        if !strict && checked >= 65_536 {
            break;
        }
    }
    if checked == 0 {
        return Ok(true);
    }
    if strict {
        return Ok((bad_ctrl + rep_chars) * 100 > checked);
    }
    // Reject files with >0.2% control bytes or >2% replacement chars even for markup sniffing.
    Ok(bad_ctrl * 500 > checked || rep_chars * 50 > checked)
}

// ============================================================================
// Shared helpers: sheet names, value coercion, CSS/color/number helpers
// ============================================================================

fn sanitize_sheet_name(raw: &str, existing: &[Sheet], fallback_idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':') && !c.is_control())
        .collect();
    let base = crate::sheet_manage::sanitize_sheet_name(&cleaned)
        .map_or_else(|| format!("Sheet{}", fallback_idx + 1), |(name, _)| name);
    if !existing
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(&base))
    {
        return base;
    }
    for n in 2u32..1000 {
        let suffix = format!(" ({n})");
        let cand = format!("{}{suffix}", crate::sheet_manage::cut_sheet_name(&base, 31 - suffix.len()));
        if !existing
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&cand))
        {
            return cand;
        }
    }
    format!("Sheet{}", fallback_idx + 1)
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
    let hb = haystack.as_bytes();
    let n = needle_lower.len();
    if n == 0 {
        return Some(0);
    }
    if hb.len() < n {
        return None;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let limit = hb.len() - n;
    for i in 0..=limit {
        let b = hb[i];
        if (b == first || b == first_upper) && starts_with_ascii_ci(&hb[i..], needle_lower) {
            return Some(i);
        }
    }
    None
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    find_ascii_ci(haystack, needle_lower).is_some()
}

/// Returns `true` if `s` contains `<tag` followed by a valid HTML/XML tag boundary
/// (whitespace, `>`, or `/`), preventing false matches like `<table_id>` or `<transaction>`.
fn contains_tag_ci(haystack: &str, tag_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let n = tag_lower.len();
    if hb.len() < n + 2 {
        return false;
    }
    let mut i = 0usize;
    while i + n + 1 < hb.len() {
        if hb[i] == b'<'
            && starts_with_ascii_ci(&hb[i + 1..], tag_lower)
            && matches!(
                hb[i + 1 + n],
                b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'
            )
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Identifiers that would lose leading zeros or IEEE-754 precision if coerced to `f64`.
fn is_leading_zero_or_long_id(t: &str) -> bool {
    crate::input_parse::is_leading_zero_code(t) || crate::input_parse::is_long_digit_code(t)
}

/// Unwrap Excel's CSV/TSV text-protection idiom `="001234"` -> `Some("001234")`.
/// Rejects real formulas like `="a"&"b"` or `=SUM(A1:A3)`.
fn unwrap_excel_text_formula_literal(s: &str) -> Option<String> {
    let rest = s.strip_prefix("=\"")?;
    let mut out = String::with_capacity(rest.len());
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                out.push('"');
                chars.next();
            } else if chars.peek().is_none() {
                return Some(out);
            } else {
                // Extra characters after closing quote (e.g. `="a"&"b"`) -> real formula, not wrapper
                return None;
            }
        } else {
            out.push(c);
        }
    }
    None
}

fn parse_strict_plain_f64(t: &str) -> Option<f64> {
    let b = t.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut has_digit = false;
    for &c in b {
        match c {
            b'0'..=b'9' => has_digit = true,
            b'+' | b'-' | b'.' | b'e' | b'E' => {}
            _ => return None,
        }
    }
    if !has_digit {
        return None;
    }
    let n = t.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

/// Financial-safe value coercion for HTML and TSV/CSV pseudo-`.xls` cells.
/// Returns `(value, suggested_auto_format, quote_prefix)`.
fn coerce_pseudo_text_cell(
    raw: &str,
    existing_fmt: &str,
    sys: DateSystem,
    allow_excel_eq_quote: bool,
) -> (Value, Option<String>, bool) {
    coerce_pseudo_text_cell_with_eu(
        raw,
        existing_fmt,
        sys,
        allow_excel_eq_quote,
        EuColumnMode::default(),
    )
}

fn coerce_pseudo_text_cell_with_eu(
    raw: &str,
    existing_fmt: &str,
    sys: DateSystem,
    allow_excel_eq_quote: bool,
    eu_mode: EuColumnMode,
) -> (Value, Option<String>, bool) {
    if existing_fmt.trim() == "@" {
        if raw.is_empty() {
            return (Value::Empty, None, false);
        }
        return (Value::Text(raw.into()), None, false);
    }

    if let Some(rest) = raw.strip_prefix('\'') {
        return (Value::Text(rest.into()), None, true);
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (Value::Empty, None, false);
    }

    if allow_excel_eq_quote {
        if let Some(unwrapped) = unwrap_excel_text_formula_literal(trimmed) {
            return (Value::Text(unwrapped.into()), None, false);
        }
    }

    // Preserve leading zeros ("001234") and >15-digit bank/ID/invoice numbers as exact Text!
    if is_leading_zero_or_long_id(trimmed) {
        return (Value::Text(trimmed.into()), None, false);
    }

    // Excel error literals
    if trimmed.starts_with('#') {
        if let Some(err) = crate::formula::ErrKind::from_text(trimmed) {
            return (Value::Error(err), None, false);
        }
    }

    // European decimal-comma mode for semicolon-delimited CSV columns/tables:
    // parse ALL comma-decimal values consistently (`12,50` -> `12.5`, `0,123` -> `0.123`,
    // `1,250` -> `1.25`, `1.234,56` -> `1234.56`, `-0,125` -> `-0.125`).
    if eu_mode.decimal_comma {
        if let Some((val, auto_fmt, _, _)) =
            parse_eu_decimal_cell(trimmed, eu_mode.dot_thousands)
        {
            return (val, auto_fmt, false);
        }
    }

    // Plain numbers, grouped numbers, currency, percent, accounting negatives, and dates or times
    // that carry a full year or two-digit minutes.
    let parsed = crate::input_parse::parse_external_text(raw, "", sys);
    (parsed.value, parsed.auto_format, parsed.quote_prefix)
}

fn normalize_xmlss_num_format(f: &str) -> String {
    let t = f.trim();
    match t.to_ascii_lowercase().as_str() {
        "" | "general" => String::new(),
        "fixed" => "0.00".into(),
        "standard" => "#,##0.00".into(),
        "percent" => "0.00%".into(),
        "scientific" => "0.00E+00".into(),
        "currency" => "¥#,##0.00".into(),
        "short date" | "medium date" => "yyyy-mm-dd".into(),
        "long date" => "yyyy\"年\"m\"月\"d\"日\"".into(),
        "time" | "long time" => "h:mm:ss".into(),
        "short time" | "medium time" => "h:mm".into(),
        "general date" => "yyyy-mm-dd hh:mm:ss".into(),
        "general number" => String::new(),
        "yes/no" | "true/false" | "on/off" => String::new(),
        _ => t.to_string(),
    }
}

fn parse_hex_color(hex: &str, allow_short3: bool) -> Option<[u8; 3]> {
    let hex = hex.trim().trim_start_matches('#');
    let b = hex.as_bytes();
    if b.len() == 6 && b.iter().all(u8::is_ascii_hexdigit) {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let bl = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some([r, g, bl]);
    }
    if allow_short3 && b.len() == 3 && b.iter().all(u8::is_ascii_hexdigit) {
        let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
        let bl = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
        return Some([r, g, bl]);
    }
    None
}

fn parse_css_color(raw: &str) -> Option<[u8; 3]> {
    let v = raw.trim().to_ascii_lowercase();
    if v.is_empty() || matches!(v.as_str(), "none" | "transparent" | "inherit" | "initial" | "auto") {
        return None;
    }
    if v.starts_with('#') {
        return parse_hex_color(&v, true);
    }
    if let Some(inner) = v
        .strip_prefix("rgb(")
        .or_else(|| v.strip_prefix("rgba("))
    {
        let inner = inner.split(')').next().unwrap_or(inner);
        let nums: Vec<f32> = inner
            .split(',')
            .filter_map(|p| p.trim().parse::<f32>().ok())
            .collect();
        if nums.len() >= 3 {
            // If rgba has alpha == 0, treat as transparent (no fill).
            if nums.len() >= 4 && nums[3] <= 0.01 {
                return None;
            }
            return Some([
                nums[0].clamp(0.0, 255.0).round() as u8,
                nums[1].clamp(0.0, 255.0).round() as u8,
                nums[2].clamp(0.0, 255.0).round() as u8,
            ]);
        }
    }
    match v.as_str() {
        "black" | "windowtext" => Some([0, 0, 0]),
        "white" | "window" => Some([255, 255, 255]),
        "red" => Some([255, 0, 0]),
        "green" => Some([0, 128, 0]),
        "lime" => Some([0, 255, 0]),
        "blue" => Some([0, 0, 255]),
        "yellow" => Some([255, 255, 0]),
        "cyan" | "aqua" => Some([0, 255, 255]),
        "magenta" | "fuchsia" => Some([255, 0, 255]),
        "gray" | "grey" => Some([128, 128, 128]),
        "silver" | "lightgray" | "lightgrey" => Some([192, 192, 192]),
        "darkgray" | "darkgrey" => Some([169, 169, 169]),
        "maroon" | "darkred" => Some([128, 0, 0]),
        "navy" | "darkblue" => Some([0, 0, 128]),
        "teal" => Some([0, 128, 128]),
        "olive" => Some([128, 128, 0]),
        "purple" => Some([128, 0, 128]),
        "orange" => Some([255, 165, 0]),
        _ => None,
    }
}

/// Incremental non-overlapping merge acceptance index preserving first-come source order.
/// When merges arrive in non-decreasing top-row order (XMLSS and HTML), active merges spanning
/// `r1` have pairwise disjoint column intervals `[c1, c2]`, so a single `BTreeMap::range(..=c2)`
/// predecessor query detects any overlap in `O(log A)` time.
#[derive(Default)]
struct PseudoMergeIndex {
    sweep_row: u32,
    active: std::collections::BTreeMap<u32, (u32, u32)>,
    expire: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32)>>,
}

impl PseudoMergeIndex {
    fn clear(&mut self) {
        self.sweep_row = 0;
        self.active.clear();
        self.expire.clear();
    }

    fn push(&mut self, sheet: &mut Sheet, r1: u32, c1: u32, r2: u32, c2: u32) {
        if r1 > r2 || c1 > c2 || (r1 == r2 && c1 == c2) {
            return;
        }
        if r1 < self.sweep_row {
            let overlaps = sheet.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("pseudo.merge_checks", 1);
                r1 <= mr2 && r2 >= mr1 && c1 <= mc2 && c2 >= mc1
            });
            if !overlaps {
                if r2 >= self.sweep_row {
                    self.active.insert(c1, (c2, r2));
                    self.expire.push(std::cmp::Reverse((r2, c1)));
                }
                sheet.merges.push((r1, c1, r2, c2));
            }
            return;
        }
        if r1 > self.sweep_row {
            self.sweep_row = r1;
            while let Some(&std::cmp::Reverse((mr2, mc1))) = self.expire.peek() {
                if mr2 >= r1 {
                    break;
                }
                self.expire.pop();
                self.active.remove(&mc1);
            }
        }
        #[cfg(test)]
        crate::capacity::expansion_cost::add("pseudo.merge_checks", 1);
        if self
            .active
            .range(..=c2)
            .next_back()
            .is_some_and(|(_, &(mc2, _))| mc2 >= c1)
        {
            return;
        }
        self.active.insert(c1, (c2, r2));
        self.expire.push(std::cmp::Reverse((r2, c1)));
        sheet.merges.push((r1, c1, r2, c2));
    }
}

fn make_hyperlink(href: &str) -> Option<crate::hyperlinks::Hyperlink> {
    let href = href.trim();
    if href.is_empty() || href.to_ascii_lowercase().starts_with("javascript:") {
        return None;
    }
    if let Some(loc) = href.strip_prefix('#') {
        if loc.is_empty() {
            return None;
        }
        Some(crate::hyperlinks::Hyperlink {
            target: String::new(),
            location: loc.to_string(),
            tooltip: String::new(),
            external: false,
            span: (0, 0),
            attributes: Vec::new(),
        })
    } else {
        Some(crate::hyperlinks::Hyperlink {
            target: href.to_string(),
            location: String::new(),
            tooltip: String::new(),
            external: true,
            span: (0, 0),
            attributes: Vec::new(),
        })
    }
}

// ============================================================================
// 1. SpreadsheetML 2003 XML parser (multi-sheet)
// ============================================================================

fn looks_like_xmlss(text: &str) -> bool {
    let head_len = floor_char_boundary(text, 8192);
    let head = text[..head_len].trim_start();
    if !head.starts_with('<') {
        return false;
    }
    let has_progid = contains_ascii_ci(head, b"mso-application")
        && contains_ascii_ci(head, b"excel.sheet");
    let has_ns = contains_ascii_ci(head, b"urn:schemas-microsoft-com:office:spreadsheet");
    let has_workbook = contains_ascii_ci(head, b"<workbook")
        || contains_ascii_ci(head, b"<ss:workbook");
    (has_progid && has_workbook) || (has_ns && has_workbook)
}

#[inline]
fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[derive(Clone, Default)]
struct XmlssStylePatch {
    parent: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    double_underline: Option<bool>,
    accounting_underline: Option<bool>,
    strikethrough: Option<bool>,
    font: Option<String>,
    size: Option<f32>,
    color: Option<[u8; 3]>,
    fill: Option<Option<[u8; 3]>>,
    borders: [Option<Border>; 4], // indexed by BorderSide::{Left, Right, Top, Bottom}
    format: Option<String>,
    halign: Option<u8>,
    valign: Option<u8>,
    wrap: Option<bool>,
    shrink_to_fit: Option<bool>,
    indent: Option<u8>,
}

impl XmlssStylePatch {
    fn apply_to(&self, cs: &mut CellStyle) {
        if let Some(v) = self.bold {
            cs.bold = v;
        }
        if let Some(v) = self.italic {
            cs.italic = v;
        }
        if let Some(v) = self.underline {
            cs.underline = v;
        }
        if let Some(v) = self.double_underline {
            cs.double_underline = v;
        }
        if let Some(v) = self.accounting_underline {
            cs.accounting_underline = v;
        }
        if let Some(v) = self.strikethrough {
            cs.strikethrough = v;
        }
        if let Some(ref f) = self.font {
            cs.font = f.clone();
        }
        if let Some(sz) = self.size {
            cs.size = sz;
        }
        if let Some(c) = self.color {
            cs.color = c;
        }
        if let Some(fill) = self.fill {
            cs.fill = fill;
        }
        for i in 0..4 {
            if let Some(b) = self.borders[i] {
                cs.border[i] = b;
            }
        }
        if let Some(ref fmt) = self.format {
            cs.format = fmt.clone();
        }
        if let Some(h) = self.halign {
            cs.halign = h;
        }
        if let Some(v) = self.valign {
            cs.valign = v;
        }
        if let Some(w) = self.wrap {
            cs.wrap = w;
        }
        if let Some(stf) = self.shrink_to_fit {
            cs.shrink_to_fit = stf;
        }
        if let Some(ind) = self.indent {
            cs.indent = ind;
        }
    }
}

fn resolve_xmlss_style(
    id: &str,
    patches: &HashMap<String, XmlssStylePatch>,
    cache: &mut HashMap<String, CellStyle>,
    depth: usize,
) -> CellStyle {
    if let Some(found) = cache.get(id) {
        return found.clone();
    }
    if depth > 16 {
        return CellStyle::default_dark();
    }
    let Some(patch) = patches.get(id) else {
        return CellStyle::default_dark();
    };
    let mut base = if let Some(ref parent_id) = patch.parent {
        if parent_id != id {
            resolve_xmlss_style(parent_id, patches, cache, depth + 1)
        } else {
            CellStyle::default_dark()
        }
    } else if id != "Default" && patches.contains_key("Default") {
        resolve_xmlss_style("Default", patches, cache, depth + 1)
    } else {
        CellStyle::default_dark()
    };
    patch.apply_to(&mut base);
    cache.insert(id.to_string(), base.clone());
    base
}

#[inline]
fn xml_local(q: &[u8]) -> &[u8] {
    match q.iter().rposition(|&b| b == b':') {
        Some(pos) => &q[pos + 1..],
        None => q,
    }
}

fn xml_attr_cow<'a>(
    e: &'a quick_xml::events::BytesStart<'a>,
    key: &[u8],
) -> Option<Cow<'a, str>> {
    for a in e.attributes().flatten() {
        if xml_local(a.key.as_ref().as_bytes()) == key {
            return Some(unescape_xml_cow(a.value));
        }
    }
    None
}

fn unescape_xml_cow(raw: Cow<'_, str>) -> Cow<'_, str> {
    if !raw.contains('&') {
        return raw;
    }
    match quick_xml::escape::unescape(&raw) {
        Ok(c) => Cow::Owned(c.into_owned()),
        Err(_) => raw,
    }
}

fn xml_usize_attr(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<usize> {
    xml_attr_cow(e, key)?.trim().parse::<usize>().ok()
}

fn xml_f32_attr(e: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<f32> {
    let v = xml_attr_cow(e, key)?.trim().parse::<f32>().ok()?;
    v.is_finite().then_some(v)
}

fn apply_xmlss_style_elem(
    tag_local: &[u8],
    e: &quick_xml::events::BytesStart<'_>,
    patch: &mut XmlssStylePatch,
) {
    match tag_local {
        b"Font" => {
            if let Some(v) = xml_attr_cow(e, b"Bold") {
                patch.bold = Some(v == "1" || v.eq_ignore_ascii_case("true"));
            }
            if let Some(v) = xml_attr_cow(e, b"Italic") {
                patch.italic = Some(v == "1" || v.eq_ignore_ascii_case("true"));
            }
            if let Some(v) = xml_attr_cow(e, b"Underline") {
                let kind = v.trim();
                let u = !kind.is_empty()
                    && !kind.eq_ignore_ascii_case("None")
                    && kind != "0"
                    && !kind.eq_ignore_ascii_case("false");
                patch.underline = Some(u);
                patch.double_underline = Some(
                    kind.eq_ignore_ascii_case("Double")
                        || kind.eq_ignore_ascii_case("DoubleAccounting"),
                );
                patch.accounting_underline = Some(
                    kind.eq_ignore_ascii_case("SingleAccounting")
                        || kind.eq_ignore_ascii_case("DoubleAccounting"),
                );
            }
            if let Some(v) = xml_attr_cow(e, b"StrikeThrough") {
                patch.strikethrough = Some(v == "1" || v.eq_ignore_ascii_case("true"));
            }
            if let Some(v) = xml_attr_cow(e, b"FontName") {
                let norm = normalize_font(&v);
                if !norm.is_empty() {
                    patch.font = Some(norm);
                }
            }
            if let Some(sz) = xml_f32_attr(e, b"Size") {
                if (1.0..=409.0).contains(&sz) {
                    patch.size = Some(sz);
                }
            }
            if let Some(v) = xml_attr_cow(e, b"Color") {
                if let Some(rgb) = parse_css_color(&v) {
                    patch.color = Some(rgb);
                }
            }
        }
        b"Interior" => {
            let pattern = xml_attr_cow(e, b"Pattern");
            let has_pattern = pattern
                .as_deref()
                .is_some_and(|p| !p.is_empty() && !p.eq_ignore_ascii_case("None"));
            if has_pattern {
                if let Some(rgb) = xml_attr_cow(e, b"Color").and_then(|c| parse_css_color(&c)) {
                    patch.fill = Some(Some(rgb));
                }
            } else if pattern
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("None"))
            {
                patch.fill = Some(None);
            }
        }
        b"Border" => {
            let Some(pos) = xml_attr_cow(e, b"Position") else {
                return;
            };
            let side_idx = match pos.as_ref() {
                "Left" => BorderSide::Left.idx(),
                "Right" => BorderSide::Right.idx(),
                "Top" => BorderSide::Top.idx(),
                "Bottom" => BorderSide::Bottom.idx(),
                _ => return,
            };
            let line_style = xml_attr_cow(e, b"LineStyle");
            let weight = xml_attr_cow(e, b"Weight").and_then(|w| w.trim().parse::<u8>().ok());
            let style_code = crate::clipboard_xmlss::xmlss_border_code(line_style.as_deref(), weight);
            let color = xml_attr_cow(e, b"Color")
                .and_then(|c| parse_css_color(&c))
                .unwrap_or([0, 0, 0]);
            patch.borders[side_idx] = if style_code == 0 {
                Some(Border::default())
            } else {
                Some(Border {
                    style: style_code,
                    color,
                })
            };
        }
        b"NumberFormat" => {
            if let Some(fmt) = xml_attr_cow(e, b"Format") {
                patch.format = Some(normalize_xmlss_num_format(&fmt));
            }
        }
        b"Alignment" => {
            if let Some(h) = xml_attr_cow(e, b"Horizontal") {
                patch.halign = Some(match h.as_ref() {
                    "Left" => 1,
                    "Center" => 2,
                    "Right" => 3,
                    "CenterAcrossSelection" => 4,
                    "Distributed" => 5,
                    _ => 0,
                });
            }
            if let Some(v) = xml_attr_cow(e, b"Vertical") {
                // CellStyle.valign: 0 General, 1 Top, 2 Center/Middle, 3 Bottom
                patch.valign = Some(match v.as_ref() {
                    "Top" => 1,
                    "Center" => 2,
                    "Bottom" => 3,
                    _ => 0,
                });
            }
            if let Some(w) = xml_attr_cow(e, b"WrapText") {
                patch.wrap = Some(w == "1" || w.eq_ignore_ascii_case("true"));
            }
            if let Some(s) = xml_attr_cow(e, b"ShrinkToFit") {
                patch.shrink_to_fit = Some(s == "1" || s.eq_ignore_ascii_case("true"));
            }
            if let Some(ind) = xml_usize_attr(e, b"Indent") {
                patch.indent = Some(ind.min(255) as u8);
            }
        }
        _ => {}
    }
}

/// Boundary-safe SpreadsheetML R1C1 -> A1 converter.
///
/// Unlike naive substring replacement, this skips `"..."` strings, `'...'` sheet names,
/// and identifiers (so function names like `SEARCH(...)` or `PERCENTILE(...)` are never
/// corrupted), handles `R[dr]C[dc]` / `R1C1` / `RC`, and passes already-A1 formulas from
/// non-compliant ERP generators through intact.
fn xmlss_r1c1_to_a1(formula: &str, row0: u32, col0: u32) -> String {
    let trimmed = formula.trim();
    let with_eq = if trimmed.starts_with('=') {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(format!("={trimmed}"))
    };
    crate::clipboard_xmlss::convert_r1c1(&with_eq, row0, col0, false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XmlssDataKind {
    String,
    Number,
    Boolean,
    DateTime,
    Error,
}

struct ActiveXmlssCell {
    row: u32,
    col: u32,
    colspan: u32,
    rowspan: u32,
    style_id: u16,
    formula: Option<String>,
    href: Option<String>,
    data_kind: XmlssDataKind,
    had_data: bool,
    text: String,
    comment_author: String,
    comment_text: String,
}

fn parse_xmlss_workbook(xml: &str, ctrl: Option<&LoadControl>) -> Result<Option<Workbook>> {
    check_load_cancelled(ctrl)?;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    // Tolerate minor HTML/ERP quirks inside SpreadsheetML exports (e.g. unquoted or extra attrs)
    reader.config_mut().check_end_names = false;

    let mut wb = Workbook::new_blank();
    wb.sheets.clear();

    let mut style_patches: HashMap<String, XmlssStylePatch> = HashMap::new();
    let mut resolved_styles: HashMap<String, CellStyle> = HashMap::new();
    let mut style_id_map: HashMap<String, u16> = HashMap::new();
    let mut styles_finalized = false;

    let mut in_style = false;
    let mut cur_style_id = String::new();
    let mut cur_style_patch = XmlssStylePatch::default();

    let mut saw_workbook = false;
    let mut saw_workbook_end = false;
    let mut saw_worksheet = false;
    let mut total_cells = 0usize;
    let mut any_formula_missing_cache = false;

    // Active worksheet state
    let mut cur_sheet: Option<Sheet> = None;
    let mut merge_index = PseudoMergeIndex::default();
    let mut col_styles: HashMap<u32, u16> = HashMap::new();
    let mut col_cursor = 0usize;
    let mut row_cursor = 0usize;
    let mut cur_row_idx: Option<usize> = None;
    let mut cur_row_span = 1usize;
    let mut cur_row_style: Option<u16> = None;
    let mut next_col = 0usize;

    let mut cur_cell: Option<ActiveXmlssCell> = None;
    let mut in_comment = false;
    let mut data_depth = 0usize;
    let mut comment_data_depth = 0usize;

    let mut finalize_styles = |wb: &mut Workbook,
                               patches: &HashMap<String, XmlssStylePatch>,
                               resolved: &mut HashMap<String, CellStyle>,
                               id_map: &mut HashMap<String, u16>| {
        if styles_finalized {
            return;
        }
        styles_finalized = true;
        let default_style = CellStyle::default_dark();
        for key in patches.keys() {
            let cs = resolve_xmlss_style(key, patches, resolved, 0);
            let sid = if cs == default_style {
                0
            } else {
                wb.styles.intern(cs)
            };
            id_map.insert(key.clone(), sid);
        }
    };

    let mut event_count = 0usize;
    loop {
        event_count += 1;
        if event_count & 1023 == 0 {
            check_load_cancelled(ctrl)?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let n = xml_local(qname.as_ref().as_bytes());
                match n {
                    b"Workbook" => saw_workbook = true,
                    b"Date1904" => wb.date_system = DateSystem::D1904,
                    b"Style" => {
                        in_style = true;
                        cur_style_id = xml_attr_cow(&e, b"ID")
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        cur_style_patch = XmlssStylePatch {
                            parent: xml_attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                            ..Default::default()
                        };
                    }
                    b"Font" | b"Interior" | b"Border" | b"NumberFormat" | b"Alignment"
                        if in_style =>
                    {
                        apply_xmlss_style_elem(n, &e, &mut cur_style_patch);
                    }
                    b"Worksheet" => {
                        finalize_styles(
                            &mut wb,
                            &style_patches,
                            &mut resolved_styles,
                            &mut style_id_map,
                        );
                        saw_worksheet = true;
                        let raw_name = xml_attr_cow(&e, b"Name")
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        let name = sanitize_sheet_name(&raw_name, &wb.sheets, wb.sheets.len());
                        let mut sh = Sheet::new_blank(name);
                        sh.loading = true;
                        cur_sheet = Some(sh);
                        merge_index.clear();
                        col_styles.clear();
                        col_cursor = 0;
                        row_cursor = 0;
                        cur_row_idx = None;
                        cur_row_span = 1;
                        cur_row_style = None;
                        next_col = 0;
                        cur_cell = None;
                        in_comment = false;
                        data_depth = 0;
                        comment_data_depth = 0;
                    }
                    b"Table" => {
                        if let Some(sh) = cur_sheet.as_mut() {
                            if let Some(w_pt) = xml_f32_attr(&e, b"DefaultColumnWidth") {
                                if w_pt > 0.0 {
                                    let px = crate::layout::pt_to_px(w_pt).clamp(8.0, 2000.0);
                                    sh.cols.set_default(px);
                                }
                            }
                            if let Some(h_pt) = xml_f32_attr(&e, b"DefaultRowHeight") {
                                if h_pt > 0.0 {
                                    let px = crate::layout::pt_to_px(h_pt).clamp(6.0, 2000.0);
                                    sh.rows.set_default(px);
                                }
                            }
                        }
                    }
                    b"Column" if cur_sheet.is_some() => {
                        apply_xmlss_column(
                            &e,
                            cur_sheet.as_mut().unwrap(),
                            &style_id_map,
                            &mut col_styles,
                            &mut col_cursor,
                        )?;
                    }
                    b"Row" if cur_sheet.is_some() => {
                        cur_row_idx = None;
                        cur_row_style = None;
                        cur_cell = None;
                        next_col = 0;
                        let sh = cur_sheet.as_mut().unwrap();
                        if let Some((ri, span, rsty)) =
                            begin_xmlss_row(&e, sh, &style_id_map, row_cursor)?
                        {
                            cur_row_idx = Some(ri);
                            cur_row_span = span;
                            cur_row_style = rsty;
                        }
                    }
                    b"Cell" if cur_sheet.is_some() => {
                        if let Some(ri) = cur_row_idx {
                            cur_cell = Some(begin_xmlss_cell(
                                &e,
                                ri,
                                &mut next_col,
                                cur_row_style,
                                &col_styles,
                                &style_id_map,
                            )?);
                        } else {
                            cur_cell = None;
                        }
                    }
                    b"Comment" if cur_cell.is_some() => {
                        in_comment = true;
                        if let Some(c) = cur_cell.as_mut() {
                            if let Some(author) = xml_attr_cow(&e, b"Author") {
                                c.comment_author = author.into_owned();
                            }
                        }
                    }
                    b"Data" if cur_cell.is_some() => {
                        if in_comment {
                            comment_data_depth += 1;
                        } else {
                            if data_depth == 0 {
                                if let Some(c) = cur_cell.as_mut() {
                                    c.data_kind = match xml_attr_cow(&e, b"Type").as_deref() {
                                        Some("Number") => XmlssDataKind::Number,
                                        Some("Boolean") => XmlssDataKind::Boolean,
                                        Some("DateTime") => XmlssDataKind::DateTime,
                                        Some("Error") => XmlssDataKind::Error,
                                        _ => XmlssDataKind::String,
                                    };
                                    c.had_data = true;
                                    c.text.clear();
                                }
                            }
                            data_depth += 1;
                        }
                    }
                    b"br" | b"BR" if data_depth > 0 => {
                        if let Some(c) = cur_cell.as_mut() {
                            c.text.push('\n');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let qname = e.name();
                let n = xml_local(qname.as_ref().as_bytes());
                match n {
                    b"Date1904" => wb.date_system = DateSystem::D1904,
                    b"Style" => {
                        let sid = xml_attr_cow(&e, b"ID")
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        if !sid.is_empty() {
                            style_patches.insert(
                                sid,
                                XmlssStylePatch {
                                    parent: xml_attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    b"Font" | b"Interior" | b"Border" | b"NumberFormat" | b"Alignment"
                        if in_style =>
                    {
                        apply_xmlss_style_elem(n, &e, &mut cur_style_patch);
                    }
                    b"Worksheet" => {
                        finalize_styles(
                            &mut wb,
                            &style_patches,
                            &mut resolved_styles,
                            &mut style_id_map,
                        );
                        saw_worksheet = true;
                        let raw_name = xml_attr_cow(&e, b"Name")
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        let name = sanitize_sheet_name(&raw_name, &wb.sheets, wb.sheets.len());
                        wb.sheets.push(Sheet::new_blank(name));
                    }
                    b"Column" if cur_sheet.is_some() => {
                        apply_xmlss_column(
                            &e,
                            cur_sheet.as_mut().unwrap(),
                            &style_id_map,
                            &mut col_styles,
                            &mut col_cursor,
                        )?;
                    }
                    b"Row" if cur_sheet.is_some() => {
                        cur_row_idx = None;
                        cur_row_style = None;
                        cur_cell = None;
                        let sh = cur_sheet.as_mut().unwrap();
                        if let Some((ri, span, _)) =
                            begin_xmlss_row(&e, sh, &style_id_map, row_cursor)?
                        {
                            row_cursor = ri.saturating_add(span);
                        }
                    }
                    b"Cell" if cur_sheet.is_some() => {
                        if let Some(ri) = cur_row_idx {
                            let cell = begin_xmlss_cell(
                                &e,
                                ri,
                                &mut next_col,
                                cur_row_style,
                                &col_styles,
                                &style_id_map,
                            )?;
                            commit_xmlss_cell(
                                cell,
                                cur_sheet.as_mut().unwrap(),
                                &mut merge_index,
                                &mut wb.styles,
                                wb.date_system,
                                &mut total_cells,
                                &mut any_formula_missing_cache,
                            )?;
                        }
                    }
                    b"br" | b"BR" if data_depth > 0 => {
                        if let Some(c) = cur_cell.as_mut() {
                            c.text.push('\n');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if data_depth > 0 {
                    if let Some(c) = cur_cell.as_mut() {
                        let raw = t.as_ref();
                        if raw.contains('&') {
                            match quick_xml::escape::unescape(raw) {
                                Ok(u) => c.text.push_str(&u),
                                Err(_) => c.text.push_str(raw),
                            }
                        } else {
                            c.text.push_str(raw);
                        }
                    }
                } else if comment_data_depth > 0 {
                    if let Some(c) = cur_cell.as_mut() {
                        let raw = t.as_ref();
                        if raw.contains('&') {
                            match quick_xml::escape::unescape(raw) {
                                Ok(u) => c.comment_text.push_str(&u),
                                Err(_) => c.comment_text.push_str(raw),
                            }
                        } else {
                            c.comment_text.push_str(raw);
                        }
                    }
                }
            }
            Ok(Event::CData(cd)) => {
                let s: &str = cd.as_ref();
                if data_depth > 0 {
                    if let Some(c) = cur_cell.as_mut() {
                        c.text.push_str(s);
                    }
                } else if comment_data_depth > 0 {
                    if let Some(c) = cur_cell.as_mut() {
                        c.comment_text.push_str(s);
                    }
                }
            }
            Ok(Event::GeneralRef(gref)) => {
                let target = if data_depth > 0 {
                    cur_cell.as_mut().map(|c| &mut c.text)
                } else if comment_data_depth > 0 {
                    cur_cell.as_mut().map(|c| &mut c.comment_text)
                } else {
                    None
                };
                if let Some(dst) = target {
                    if let Ok(Some(ch)) = gref.resolve_char_ref() {
                        dst.push(ch);
                    } else {
                        match gref.as_ref() {
                            "amp" => dst.push('&'),
                            "lt" => dst.push('<'),
                            "gt" => dst.push('>'),
                            "quot" => dst.push('"'),
                            "apos" => dst.push('\''),
                            "nbsp" => dst.push(' '),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let qname = e.name();
                let n = xml_local(qname.as_ref().as_bytes());
                match n {
                    b"Style" => {
                        in_style = false;
                        if !cur_style_id.is_empty() {
                            style_patches.insert(
                                std::mem::take(&mut cur_style_id),
                                std::mem::take(&mut cur_style_patch),
                            );
                        }
                    }
                    b"Data" => {
                        if in_comment {
                            comment_data_depth = comment_data_depth.saturating_sub(1);
                        } else {
                            data_depth = data_depth.saturating_sub(1);
                        }
                    }
                    b"Comment" => {
                        in_comment = false;
                        comment_data_depth = 0;
                    }
                    b"Cell" => {
                        if let (Some(cell), Some(sh)) = (cur_cell.take(), cur_sheet.as_mut()) {
                            commit_xmlss_cell(
                                cell,
                                sh,
                                &mut merge_index,
                                &mut wb.styles,
                                wb.date_system,
                                &mut total_cells,
                                &mut any_formula_missing_cache,
                            )?;
                        }
                        in_comment = false;
                        data_depth = 0;
                        comment_data_depth = 0;
                    }
                    b"Row" => {
                        if let Some(ri) = cur_row_idx.take() {
                            row_cursor = ri.saturating_add(cur_row_span);
                        }
                        cur_row_style = None;
                        cur_cell = None;
                    }
                    b"Worksheet" => {
                        if let Some(mut sh) = cur_sheet.take() {
                            sh.loading = false;
                            sh.edited = false;
                            wb.sheets.push(sh);
                        }
                        cur_row_idx = None;
                        cur_row_style = None;
                        cur_cell = None;
                    }
                    b"Workbook" => {
                        saw_workbook_end = true;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                if !saw_workbook_end {
                    bail!(
                        "伪 .xls SpreadsheetML 文件损坏或被截断（偏移 {} 字节）：{e}",
                        reader.buffer_position()
                    );
                }
                break;
            }
            _ => {}
        }
    }

    if saw_workbook && !saw_workbook_end {
        bail!(
            "伪 .xls SpreadsheetML 文件损坏或被截断（缺少 </Workbook> 结束标记，偏移 {} 字节）",
            reader.buffer_position()
        );
    }

    if let Some(mut sh) = cur_sheet.take() {
        sh.loading = false;
        sh.edited = false;
        wb.sheets.push(sh);
    }

    if !saw_workbook || !saw_worksheet || wb.sheets.is_empty() {
        return Ok(None);
    }
    if any_formula_missing_cache {
        check_load_cancelled(ctrl)?;
        crate::formula::recalc_all(&mut wb);
    }
    Ok(Some(wb))
}

/// SpreadsheetML uses one-based explicit indices. Invalid values must never fall
/// back to the implicit cursor, or the next cell can overwrite unrelated data.
fn xmlss_column_index(e: &quick_xml::events::BytesStart<'_>, cursor: usize) -> Result<usize> {
    let col = match xml_attr_cow(e, b"Index") {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(|| {
                anyhow::anyhow!("伪 .xls SpreadsheetML 列号无效（ss:Index），已中止导入")
            })?,
        None => cursor,
    };
    if col >= crate::sync::MAX_COLS as usize {
        bail!(
            "伪 .xls SpreadsheetML 列号超出工作表上限（{} 列），已中止导入",
            crate::sync::MAX_COLS
        );
    }
    if col < cursor {
        bail!("伪 .xls SpreadsheetML 列号回退或重叠，已中止导入以避免数据覆盖");
    }
    Ok(col)
}

/// Span and MergeAcross count additional columns, excluding the starting column.
fn xmlss_column_end(
    e: &quick_xml::events::BytesStart<'_>,
    col: usize,
    attr: &[u8],
) -> Result<usize> {
    let extra = match xml_attr_cow(e, attr) {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| anyhow::anyhow!("伪 .xls SpreadsheetML 列跨度无效，已中止导入"))?,
        None => 0,
    };
    if extra >= crate::sync::MAX_COLS as usize - col {
        bail!(
            "伪 .xls SpreadsheetML 列跨度超出工作表上限（{} 列），已中止导入",
            crate::sync::MAX_COLS
        );
    }
    Ok(col + extra + 1)
}

fn apply_xmlss_column(
    e: &quick_xml::events::BytesStart<'_>,
    sheet: &mut Sheet,
    style_id_map: &HashMap<String, u16>,
    col_styles: &mut HashMap<u32, u16>,
    col_cursor: &mut usize,
) -> Result<()> {
    let c_idx = xmlss_column_index(e, *col_cursor)?;
    let end = xmlss_column_end(e, c_idx, b"Span")?;

    if let Some(w_pt) = xml_f32_attr(e, b"Width") {
        if w_pt > 0.0 {
            let px = crate::layout::pt_to_px(w_pt).clamp(4.0, 2000.0);
            if end - c_idx <= 1024 {
                sheet.cols.set_many((c_idx as u32..end as u32).map(|c| (c, px)));
            }
        }
    }
    if xml_attr_cow(e, b"Hidden").as_deref() == Some("1") && end > c_idx {
        sheet.hidden_cols.insert_range(c_idx as u32, (end - 1) as u32);
    }
    if let Some(sid) = xml_attr_cow(e, b"StyleID")
        .and_then(|id| style_id_map.get(id.as_ref()).copied())
        .filter(|&id| id != 0)
    {
        let cap = (end - c_idx).min(1024);
        for cc in c_idx..(c_idx + cap) {
            col_styles.insert(cc as u32, sid);
        }
    }
    *col_cursor = end;
    Ok(())
}

fn begin_xmlss_row(
    e: &quick_xml::events::BytesStart<'_>,
    sheet: &mut Sheet,
    style_id_map: &HashMap<String, u16>,
    row_cursor: usize,
) -> Result<Option<(usize, usize, Option<u16>)>> {
    let one_based = if let Some(raw) = xml_attr_cow(e, b"Index") {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            row_cursor.saturating_add(1)
        } else if let Ok(v) = trimmed.parse::<usize>() {
            if v == 0 {
                bail!(
                    "伪 .xls SpreadsheetML 行号无效（ss:Index=0），已中止导入以避免数据覆盖或截断"
                );
            }
            v
        } else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            bail!(
                "伪 .xls SpreadsheetML 行号超出工作表上限（{} 行），已中止导入以避免数据覆盖或截断",
                crate::sync::MAX_ROWS
            );
        } else {
            bail!(
                "伪 .xls SpreadsheetML 行号无效（ss:Index=\"{}\"），已中止导入以避免数据覆盖或截断",
                trimmed
            );
        }
    } else {
        row_cursor.saturating_add(1)
    };
    if one_based <= row_cursor {
        bail!("SpreadsheetML 第 {one_based} 行与已导入的前 {row_cursor} 行重叠，请检查行号或跨行设置");
    }
    let ri = one_based - 1;
    if ri >= crate::sync::MAX_ROWS as usize {
        bail!(
            "伪 .xls SpreadsheetML 行号超出工作表上限（{} 行），已中止导入以避免数据覆盖或截断",
            crate::sync::MAX_ROWS
        );
    }
    let span = xml_usize_attr(e, b"Span").unwrap_or(0).saturating_add(1);
    let end = ri.saturating_add(span).min(crate::sync::MAX_ROWS as usize);
    if let Some(h_pt) = xml_f32_attr(e, b"Height") {
        if h_pt > 0.0 {
            let px = crate::layout::pt_to_px(h_pt).clamp(4.0, 2000.0);
            if end - ri <= 1024 {
                sheet.rows.set_many((ri as u32..end as u32).map(|r| (r, px)));
            }
        }
    }
    if xml_attr_cow(e, b"Hidden").as_deref() == Some("1") && end > ri {
        sheet.hidden_rows_user.insert_range(ri as u32, (end - 1) as u32);
    }
    let rsty = xml_attr_cow(e, b"StyleID")
        .and_then(|id| style_id_map.get(id.as_ref()).copied())
        .filter(|&id| id != 0);
    Ok(Some((ri, span, rsty)))
}

fn begin_xmlss_cell(
    e: &quick_xml::events::BytesStart<'_>,
    row_idx: usize,
    next_col: &mut usize,
    row_style: Option<u16>,
    col_styles: &HashMap<u32, u16>,
    style_id_map: &HashMap<String, u16>,
) -> Result<ActiveXmlssCell> {
    let col = xmlss_column_index(e, *next_col)?;
    let end = xmlss_column_end(e, col, b"MergeAcross")?;
    let colspan = (end - col) as u32;
    let down = xml_usize_attr(e, b"MergeDown").unwrap_or(0).saturating_add(1);
    let max_r = (crate::sync::MAX_ROWS as usize).saturating_sub(row_idx);
    let rowspan = down.min(max_r).max(1) as u32;
    *next_col = end;

    let style_id = xml_attr_cow(e, b"StyleID")
        .and_then(|id| style_id_map.get(id.as_ref()).copied())
        .or(row_style)
        .or_else(|| col_styles.get(&(col as u32)).copied())
        .unwrap_or(0);
    let formula = xml_attr_cow(e, b"Formula")
        .filter(|f| !f.trim().is_empty())
        .map(|f| xmlss_r1c1_to_a1(&f, row_idx as u32, col as u32));
    let href = xml_attr_cow(e, b"HRef")
        .filter(|h| !h.trim().is_empty())
        .map(|h| h.into_owned());

    Ok(ActiveXmlssCell {
        row: row_idx as u32,
        col: col as u32,
        colspan,
        rowspan,
        style_id,
        formula,
        href,
        data_kind: XmlssDataKind::String,
        had_data: false,
        text: String::new(),
        comment_author: String::new(),
        comment_text: String::new(),
    })
}

fn commit_xmlss_cell(
    cell: ActiveXmlssCell,
    sheet: &mut Sheet,
    merge_index: &mut PseudoMergeIndex,
    styles: &mut crate::style::StyleTable,
    sys: DateSystem,
    total_cells: &mut usize,
    any_formula_missing_cache: &mut bool,
) -> Result<()> {
    let r = cell.row;
    let c = cell.col;
    let mut style_id = cell.style_id;
    let formula = cell.formula.map(std::sync::Arc::<str>::from);

    let value = if !cell.had_data {
        Value::Empty
    } else {
        match cell.data_kind {
            XmlssDataKind::String => {
                if cell.text.is_empty() {
                    Value::Empty
                } else {
                    Value::Text(cell.text.into())
                }
            }
            XmlssDataKind::Number => {
                let t = cell.text.trim();
                if t.is_empty() {
                    Value::Empty
                } else if let Some(n) = parse_strict_plain_f64(t) {
                    Value::Number(n)
                } else if t.contains(',') {
                    let parsed = crate::input_parse::parse_cell_input(t, "", sys);
                    if matches!(parsed.value, Value::Number(_)) {
                        parsed.value
                    } else {
                        Value::Text(cell.text.into())
                    }
                } else {
                    Value::Text(cell.text.into())
                }
            }
            XmlssDataKind::Boolean => {
                let t = cell.text.trim();
                if t.is_empty() {
                    Value::Empty
                } else {
                    Value::Bool(t == "1" || t.eq_ignore_ascii_case("true"))
                }
            }
            XmlssDataKind::DateTime => {
                let t = cell.text.trim();
                if t.is_empty() {
                    Value::Empty
                } else if let Some((serial, _)) = crate::clipboard_xmlss::iso_to_serial(sys, t) {
                    let existing_fmt = styles.get(style_id).format.trim().to_string();
                    if existing_fmt.is_empty() {
                        let mut cs = styles.get(style_id).clone();
                        let frac = serial - serial.floor();
                        cs.format = if frac.abs() > 1e-6 {
                            "yyyy-mm-dd hh:mm:ss".into()
                        } else {
                            "yyyy-mm-dd".into()
                        };
                        style_id = styles.intern(cs);
                    }
                    Value::Number(serial)
                } else {
                    Value::Text(cell.text.into())
                }
            }
            XmlssDataKind::Error => {
                let t = cell.text.trim();
                if t.is_empty() {
                    Value::Empty
                } else if let Some(ek) = crate::formula::ErrKind::from_text(t) {
                    Value::Error(ek)
                } else {
                    Value::Text(cell.text.into())
                }
            }
        }
    };

    if formula.is_some() && matches!(value, Value::Empty) {
        *any_formula_missing_cache = true;
    }

    let has_content = !matches!(value, Value::Empty) || formula.is_some();
    if has_content {
        if *total_cells >= MAX_PSEUDO_CELLS {
            bail!(
                "伪 .xls 单元格数量超过上限（最多 {} 格），已中止导入以避免截断",
                MAX_PSEUDO_CELLS
            );
        }
        *total_cells += 1;
        sheet.set(r, c, Cell { value, formula });
    }
    if style_id != 0 {
        sheet.set_style_loaded(r, c, style_id);
    }
    if cell.colspan > 1 || cell.rowspan > 1 {
        merge_index.push(sheet, r, c, r + cell.rowspan - 1, c + cell.colspan - 1);
    }
    if let Some(href) = cell.href.as_deref().and_then(make_hyperlink) {
        sheet.hyperlinks.insert((r, c), href);
    }
    let note_txt = cell.comment_text.trim();
    if !note_txt.is_empty() {
        sheet.notes.insert(
            CellRef::new(r, c),
            crate::notes::Note {
                r,
                c,
                text: note_txt.to_string(),
                author: cell.comment_author,
            },
        );
    }
    Ok(())
}

// ============================================================================
// 2. HTML <table> parser
// ============================================================================

fn looks_like_html_table(text: &str) -> bool {
    let head_len = floor_char_boundary(text, 16 * 1024);
    let head = text[..head_len].trim_start();
    let has_html_marker = head.starts_with('<')
        || contains_ascii_ci(head, b"<!doctype html")
        || contains_ascii_ci(head, b"<html")
        || contains_ascii_ci(head, b"<table")
        || contains_ascii_ci(head, b"urn:schemas-microsoft-com:office:excel");
    if !has_html_marker {
        return false;
    }
    contains_tag_ci(text, b"table")
        && (contains_tag_ci(text, b"tr")
            || contains_tag_ci(text, b"td")
            || contains_tag_ci(text, b"th"))
}

#[derive(Default)]
struct HtmlCssRules {
    /// Element defaults (`td`, `th`, `table`, `tr`)
    elements: HashMap<String, String>,
    /// Class rules (`.xl65` -> key `"xl65"`, `td.txt` -> key `"txt"` / `"td.txt"`)
    classes: HashMap<String, String>,
}

impl HtmlCssRules {
    fn parse_all(html: &str) -> Self {
        let mut rules = Self::default();
        let mut pos = 0usize;
        while let Some(rel) = find_ascii_ci(&html[pos..], b"<style") {
            let tag_start = pos + rel;
            let Some(gt_rel) = html[tag_start..].find('>') else {
                break;
            };
            let body_start = tag_start + gt_rel + 1;
            let body_end = find_ascii_ci(&html[body_start..], b"</style")
                .map(|r| body_start + r)
                .unwrap_or(html.len());
            rules.parse_stylesheet(&html[body_start..body_end]);
            pos = body_end;
        }
        rules
    }

    fn parse_stylesheet(&mut self, css: &str) {
        // Strip CSS comments `/* ... */` and HTML-inside-style wrappers `<!--` / `-->`
        let cleaned = strip_css_comments(css);
        let bytes = cleaned.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            // Skip whitespace
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            // Skip @-rules (`@page { ... }`, `@media ... { ... }`, `@charset ...;`)
            if bytes[i] == b'@' {
                while i < bytes.len() && bytes[i] != b'{' && bytes[i] != b';' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b';' {
                    i += 1;
                } else if i < bytes.len() && bytes[i] == b'{' {
                    let mut depth = 1usize;
                    i += 1;
                    while i < bytes.len() && depth > 0 {
                        if bytes[i] == b'{' {
                            depth += 1;
                        } else if bytes[i] == b'}' {
                            depth -= 1;
                        }
                        i += 1;
                    }
                }
                continue;
            }
            let sel_start = i;
            let Some(brace_rel) = cleaned[i..].find('{') else {
                break;
            };
            let brace = i + brace_rel;
            let Some(close_rel) = cleaned[brace + 1..].find('}') else {
                break;
            };
            let close = brace + 1 + close_rel;
            let selectors = cleaned[sel_start..brace].trim();
            let decls = cleaned[brace + 1..close].trim();
            if !decls.is_empty() {
                for raw_sel in selectors.split(',') {
                    let sel = raw_sel.trim().to_ascii_lowercase();
                    if sel.is_empty() {
                        continue;
                    }
                    // Take the last simple selector after combinators/spaces (e.g. `table td.num` -> `td.num`)
                    let last_part = sel
                        .split(|c: char| c.is_ascii_whitespace() || c == '>')
                        .rfind(|s| !s.is_empty())
                        .unwrap_or("");
                    if let Some(cls) = last_part.strip_prefix('.') {
                        let cls = cls.split(':').next().unwrap_or(cls).trim();
                        if !cls.is_empty() {
                            append_css(&mut self.classes, cls, decls);
                        }
                    } else if let Some((tag, cls)) = last_part.split_once('.') {
                        let cls = cls.split(':').next().unwrap_or(cls).trim();
                        if !cls.is_empty() {
                            append_css(&mut self.classes, cls, decls);
                            if !tag.is_empty() {
                                append_css(&mut self.classes, &format!("{tag}.{cls}"), decls);
                            }
                        }
                    } else {
                        let elem = last_part.split(':').next().unwrap_or(last_part).trim();
                        if matches!(elem, "td" | "th" | "tr" | "table") {
                            append_css(&mut self.elements, elem, decls);
                        }
                    }
                }
            }
            i = close + 1;
        }
    }
}

fn append_css(map: &mut HashMap<String, String>, key: &str, decls: &str) {
    let entry = map.entry(key.to_string()).or_default();
    if !entry.is_empty() && !entry.ends_with(';') {
        entry.push(';');
    }
    entry.push_str(decls);
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let b = css.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i..].starts_with(b"/*") {
            if let Some(end) = css[i + 2..].find("*/") {
                i = i + 2 + end + 2;
                continue;
            }
            break;
        }
        if b[i..].starts_with(b"<!--") {
            i += 4;
            continue;
        }
        if b[i..].starts_with(b"-->") {
            i += 3;
            continue;
        }
        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_html_sheet_name(html: &str, file_stem: Option<&str>) -> String {
    // 1. Excel HTML `<x:Name>...</x:Name>`
    if let Some(pos) = find_ascii_ci(html, b"<x:name>") {
        let start = pos + 8;
        if let Some(end_rel) = find_ascii_ci(&html[start..], b"</x:name>") {
            let raw = decode_html_entities(&html[start..start + end_rel]);
            let t = raw.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    // 2. `<title>...</title>`
    if let Some(pos) = find_ascii_ci(html, b"<title") {
        if let Some(gt) = html[pos..].find('>') {
            let start = pos + gt + 1;
            if let Some(end_rel) = find_ascii_ci(&html[start..], b"</title") {
                let raw = decode_html_entities(&html[start..start + end_rel]);
                let t = raw.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
    }
    file_stem.unwrap_or("Sheet1").to_string()
}

/// Extract an HTML attribute value (`name="val"`, `name='val'`, or `name=val`) with
/// proper attribute-name boundary checks (so `align` does not match `valign`).
fn html_attr_value(tag_head: &str, name_lower: &[u8]) -> Option<String> {
    let hb = tag_head.as_bytes();
    let n = name_lower.len();
    if hb.len() <= n + 1 {
        return None;
    }
    // Skip tag name `<td`
    let mut i = 1usize;
    while i < hb.len() && !hb[i].is_ascii_whitespace() && hb[i] != b'>' && hb[i] != b'/' {
        i += 1;
    }
    while i < hb.len() {
        while i < hb.len() && hb[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= hb.len() || hb[i] == b'>' || hb[i] == b'/' {
            break;
        }
        let kstart = i;
        while i < hb.len()
            && !hb[i].is_ascii_whitespace()
            && hb[i] != b'='
            && hb[i] != b'>'
            && hb[i] != b'/'
        {
            i += 1;
        }
        let key = &hb[kstart..i];
        while i < hb.len() && hb[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < hb.len() && hb[i] == b'=' {
            i += 1;
            while i < hb.len() && hb[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < hb.len() && (hb[i] == b'"' || hb[i] == b'\'') {
                let q = hb[i];
                i += 1;
                let vstart = i;
                while i < hb.len() && hb[i] != q {
                    i += 1;
                }
                let slice = &tag_head[vstart..i];
                if i < hb.len() {
                    i += 1;
                }
                Some(slice)
            } else {
                let vstart = i;
                while i < hb.len() && !hb[i].is_ascii_whitespace() && hb[i] != b'>' {
                    i += 1;
                }
                Some(&tag_head[vstart..i])
            }
        } else {
            None
        };
        if key.len() == n && starts_with_ascii_ci(key, name_lower) {
            return Some(decode_html_entities(val.unwrap_or("")));
        }
    }
    None
}

fn html_has_attr(tag_head: &str, name_lower: &[u8]) -> bool {
    html_attr_value(tag_head, name_lower).is_some()
}

/// Find the end of an HTML start tag `>` while respecting quoted attribute values
/// (e.g. `style="font-family:'>'"` or `title="a>b"`).
fn find_html_tag_close(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut quote: Option<u8> = None;
    for (idx, &ch) in b.iter().enumerate() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                b'"' | b'\'' => quote = Some(ch),
                b'>' => return Some(idx),
                _ => {}
            },
        }
    }
    None
}

/// Locate the boundary terminating the current `<td>`/`<th>` cell while properly
/// tracking nested `<table>...</table>` depth so inner tables never prematurely
/// truncate an outer cell.
fn find_html_cell_end(slice: &str) -> (usize, usize) {
    let b = slice.as_bytes();
    let mut pos = 0usize;
    let mut nested_table_depth = 0usize;

    while pos < b.len() {
        let Some(rel) = b[pos..].iter().position(|&c| c == b'<') else {
            return (b.len(), 0);
        };
        let at = pos + rel;
        let rest = &b[at..];

        // Skip HTML comments
        if rest.starts_with(b"<!--") {
            if let Some(end) = slice[at + 4..].find("-->") {
                pos = at + 4 + end + 3;
                continue;
            }
            return (b.len(), 0);
        }

        if is_open_tag(rest, b"table") {
            nested_table_depth += 1;
            pos = at + 6;
            continue;
        }
        if is_close_tag(rest, b"table") {
            if nested_table_depth > 0 {
                nested_table_depth -= 1;
                pos = at + 7;
                continue;
            }
            return (at, 0);
        }
        if nested_table_depth == 0 {
            if is_close_tag(rest, b"td") || is_close_tag(rest, b"th") {
                let adv = rest
                    .iter()
                    .position(|&c| c == b'>')
                    .map(|p| p + 1)
                    .unwrap_or(rest.len());
                return (at, adv);
            }
            if is_open_tag(rest, b"td")
                || is_open_tag(rest, b"th")
                || is_open_tag(rest, b"tr")
                || is_close_tag(rest, b"tr")
            {
                return (at, 0);
            }
        }
        pos = at + 1;
    }
    (b.len(), 0)
}

#[inline]
fn is_open_tag(rest: &[u8], tag_lower: &[u8]) -> bool {
    let n = tag_lower.len();
    rest.len() > n + 1
        && rest[0] == b'<'
        && starts_with_ascii_ci(&rest[1..], tag_lower)
        && matches!(
            rest[1 + n],
            b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'
        )
}

#[inline]
fn is_close_tag(rest: &[u8], tag_lower: &[u8]) -> bool {
    let n = tag_lower.len();
    rest.len() > n + 2
        && rest[0] == b'<'
        && rest[1] == b'/'
        && starts_with_ascii_ci(&rest[2..], tag_lower)
        && matches!(rest[2 + n], b'>' | b' ' | b'\t' | b'\r' | b'\n')
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let mut ent = String::new();
        while let Some(&n) = chars.peek() {
            if n == ';' || ent.len() > 14 || n == '&' || n == '<' || n.is_whitespace() {
                break;
            }
            ent.push(n);
            chars.next();
        }
        if chars.peek() == Some(&';') {
            chars.next();
            let decoded = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = ent.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match ent.as_str() {
                    "nbsp" | "NBSP" => Some(' '),
                    "amp" | "AMP" => Some('&'),
                    "lt" | "LT" => Some('<'),
                    "gt" | "GT" => Some('>'),
                    "quot" | "QUOT" => Some('"'),
                    "apos" => Some('\''),
                    "yen" => Some('¥'),
                    "euro" => Some('€'),
                    "pound" => Some('£'),
                    "copy" => Some('©'),
                    "reg" => Some('®'),
                    "times" => Some('×'),
                    "divide" => Some('÷'),
                    "plusmn" => Some('±'),
                    "mdash" => Some('—'),
                    "ndash" => Some('–'),
                    "ldquo" => Some('“'),
                    "rdquo" => Some('”'),
                    "lsquo" => Some('‘'),
                    "rsquo" => Some('’'),
                    "hellip" => Some('…'),
                    "middot" => Some('·'),
                    "ensp" | "emsp" | "thinsp" => Some(' '),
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

fn css_hides(css: &str) -> bool {
    let is = |name: &str, value: &str| {
        parse_css_prop(css, name).is_some_and(|v| {
            v.split_whitespace().next().is_some_and(|v| v.eq_ignore_ascii_case(value))
        })
    };
    is("display", "none") || is("visibility", "hidden")
}

/// Which markup of a cell the page does not show.
struct Hidden<'a> {
    rules: &'a HtmlCssRules,
    /// Excel hides the part of a long text that does not fit its column; it still belongs to
    /// the cell.
    keep: bool,
}

impl<'a> Hidden<'a> {
    fn new(html: &str, rules: &'a HtmlCssRules) -> Self {
        Self { rules, keep: contains_ascii_ci(html, b"content=\"microsoft excel") }
    }

    fn tag(&self, tag: &str) -> bool {
        html_has_attr(tag, b"hidden")
            || html_attr_value(tag, b"style").is_some_and(|style| css_hides(&style))
            || html_attr_value(tag, b"class").is_some_and(|class| {
                let name = tag[1..].split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
                class.split_whitespace().any(|class| {
                    let class = class.to_ascii_lowercase();
                    let scoped = format!("{}.{class}", name.to_ascii_lowercase());
                    [class, scoped]
                        .iter()
                        .any(|key| self.rules.classes.get(key).is_some_and(|css| css_hides(css)))
                })
            })
    }

    /// Where the hidden element opened by `inner[at..after]` ends.
    fn skip(&self, inner: &str, at: usize, after: usize) -> Option<usize> {
        let tag = &inner[at..after];
        if self.keep || !self.tag(tag) || tag.ends_with("/>") {
            return None;
        }
        let name: Vec<u8> = tag.as_bytes()[1..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .map(u8::to_ascii_lowercase)
            .collect();
        if name.is_empty() || matches!(name.as_slice(), b"br" | b"input" | b"img" | b"hr") {
            return None;
        }
        let (mut depth, mut pos) = (1usize, after);
        while let Some(rel) = inner[pos..].find('<') {
            let from = pos + rel;
            let rest = &inner.as_bytes()[from..];
            let Some(len) = find_html_tag_close(&inner[from..]) else { break };
            pos = from + 1;
            if is_open_tag(rest, &name) {
                depth += 1;
                pos = from + len + 1;
            } else if is_close_tag(rest, &name) {
                depth -= 1;
                pos = from + len + 1;
                if depth == 0 {
                    return Some(pos);
                }
            }
        }
        // Never closed: everything up to the end of the cell is hidden.
        Some(inner.len())
    }
}

/// The chosen option of a drop-down list, which is all of it that a page shows.
fn selected_option(list: &str) -> &str {
    let mut first = None;
    let mut at = 0;
    while let Some(from) = find_ascii_ci(&list[at..], b"<option").map(|r| at + r) {
        let Some(len) = find_html_tag_close(&list[from..]) else { break };
        let tag = &list[from..=from + len];
        let body = &list[from + len + 1..];
        let body = &body[..body.find('<').unwrap_or(body.len())];
        if html_has_attr(tag, b"selected") {
            return body.trim();
        }
        first.get_or_insert(body.trim());
        at = from + len + 1;
    }
    first.unwrap_or("")
}

struct ExtractedInner {
    text: String,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: Option<[u8; 3]>,
    href: Option<String>,
}

/// Strip HTML tags inside a `<td>`/`<th>`, converting `<br>` and block closings to `\n`,
/// decoding entities, collapsing raw source indentation whitespace, and harvesting
/// basic inline semantic tags (`<b>`, `<i>`, `<u>`, `<s>`, `<font color>`, `<a href>`).
fn extract_html_cell_inner(inner: &str, hidden: &Hidden<'_>) -> ExtractedInner {
    let mut out = String::with_capacity(inner.len());
    let mut bold = false;
    let mut italic = false;
    let mut underline = false;
    let mut strike = false;
    let mut color = None;
    let mut href = None;

    let b = inner.as_bytes();
    let mut i = 0usize;
    let mut saw_text = false;

    while i < b.len() {
        if b[i] == b'<' {
            let rest = &b[i..];
            // Strip HTML comments
            if rest.starts_with(b"<!--") {
                if let Some(end) = inner[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            // Skip embedded `<script>` or `<style>` inside a cell
            if is_open_tag(rest, b"script") {
                i = find_ascii_ci(&inner[i + 7..], b"</script>")
                    .map(|r| i + 7 + r + 9)
                    .unwrap_or(b.len());
                continue;
            }
            if is_open_tag(rest, b"style") {
                i = find_ascii_ci(&inner[i + 6..], b"</style>")
                    .map(|r| i + 6 + r + 8)
                    .unwrap_or(b.len());
                continue;
            }
            let Some(gt_rel) = find_html_tag_close(&inner[i..]) else {
                break;
            };
            let tag = &inner[i..=i + gt_rel];
            let tb = tag.as_bytes();
            if let Some(end) = hidden.skip(inner, i, i + gt_rel + 1) {
                i = end;
                continue;
            }
            if is_open_tag(tb, b"select") {
                let from = i + gt_rel + 1;
                let len = find_ascii_ci(&inner[from..], b"</select").unwrap_or(inner.len() - from);
                out.push_str(selected_option(&inner[from..from + len]));
                saw_text = true;
                i = from + len;
                continue;
            }
            if is_open_tag(tb, b"br") {
                out.push('\n');
            } else if is_close_tag(tb, b"p")
                || is_close_tag(tb, b"div")
                || is_close_tag(tb, b"tr")
                || is_close_tag(tb, b"li")
            {
                if saw_text && !out.ends_with('\n') {
                    out.push('\n');
                }
            } else if is_open_tag(tb, b"b") || is_open_tag(tb, b"strong") {
                bold = true;
            } else if is_open_tag(tb, b"i") || is_open_tag(tb, b"em") {
                italic = true;
            } else if is_open_tag(tb, b"u") {
                underline = true;
            } else if is_open_tag(tb, b"s")
                || is_open_tag(tb, b"del")
                || is_open_tag(tb, b"strike")
            {
                strike = true;
            } else if is_open_tag(tb, b"font") {
                if color.is_none() {
                    color = html_attr_value(tag, b"color").and_then(|c| parse_css_color(&c));
                }
            } else if is_open_tag(tb, b"a") {
                if href.is_none() {
                    href = html_attr_value(tag, b"href");
                }
            } else if is_open_tag(tb, b"span") {
                if color.is_none() {
                    if let Some(st) = html_attr_value(tag, b"style") {
                        color = parse_css_prop(&st, "color").and_then(|v| parse_css_color(&v));
                    }
                }
            }
            i += gt_rel + 1;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap();
        if ch == '\r' || ch == '\n' || ch == '\t' {
            // Collapse raw HTML source indentation whitespace to a single space
            if !out.ends_with([' ', '\n']) && !out.is_empty() {
                out.push(' ');
            }
        } else {
            if !ch.is_whitespace() {
                saw_text = true;
            }
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    let decoded = decode_html_entities(&out);
    // Clean up whitespace around explicit `\n` line breaks while preserving internal spaces.
    let text = if decoded.contains('\n') {
        let lines: Vec<&str> = decoded.split('\n').map(str::trim).collect();
        let trimmed_lines = trim_empty_edge_lines(&lines);
        trimmed_lines.join("\n")
    } else {
        decoded.trim().to_string()
    };

    ExtractedInner {
        text,
        bold,
        italic,
        underline,
        strike,
        color,
        href,
    }
}

fn trim_empty_edge_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let start = lines.iter().position(|l| !l.is_empty()).unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map(|p| p + 1)
        .unwrap_or(start);
    &lines[start..end]
}

/// Iterate `key: value` CSS declarations cleanly, respecting quotes (`"..."` / `'...'`).
fn iter_css_decls(css: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = css.as_bytes();
    let mut i = 0usize;
    let mut start = 0usize;
    let mut quote: Option<u8> = None;

    let mut push_decl = |segment: &str| {
        if let Some((k, v)) = segment.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_end_matches("!important").trim();
            if !key.is_empty() && !val.is_empty() {
                out.push((key, val.to_string()));
            }
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b';' => {
                    push_decl(&css[start..i]);
                    start = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    if start < css.len() {
        push_decl(&css[start..]);
    }
    out
}

fn parse_css_prop(css: &str, prop_lower: &str) -> Option<String> {
    let mut found = None;
    for (k, v) in iter_css_decls(css) {
        if k == prop_lower {
            found = Some(v);
        }
    }
    found
}

fn clean_mso_number_format(raw: &str) -> String {
    let unquoted = raw.trim().trim_matches(['"', '\'']).trim();
    // Unescape CSS backslash escapes (`\@` -> `@`, `yyyy\-mm\-dd` -> `yyyy-mm-dd`,
    // `\#\,\#\#0\.00` -> `#,##0.00`, and 4..=6 hex CSS unicode escapes like `\0022` -> `"`).
    let mut out = String::with_capacity(unquoted.len());
    let chars: Vec<char> = unquoted.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            let mut hex_end = i + 1;
            while hex_end < chars.len()
                && hex_end - (i + 1) < 6
                && chars[hex_end].is_ascii_hexdigit()
            {
                hex_end += 1;
            }
            let hex_len = hex_end - (i + 1);
            if hex_len >= 4 {
                let hex_str: String = chars[i + 1..hex_end].iter().collect();
                if let Some(ch) = u32::from_str_radix(&hex_str, 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    out.push(ch);
                    i = hex_end;
                    if i < chars.len() && chars[i] == ' ' {
                        i += 1;
                    }
                    continue;
                }
            }
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    normalize_xmlss_num_format(&out)
}

fn parse_css_border_value(val: &str) -> Option<Border> {
    let low = val.trim().to_ascii_lowercase();
    if low.is_empty() || low.starts_with("none") || low == "0" || low.starts_with("0px") || low.starts_with("0pt") {
        return Some(Border::default());
    }
    let mut style_code: u8 = 1; // thin
    let mut color = [0u8; 3];
    for tok in low.split_whitespace() {
        if tok == "none" || tok == "hidden" {
            return Some(Border::default());
        } else if tok == "double" {
            style_code = Border::from_ooxml_name("double");
        } else if tok == "dashed" {
            style_code = Border::from_ooxml_name("dashed");
        } else if tok == "dotted" {
            style_code = Border::from_ooxml_name("dotted");
        } else if tok == "thick" {
            style_code = Border::from_ooxml_name("thick");
        } else if tok == "medium" {
            style_code = Border::from_ooxml_name("medium");
        } else if let Some(px) = parse_css_length_px(tok) {
            if px <= 0.01 {
                return Some(Border::default());
            } else if px >= 2.5 {
                style_code = Border::from_ooxml_name("thick");
            } else if px >= 1.75 {
                style_code = Border::from_ooxml_name("medium");
            }
        } else if let Some(rgb) = parse_css_color(tok) {
            color = rgb;
        }
    }
    Some(Border {
        style: style_code,
        color,
    })
}

fn parse_css_length_px(tok: &str) -> Option<f32> {
    let t = tok.trim().to_ascii_lowercase();
    if let Some(v) = t.strip_suffix("px") {
        v.trim().parse::<f32>().ok().filter(|n| n.is_finite())
    } else if let Some(v) = t.strip_suffix("pt") {
        v.trim()
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|pt| pt * 96.0 / 72.0)
    } else {
        t.parse::<f32>().ok().filter(|n| n.is_finite())
    }
}

fn parse_css_font_size_pt(val: &str) -> Option<f32> {
    let t = val.trim().to_ascii_lowercase();
    if let Some(v) = t.strip_suffix("pt") {
        v.trim()
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite() && (4.0..=200.0).contains(n))
    } else if let Some(v) = t.strip_suffix("px") {
        v.trim()
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite() && (5.0..=266.0).contains(n))
            .map(|px| (px * 72.0 / 96.0 * 2.0).round() / 2.0)
    } else {
        None
    }
}

fn apply_css_to_cell_style(css: &str, cs: &mut CellStyle) {
    for (k, v) in iter_css_decls(css) {
        let low = v.to_ascii_lowercase();
        match k.as_str() {
            "font-weight" => {
                if low.contains("bold") {
                    cs.bold = true;
                } else if low == "normal" {
                    cs.bold = false;
                } else if let Ok(w) = low.parse::<u32>() {
                    cs.bold = w >= 600;
                }
            }
            "font-style" => {
                cs.italic = low.contains("italic") || low.contains("oblique");
            }
            "text-decoration" | "text-decoration-line" => {
                if low.contains("underline") {
                    cs.underline = true;
                }
                if low.contains("line-through") {
                    cs.strikethrough = true;
                }
                if low == "none" {
                    cs.underline = false;
                    cs.strikethrough = false;
                }
            }
            "font-family" => {
                if let Some(first) = v.split(',').next() {
                    let norm = normalize_font(first.trim().trim_matches(['"', '\'']));
                    if !norm.is_empty() {
                        cs.font = norm;
                    }
                }
            }
            "font-size" => {
                if let Some(pt) = parse_css_font_size_pt(&v) {
                    cs.size = pt;
                }
            }
            "color" => {
                if let Some(rgb) = parse_css_color(&v) {
                    cs.color = rgb;
                }
            }
            "background-color" => {
                if low == "transparent" || low == "none" {
                    cs.fill = None;
                } else if let Some(rgb) = parse_css_color(&v) {
                    cs.fill = Some(rgb);
                }
            }
            "background" => {
                if low == "transparent" || low == "none" {
                    cs.fill = None;
                } else if let Some(rgb) = parse_css_color(&v) {
                    cs.fill = Some(rgb);
                } else {
                    // Shorthand `background: #ffff00 none repeat`
                    for tok in v.split_whitespace() {
                        if let Some(rgb) = parse_css_color(tok) {
                            cs.fill = Some(rgb);
                            break;
                        }
                    }
                }
            }
            "text-align" => {
                cs.halign = if low.starts_with("left") {
                    1
                } else if low.starts_with("center") {
                    2
                } else if low.starts_with("right") {
                    3
                } else {
                    cs.halign
                };
            }
            "vertical-align" => {
                cs.valign = if low.starts_with("top") {
                    1
                } else if low.starts_with("middle") || low.starts_with("center") {
                    2
                } else if low.starts_with("bottom") {
                    3
                } else {
                    cs.valign
                };
            }
            "white-space" => {
                cs.wrap = low.contains("normal")
                    || low.contains("pre-wrap")
                    || low.contains("pre-line");
            }
            "border" => {
                if let Some(b) = parse_css_border_value(&v) {
                    cs.border = [b; 4];
                }
            }
            "border-left" => {
                if let Some(b) = parse_css_border_value(&v) {
                    cs.border[BorderSide::Left.idx()] = b;
                }
            }
            "border-right" => {
                if let Some(b) = parse_css_border_value(&v) {
                    cs.border[BorderSide::Right.idx()] = b;
                }
            }
            "border-top" => {
                if let Some(b) = parse_css_border_value(&v) {
                    cs.border[BorderSide::Top.idx()] = b;
                }
            }
            "border-bottom" => {
                if let Some(b) = parse_css_border_value(&v) {
                    cs.border[BorderSide::Bottom.idx()] = b;
                }
            }
            "mso-number-format" | "vnd.ms-excel.numberformat" => {
                cs.format = clean_mso_number_format(&v);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ActiveHtmlSpan {
    /// Inclusive last row index occupied by this `rowspan` (`cell_r + rowspan - 1`).
    end_row: u32,
    /// Inclusive start column index (`cell_c`).
    col_start: u32,
    /// Exclusive end column index (`cell_c + colspan`).
    col_end: u32,
}

fn parse_html_workbook(
    html: &str,
    file_stem: Option<&str>,
    ctrl: Option<&LoadControl>,
) -> Result<Option<Workbook>> {
    let mut wb = Workbook::new_blank();
    wb.sheets.clear();
    let mut formulas = HtmlFormulas::default();
    let name = extract_html_sheet_name(html, file_stem);
    if !parse_html_sheet(html, &name, &mut wb, &mut formulas, ctrl)? {
        return Ok(None);
    }
    formulas.finish(&mut wb, ctrl)?;
    Ok(Some(wb))
}

/// Every page of a web archive becomes a worksheet.
fn parse_web_archive(
    archive: &mhtml::Archive,
    file_stem: Option<&str>,
    ctrl: Option<&LoadControl>,
) -> Result<Option<Workbook>> {
    let mut wb = Workbook::new_blank();
    wb.sheets.clear();
    let mut formulas = HtmlFormulas::default();
    let mut any = false;
    for page in &archive.pages {
        let name = page.name.clone().unwrap_or_else(|| extract_html_sheet_name(&page.html, file_stem));
        if parse_html_sheet(&page.html, &name, &mut wb, &mut formulas, ctrl)? {
            any = true;
        } else if page.name.is_some() {
            let name = sanitize_sheet_name(&name, &wb.sheets, wb.sheets.len());
            wb.sheets.push(Sheet::new_blank(name));
        }
    }
    if !any {
        return Ok(None);
    }
    formulas.finish(&mut wb, ctrl)?;
    Ok(Some(wb))
}

/// The columns a `<col>` stands for, and their width.
fn html_col_width(tag: &str) -> (u32, Option<f32>) {
    let span = html_attr_value(tag, b"span")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 256);
    let width = html_attr_value(tag, b"width").and_then(|w| parse_css_length_px(&w)).or_else(|| {
        html_attr_value(tag, b"style")
            .and_then(|st| parse_css_prop(&st, "width"))
            .and_then(|w| parse_css_length_px(&w))
    });
    (span, width)
}

/// Formulas that still need a result.
#[derive(Default)]
struct HtmlFormulas {
    missing_cache: bool,
    /// One logical workbook may span multiple web archive pages.
    written: usize,
    /// Cells whose text starts with `=`, as `(sheet, row, column, text)`.
    typed: Vec<(usize, u32, u32, Arc<str>)>,
}

// Unresolved prose can parse as a name or as the intersection of names.
// A reference may legitimately propagate #NAME? from an earlier cell.
fn html_formula_has_reference(node: &crate::formula::Node) -> bool {
    use crate::formula::Node;
    match node {
        Node::Ref(_) | Node::Spill(_) | Node::Range(..) => true,
        Node::Func(_, args) | Node::Union(args) => args.iter().any(html_formula_has_reference),
        Node::Implicit(a) | Node::Percent(a) | Node::Unary(_, a) => html_formula_has_reference(a),
        Node::DynRange(a, b) | Node::Intersect(a, b) | Node::Binary(_, a, b) => {
            html_formula_has_reference(a) || html_formula_has_reference(b)
        }
        _ => false,
    }
}

impl HtmlFormulas {
    fn finish(self, wb: &mut Workbook, ctrl: Option<&LoadControl>) -> Result<()> {
        if self.missing_cache {
            check_load_cancelled(ctrl)?;
            crate::formula::recalc_all(wb);
        }
        // `=hello world` is text that happens to start with `=`.
        for (sheet, r, c, text) in self.typed {
            if let Some(sheet) = wb.sheets.get_mut(sheet)
                && sheet.value(r, c) == Value::Error(crate::formula::ErrKind::Name)
                && !crate::formula::parse(&text[1..]).is_ok_and(|expr| html_formula_has_reference(&expr))
            {
                sheet.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
            }
        }
        Ok(())
    }
}

/// Appends the tables of one page as a worksheet, if there are any.
fn parse_html_sheet(
    html: &str,
    sheet_name: &str,
    wb: &mut Workbook,
    formulas: &mut HtmlFormulas,
    ctrl: Option<&LoadControl>,
) -> Result<bool> {
    check_load_cancelled(ctrl)?;
    let css_rules = HtmlCssRules::parse_all(html);
    let hidden = Hidden::new(html, &css_rules);
    let (flat, gaps) = tables::flatten(html, &hidden);
    let mut gaps = gaps.into_iter().peekable();
    let html = flat.as_ref();

    let mut sheet = Sheet::new_blank(sanitize_sheet_name(sheet_name, &wb.sheets, wb.sheets.len()));
    sheet.loading = true;
    let mut merge_index = PseudoMergeIndex::default();

    let default_style = CellStyle::default_dark();
    let limit = MAX_PSEUDO_CELLS;
    #[cfg(test)]
    let limit = crate::capacity::expansion_cost::limit("html.cells", limit);
    let mut any_row_seen = false;
    let mut row_hidden = false;

    // Active `rowspan` column intervals within the current `<table>`:
    // strictly disjoint and kept sorted by `col_start` — O(1) memory per merged cell
    // regardless of `rowspan * colspan`.
    let mut active_spans: Vec<ActiveHtmlSpan> = Vec::new();
    let mut cur_row: u32 = 0;
    let mut in_table = false;
    let mut table_has_border = false;
    let mut in_row = false;
    let mut row_has_cells = false;
    let mut cur_col: u32 = 0;
    let mut cur_row_css = String::new();
    let mut col_idx_hint: u32 = 0;

    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut iter_count = 0usize;

    while i < bytes.len() {
        iter_count += 1;
        if iter_count & 1023 == 0 {
            check_load_cancelled(ctrl)?;
        }
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel;
        let rest = &bytes[i..];

        // Skip HTML comments
        if rest.starts_with(b"<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                continue;
            }
            break;
        }
        // Skip <style> / <script> / <xml> blocks so their contents are never scanned as table markup
        if is_open_tag(rest, b"style") {
            i = find_ascii_ci(&html[i + 6..], b"</style")
                .and_then(|r| {
                    let s = i + 6 + r;
                    find_html_tag_close(&html[s..]).map(|g| s + g + 1)
                })
                .unwrap_or(bytes.len());
            continue;
        }
        if is_open_tag(rest, b"script") {
            i = find_ascii_ci(&html[i + 7..], b"</script")
                .and_then(|r| {
                    let s = i + 7 + r;
                    find_html_tag_close(&html[s..]).map(|g| s + g + 1)
                })
                .unwrap_or(bytes.len());
            continue;
        }
        if is_open_tag(rest, b"xml") {
            i = find_ascii_ci(&html[i + 4..], b"</xml")
                .and_then(|r| {
                    let s = i + 4 + r;
                    find_html_tag_close(&html[s..]).map(|g| s + g + 1)
                })
                .unwrap_or(bytes.len());
            continue;
        }

        if is_open_tag(rest, b"table") {
            let Some(gt) = find_html_tag_close(&html[i..]) else {
                break;
            };
            if in_table && in_row {
                if row_has_cells {
                    cur_row = cur_row.saturating_add(1);
                }
                active_spans.retain(|s| s.end_row >= cur_row);
                in_row = false;
                row_has_cells = false;
            }
            if !in_table {
                // Starting a new top-level <table>: advance past any lingering rowspans from prior table
                if let Some(max_occ) = active_spans.iter().map(|s| s.end_row).max() {
                    cur_row = cur_row.max(max_occ.saturating_add(1));
                }
                active_spans.clear();
                in_table = true;
                let tag = &html[i..=i + gt];
                table_has_border = html_attr_value(tag, b"border")
                    .is_some_and(|b| {
                        let t = b.trim().to_ascii_lowercase();
                        !t.is_empty() && t != "0" && t != "0px" && t != "none"
                    });
                col_idx_hint = 0;
            }
            i += gt + 1;
            continue;
        }

        if is_close_tag(rest, b"table") {
            if in_row {
                if row_has_cells {
                    cur_row = cur_row.saturating_add(1);
                }
                in_row = false;
                row_has_cells = false;
            }
            if let Some(max_occ) = active_spans.iter().map(|s| s.end_row).max() {
                cur_row = cur_row.max(max_occ.saturating_add(1));
            }
            active_spans.clear();
            in_table = false;
            table_has_border = false;
            cur_row_css.clear();
            i += find_html_tag_close(&html[i..]).map(|p| p + 1).unwrap_or(1);
            continue;
        }

        if in_table && is_open_tag(rest, b"col") {
            let Some(gt) = find_html_tag_close(&html[i..]) else {
                break;
            };
            let tag = &html[i..=i + gt];
            let (span, width_px) = html_col_width(tag);
            if let Some(px) = width_px {
                let px = px.clamp(12.0, 1200.0);
                for offset in 0..span {
                    let col = col_idx_hint.saturating_add(offset);
                    if col < crate::sync::MAX_COLS {
                        sheet.cols.set_many(std::iter::once((col, px)));
                    }
                }
            }
            col_idx_hint = col_idx_hint.saturating_add(span);
            i += gt + 1;
            continue;
        }

        if is_open_tag(rest, b"tr") {
            let Some(gt) = find_html_tag_close(&html[i..]) else {
                break;
            };
            let tag = &html[i..=i + gt];
            if in_row {
                if row_has_cells {
                    cur_row = cur_row.saturating_add(1);
                }
                active_spans.retain(|s| s.end_row >= cur_row);
            }
            in_table = true;
            in_row = true;
            row_has_cells = false;
            cur_col = 0;
            cur_row_css.clear();
            row_hidden = hidden.tag(tag);

            if let Some(elem_css) = css_rules.elements.get("tr") {
                cur_row_css.push_str(elem_css);
                cur_row_css.push(';');
            }
            if let Some(cls) = html_attr_value(tag, b"class") {
                for name in cls.split_whitespace() {
                    let low = name.to_ascii_lowercase();
                    if let Some(css) = css_rules.classes.get(&low) {
                        cur_row_css.push_str(css);
                        cur_row_css.push(';');
                    }
                }
            }
            if let Some(bg) = html_attr_value(tag, b"bgcolor") {
                cur_row_css.push_str("background-color:");
                cur_row_css.push_str(&bg);
                cur_row_css.push(';');
            }
            if let Some(st) = html_attr_value(tag, b"style") {
                cur_row_css.push_str(&st);
                cur_row_css.push(';');
            }
            if cur_row < crate::sync::MAX_ROWS {
                if let Some(h_px) = html_attr_value(tag, b"height")
                    .and_then(|h| parse_css_length_px(&h))
                    .or_else(|| {
                        parse_css_prop(&cur_row_css, "height").and_then(|h| parse_css_length_px(&h))
                    })
                {
                    let px = h_px.clamp(8.0, 800.0);
                    sheet.rows.set_many(std::iter::once((cur_row, px)));
                }
            }
            i += gt + 1;
            continue;
        }

        if is_close_tag(rest, b"tr") {
            if in_row {
                if row_has_cells {
                    cur_row = cur_row.saturating_add(1);
                }
                active_spans.retain(|s| s.end_row >= cur_row);
                in_row = false;
                row_has_cells = false;
                cur_row_css.clear();
            }
            i += find_html_tag_close(&html[i..]).map(|p| p + 1).unwrap_or(1);
            continue;
        }

        let is_th = is_open_tag(rest, b"th");
        let is_td = !is_th && is_open_tag(rest, b"td");
        if is_td || is_th {
            let Some(gt) = find_html_tag_close(&html[i..]) else {
                break;
            };
            let tag_start = i;
            let tag_head = &html[i..=i + gt];
            let body_start = i + gt + 1;
            let Some(tail) = html.get(body_start..) else {
                break;
            };
            let (end_rel, adv) = find_html_cell_end(tail);
            let inner = tail.get(..end_rel).unwrap_or("");
            i = (body_start + end_rel + adv).min(bytes.len());

            if !in_row {
                in_table = true;
                in_row = true;
                row_hidden = false;
                cur_col = 0;
            }
            if cur_row >= crate::sync::MAX_ROWS {
                bail!(
                    "伪 .xls HTML 表格行数超过工作表上限（{} 行），已中止导入以避免截断",
                    crate::sync::MAX_ROWS
                );
            }
            any_row_seen = true;
            row_has_cells = true;

            while let Some((offset, col)) = gaps.next_if(|(offset, _)| *offset <= tag_start) {
                if offset == tag_start { cur_col = cur_col.max(col); }
            }
            // Advance `cur_col` past any cells occupied by previous rows' `rowspan`.
            active_spans.retain(|s| s.end_row >= cur_row);
            let mut span_idx = active_spans.partition_point(|s| s.col_end <= cur_col);
            while let Some(span) = active_spans.get(span_idx) {
                if span.col_start > cur_col {
                    break;
                }
                cur_col = span.col_end;
                span_idx += 1;
            }
            if cur_col >= crate::sync::MAX_COLS {
                bail!(
                    "伪 .xls HTML 表格列数超过工作表上限（{} 列），已中止导入以避免截断",
                    crate::sync::MAX_COLS
                );
            }

            let raw_colspan = html_attr_value(tag_head, b"colspan")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(1)
                .max(1);
            let raw_rowspan = html_attr_value(tag_head, b"rowspan")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(1)
                .clamp(1, MAX_HTML_ROWSPAN);

            let max_c = crate::sync::MAX_COLS.saturating_sub(cur_col);
            let max_r = crate::sync::MAX_ROWS.saturating_sub(cur_row);
            let mut colspan = raw_colspan.min(max_c).max(1);
            let rowspan = raw_rowspan.min(max_r).max(1);

            // Prevent colspan from running into an already-occupied rowspan cell on the current row.
            if let Some(next_span) = active_spans.get(span_idx) {
                colspan = colspan.min(next_span.col_start - cur_col);
            }

            let cell_r = cur_row;
            let cell_c = cur_col;
            cur_col = cur_col.saturating_add(colspan);

            // Record spanned interval for subsequent rows in O(1) memory.
            if rowspan > 1 {
                let new_span = ActiveHtmlSpan {
                    end_row: cell_r + rowspan - 1,
                    col_start: cell_c,
                    col_end: cell_c + colspan,
                };
                let insert_at = active_spans.partition_point(|s| s.col_start < new_span.col_start);
                active_spans.insert(insert_at, new_span);
            }

            // Build cascaded CellStyle
            let mut cs = default_style.clone();
            if table_has_border || html_has_attr(tag_head, tables::BORDER_MARK.as_bytes()) {
                cs.set_all_borders(1, [0, 0, 0]);
            }
            if is_th {
                cs.bold = true;
                cs.halign = 2; // Center
            }
            let tag_key = if is_th { "th" } else { "td" };
            if let Some(css) = css_rules.elements.get(tag_key) {
                apply_css_to_cell_style(css, &mut cs);
            }
            if !cur_row_css.is_empty() {
                apply_css_to_cell_style(&cur_row_css, &mut cs);
            }
            if let Some(cls) = html_attr_value(tag_head, b"class") {
                for name in cls.split_whitespace() {
                    let low = name.to_ascii_lowercase();
                    if let Some(css) = css_rules.classes.get(&low) {
                        apply_css_to_cell_style(css, &mut cs);
                    }
                    let scoped = format!("{tag_key}.{low}");
                    if let Some(css) = css_rules.classes.get(&scoped) {
                        apply_css_to_cell_style(css, &mut cs);
                    }
                }
            }
            // Legacy HTML attributes on <td>/<th>
            if let Some(align) = html_attr_value(tag_head, b"align") {
                match align.trim().to_ascii_lowercase().as_str() {
                    "left" => cs.halign = 1,
                    "center" => cs.halign = 2,
                    "right" => cs.halign = 3,
                    _ => {}
                }
            }
            if let Some(valign) = html_attr_value(tag_head, b"valign") {
                match valign.trim().to_ascii_lowercase().as_str() {
                    "top" => cs.valign = 1,
                    "middle" | "center" => cs.valign = 2,
                    "bottom" => cs.valign = 3,
                    _ => {}
                }
            }
            if let Some(bg) = html_attr_value(tag_head, b"bgcolor") {
                if let Some(rgb) = parse_css_color(&bg) {
                    cs.fill = Some(rgb);
                }
            }
            // Inline `style="..."` wins over class & legacy attributes
            if let Some(inline_style) = html_attr_value(tag_head, b"style") {
                apply_css_to_cell_style(&inline_style, &mut cs);
            }

            let extracted = extract_html_cell_inner(inner, &hidden);
            if extracted.bold {
                cs.bold = true;
            }
            if extracted.italic {
                cs.italic = true;
            }
            if extracted.underline {
                cs.underline = true;
            }
            if extracted.strike {
                cs.strikethrough = true;
            }
            if let Some(rgb) = extracted.color {
                cs.color = rgb;
            }
            if extracted.text.contains('\n') {
                cs.wrap = true;
            }

            // Optional Excel HTML formula attribute `x:fmla="=SUM(A1:A5)"`
            let mut formula = html_attr_value(tag_head, b"x:fmla")
                .filter(|f| !f.trim().is_empty())
                .map(|f| {
                    let a1 = xmlss_r1c1_to_a1(&f, cell_r, cell_c);
                    std::sync::Arc::<str>::from(a1)
                });
            // Text that starts with `=` is a formula, as it is when Excel opens the page.
            let typed = formula.is_none()
                && cs.format.trim() != "@"
                && !html_has_attr(tag_head, b"x:str")
                && extracted.text.len() > 1
                && extracted.text.starts_with('=')
                && unwrap_excel_text_formula_literal(&extracted.text).is_none()
                && crate::formula::parse(&extracted.text[1..]).is_ok();
            if typed {
                let text: Arc<str> = extracted.text.as_str().into();
                formulas.typed.push((wb.sheets.len(), cell_r, cell_c, text.clone()));
                formula = Some(text);
            }

            // Determine cell value respecting `x:str`, `x:num`, `x:bool`, `x:err`, `mso-number-format:@`,
            // and leading-zero / >15-digit preservation.
            let mut quote_prefix = false;
            let value = if typed {
                Value::Empty
            } else if let Some(err_s) = html_attr_value(tag_head, b"x:err") {
                crate::formula::ErrKind::from_text(err_s.trim())
                    .map(Value::Error)
                    .unwrap_or_else(|| Value::Text(extracted.text.clone().into()))
            } else if let Some(bool_s) = html_attr_value(tag_head, b"x:bool") {
                let t = bool_s.trim();
                let src = if t.is_empty() { extracted.text.trim() } else { t };
                Value::Bool(src == "1" || src.eq_ignore_ascii_case("true"))
            } else if html_has_attr(tag_head, b"x:str") {
                let raw_attr = html_attr_value(tag_head, b"x:str").unwrap_or_default();
                let chosen = if !raw_attr.is_empty() {
                    raw_attr
                } else {
                    extracted.text.clone()
                };
                if chosen.is_empty() {
                    Value::Empty
                } else {
                    Value::Text(chosen.into())
                }
            } else if let Some(num_attr) = html_attr_value(tag_head, b"x:num") {
                if cs.format.trim() == "@" {
                    let chosen = if !extracted.text.is_empty() {
                        extracted.text.as_str()
                    } else {
                        num_attr.trim()
                    };
                    if chosen.is_empty() {
                        Value::Empty
                    } else {
                        Value::Text(chosen.into())
                    }
                } else {
                    let attr_trimmed = num_attr.trim();
                    if !attr_trimmed.is_empty() {
                        if is_leading_zero_or_long_id(attr_trimmed) {
                            Value::Text(attr_trimmed.into())
                        } else if let Some(n) = parse_strict_plain_f64(attr_trimmed) {
                            Value::Number(n)
                        } else {
                            let src = if !extracted.text.is_empty() {
                                extracted.text.as_str()
                            } else {
                                attr_trimmed
                            };
                            let (v, auto_fmt, qp) = coerce_pseudo_text_cell(
                                src,
                                &cs.format,
                                wb.date_system,
                                true,
                            );
                            quote_prefix = qp;
                            if cs.format.is_empty() {
                                if let Some(af) = auto_fmt {
                                    cs.format = af;
                                }
                            }
                            v
                        }
                    } else {
                        let (v, auto_fmt, qp) = coerce_pseudo_text_cell(
                            &extracted.text,
                            &cs.format,
                            wb.date_system,
                            true,
                        );
                        quote_prefix = qp;
                        if cs.format.is_empty() {
                            if let Some(af) = auto_fmt {
                                cs.format = af;
                            }
                        }
                        v
                    }
                }
            } else {
                let (v, auto_fmt, qp) =
                    coerce_pseudo_text_cell(&extracted.text, &cs.format, wb.date_system, true);
                quote_prefix = qp;
                if cs.format.is_empty() {
                    if let Some(af) = auto_fmt {
                        cs.format = af;
                    }
                }
                v
            };

            if formula.is_some() && matches!(value, Value::Empty) {
                formulas.missing_cache = true;
            }

            let has_content = !matches!(value, Value::Empty) || formula.is_some();
            if has_content {
                if formulas.written >= limit {
                    bail!(
                        "伪 .xls HTML 表格单元格数量超过上限（最多 {} 格），已中止导入以避免截断",
                        MAX_PSEUDO_CELLS
                    );
                }
                formulas.written += 1;
                if row_hidden {
                    sheet.hidden_rows_user.insert_range(cell_r, cell_r);
                }
                #[cfg(test)]
                crate::capacity::expansion_cost::add("html.written", 1);
                sheet.set(cell_r, cell_c, Cell { value, formula });
            }

            if cs != default_style || quote_prefix {
                let sid = wb
                    .styles
                    .intern_with_ext(cs, Default::default(), None, quote_prefix);
                if sid != 0 {
                    sheet.set_style_loaded(cell_r, cell_c, sid);
                }
            }
            if colspan > 1 || rowspan > 1 {
                merge_index.push(
                    &mut sheet,
                    cell_r,
                    cell_c,
                    cell_r + rowspan - 1,
                    cell_c + colspan - 1,
                );
            }
            if let Some(link) = extracted.href.as_deref().and_then(make_hyperlink) {
                sheet.hyperlinks.insert((cell_r, cell_c), link);
            }
            continue;
        }

        i += 1;
    }

    if !any_row_seen {
        return Ok(false);
    }

    sheet.loading = false;
    sheet.edited = false;
    wb.sheets.push(sheet);
    Ok(true)
}

// ============================================================================
// 3. TSV / CSV disguised as `.xls`
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EuDecimalSignal {
    None,
    UnambiguousEu { has_dot_thousands: bool },
    AmbiguousComma3,
    UnambiguousUs,
}

#[derive(Clone, Copy, Debug, Default)]
struct EuColumnMode {
    decimal_comma: bool,
    dot_thousands: bool,
}

fn eu_decimals_suffix(decimals: usize, max_d: usize) -> String {
    let d = decimals.min(max_d);
    if d == 0 {
        String::new()
    } else {
        let mut s = String::with_capacity(d + 1);
        s.push('.');
        for _ in 0..d {
            s.push('0');
        }
        s
    }
}

fn strip_eu_currency_suffix(s: &str) -> Option<(String, &str)> {
    let s = s.trim_end();
    if let Some(rest) = s.strip_suffix('€') {
        return Some(("€".to_string(), rest.trim_end()));
    }
    if let Some(rest) = s.strip_suffix('£') {
        return Some(("[$£-809]".to_string(), rest.trim_end()));
    }
    if let Some(rest) = s.strip_suffix('$') {
        return Some(("$".to_string(), rest.trim_end()));
    }
    if let Some(rest) = s.strip_suffix('¥').or_else(|| s.strip_suffix('￥')) {
        return Some(("¥".to_string(), rest.trim_end()));
    }
    if let Some((head, tail)) = s.rsplit_once(|c: char| c.is_whitespace()) {
        match tail {
            "EUR" | "USD" | "GBP" | "CHF" | "CNY" | "PLN" | "SEK" | "NOK" | "DKK" | "CZK" => {
                return Some((format!("[${tail}] "), head.trim_end()));
            }
            _ => {}
        }
    }
    None
}

/// Parse a European decimal-comma (and optional dot-thousands) numeric body.
/// Returns `(value, has_dot_thousands, decimals, is_unambiguous_eu)`.
fn parse_eu_core_number(
    s: &str,
    allow_dot_only_thousands: bool,
) -> Option<(f64, bool, usize, bool)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest.trim_start())
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest.trim_start())
    } else {
        (false, s)
    };
    if body.is_empty() {
        return None;
    }

    if let Some((int_part, frac_part)) = body.split_once(',') {
        if int_part.is_empty()
            || frac_part.is_empty()
            || frac_part.contains(',')
            || frac_part.contains('.')
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let (clean_int, has_dot_thousands) = if int_part.contains('.') {
            let mut groups = int_part.split('.');
            let first = groups.next()?;
            if first.is_empty()
                || first.len() > 3
                || first.starts_with('0')
                || !first.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let mut buf = String::with_capacity(int_part.len());
            buf.push_str(first);
            let mut count = 0usize;
            for g in groups {
                if g.len() != 3 || !g.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                buf.push_str(g);
                count += 1;
            }
            if count == 0 {
                return None;
            }
            (buf, true)
        } else {
            if !int_part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Reject multi-digit leading-zero integer parts (`00,123`, `01,50`) so IDs stay text.
            if int_part.len() > 1 && int_part.starts_with('0') {
                return None;
            }
            (int_part.to_string(), false)
        };
        let mut num_str = String::with_capacity(clean_int.len() + frac_part.len() + 2);
        if neg {
            num_str.push('-');
        }
        num_str.push_str(&clean_int);
        num_str.push('.');
        num_str.push_str(frac_part);
        let raw_val = num_str.parse::<f64>().ok()?;
        if !raw_val.is_finite() {
            return None;
        }
        let val = if raw_val == 0.0 { 0.0 } else { raw_val };
        // Unambiguous EU decimal comma: cannot be a valid single-comma US thousands integer.
        let is_unambiguous_eu =
            has_dot_thousands || int_part == "0" || int_part.len() > 3 || frac_part.len() != 3;
        return Some((val, has_dot_thousands, frac_part.len(), is_unambiguous_eu));
    }

    if body.contains('.') {
        let mut groups = body.split('.');
        let first = groups.next()?;
        if first.is_empty()
            || first.len() > 3
            || first.starts_with('0')
            || !first.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let mut buf = String::with_capacity(body.len());
        buf.push_str(first);
        let mut count = 0usize;
        for g in groups {
            if g.len() != 3 || !g.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            buf.push_str(g);
            count += 1;
        }
        if count >= 2 || (count == 1 && allow_dot_only_thousands) {
            let mut num_str = String::with_capacity(buf.len() + 1);
            if neg {
                num_str.push('-');
            }
            num_str.push_str(&buf);
            let raw_val = num_str.parse::<f64>().ok()?;
            if !raw_val.is_finite() {
                return None;
            }
            let val = if raw_val == 0.0 { 0.0 } else { raw_val };
            // A single dot may be a decimal point. Two or more valid groups
            // establish the column's thousands separator even without cents.
            return Some((val, true, 0, count >= 2));
        }
    }

    None
}

/// Parse a European decimal-comma cell (plain, percent, currency prefix/suffix, or accounting parens).
/// Returns `(value, auto_format, is_unambiguous_eu, has_dot_thousands)`.
fn parse_eu_decimal_cell(
    t: &str,
    allow_dot_only_thousands: bool,
) -> Option<(Value, Option<String>, bool, bool)> {
    let t = t.trim();
    if t.is_empty() {
        return None;
    }

    // 1. Accounting parentheses: `(12,50)`, `(1.234,56)`, `(€12,50)`, `€(12,50)`, `(12,50 €)`, `(12,5%)`
    let mut outer_sym: Option<String> = None;
    let paren_inner = if let Some(inner) = t.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        Some(inner.trim())
    } else if let Some((sym, rest)) = crate::currency::strip_currency_input_prefix(t) {
        let rest = rest.trim();
        if let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            outer_sym = Some(sym);
            Some(inner.trim())
        } else {
            None
        }
    } else {
        None
    };
    if let Some(body) = paren_inner {
        if body.is_empty() || body.starts_with('-') || body.starts_with('+') {
            return None;
        }
        if outer_sym.is_none() {
            if let Some(pct_body) = body.strip_suffix('%') {
                let (val, has_dot_thousands, decimals, unambig) =
                    parse_eu_core_number(pct_body.trim(), allow_dot_only_thousands)?;
                let dec = eu_decimals_suffix(decimals, 4);
                let fmt = format!("0{dec}%;(0{dec}%)");
                let out = if val == 0.0 { 0.0 } else { -val / 100.0 };
                return Some((Value::Number(out), Some(fmt), unambig, has_dot_thousands));
            }
        }
        let (sym, num_part) = if let Some(s) = outer_sym {
            (Some(s), body)
        } else if let Some((s, rest)) = crate::currency::strip_currency_input_prefix(body) {
            (Some(s), rest.trim())
        } else if let Some((s, rest)) = strip_eu_currency_suffix(body) {
            (Some(s), rest.trim())
        } else {
            (None, body)
        };
        if num_part.is_empty() || num_part.starts_with('-') || num_part.starts_with('+') {
            return None;
        }
        let (val, has_dot_thousands, decimals, unambig) =
            parse_eu_core_number(num_part, allow_dot_only_thousands)?;
        let dec = eu_decimals_suffix(decimals, 4);
        let fmt = if let Some(s) = sym {
            format!("{s}#,##0{dec};({s}#,##0{dec})")
        } else if has_dot_thousands {
            format!("#,##0{dec};(#,##0{dec})")
        } else {
            format!("0{dec};(0{dec})")
        };
        let out = if val == 0.0 { 0.0 } else { -val };
        return Some((Value::Number(out), Some(fmt), unambig, has_dot_thousands));
    }

    // 2. Percent: `12,5%`, `-0,125%`, `12,5 %`
    if let Some(pct_body) = t.strip_suffix('%') {
        let (val, has_dot_thousands, decimals, unambig) =
            parse_eu_core_number(pct_body.trim(), allow_dot_only_thousands)?;
        let fmt = format!("0{}%", eu_decimals_suffix(decimals, 4));
        let out = if val == 0.0 { 0.0 } else { val / 100.0 };
        return Some((Value::Number(out), Some(fmt), unambig, has_dot_thousands));
    }

    // 3. Prefix currency: `€12,50`, `-€1.234,56`, `EUR 12,50`, `€-12,50`
    let (leading_neg, rest_after_sign) = if let Some(r) = t.strip_prefix('-') {
        (true, r.trim_start())
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r.trim_start())
    } else {
        (false, t)
    };
    if let Some((sym, after_sym)) = crate::currency::strip_currency_input_prefix(rest_after_sign) {
        let num_part = after_sym.trim();
        if !num_part.is_empty()
            && !(leading_neg && (num_part.starts_with('-') || num_part.starts_with('+')))
        {
            if let Some((mut val, has_dot_thousands, decimals, unambig)) =
                parse_eu_core_number(num_part, allow_dot_only_thousands)
            {
                if leading_neg && val != 0.0 {
                    val = -val;
                }
                let fmt = format!("{sym}#,##0{}", eu_decimals_suffix(decimals, 4));
                return Some((Value::Number(val), Some(fmt), unambig, has_dot_thousands));
            }
        }
    }

    // 4. Suffix currency: `12,50 €`, `-1.234,56 €`, `12,50 EUR`
    if let Some((sym, before_sym)) = strip_eu_currency_suffix(t) {
        if let Some((val, has_dot_thousands, decimals, unambig)) =
            parse_eu_core_number(before_sym.trim(), allow_dot_only_thousands)
        {
            let fmt = format!("{sym}#,##0{}", eu_decimals_suffix(decimals, 4));
            return Some((Value::Number(val), Some(fmt), unambig, has_dot_thousands));
        }
    }

    // 5. Plain European decimal-comma / dot-thousands number
    let (val, has_dot_thousands, decimals, unambig) =
        parse_eu_core_number(t, allow_dot_only_thousands)?;
    let fmt = has_dot_thousands.then(|| format!("#,##0{}", eu_decimals_suffix(decimals, 4)));
    Some((Value::Number(val), fmt, unambig, has_dot_thousands))
}

fn strip_us_numeric_wrappers(t: &str) -> &str {
    let mut s = t.trim();
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        s = inner.trim();
    } else if let Some((_, rest)) = crate::currency::strip_currency_input_prefix(s) {
        let rest = rest.trim();
        if let Some(inner) = rest.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
            s = inner.trim();
        }
    }
    if let Some(pct) = s.strip_suffix('%') {
        s = pct.trim();
    }
    if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
        s = rest.trim_start();
    }
    if let Some((_, after_sym)) = crate::currency::strip_currency_input_prefix(s) {
        s = after_sym.trim();
    }
    if let Some((_, before_sym)) = strip_eu_currency_suffix(s) {
        s = before_sym.trim();
    }
    if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
        s = rest.trim_start();
    }
    s
}

fn classify_semicolon_cell_locale(raw: &str) -> EuDecimalSignal {
    let t = raw.trim();
    if t.is_empty()
        || raw.starts_with('\'')
        || t.starts_with('=')
        || is_leading_zero_or_long_id(t)
    {
        return EuDecimalSignal::None;
    }

    if let Some((_, _, is_unambiguous_eu, has_dot_thousands)) = parse_eu_decimal_cell(t, false) {
        if is_unambiguous_eu {
            return EuDecimalSignal::UnambiguousEu { has_dot_thousands };
        }
        if t.contains(',') {
            return EuDecimalSignal::AmbiguousComma3;
        }
    }

    let core = strip_us_numeric_wrappers(t);
    if core.is_empty() {
        return EuDecimalSignal::None;
    }
    let has_comma = core.contains(',');
    let has_dot = core.contains('.');
    if has_comma && has_dot {
        if core.find(',') < core.find('.')
            && matches!(
                crate::input_parse::parse_cell_input(t, "", DateSystem::D1900).value,
                Value::Number(_)
            )
        {
            return EuDecimalSignal::UnambiguousUs;
        }
    } else if has_comma && !has_dot {
        if core.matches(',').count() >= 2
            && matches!(
                crate::input_parse::parse_cell_input(t, "", DateSystem::D1900).value,
                Value::Number(_)
            )
        {
            return EuDecimalSignal::UnambiguousUs;
        }
    } else if has_dot && !has_comma && core.matches('.').count() == 1 {
        if let Some((i, f)) = core.split_once('.') {
            if !f.is_empty()
                && f.bytes().all(|b| b.is_ascii_digit())
                && i.bytes().all(|b| b.is_ascii_digit())
                && !(i.len() > 1 && i.starts_with('0'))
            {
                let ambig_dot3 = (1..=3).contains(&i.len()) && !i.starts_with('0') && f.len() == 3;
                if !ambig_dot3 {
                    return EuDecimalSignal::UnambiguousUs;
                }
            }
        }
    }

    EuDecimalSignal::None
}

fn detect_european_decimal_columns(
    cells: &[(u32, u32, String)],
    max_cols: usize,
    ctrl: Option<&LoadControl>,
) -> Result<Vec<EuColumnMode>> {
    if max_cols == 0 {
        return Ok(Vec::new());
    }
    let mut col_eu = vec![0usize; max_cols];
    let mut col_us = vec![0usize; max_cols];
    let mut col_dot_thousands = vec![false; max_cols];
    let mut table_eu = 0usize;
    let mut table_us = 0usize;
    for (idx, (_, c, raw)) in cells.iter().enumerate() {
        if idx & 1023 == 0 {
            check_load_cancelled(ctrl)?;
        }
        let c_idx = *c as usize;
        match classify_semicolon_cell_locale(raw) {
            EuDecimalSignal::UnambiguousEu { has_dot_thousands } => {
                col_eu[c_idx] += 1;
                table_eu += 1;
                if has_dot_thousands {
                    col_dot_thousands[c_idx] = true;
                }
            }
            EuDecimalSignal::UnambiguousUs => {
                col_us[c_idx] += 1;
                table_us += 1;
            }
            EuDecimalSignal::AmbiguousComma3 | EuDecimalSignal::None => {}
        }
    }

    let mut modes = Vec::with_capacity(max_cols);
    for c in 0..max_cols {
        let decimal_comma =
            (col_eu[c] > 0 && col_us[c] == 0) || (col_us[c] == 0 && table_eu > 0 && table_us == 0);
        let dot_thousands = decimal_comma && col_dot_thousands[c];
        modes.push(EuColumnMode {
            decimal_comma,
            dot_thousands,
        });
    }
    Ok(modes)
}

/// Keep only populated fields. Even a valid sparse file can have millions of
/// delimiters, so neither blank fields nor blank rows get a String/Vec slot.
struct DelimitedCells {
    cells: Vec<(u32, u32, String)>,
    max_cols: usize,
}

fn collect_delimited_cells(
    text: &str,
    delim: char,
    strict: bool,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Option<DelimitedCells>> {
    use crate::csv::FieldScanError;

    let mut data = DelimitedCells {
        cells: Vec::new(),
        max_cols: 0,
    };
    let mut row = 0u32;
    let mut col = 0u32;
    let mut multi = 0u32;
    let mut populated_second = 0u32;
    let mut has_second = false;
    let mut widths = HashMap::<u32, u32>::new();
    let result =
        crate::csv::visit_fields_while(text, delim, '"', strict, &mut check, |field, last| {
            let empty = field.trim().is_empty();
            if last && col == 0 && (field.is_empty() || (strict && empty)) {
                return Ok(());
            }
            if row >= crate::sync::MAX_ROWS {
                bail!(
                    "伪 .xls 文本行数超过工作表上限（{} 行），已中止导入以避免截断",
                    crate::sync::MAX_ROWS
                );
            }
            // A delimiter after the last column starts one more field, even at EOF.
            if !last && col + 1 >= crate::sync::MAX_COLS {
                bail!(
                    "伪 .xls 文本列数超过工作表上限（{} 列），已中止导入以避免截断",
                    crate::sync::MAX_COLS
                );
            }
            if !empty {
                if data.cells.len() >= MAX_PSEUDO_CELLS {
                    bail!(
                        "伪 .xls 文本单元格数量超过上限（最多 {} 格），已中止导入以避免截断",
                        MAX_PSEUDO_CELLS
                    );
                }
                has_second |= col > 0;
                data.cells.push((row, col, field));
            }
            col += 1;
            if last {
                data.max_cols = data.max_cols.max(col as usize);
                if col >= 2 {
                    multi += 1;
                    *widths.entry(col).or_default() += 1;
                }
                populated_second += u32::from(has_second);
                has_second = false;
                row += 1;
                col = 0;
            }
            Ok(())
        });
    match result {
        Err(FieldScanError::Stopped(err)) => return Err(err),
        Err(FieldScanError::Syntax(_)) if delim == '\t' && strict => {
            // Drop partial output before retrying ERP exports with malformed quoting.
            drop(data);
            return collect_delimited_cells(text, delim, false, check);
        }
        Err(FieldScanError::Syntax(_)) => return Ok(None),
        Ok(()) => {}
    }
    let tabular = if delim == '\t' {
        multi > 0 && multi * 2 >= row
    } else {
        // Keep the prose guard and allow sparse report titles/footers.
        let mode = widths.values().copied().max().unwrap_or(0);
        mode >= 2 && mode * 2 >= row && populated_second >= 2
    };
    Ok(tabular.then_some(data))
}

fn try_parse_delimited_workbook(
    text: &str,
    file_stem: Option<&str>,
    ctrl: Option<&LoadControl>,
) -> Result<Option<(Workbook, PseudoXlsKind)>> {
    check_load_cancelled(ctrl)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // Reject XML/HTML fragments that failed proper markup parsing, plus JSON/RTF.
    if trimmed.starts_with("<?xml")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<HTML")
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
    {
        return Ok(None);
    }

    let mut chosen = None;
    for (delim, kind) in sniff_tabular_candidates(text, ctrl)? {
        check_load_cancelled(ctrl)?;
        if let Some(data) =
            collect_delimited_cells(text, delim, true, || check_load_cancelled(ctrl))?
        {
            chosen = Some((data, delim, kind));
            break;
        }
    }
    let Some((data, delim, kind)) = chosen else {
        return Ok(None);
    };

    let eu_cols = if delim == ';' {
        detect_european_decimal_columns(&data.cells, data.max_cols, ctrl)?
    } else {
        Vec::new()
    };

    let mut wb = Workbook::new_blank();
    wb.sheets.clear();
    let sheet_name = sanitize_sheet_name(file_stem.unwrap_or("Sheet1"), &[], 0);
    let mut sheet = Sheet::new_blank(sheet_name);
    sheet.loading = true;

    let default_style = CellStyle::default_dark();
    let mut total_cells = 0usize;
    for (idx, (r_idx, c_idx, raw)) in data.cells.into_iter().enumerate() {
        if idx & 1023 == 0 {
            check_load_cancelled(ctrl)?;
        }
        let eu_mode = eu_cols.get(c_idx as usize).copied().unwrap_or_default();
        let (value, auto_fmt, quote_prefix) =
            coerce_pseudo_text_cell_with_eu(&raw, "", wb.date_system, true, eu_mode);
        if matches!(value, Value::Empty) {
            continue;
        }
        total_cells += 1;
        sheet.set(
            r_idx,
            c_idx,
            Cell {
                value,
                formula: None,
            },
        );
        if auto_fmt.is_some() || quote_prefix {
            let mut cs = default_style.clone();
            if let Some(fmt) = auto_fmt {
                cs.format = fmt;
            }
            let sid = wb
                .styles
                .intern_with_ext(cs, Default::default(), None, quote_prefix);
            if sid != 0 {
                sheet.set_style_loaded(r_idx, c_idx, sid);
            }
        }
    }

    if total_cells == 0 {
        return Ok(None);
    }

    sheet.loading = false;
    sheet.edited = false;
    wb.sheets.push(sheet);
    Ok(Some((wb, kind)))
}

/// Count unquoted occurrences of `delim` in a single line.
fn count_unquoted_delim(line: &str, delim: char, ctrl: Option<&LoadControl>) -> Result<usize> {
    let mut in_quotes = false;
    let mut count = 0usize;
    let mut chars = line.chars().peekable();
    let mut ticks = 0usize;
    while let Some(c) = chars.next() {
        if ticks & 8191 == 0 {
            check_load_cancelled(ctrl)?;
        }
        ticks += 1;
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = false;
                }
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == delim {
            count += 1;
        }
    }
    Ok(count)
}

/// Score a CSV delimiter (`,` or `;`) by full-row & header column-count consistency
/// across `sample_lines`. Higher tuple wins; ties preserve the order in `candidates` (`,` before `;`).
fn score_csv_delimiter(counts: &[usize]) -> Option<(bool, bool, usize, usize, usize)> {
    let multi = counts.iter().filter(|&&c| c >= 1).count();
    if multi < 2 || multi * 2 < counts.len() {
        return None;
    }
    let mut freq: HashMap<usize, usize> = HashMap::new();
    for &c in counts {
        if c >= 1 {
            *freq.entry(c).or_insert(0) += 1;
        }
    }
    let (mode_delim, mode_count) = freq
        .into_iter()
        .max_by_key(|&(delim_count, rows)| (rows, delim_count))?;
    let all_match_mode = mode_count == counts.len();
    let header_matches_mode = counts.first().copied() == Some(mode_delim);
    Some((
        all_match_mode,
        header_matches_mode,
        mode_count,
        multi,
        mode_delim,
    ))
}

fn sniff_tabular_candidates(
    text: &str,
    ctrl: Option<&LoadControl>,
) -> Result<Vec<(char, PseudoXlsKind)>> {
    let mut sample_lines = Vec::new();
    for (i, line) in text.split(['\r', '\n']).enumerate() {
        if i & 1023 == 0 {
            check_load_cancelled(ctrl)?;
        }
        let line = line.trim_end();
        if !line.is_empty() {
            sample_lines.push(line);
            if sample_lines.len() == 32 {
                break;
            }
        }
    }
    if sample_lines.is_empty() {
        return Ok(Vec::new());
    }

    // Priority 1: Tab-delimited (classic ERP / bank / Excel Unicode Text `.xls`)
    let mut tab_lines = 0usize;
    for line in &sample_lines {
        tab_lines += usize::from(count_unquoted_delim(line, '\t', ctrl)? > 0);
    }
    if tab_lines >= 1 && (sample_lines.len() == 1 || tab_lines * 2 >= sample_lines.len()) {
        return Ok(vec![('\t', PseudoXlsKind::Tsv)]);
    }

    // Priority 2: Comma or Semicolon CSV (requires >= 2 rows to distinguish from prose!)
    // Score BOTH `,` and `;` across all sampled lines rather than picking first-match `,`,
    // so semicolon-delimited exports with European decimal commas (`12,50`) select `;` cleanly.
    if sample_lines.len() < 2 {
        return Ok(Vec::new());
    }
    let mut scored: Vec<(char, (bool, bool, usize, usize, usize))> = Vec::with_capacity(2);
    for delim in [',', ';'] {
        let counts = sample_lines
            .iter()
            .map(|line| count_unquoted_delim(line, delim, ctrl))
            .collect::<Result<Vec<_>>>()?;
        if let Some(score) = score_csv_delimiter(&counts) {
            scored.push((delim, score));
        }
    }
    if let [(_, comma), (_, semicolon)] = scored.as_slice() {
        // A headerless table of decimal-comma amounts can have *more* commas
        // than field separators. Prefer the stable numeric interpretation only
        // when both candidates describe every sampled row equally well.
        let amounts = comma.0 && semicolon.0 && sample_lines.iter().all(|line| {
            let mut saw_amount = false;
            for field in line.split(';').filter(|f| f.contains(',')) {
                if field.len() > 128 || !matches!(
                    classify_semicolon_cell_locale(field.trim()),
                    EuDecimalSignal::UnambiguousEu { .. }
                ) {
                    return false;
                }
                saw_amount = true;
            }
            saw_amount
        });
        if semicolon > comma || amounts {
            scored.swap(0, 1);
        }
    }
    Ok(scored
        .into_iter()
        .map(|(delim, _)| (delim, PseudoXlsKind::Csv))
        .collect())
}

#[cfg(test)]
fn sniff_tabular_delimiter(text: &str) -> Option<(char, PseudoXlsKind)> {
    sniff_tabular_candidates(text, None)
        .unwrap()
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_real_cfb_zip_and_binary_garbage() {
        // Real CFB header (even truncated/corrupted)
        let corrupt_cfb = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00, 0x00];
        assert!(try_parse_pseudo_xls_bytes(&corrupt_cfb, Some("bad")).unwrap().is_none());

        // ZIP / OOXML renamed to .xls
        let zip_magic = b"PK\x03\x04\x14\x00\x00\x00\x08\x00";
        assert!(try_parse_pseudo_xls_bytes(zip_magic, Some("renamed")).unwrap().is_none());

        // PDF / PNG / raw binary with NULs or high-entropy control bytes
        assert!(try_parse_pseudo_xls_bytes(b"%PDF-1.7\n1 0 obj", None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR", None).unwrap().is_none());
        let random_bin: Vec<u8> = (0u8..=255).collect();
        assert!(try_parse_pseudo_xls_bytes(&random_bin, None).unwrap().is_none());

        // Plain prose / single-line text / JSON / non-spreadsheet XML must NOT become spreadsheets
        assert!(try_parse_pseudo_xls_bytes(b"not an xls file", None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes(b"Hello, world!", None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes(br#"{"a":1,"b":2}"#, None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes(b"<note><to>Alice</to><body>Hi</body></note>", None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes(b"<order><table_id>1</table_id><transaction>99</transaction></order>", None).unwrap().is_none());
    }

    #[test]
    fn parses_multisheet_spreadsheetml_2003_xml_with_formulas_styles_merges_and_widths() {
        let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<?mso-application progid="Excel.Sheet"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal">
   <Font ss:FontName="SimSun" ss:Size="11" ss:Color="#000000"/>
  </Style>
  <Style ss:ID="hdr" ss:Parent="Default">
   <Font ss:Bold="1" ss:Italic="1" ss:Color="#FFFFFF"/>
   <Interior ss:Color="#1F4E79" ss:Pattern="Solid"/>
   <Alignment ss:Horizontal="Center" ss:Vertical="Center" ss:WrapText="1"/>
   <Borders>
    <Border ss:Position="Bottom" ss:LineStyle="Continuous" ss:Weight="2" ss:Color="#000000"/>
   </Borders>
  </Style>
  <Style ss:ID="amt">
   <NumberFormat ss:Format="#,##0.00"/>
  </Style>
  <Style ss:ID="txt">
   <NumberFormat ss:Format="@"/>
  </Style>
 </Styles>
 <Worksheet ss:Name="发票明细">
  <Table ss:DefaultColumnWidth="60" ss:DefaultRowHeight="18">
   <Column ss:Width="120"/>
   <Column ss:Index="3" ss:Width="90" ss:Hidden="1"/>
   <Row ss:Height="24">
    <Cell ss:StyleID="hdr" ss:MergeAcross="1"><Data ss:Type="String">2026年对账汇总</Data></Cell>
    <Cell ss:Index="3" ss:StyleID="hdr"><Data ss:Type="String">金额</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="txt"><Data ss:Type="String">001234</Data><Comment ss:Author="财务"><Data>核对无误</Data></Comment></Cell>
    <Cell><Data ss:Type="DateTime">2026-03-15T00:00:00.000</Data></Cell>
    <Cell ss:StyleID="amt"><Data ss:Type="Number">1250.5</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="txt"><Data ss:Type="String">6222021234567890123</Data></Cell>
    <Cell ss:Formula="=SEARCH(&quot;22&quot;,RC[-1])"><Data ss:Type="Number">2</Data></Cell>
    <Cell ss:StyleID="amt" ss:Formula="=SUM(R[-1]C:R[-1]C)*2"/>
   </Row>
  </Table>
 </Worksheet>
 <Worksheet ss:Name="汇总表">
  <Table>
   <Row>
    <Cell ss:HRef="https://example.com/inv"><Data ss:Type="String">总计</Data></Cell>
    <Cell ss:Formula="=发票明细!R3C3"/>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;

        let (wb, diag) = try_parse_pseudo_xls_bytes(xml.as_bytes(), Some("erp"))
            .unwrap()
            .expect("should detect SpreadsheetML 2003");
        assert!(diag.has_fatal());
        assert!(wb.load_incomplete);
        assert!(diag.problems[0].what.contains("SpreadsheetML 2003"));
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(wb.sheets[0].name, "发票明细");
        assert_eq!(wb.sheets[1].name, "汇总表");

        let s0 = &wb.sheets[0];
        assert_eq!(s0.merges, vec![(0, 0, 0, 1)]);
        assert_eq!(s0.value(0, 0), Value::Text("2026年对账汇总".into()));
        assert_eq!(s0.value(1, 0), Value::Text("001234".into()));
        assert_eq!(s0.value(2, 0), Value::Text("6222021234567890123".into()));
        // Comment must not overwrite cell text and should populate sheet.notes
        assert_eq!(
            s0.notes.get(&CellRef::new(1, 0)).map(|n| (n.author.as_str(), n.text.as_str())),
            Some(("财务", "核对无误"))
        );
        // DateTime parsed into serial with default date format
        let expected_date = crate::formula::date_to_serial_in(DateSystem::D1900, 2026, 3, 15).unwrap();
        assert_eq!(s0.value(1, 1), Value::Number(expected_date));
        assert_eq!(wb.styles.get(s0.style_of(1, 1)).format, "yyyy-mm-dd");
        // SEARCH function name must NOT be mangled by R1C1->A1!
        assert_eq!(
            s0.get(2, 1).unwrap().formula.as_deref(),
            Some("=SEARCH(\"22\",A3)")
        );
        // Missing cached value on formula cell should be recalculated cleanly
        assert_eq!(
            s0.get(2, 2).unwrap().formula.as_deref(),
            Some("=SUM(C2:C2)*2")
        );
        assert_eq!(s0.value(2, 2), Value::Number(2501.0));
        // Header style inheritance + border + alignment + font
        let hdr_st = wb.styles.get(s0.style_of(0, 0));
        assert!(hdr_st.bold && hdr_st.italic && hdr_st.wrap);
        assert_eq!(hdr_st.font, "宋体");
        assert_eq!(hdr_st.color, [255, 255, 255]);
        assert_eq!(hdr_st.fill, Some([0x1F, 0x4E, 0x79]));
        assert_eq!(hdr_st.halign, 2);
        assert_eq!(hdr_st.valign, 2);
        assert_eq!(hdr_st.border[BorderSide::Bottom.idx()].style, 2);
        // Column width & hidden column & row height
        assert!((s0.cols.size(0) - crate::layout::pt_to_px(120.0)).abs() < 0.5);
        assert!(s0.hidden_cols.contains(&2));
        assert!((s0.rows.size(0) - crate::layout::pt_to_px(24.0)).abs() < 0.5);

        // Second worksheet cross-sheet formula & hyperlink
        let s1 = &wb.sheets[1];
        assert_eq!(s1.get(0, 1).unwrap().formula.as_deref(), Some("=发票明细!$C$3"));
        assert_eq!(s1.value(0, 1), Value::Number(2501.0));
        assert_eq!(
            s1.hyperlinks.get(&(0, 0)).map(|h| h.target.as_str()),
            Some("https://example.com/inv")
        );
    }

    #[test]
    fn parses_gbk_html_table_with_merges_entities_styles_and_leading_zeros() {
        let html_utf8 = r##"<!DOCTYPE html>
<html>
<head>
<meta http-equiv="Content-Type" content="text/html; charset=gb2312">
<title>银行对账单</title>
<style>
<!--
.hdr { font-weight: bold; background-color: #D9E1F2; color: #1F4E79; text-align: center; vertical-align: middle; }
.txt { mso-number-format: "\@"; }
.amt { mso-number-format: "\#\,\#\#0\.00"; text-align: right; }
-->
</style>
</head>
<body>
<table>
  <tr><th colspan="4" class="hdr">2026年对账汇总</th></tr>
  <tr>
    <td rowspan="2" class="hdr">部门</td>
    <td class="hdr">工号</td>
    <td class="hdr">银行账号</td>
    <td class="hdr">金额</td>
  </tr>
  <tr>
    <td class="txt">001234</td>
    <td style="vnd.ms-excel.numberformat:@">6222021234567890123</td>
    <td class="amt">1,280.50</td>
  </tr>
  <tr>
    <td>财务&amp;税务<br/>&#31532;&#x4E00;组</td>
    <td>000789</td>
    <td>110101199001011234</td>
    <td style="font-style:italic;color:red">2026-03-15</td>
  </tr>
</table>
</body>
</html>"##;
        let (gbk_bytes, _, unmappable) = encoding_rs::GB18030.encode(html_utf8);
        assert!(!unmappable);
        assert!(std::str::from_utf8(&gbk_bytes).is_err(), "encoded bytes must be genuine GBK");

        let (wb, diag) = try_parse_pseudo_xls_bytes(&gbk_bytes, Some("bank"))
            .unwrap()
            .expect("should parse GBK HTML pseudo-.xls");
        assert!(diag.has_fatal());
        assert!(wb.load_incomplete);
        assert!(diag.problems[0].what.contains("HTML 表格"));
        assert_eq!(wb.sheets.len(), 1);
        let sh = &wb.sheets[0];
        assert_eq!(sh.name, "银行对账单");

        // Merges: title A1:D1 and rowspan A2:A3
        assert_eq!(sh.merges, vec![(0, 0, 0, 3), (1, 0, 2, 0)]);

        // Row 2 MUST shift past occupied (2, 0) from rowspan!
        assert_eq!(sh.value(1, 0), Value::Text("部门".into()));
        assert_eq!(sh.value(2, 0), Value::Empty);
        assert_eq!(sh.value(2, 1), Value::Text("001234".into()));
        assert_eq!(wb.styles.get(sh.style_of(2, 1)).format, "@");
        assert_eq!(sh.value(2, 2), Value::Text("6222021234567890123".into()));
        assert_eq!(wb.styles.get(sh.style_of(2, 2)).format, "@");
        assert_eq!(sh.value(2, 3), Value::Number(1280.5));
        assert_eq!(wb.styles.get(sh.style_of(2, 3)).format, "#,##0.00");
        assert_eq!(wb.styles.get(sh.style_of(2, 3)).halign, 3);

        // Row 3: HTML entities + <br/> + unstyled leading-zero & 18-digit ID preserved as Text!
        assert_eq!(sh.value(3, 0), Value::Text("财务&税务\n第一组".into()));
        assert!(wb.styles.get(sh.style_of(3, 0)).wrap);
        assert_eq!(sh.value(3, 1), Value::Text("000789".into()));
        assert_eq!(sh.value(3, 2), Value::Text("110101199001011234".into()));
        let exp_date = crate::formula::date_to_serial_in(DateSystem::D1900, 2026, 3, 15).unwrap();
        assert_eq!(sh.value(3, 3), Value::Number(exp_date));
        let st33 = wb.styles.get(sh.style_of(3, 3));
        assert!(st33.italic);
        assert_eq!(st33.color, [255, 0, 0]);
        assert_eq!(st33.format, "yyyy-mm-dd");

        // Header style from CSS class inside <!-- ... -->
        let hdr = wb.styles.get(sh.style_of(0, 0));
        assert!(hdr.bold);
        assert_eq!(hdr.fill, Some([0xD9, 0xE1, 0xF2]));
        assert_eq!(hdr.color, [0x1F, 0x4E, 0x79]);
        assert_eq!(hdr.halign, 2);
        assert_eq!(hdr.valign, 2);
    }

    #[test]
    fn parses_utf16le_tsv_and_gbk_csv_preserving_leading_zeros_and_long_ids() {
        // UTF-16LE with BOM tab-delimited export (classic ERP/Excel Unicode Text `.xls`)
        let tsv = "单号\t账号\t金额\t备注\r\n001234\t6222021234567890123\t1234.56\t=\"009988\"\r\n001235\t0\t0.05\tTRUE\r\n";
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for u in tsv.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        let (wb_tsv, diag_tsv) = try_parse_pseudo_xls_bytes(&utf16_bytes, Some("erp_export"))
            .unwrap()
            .expect("should parse UTF-16LE TSV pseudo-.xls");
        assert!(diag_tsv.has_fatal());
        assert!(diag_tsv.problems[0].what.contains("制表符文本"));
        let sh = &wb_tsv.sheets[0];
        assert_eq!(sh.name, "erp_export");
        assert_eq!(sh.value(1, 0), Value::Text("001234".into()));
        assert_eq!(sh.value(1, 1), Value::Text("6222021234567890123".into()));
        assert_eq!(sh.value(1, 2), Value::Number(1234.56));
        assert_eq!(sh.value(1, 3), Value::Text("009988".into()));
        assert_eq!(sh.value(2, 0), Value::Text("001235".into()));
        assert_eq!(sh.value(2, 1), Value::Number(0.0));
        assert_eq!(sh.value(2, 2), Value::Number(0.05));
        assert_eq!(sh.value(2, 3), Value::Bool(true));

        // GBK CSV with report title row + quoted commas + long invoice number
        let csv_str = "电子发票台账\n发票号,购方名称,含税金额\n26112000000012345678,\"甲,乙公司\",1250.00\n00004567,丙公司,300.50\n";
        let (gbk_csv, _, _) = encoding_rs::GB18030.encode(csv_str);
        let (wb_csv, diag_csv) = try_parse_pseudo_xls_bytes(&gbk_csv, Some("invoices"))
            .unwrap()
            .expect("should parse GBK CSV pseudo-.xls");
        assert!(diag_csv.has_fatal());
        assert!(diag_csv.problems[0].what.contains("CSV"));
        let sc = &wb_csv.sheets[0];
        assert_eq!(sc.value(0, 0), Value::Text("电子发票台账".into()));
        assert_eq!(sc.value(2, 0), Value::Text("26112000000012345678".into()));
        assert_eq!(sc.value(2, 1), Value::Text("甲,乙公司".into()));
        assert_eq!(sc.value(2, 2), Value::Number(1250.0));
        assert_eq!(sc.value(3, 0), Value::Text("00004567".into()));
    }

    #[test]
    fn stacks_multiple_sibling_html_tables_and_handles_utf8_with_stale_gb2312_meta() {
        let html = r#"<html><head><meta charset="gb2312"></head><body>
<table><tr><td colspan="2">报表标题</td></tr></table>
<table><tr><th>品名</th><th>数量</th></tr><tr><td>钢材</td><td>100</td></tr></table>
</body></html>"#;
        // Bytes are genuine UTF-8 despite stale `<meta charset="gb2312">`
        let (wb, diag) = try_parse_pseudo_xls_bytes(html.as_bytes(), None)
            .unwrap()
            .expect("should parse multi-table UTF-8 HTML");
        assert!(diag.has_fatal());
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Text("报表标题".into()));
        assert_eq!(sh.merges, vec![(0, 0, 0, 1)]);
        assert_eq!(sh.value(1, 0), Value::Text("品名".into()));
        assert_eq!(sh.value(1, 1), Value::Text("数量".into()));
        assert_eq!(sh.value(2, 0), Value::Text("钢材".into()));
        assert_eq!(sh.value(2, 1), Value::Number(100.0));
    }

    #[test]
    fn xmlss_r1c1_converter_preserves_functions_strings_and_a1_formulas() {
        assert_eq!(xmlss_r1c1_to_a1("=RC[-1]+R[1]C[-1]", 0, 1), "=A1+A2");
        assert_eq!(xmlss_r1c1_to_a1("=R1C1+R2C3", 5, 5), "=$A$1+$C$2");
        assert_eq!(xmlss_r1c1_to_a1("=SEARCH(\"R1C1\",RC[-1])", 0, 1), "=SEARCH(\"R1C1\",A1)");
        assert_eq!(xmlss_r1c1_to_a1("='RC表'!R1C1+RC[-1]", 2, 1), "='RC表'!$A$1+A3");
        // Broken ERP A1 formula passes through untouched
        assert_eq!(xmlss_r1c1_to_a1("=SUM(A1:C5)", 5, 0), "=SUM(A1:C5)");
    }

    #[test]
    fn encoding_variants_bom_bomless_utf16_and_declared_charsets() {
        // 1. UTF-8 BOM TSV
        let mut utf8_bom = vec![0xEFu8, 0xBB, 0xBF];
        utf8_bom.extend_from_slice("科目\t余额\n1001\t500.25\n".as_bytes());
        let (wb, diag) = try_parse_pseudo_xls_bytes(&utf8_bom, None)
            .unwrap()
            .expect("UTF-8 BOM TSV");
        assert!(diag.problems[0].detail.contains("UTF-8"));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Text("科目".into()));
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(500.25));

        // 2. BOM-less UTF-16LE HTML table
        let html_u16 = "<table><tr><td>凭证号</td><td>00042</td></tr></table>";
        let mut u16_le = Vec::new();
        for u in html_u16.encode_utf16() {
            u16_le.extend_from_slice(&u.to_le_bytes());
        }
        let (wb2, diag2) = try_parse_pseudo_xls_bytes(&u16_le, None)
            .unwrap()
            .expect("BOM-less UTF-16LE HTML");
        assert!(diag2.problems[0].detail.contains("UTF-16LE"));
        assert_eq!(wb2.sheets[0].value(0, 0), Value::Text("凭证号".into()));
        assert_eq!(wb2.sheets[0].value(0, 1), Value::Text("00042".into()));

        // 3. XML with declared GBK encoding
        let xml_gbk_src = "<?xml version=\"1.0\" encoding=\"GBK\"?>\n\
            <Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\" xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\">\
            <Worksheet ss:Name=\"总账\"><Table><Row><Cell><Data ss:Type=\"String\">现金日记账</Data></Cell></Row></Table></Worksheet></Workbook>";
        let (gbk_bytes, _, _) = encoding_rs::GB18030.encode(xml_gbk_src);
        let (wb3, _) = try_parse_pseudo_xls_bytes(&gbk_bytes, None)
            .unwrap()
            .expect("GBK XMLSS");
        assert_eq!(wb3.sheets[0].name, "总账");
        assert_eq!(wb3.sheets[0].value(0, 0), Value::Text("现金日记账".into()));

        // 4. HTML with declared Big5 encoding
        let big5_html = "<html><head><meta charset=\"big5\"></head><body><table><tr><td>會計科目</td><td>100</td></tr></table></body></html>";
        let (big5_bytes, _, _) = encoding_rs::BIG5.encode(big5_html);
        let (wb4, diag4) = try_parse_pseudo_xls_bytes(&big5_bytes, None)
            .unwrap()
            .expect("Big5 HTML");
        assert!(diag4.problems[0].detail.contains("Big5"));
        assert_eq!(wb4.sheets[0].value(0, 0), Value::Text("會計科目".into()));
    }

    #[test]
    fn html_excel_x_attrs_borders_links_nested_table_and_css_escapes() {
        let html = r##"<html xmlns:x="urn:schemas-microsoft-com:office:excel">
<head>
<xml><x:ExcelWorkbook><x:ExcelWorksheets><x:ExcelWorksheet><x:Name>付款清单</x:Name></x:ExcelWorksheet></x:ExcelWorksheets></x:ExcelWorkbook></xml>
<style>
.cny { mso-number-format: "\0022¥\0022#,##0.00"; }
</style>
</head>
<body>
<table border="1">
  <colgroup><col width="150"><col style="width:90pt"></colgroup>
  <tr height="30">
    <td x:num="46024" style="mso-number-format:'yyyy\-mm\-dd'">2026-01-02</td>
    <td x:str="00123">00123</td>
    <td x:bool="TRUE">TRUE</td>
    <td x:err="#N/A">#N/A</td>
  </tr>
  <tr>
    <td class="cny" x:num="1234.5">¥1,234.50</td>
    <td x:fmla="=A2*2"></td>
    <td><a href="https://tax.example.cn/fapiao">查看发票</a></td>
    <td><table><tr><td>内嵌A</td></tr><tr><td>内嵌B</td></tr></table></td>
  </tr>
</table>
</body></html>"##;

        let (wb, _) = try_parse_pseudo_xls_bytes(html.as_bytes(), None)
            .unwrap()
            .expect("Excel HTML");
        let sh = &wb.sheets[0];
        assert_eq!(sh.name, "付款清单");
        assert_eq!(sh.value(0, 0), Value::Number(46024.0));
        assert_eq!(wb.styles.get(sh.style_of(0, 0)).format, "yyyy-mm-dd");
        assert_eq!(wb.styles.get(sh.style_of(0, 0)).border[BorderSide::Top.idx()].style, 1);
        assert_eq!(sh.value(0, 1), Value::Text("00123".into()));
        assert_eq!(sh.value(0, 2), Value::Bool(true));
        assert_eq!(sh.value(0, 3), Value::Error(crate::formula::ErrKind::Na));
        assert_eq!(sh.value(1, 0), Value::Number(1234.5));
        assert_eq!(wb.styles.get(sh.style_of(1, 0)).format, "\"¥\"#,##0.00");
        assert_eq!(sh.get(1, 1).unwrap().formula.as_deref(), Some("=A2*2"));
        assert_eq!(sh.value(1, 1), Value::Number(2469.0));
        assert_eq!(sh.value(1, 2), Value::Text("查看发票".into()));
        assert_eq!(
            sh.hyperlinks.get(&(1, 2)).map(|h| h.target.as_str()),
            Some("https://tax.example.cn/fapiao")
        );
        // The cells of a nested <table> get rows of their own, as in Excel.
        assert_eq!(sh.value(1, 3), Value::Text("内嵌A".into()));
        assert_eq!(sh.value(2, 3), Value::Text("内嵌B".into()));
        assert_eq!(sh.merges, vec![(1, 0, 2, 0), (1, 1, 2, 1), (1, 2, 2, 2)]);
        assert!((sh.cols.size(0) - 150.0).abs() < 0.5);
        assert!((sh.cols.size(1) - 120.0).abs() < 0.5);
        assert!((sh.rows.size(0) - 30.0).abs() < 0.5);
    }

    #[test]
    fn xmlss_date1904_rich_data_and_malformed_rejection() {
        let xml = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <ExcelWorkbook xmlns="urn:schemas-microsoft-com:office:excel"><Date1904/></ExcelWorkbook>
 <Worksheet ss:Name="MacSheet">
  <Table>
   <Row ss:Span="1">
    <Cell><Data ss:Type="DateTime">1904-01-02T00:00:00.000</Data></Cell>
    <Cell><ss:Data ss:Type="String"><B>粗体</B>与普通</ss:Data></Cell>
   </Row>
   <Row>
    <Cell><Data ss:Type="String">第三行</Data></Cell>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"#;
        let (wb, _) = try_parse_pseudo_xls_bytes(xml.as_bytes(), None)
            .unwrap()
            .expect("Date1904 XMLSS");
        assert_eq!(wb.date_system, DateSystem::D1904);
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Number(1.0));
        assert_eq!(sh.value(0, 1), Value::Text("粗体与普通".into()));
        // Row 0 had ss:Span="1" (covers rows 0..=1), so next row lands on index 2
        assert_eq!(sh.value(2, 0), Value::Text("第三行".into()));

        // Malformed / non-worksheet XMLSS must return None
        let bad = "<Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\"></Workbook>";
        assert!(try_parse_pseudo_xls_bytes(bad.as_bytes(), None).unwrap().is_none());
    }

    #[test]
    fn financial_coercion_and_prose_rejection_edges() {
        // Multi-line prose ending with commas must NOT be misclassified as CSV
        let prose = "Dear team,\nBest regards,\n";
        assert!(try_parse_pseudo_xls_bytes(prose.as_bytes(), None).unwrap().is_none());

        // Single-column text & empty input must return None
        assert!(try_parse_pseudo_xls_bytes(b"   \r\n\t\r\n", None).unwrap().is_none());
        assert!(try_parse_pseudo_xls_bytes("第一行\n第二行\n第三行\n".as_bytes(), None).unwrap().is_none());

        // Coercion edge cases
        let tsv = "k\tv\n\
            zero\t0\n\
            neg_zero\t-0\n\
            dec\t0.05\n\
            neg_dec\t-0.25\n\
            double_zero\t00\n\
            lead_zero\t001234\n\
            digits15\t123456789012345\n\
            digits16\t1234567890123456\n\
            card19\t6222021234567890123\n\
            apos\t'00999\n\
            eq_text\t=\"00888\"\n\
            eq_expr\t=\"a\"&\"b\"\n\
            short_code\t1-2\n";
        let (wb, _) = try_parse_pseudo_xls_bytes(tsv.as_bytes(), None)
            .unwrap()
            .expect("financial edge TSV");
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(1, 1), Value::Number(0.0));
        assert_eq!(sh.value(2, 1), Value::Number(0.0));
        assert_eq!(sh.value(3, 1), Value::Number(0.05));
        assert_eq!(sh.value(4, 1), Value::Number(-0.25));
        assert_eq!(sh.value(5, 1), Value::Text("00".into()));
        assert_eq!(sh.value(6, 1), Value::Text("001234".into()));
        assert_eq!(sh.value(7, 1), Value::Number(123_456_789_012_345.0));
        assert_eq!(sh.value(8, 1), Value::Text("1234567890123456".into()));
        assert_eq!(sh.value(9, 1), Value::Text("6222021234567890123".into()));
        assert_eq!(sh.value(10, 1), Value::Text("00999".into()));
        assert!(wb.styles.quote_of(sh.style_of(10, 1)));
        assert_eq!(sh.value(11, 1), Value::Text("00888".into()));
        assert_eq!(sh.value(12, 1), Value::Text("=\"a\"&\"b\"".into()));
        assert_eq!(sh.value(13, 1), Value::Text("1-2".into()));
    }

    #[test]
    fn on_disk_guard_blocks_overwrite_and_allows_save_as_xlsx_and_xls() {
        let dir = tempfile::tempdir().unwrap();
        // Non-.xls extension must return Ok(None)
        let html_ext = dir.path().join("page.html");
        std::fs::write(&html_ext, "<table><tr><td>A</td><td>1</td></tr></table>").unwrap();
        assert!(try_load_pseudo_xls(&html_ext).unwrap().is_none());

        // Pseudo-.xls HTML file on disk
        let orig = dir.path().join("erp_report.xls");
        let raw_html = r#"<html><head><meta charset="utf-8"><style>.t{mso-number-format:"\@";font-weight:bold;}</style></head>
<body><table>
<tr><td colspan="2" class="t">汇总表</td></tr>
<tr><td class="t">001234</td><td>6222021234567890123</td></tr>
<tr><td>数量</td><td>42.5</td></tr>
</table></body></html>"#;
        std::fs::write(&orig, raw_html).unwrap();

        let (wb, diag) = try_load_pseudo_xls(&orig)
            .unwrap()
            .expect("should load pseudo .xls from disk");
        assert!(diag.has_fatal());
        assert!(wb.load_incomplete);
        assert_eq!(wb.path.as_deref(), Some(orig.as_path()));

        // Blind overwrite of original pseudo-.xls MUST be rejected, leaving original intact
        let overwrite = crate::xlsx::save_atomic(&orig, &wb);
        assert!(overwrite.is_err(), "blind overwrite of pseudo-.xls must be blocked");
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), raw_html);

        // Save As NEW `.xlsx` must succeed and round-trip losslessly
        let out_xlsx = dir.path().join("saved.xlsx");
        crate::xlsx::save_atomic(&out_xlsx, &wb).expect("Save As .xlsx must succeed");
        let (re_xlsx, diag_xlsx) = crate::xlsx::load_diag(&out_xlsx).unwrap();
        assert!(!diag_xlsx.has_fatal());
        assert_eq!(re_xlsx.sheets[0].merges, vec![(0, 0, 0, 1)]);
        assert_eq!(re_xlsx.sheets[0].value(1, 0), Value::Text("001234".into()));
        assert_eq!(re_xlsx.sheets[0].value(1, 1), Value::Text("6222021234567890123".into()));
        assert_eq!(re_xlsx.sheets[0].value(2, 1), Value::Number(42.5));
        assert!(re_xlsx.styles.get(re_xlsx.sheets[0].style_of(1, 0)).bold);
        assert_eq!(re_xlsx.styles.get(re_xlsx.sheets[0].style_of(1, 0)).format, "@");

        // Save As NEW `.xls` (genuine BIFF8!) must succeed and round-trip losslessly
        let out_xls = dir.path().join("saved_real.xls");
        crate::xlsx::save_atomic(&out_xls, &wb).expect("Save As .xls must succeed");
        let saved_bytes = std::fs::read(&out_xls).unwrap();
        assert!(
            saved_bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]),
            "Save As .xls must write a genuine CFB/BIFF8 .xls container"
        );
        // Genuine CFB .xls must NOT be intercepted by try_load_pseudo_xls
        assert!(try_load_pseudo_xls(&out_xls).unwrap().is_none());
        let (re_xls, diag_xls) = crate::xlsx::load_diag(&out_xls).unwrap();
        assert!(!diag_xls.has_fatal());
        assert_eq!(re_xls.sheets[0].merges, vec![(0, 0, 0, 1)]);
        assert_eq!(re_xls.sheets[0].value(1, 0), Value::Text("001234".into()));
        assert_eq!(re_xls.sheets[0].value(1, 1), Value::Text("6222021234567890123".into()));
        assert_eq!(re_xls.sheets[0].value(2, 1), Value::Number(42.5));
        assert!(re_xls.styles.get(re_xls.sheets[0].style_of(1, 0)).bold);
        assert_eq!(re_xls.styles.get(re_xls.sheets[0].style_of(1, 0)).format, "@");
    }

    #[test]
    fn semicolon_csv_with_european_decimal_commas_prefers_semicolon_over_comma() {
        // Semicolon CSV where every data row carries a European decimal comma (`12,50`).
        // `,` appears on 2/3 lines (data rows only), while `;` matches all 3 lines including header.
        let eu_semi = "货号;金额\nA001;12,50\nA002;23,75\n";
        assert_eq!(sniff_tabular_delimiter(eu_semi), Some((';', PseudoXlsKind::Csv)));
        let (wb, diag) = try_parse_pseudo_xls_bytes(eu_semi.as_bytes(), Some("eu_export"))
            .unwrap()
            .expect("semicolon CSV with decimal commas must parse");
        assert!(diag.has_fatal());
        assert!(diag.problems[0].what.contains("CSV"));
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Text("货号".into()));
        assert_eq!(sh.value(0, 1), Value::Text("金额".into()));
        assert_eq!(sh.value(0, 2), Value::Empty);
        assert_eq!(sh.value(1, 0), Value::Text("A001".into()));
        assert_eq!(sh.value(1, 1), Value::Number(12.5));
        assert_eq!(sh.value(1, 2), Value::Empty);
        assert_eq!(sh.value(2, 0), Value::Text("A002".into()));
        assert_eq!(sh.value(2, 1), Value::Number(23.75));
        assert_eq!(sh.value(2, 2), Value::Empty);

        // Even with a single-line report title above the header, `;` still beats `,` on mode coverage.
        let titled_semi = "欧洲对账单\n货号;金额\nA001;12,50\nA002;23,75\n";
        assert_eq!(
            sniff_tabular_delimiter(titled_semi),
            Some((';', PseudoXlsKind::Csv))
        );
        let (wb_t, _) = try_parse_pseudo_xls_bytes(titled_semi.as_bytes(), None)
            .unwrap()
            .expect("titled semicolon CSV must parse");
        assert_eq!(wb_t.sheets[0].value(1, 0), Value::Text("货号".into()));
        assert_eq!(wb_t.sheets[0].value(1, 1), Value::Text("金额".into()));
        assert_eq!(wb_t.sheets[0].value(2, 1), Value::Number(12.5));
        assert_eq!(wb_t.sheets[0].value(3, 1), Value::Number(23.75));

        // Normal comma CSV whose text cells contain semicolons must STILL pick `,` cleanly.
        let comma_with_semis = "品名,备注,金额\n螺丝,规格;M6,100.5\n螺母,规格;M8,200.25\n";
        assert_eq!(
            sniff_tabular_delimiter(comma_with_semis),
            Some((',', PseudoXlsKind::Csv))
        );
        let (wb_c, _) = try_parse_pseudo_xls_bytes(comma_with_semis.as_bytes(), None)
            .unwrap()
            .expect("comma CSV with semicolons in values must parse");
        let sc = &wb_c.sheets[0];
        assert_eq!(sc.value(0, 0), Value::Text("品名".into()));
        assert_eq!(sc.value(0, 1), Value::Text("备注".into()));
        assert_eq!(sc.value(0, 2), Value::Text("金额".into()));
        assert_eq!(sc.value(1, 1), Value::Text("规格;M6".into()));
        assert_eq!(sc.value(1, 2), Value::Number(100.5));
        assert_eq!(sc.value(2, 1), Value::Text("规格;M8".into()));
        assert_eq!(sc.value(2, 2), Value::Number(200.25));
    }

    #[test]
    fn issue_05_european_semicolon_csv_consistent_decimal_commas_and_guards() {
        // Full European semicolon CSV with 0,123 / 12,50 / 1,250 / 1.234,56 / -0,125 / currency / percent / IDs
        let eu = "编号;金额;重量;税率;备注\n\
            001234;12,50;1,250;12,5%;€1.234,56\n\
            6222021234567890123;0,123;2,500;-0,125%;12,50 €\n\
            009999;1.234,56;0,050;(12,5%);(1.234,56)\n\
            000001;-0,125;1,000;0,0%;2.000\n\
            000002;00,123;3,250;5,0%;1.234.567\n";
        let (wb, _) = try_parse_pseudo_xls_bytes(eu.as_bytes(), Some("eu"))
            .unwrap()
            .expect("EU semicolon CSV must parse");
        let sh = &wb.sheets[0];
        // Leading zeros & >15-digit IDs remain exact Text
        assert_eq!(sh.value(1, 0), Value::Text("001234".into()));
        assert_eq!(sh.value(2, 0), Value::Text("6222021234567890123".into()));
        // Col 1 (金额): consistent EU decimal parsing (never 1000x inflated!)
        assert_eq!(sh.value(1, 1), Value::Number(12.5));
        assert_eq!(sh.value(2, 1), Value::Number(0.123));
        assert_eq!(sh.value(3, 1), Value::Number(1234.56));
        assert_eq!(wb.styles.get(sh.style_of(3, 1)).format, "#,##0.00");
        assert_eq!(sh.value(4, 1), Value::Number(-0.125));
        assert_eq!(sh.value(5, 1), Value::Text("00,123".into()));
        // Col 2 (重量): 3-decimal comma values inherit table-wide EU decimal mode -> 1.25, 2.5, etc.
        assert_eq!(sh.value(1, 2), Value::Number(1.25));
        assert_eq!(sh.value(2, 2), Value::Number(2.5));
        assert_eq!(sh.value(3, 2), Value::Number(0.05));
        assert_eq!(sh.value(4, 2), Value::Number(1.0));
        assert_eq!(sh.value(5, 2), Value::Number(3.25));
        // Col 3 (税率): EU percents
        assert_eq!(sh.value(1, 3), Value::Number(0.125));
        assert_eq!(sh.value(2, 3), Value::Number(-0.00125));
        assert_eq!(sh.value(3, 3), Value::Number(-0.125));
        assert_eq!(sh.value(4, 3), Value::Number(0.0));
        // Col 4 (备注): EU currency prefix/suffix, accounting parens, dot-thousands
        assert_eq!(sh.value(1, 4), Value::Number(1234.56));
        assert_eq!(sh.value(2, 4), Value::Number(12.5));
        assert_eq!(sh.value(3, 4), Value::Number(-1234.56));
        assert_eq!(sh.value(4, 4), Value::Number(2000.0));
        assert_eq!(sh.value(5, 4), Value::Number(1_234_567.0));

        // Mixed semicolon CSV: Col 1 is EU, Col 2 has US decimal dots (1,234.56 + 1,250)
        let mixed = "ID;EU_Amt;US_Amt\nA;12,50;1,234.56\nB;1,250;1,250\nC;0,123;0.125\n";
        let (wb_m, _) = try_parse_pseudo_xls_bytes(mixed.as_bytes(), None)
            .unwrap()
            .expect("mixed semicolon CSV must parse");
        let sm = &wb_m.sheets[0];
        assert_eq!(sm.value(1, 1), Value::Number(12.5));
        assert_eq!(sm.value(2, 1), Value::Number(1.25));
        assert_eq!(sm.value(3, 1), Value::Number(0.123));
        assert_eq!(sm.value(1, 2), Value::Number(1234.56));
        assert_eq!(sm.value(2, 2), Value::Number(1250.0));
        assert_eq!(sm.value(3, 2), Value::Number(0.125));

        // Standard US comma CSV: quoted `"1,234.56"` stays 1234.56 and `"0,123"` stays Text (NEVER 123!)
        let us_csv = "Item,Amount,Raw\nA,\"1,234.56\",\"0,123\"\nB,\"1,250\",\"00,123\"\n";
        let (wb_u, _) = try_parse_pseudo_xls_bytes(us_csv.as_bytes(), None)
            .unwrap()
            .expect("US comma CSV must parse");
        let su = &wb_u.sheets[0];
        assert_eq!(su.value(1, 1), Value::Number(1234.56));
        assert_eq!(su.value(2, 1), Value::Number(1250.0));
        assert_eq!(su.value(1, 2), Value::Text("0,123".into()));
        assert_eq!(su.value(2, 2), Value::Text("00,123".into()));
    }

    #[test]
    fn issue_06_xmlss_out_of_bounds_or_zero_row_index_fails_fast() {
        let make_xml = |rows: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="Sheet1"><Table>{rows}</Table></Worksheet>
</Workbook>"#
            )
        };

        // 1. Out-of-bounds ss:Index > MAX_ROWS must fail fast (never overwrite prior row!)
        let oob = make_xml(
            r#"<Row><Cell><Data ss:Type="String">keep</Data></Cell></Row>
               <Row ss:Index="1048577"><Cell><Data ss:Type="String">clobber</Data></Cell></Row>"#,
        );
        let err = try_parse_pseudo_xls_bytes(oob.as_bytes(), None).unwrap_err();
        assert!(
            err.to_string().contains("行号超出工作表上限"),
            "unexpected error: {err}"
        );

        // 2. Empty <Row ss:Index="1048577"/> must also fail fast
        let oob_empty = make_xml(
            r#"<Row><Cell><Data ss:Type="String">keep</Data></Cell></Row>
               <Row ss:Index="1048577"/>"#,
        );
        assert!(try_parse_pseudo_xls_bytes(oob_empty.as_bytes(), None).is_err());

        // 3. Huge integer overflowing usize must also fail fast
        let huge = make_xml(
            r#"<Row><Cell><Data ss:Type="String">keep</Data></Cell></Row>
               <Row ss:Index="99999999999999999999999999"><Cell><Data ss:Type="String">x</Data></Cell></Row>"#,
        );
        assert!(try_parse_pseudo_xls_bytes(huge.as_bytes(), None).is_err());

        // 4. Invalid ss:Index="0" must fail fast (never overwrite prior row or rewind row_cursor)
        let zero = make_xml(
            r#"<Row><Cell><Data ss:Type="String">keep</Data></Cell></Row>
               <Row ss:Index="0"><Cell><Data ss:Type="String">clobber</Data></Cell></Row>"#,
        );
        assert!(try_parse_pseudo_xls_bytes(zero.as_bytes(), None).is_err());

        // 5. Sequential row after MAX_ROWS (1048576) must fail fast
        let seq_oob = make_xml(
            r#"<Row ss:Index="1048576"><Cell><Data ss:Type="String">last</Data></Cell></Row>
               <Row><Cell><Data ss:Type="String">overflow</Data></Cell></Row>"#,
        );
        assert!(try_parse_pseudo_xls_bytes(seq_oob.as_bytes(), None).is_err());

        // 6. Exact MAX_ROWS (1048576) is valid and places cell on 0-based index 1048575
        let valid_last = make_xml(
            r#"<Row ss:Index="1048576"><Cell><Data ss:Type="String">last</Data></Cell></Row>"#,
        );
        let (wb, _) = try_parse_pseudo_xls_bytes(valid_last.as_bytes(), None)
            .unwrap()
            .expect("row 1048576 is valid");
        assert_eq!(
            wb.sheets[0].value(crate::sync::MAX_ROWS - 1, 0),
            Value::Text("last".into())
        );
    }

    #[test]
    fn issue_07_html_huge_rowspan_colspan_uses_o1_memory_and_clamps_spans() {
        // 1. 65-byte DoS payload: rowspan=10000 x colspan=16384 followed by <tr><td>y</td></tr>
        // Must NOT allocate 163.8M entries; finishes in <100ms and rejects col overflow (Issue 13.3).
        let dos_full =
            "<table><tr><td rowspan=\"10000\" colspan=\"16384\">x</td></tr><tr><td>y</td></tr></table>";
        let t0 = std::time::Instant::now();
        let res_full = try_parse_pseudo_xls_bytes(dos_full.as_bytes(), None);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(200),
            "huge rowspan x colspan took too long: {:?}",
            t0.elapsed()
        );
        let err = res_full.unwrap_err();
        assert!(
            err.to_string().contains("列数超过工作表上限"),
            "expected MAX_COLS overflow error, got: {err}"
        );

        // 2. Huge rowspan=10000 x colspan=16383 leaves column 16383 open for row 1's `y`
        let dos_open =
            "<table><tr><td rowspan=\"10000\" colspan=\"16383\">x</td></tr><tr><td>y</td></tr></table>";
        let t1 = std::time::Instant::now();
        let (wb, _) = try_parse_pseudo_xls_bytes(dos_open.as_bytes(), None)
            .unwrap()
            .expect("rowspan=10000 colspan=16383 must parse cleanly");
        assert!(
            t1.elapsed() < std::time::Duration::from_millis(200),
            "huge rowspan x colspan took too long: {:?}",
            t1.elapsed()
        );
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Text("x".into()));
        assert_eq!(sh.value(1, crate::sync::MAX_COLS - 1), Value::Text("y".into()));
        assert_eq!(sh.merges, vec![(0, 0, 9999, crate::sync::MAX_COLS - 2)]);

        // 3. Interleaved active rowspans clamp colspan against the next active span properly
        let interleaved = "<table>\
            <tr><td rowspan=\"2\" colspan=\"2\">L</td><td>M1</td><td>M2</td><td rowspan=\"2\" colspan=\"2\">R</td></tr>\
            <tr><td colspan=\"5\">CLAMPED</td><td>AFTER</td></tr>\
            <tr><td>B0</td><td>B1</td><td>B2</td></tr>\
            </table>";
        let (wb_i, _) = try_parse_pseudo_xls_bytes(interleaved.as_bytes(), None)
            .unwrap()
            .expect("interleaved spans");
        let si = &wb_i.sheets[0];
        assert_eq!(si.value(1, 2), Value::Text("CLAMPED".into()));
        assert_eq!(si.value(1, 6), Value::Text("AFTER".into()));
        assert_eq!(si.value(2, 0), Value::Text("B0".into()));
        assert!(si.merges.contains(&(1, 2, 1, 3)));
    }

    #[test]
    fn issue_13_x_num_preservation_truncated_xmlss_and_html_bounds() {
        // 13.1: x:num with leading zero, >15-digit ID, and mso-number-format:@
        let html = r##"<html><head><style>.txt { mso-number-format: "\@"; }</style></head><body><table>
            <tr>
                <td x:num="001234">001234</td>
                <td x:num="12345678901234567890">12345678901234567890</td>
                <td x:num="12345678901234567890">1.23E+19</td>
                <td class="txt" x:num="12345">12345</td>
                <td style="mso-number-format:'@'" x:num="12345">0012345</td>
                <td x:num>001234</td>
                <td x:num="1234.56">¥1,234.56</td>
            </tr>
        </table></body></html>"##;
        let (wb, _) = try_parse_pseudo_xls_bytes(html.as_bytes(), None)
            .unwrap()
            .expect("HTML x:num test");
        let sh = &wb.sheets[0];
        assert_eq!(sh.value(0, 0), Value::Text("001234".into()));
        assert_eq!(sh.value(0, 1), Value::Text("12345678901234567890".into()));
        assert_eq!(sh.value(0, 2), Value::Text("12345678901234567890".into()));
        assert_eq!(sh.value(0, 3), Value::Text("12345".into()));
        assert_eq!(sh.value(0, 4), Value::Text("0012345".into()));
        assert_eq!(sh.value(0, 5), Value::Text("001234".into()));
        assert_eq!(sh.value(0, 6), Value::Number(1234.56));

        // 13.2: Truncated SpreadsheetML XML (both mid-tag syntax error AND clean EOF before </Workbook>)
        let trunc_mid = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="S1"><Table>
  <Row><Cell><Data ss:Type="String">ok</Data></Cell></Row>
  <Row><Cell><Data ss:Type="Str"#;
        let err_mid = try_parse_pseudo_xls_bytes(trunc_mid.as_bytes(), None).unwrap_err();
        assert!(
            err_mid.to_string().contains("损坏或被截断"),
            "expected truncation error, got: {err_mid}"
        );

        let trunc_eof = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="S1"><Table>
  <Row><Cell><Data ss:Type="String">ok</Data></Cell></Row>"#;
        let err_eof = try_parse_pseudo_xls_bytes(trunc_eof.as_bytes(), None).unwrap_err();
        assert!(
            err_eof.to_string().contains("损坏或被截断"),
            "expected missing </Workbook> error, got: {err_eof}"
        );

        // 13.3: HTML exceeding MAX_COLS and MAX_ROWS must bail explicitly
        let html_col_oob = "<table><tr><td colspan=\"16384\">fill</td><td>overflow</td></tr></table>";
        let err_col = try_parse_pseudo_xls_bytes(html_col_oob.as_bytes(), None).unwrap_err();
        assert!(
            err_col.to_string().contains("列数超过工作表上限"),
            "expected MAX_COLS error, got: {err_col}"
        );

        let mut html_row_oob = String::from("<html><body>");
        // 105 tables x rowspan=10000 pushes cur_row to MAX_ROWS (1_048_576); 106th table overflows!
        for _ in 0..106 {
            html_row_oob.push_str("<table><tr><td rowspan=\"10000\">r</td></tr></table>");
        }
        html_row_oob.push_str("</body></html>");
        let err_row = try_parse_pseudo_xls_bytes(html_row_oob.as_bytes(), None).unwrap_err();
        assert!(
            err_row.to_string().contains("行数超过工作表上限"),
            "expected MAX_ROWS error, got: {err_row}"
        );
    }

    #[test]
    fn delimited_limits_are_checked_during_tokenization_and_stop_tsv_fallback() {
        let max_cols = crate::sync::MAX_COLS as usize;
        for (delim, prefix) in [
            (',', "id,"),
            (';', "id;"),
            ('\t', "id\t"),
            ('\t', "\"id\"x\t"),
        ] {
            let text = format!(
                "{prefix}{}{}",
                delim.to_string().repeat(max_cols),
                "x".repeat(100_000)
            );
            let mut polls = 0;
            let err = collect_delimited_cells(&text, delim, true, || {
                polls += 1;
                if polls > 5 {
                    bail!("parser consumed the oversized row's tail");
                }
                Ok(())
            })
            .err()
            .expect("column overflow must fail before scanning the tail");
            assert!(err.to_string().contains("列数超过"), "{err}");
        }

        let too_many_rows = ",\n".repeat(crate::sync::MAX_ROWS as usize + 1);
        let err = collect_delimited_cells(&too_many_rows, ',', true, || Ok(()))
            .err()
            .unwrap();
        assert!(err.to_string().contains("行数超过"), "{err}");
        let too_many_cells = "x,x\n".repeat(MAX_PSEUDO_CELLS / 2 + 1);
        let err = collect_delimited_cells(&too_many_cells, ',', true, || Ok(()))
            .err()
            .unwrap();
        assert!(err.to_string().contains("单元格数量超过"), "{err}");
    }

    #[test]
    fn delimited_load_cancels_inside_multiline_fields_in_strict_and_loose_modes() {
        for (delim, prefix, cancel_at) in [
            (',', "id,", 2),
            (';', "id;", 2),
            ('\t', "id\t", 2),
            // First poll is in strict mode, then malformed quoting triggers the permissive retry.
            ('\t', "\"id\"x\t", 3),
        ] {
            let text = format!("{prefix}\"{}\"", "abc\n".repeat(30_000));
            let ctrl = LoadControl::new();
            let mut polls = 0;
            let err = collect_delimited_cells(&text, delim, true, || {
                polls += 1;
                if polls == cancel_at {
                    ctrl.cancel();
                }
                check_load_cancelled(Some(&ctrl))
            })
            .err()
            .expect("mid-field cancellation must not be mistaken for a syntax error");
            assert!(crate::xlsx::is_load_cancelled_err(&err), "{err}");
            assert_eq!(polls, cancel_at, "must not retry after cancellation");
        }
    }

    #[test]
    fn delimited_sparse_records_preserve_coordinates_without_counting_empty_fields() {
        let last = crate::sync::MAX_COLS - 1;
        let row = format!("x{}y\n", ",".repeat(last as usize));
        let text = row.repeat(40); // 655,360 fields, only 80 populated
        let data = collect_delimited_cells(&text, ',', true, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(data.max_cols, crate::sync::MAX_COLS as usize);
        assert_eq!(data.cells.len(), 80);
        assert_eq!(data.cells[79], (39, last, "y".into()));

        let tsv = "id\titem\n1\t\"24\" Display\n2\t\"abc\tdef\nnext\"\n";
        let (wb, _) = try_parse_delimited_workbook(tsv, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(wb.sheets[0].value(1, 1), Value::Text("24 Display".into()));
        assert_eq!(
            wb.sheets[0].value(2, 1),
            Value::Text("abc\tdef\nnext".into())
        );
    }

    #[test]
    fn sec_6_4_load_control_cancellation_for_xmlss_html_and_csv() {
        let cancelled = Arc::new(LoadControl::new());
        cancelled.cancel();

        // 1. On-disk cancellation via try_load_pseudo_xls_with_control
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("cancel_me.xls");
        std::fs::write(&csv_path, "A,B\n1,2\n3,4\n").unwrap();
        let err = try_load_pseudo_xls_with_control(&csv_path, Some(cancelled.clone())).unwrap_err();
        assert!(crate::xlsx::is_load_cancelled_err(&err), "got: {err}");

        // Non-cancelled LoadControl loads normally
        let active = Arc::new(LoadControl::new());
        let (wb, _) = try_load_pseudo_xls_with_control(&csv_path, Some(active))
            .unwrap()
            .expect("uncancelled LoadControl must load CSV");
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(1.0));

        // 2. Direct parser cancellation inside XMLSS, HTML, and CSV/TSV (each >1024 iterations)
        let mut big_xml = String::from(
            r#"<?xml version="1.0"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet ss:Name="S"><Table>"#,
        );
        for i in 0..1200 {
            big_xml.push_str(&format!("<Row><Cell><Data ss:Type=\"Number\">{i}</Data></Cell></Row>"));
        }
        big_xml.push_str("</Table></Worksheet></Workbook>");
        let e_xml = parse_xmlss_workbook(&big_xml, Some(&cancelled)).unwrap_err();
        assert!(crate::xlsx::is_load_cancelled_err(&e_xml), "xmlss err: {e_xml}");

        let mut big_html = String::from("<table>");
        for i in 0..1200 {
            big_html.push_str(&format!("<tr><td>{i}</td><td>v</td></tr>"));
        }
        big_html.push_str("</table>");
        let e_html = parse_html_workbook(&big_html, None, Some(&cancelled)).unwrap_err();
        assert!(crate::xlsx::is_load_cancelled_err(&e_html), "html err: {e_html}");

        let mut big_csv = String::from("k;v\n");
        for i in 0..1200 {
            big_csv.push_str(&format!("K{i};{i},50\n"));
        }
        let e_csv = try_parse_delimited_workbook(&big_csv, None, Some(&cancelled)).unwrap_err();
        assert!(crate::xlsx::is_load_cancelled_err(&e_csv), "csv err: {e_csv}");

        // 3. Uncancelled LoadControl passes through the 1024-iteration checkpoints cleanly
        let ok_ctrl = LoadControl::new();
        assert!(parse_xmlss_workbook(&big_xml, Some(&ok_ctrl)).unwrap().is_some());
        assert!(parse_html_workbook(&big_html, None, Some(&ok_ctrl)).unwrap().is_some());
        assert!(try_parse_delimited_workbook(&big_csv, None, Some(&ok_ctrl)).unwrap().is_some());
    }
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod workbook_html_limits {
    use super::*;
    use crate::capacity::expansion_cost::observe;

    #[test]
    fn archive_pages_debit_the_same_content_budget_and_count_formula_only_cells() {
        let left = "<table><tr><td>1</td><td></td><td>2</td></tr></table>";
        let right = "<table><tr><td x:fmla=\"=1+2\"></td><td>4</td></tr></table>";
        for split in [false, true] {
            let pages =
                if split { vec![left.to_owned(), right.to_owned()] } else { vec![format!("{left}{right}")] };
            let archive = mhtml::Archive {
                pages: pages
                    .into_iter()
                    .enumerate()
                    .map(|(i, html)| mhtml::Page { html, name: Some(format!("Page{i}")) })
                    .collect(),
                encoding_name: "UTF-8".into(),
                damaged: 0,
            };
            for limit in [4, 3] {
                let (result, seen) =
                    observe(Some(("html.cells", limit)), || parse_web_archive(&archive, None, None));
                if limit == 3 {
                    let message = result.err().expect("第 4 个内容格须中止整簿导入").to_string();
                    assert!(message.contains("上限"));
                    assert_eq!(seen.get("html.written"), 3);
                } else {
                    let w = result.unwrap().unwrap();
                    assert_eq!(seen.get("html.written"), 4);
                    assert_eq!(w.sheets.len(), if split { 2 } else { 1 });
                    assert_eq!(w.sheet(0).value(0, 1), Value::Empty);
                    assert_eq!(w.sheet(0).value(0, 2), Value::Number(2.));
                    let formulas = w
                        .sheets
                        .iter()
                        .map(|sh| {
                            sh.iter()
                                .filter(|(_, c)| c.formula.is_some() && c.value == Value::Number(3.))
                                .count()
                        })
                        .sum::<usize>();
                    assert_eq!(formulas, 1);
                }
            }
        }
    }

    #[test]
    fn nested_table_gaps_keep_sparse_positions_without_blank_cell_expansion() {
        for n in [4usize, 16, 32, 64] {
            let wide = format!(
                "<table><tr>{}</tr>{}</table>",
                "<td>1</td>".repeat(n),
                "<tr><td>2</td></tr>".repeat(n - 1)
            );
            let narrow = format!("<table>{}</table>", "<tr><td>3</td></tr>".repeat(n));
            for reversed in [true, false] {
                let (l, r) = if reversed { (&narrow, &wide) } else { (&wide, &narrow) };
                let html = format!("<table><tr><td>{l}</td><td>{r}</td></tr></table>");
                let css = HtmlCssRules::parse_all(&html);
                let hidden = Hidden::new(&html, &css);
                let (flat, offsets) = tables::flatten(&html, &hidden);
                let (result, wr) =
                    observe(Some(("html.cells", 3 * n - 1)), || parse_html_workbook(&html, None, None));
                let w = result.unwrap().unwrap();
                let s = w.sheet(0);
                let offset = u32::from(reversed);
                let other = if reversed { 0 } else { n as u32 };
                assert_eq!(s.iter().count(), 3 * n - 1);
                assert_eq!(wr.get("html.written"), 3 * n - 1);
                assert!(s.merges.is_empty());
                for i in 0..n as u32 {
                    assert_eq!(s.value(0, i + offset), Value::Number(1.));
                    assert_eq!(s.value(i, other), Value::Number(3.));
                    if i > 0 {
                        assert_eq!(s.value(i, offset), Value::Number(2.));
                        assert_eq!(s.value(i, offset + 1), Value::Empty);
                    }
                }
                let fillers = flat.matches("<td></td>").count();
                eprintln!(
                    "nested n={n} reversed={reversed} gaps={} fillers={fillers} bytes={}",
                    offsets.len(),
                    flat.len()
                );
                assert_eq!(fillers, 0);
                assert_eq!(offsets.len(), if reversed { 0 } else { n - 1 });
                assert!(flat.len() <= 6 * html.len());
            }
        }
        let nested = "<table><tr><td><table><tr><td rowspan=\"2\">7</td><td>8</td></tr>\
                      <tr><td>9</td></tr></table></td><td><table><tr><td>A</td></tr>\
                      <tr><td>B</td></tr></table></td></tr></table>";
        let w = parse_html_workbook(nested, None, None).unwrap().unwrap();
        assert_eq!(w.sheet(0).merges, vec![(0, 0, 1, 0)]);
        assert_eq!(w.sheet(0).value(1, 1), Value::Number(9.));
        assert_eq!(w.sheet(0).value(1, 2), Value::text("B"));
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::{PseudoMergeIndex, parse_html_workbook, parse_xmlss_workbook};
    use crate::model::{Sheet, Value};
    use std::fmt::Write as _;

    // #290: Pseudo-XLS XMLSS & HTML merge acceptance must preserve first-come priority across
    // blank, duplicate, partially overlapping, adjacent, and multi-sheet merges in O(N log A).
    #[test]
    fn m5p3b_290_pseudo_xls_merges_first_come_priority_and_variants() {
        // 1. Disjoint 64-row merges (populated and blank) in both XMLSS and HTML must run in O(N) checks.
        for blank in [false, true] {
            let mut xmlss = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet ss:Name="Report"><Table>"#,
            );
            let mut html = String::from("<html><body><table>");
            for i in 0..64u32 {
                if blank {
                    xmlss.push_str(r#"<Row><Cell ss:MergeAcross="1"/></Row>"#);
                    html.push_str(r#"<tr><td colspan="2"></td></tr>"#);
                } else {
                    write!(
                        xmlss,
                        r#"<Row><Cell ss:MergeAcross="1"><Data ss:Type="String">Sec {i}</Data></Cell></Row>"#
                    )
                    .unwrap();
                    write!(html, r#"<tr><td colspan="2">Sec {i}</td></tr>"#).unwrap();
                }
            }
            xmlss.push_str(
                r#"<Row><Cell><Data ss:Type="String">End</Data></Cell></Row></Table></Worksheet></Workbook>"#,
            );
            html.push_str("<tr><td>End</td></tr></table></body></html>");

            let (wb_xml_res, xml_readings) = crate::capacity::expansion_cost::observe(None, || {
                parse_xmlss_workbook(&xmlss, None)
            });
            let (wb_html_res, html_readings) = crate::capacity::expansion_cost::observe(None, || {
                parse_html_workbook(&html, None, None)
            });
            let xml_checks = xml_readings.get("pseudo.merge_checks");
            let html_checks = html_readings.get("pseudo.merge_checks");
            assert!(
                xml_checks > 0 && xml_checks <= 128,
                "xmlss 64 merges must stay O(N), got {xml_checks} checks (quadratic would be 2016)"
            );
            assert!(
                html_checks > 0 && html_checks <= 128,
                "html 64 merges must stay O(N), got {html_checks} checks (quadratic would be 2016)"
            );
            let wb_xml = wb_xml_res.unwrap().unwrap();
            let wb_html = wb_html_res.unwrap().unwrap();
            for sh in [&wb_xml.sheets[0], &wb_html.sheets[0]] {
                assert_eq!(sh.merges.len(), 64);
                for i in 0..64u32 {
                    assert_eq!(sh.merges[i as usize], (i, 0, i, 1));
                    if blank {
                        assert_eq!(sh.value(i, 0), Value::Empty);
                    } else {
                        assert_eq!(sh.value(i, 0), Value::text(format!("Sec {i}")));
                    }
                }
                assert_eq!(sh.value(64, 0), Value::text("End"));
            }
        }

        // 2. Direct duplicate, partial overlap, vertical overlap, and adjacent priority check.
        let mut sheet = Sheet::new("Check");
        let mut index = PseudoMergeIndex::default();
        for &(r1, c1, r2, c2) in &[
            (0u32, 0u32, 0u32, 1u32),
            (0, 0, 0, 1), // duplicate
            (0, 1, 0, 2), // partial horizontal overlap
            (0, 2, 0, 3), // adjacent -> accepted
            (0, 0, 2, 0), // vertical overlap with (0,0,0,1)
            (1, 0, 1, 1), // next row -> accepted
        ] {
            index.push(&mut sheet, r1, c1, r2, c2);
        }
        assert_eq!(sheet.merges, vec![(0, 0, 0, 1), (0, 2, 0, 3), (1, 0, 1, 1)]);

        // 3. XMLSS vertical MergeDown overlapping a subsequent row's MergeAcross + adjacent cells,
        //    plus a second Worksheet with identical coordinates (index must reset per sheet).
        let xmlss_overlap = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">"#,
            r#"<Worksheet ss:Name="S1"><Table>"#,
            r#"<Row><Cell ss:MergeDown="2"><Data ss:Type="String">Tall</Data></Cell></Row>"#,
            r#"<Row><Cell ss:MergeAcross="1"><Data ss:Type="String">Overlap</Data></Cell>"#,
            r#"<Cell ss:MergeAcross="1"><Data ss:Type="String">NextCol</Data></Cell></Row>"#,
            r#"<Row><Cell ss:Index="2" ss:MergeAcross="1"><Data ss:Type="String">AdjToTall</Data></Cell></Row>"#,
            r#"</Table></Worksheet>"#,
            r#"<Worksheet ss:Name="S2"><Table>"#,
            r#"<Row><Cell ss:MergeDown="2"><Data ss:Type="String">Tall2</Data></Cell></Row>"#,
            r#"</Table></Worksheet></Workbook>"#
        );
        let wb = parse_xmlss_workbook(xmlss_overlap, None).unwrap().unwrap();
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(
            wb.sheets[0].merges,
            vec![(0, 0, 2, 0), (1, 2, 1, 3), (2, 1, 2, 2)]
        );
        assert_eq!(wb.sheets[1].merges, vec![(0, 0, 2, 0)]);

        // 4. HTML rowspan + adjacent colspan.
        let html_span = concat!(
            r#"<html><body><table>"#,
            r#"<tr><td rowspan="2">Tall</td><td colspan="2">Top</td></tr>"#,
            r#"<tr><td colspan="2">Bot</td></tr>"#,
            r#"</table></body></html>"#
        );
        let wb_h = parse_html_workbook(html_span, None, None).unwrap().unwrap();
        assert_eq!(wb_h.sheets[0].merges, vec![(0, 0, 1, 0), (0, 1, 0, 2), (1, 1, 1, 2)]);
    }
}
