//! Shared strings and worksheet rows are sliced directly on raw UTF-8 bytes
//! without a pre-pass XML lexer, and decoded by a persistent worker pool.
use super::{
    Formulas, Loaded, MasterSpec, ParsedCell, PartNamespace, RowLayout, SharedMasters, Strings, StyleLookup,
    expand_shared, formula_range, office_cell_text, parse_section, string_item,
};
use crate::store::{LoadedPage, LoadedPagesBuilder, LoadedStylePage, LoadedStylesBuilder};
use anyhow::{Context, Result, ensure};
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};
use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, RwLock};

const READ_BUF_BYTES: usize = 256 * 1024;

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static CACHED: AtomicU8 = AtomicU8::new(0);
    match CACHED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let ok = std::arch::is_x86_feature_detected!("avx2");
            CACHED.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
            ok
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memchr_avx2(needle: u8, hay: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let len = hay.len();
    let ptr = hay.as_ptr();
    let vn = _mm256_set1_epi8(needle as i8);
    let mut i = 0usize;
    while i + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, vn)) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    while i < len {
        if unsafe { *ptr.add(i) } == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memchr2_avx2(n1: u8, n2: u8, hay: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let len = hay.len();
    let ptr = hay.as_ptr();
    let v1 = _mm256_set1_epi8(n1 as i8);
    let v2 = _mm256_set1_epi8(n2 as i8);
    let mut i = 0usize;
    while i + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let eq = _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v1), _mm256_cmpeq_epi8(chunk, v2));
        let mask = _mm256_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    while i < len {
        let b = unsafe { *ptr.add(i) };
        if b == n1 || b == n2 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memchr3_avx2(n1: u8, n2: u8, n3: u8, hay: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let len = hay.len();
    let ptr = hay.as_ptr();
    let v1 = _mm256_set1_epi8(n1 as i8);
    let v2 = _mm256_set1_epi8(n2 as i8);
    let v3 = _mm256_set1_epi8(n3 as i8);
    let mut i = 0usize;
    while i + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let eq12 = _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v1), _mm256_cmpeq_epi8(chunk, v2));
        let eq = _mm256_or_si256(eq12, _mm256_cmpeq_epi8(chunk, v3));
        let mask = _mm256_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    while i < len {
        let b = unsafe { *ptr.add(i) };
        if b == n1 || b == n2 || b == n3 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
pub(crate) fn simd_memchr(needle: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if hay.len() >= 32 && has_avx2() {
            return unsafe { memchr_avx2(needle, hay) };
        }
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let vn = unsafe { _mm_set1_epi8(needle as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            if unsafe { *ptr.add(i) } == needle {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == needle)
    }
}

#[inline]
pub(crate) fn simd_memchr2(n1: u8, n2: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if hay.len() >= 32 && has_avx2() {
            return unsafe { memchr2_avx2(n1, n2, hay) };
        }
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let v1 = unsafe { _mm_set1_epi8(n1 as i8) };
            let v2 = unsafe { _mm_set1_epi8(n2 as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let eq = unsafe { _mm_or_si128(_mm_cmpeq_epi8(chunk, v1), _mm_cmpeq_epi8(chunk, v2)) };
                let mask = unsafe { _mm_movemask_epi8(eq) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            let b = unsafe { *ptr.add(i) };
            if b == n1 || b == n2 {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == n1 || b == n2)
    }
}

#[inline]
pub(crate) fn simd_memchr3(n1: u8, n2: u8, n3: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if hay.len() >= 32 && has_avx2() {
            return unsafe { memchr3_avx2(n1, n2, n3, hay) };
        }
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let v1 = unsafe { _mm_set1_epi8(n1 as i8) };
            let v2 = unsafe { _mm_set1_epi8(n2 as i8) };
            let v3 = unsafe { _mm_set1_epi8(n3 as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let eq12 = unsafe { _mm_or_si128(_mm_cmpeq_epi8(chunk, v1), _mm_cmpeq_epi8(chunk, v2)) };
                let eq = unsafe { _mm_or_si128(eq12, _mm_cmpeq_epi8(chunk, v3)) };
                let mask = unsafe { _mm_movemask_epi8(eq) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            let b = unsafe { *ptr.add(i) };
            if b == n1 || b == n2 || b == n3 {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == n1 || b == n2 || b == n3)
    }
}

#[inline]
fn is_xml_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

#[inline]
fn local_tag_name(raw: &[u8]) -> &[u8] {
    match simd_memchr(b':', raw) {
        Some(colon) => &raw[colon + 1..],
        None => raw,
    }
}

#[derive(Clone, Copy, Debug)]
enum XmlSlice {
    Comment { end: usize },
    CData { end: usize },
    DeclOrPi { end: usize },
    Start { end: usize, name_start: usize, name_end: usize, empty: bool },
    End { end: usize, name_start: usize, name_end: usize },
}

/// Inspect the XML construct starting at `buf[at]` (where `buf[at] == b'<'`).
/// Returns `Ok(None)` when more bytes from the underlying `Read` are required.
fn parse_lt_at(buf: &[u8], at: usize) -> Result<Option<XmlSlice>> {
    let rest = &buf[at..];
    if rest.len() < 2 {
        return Ok(None);
    }
    match rest[1] {
        b'!' => {
            if rest.len() < 4 {
                return Ok(None);
            }
            if rest.starts_with(b"<!--") {
                let Some(rel) = find_subslice(&rest[4..], b"-->") else {
                    return Ok(None);
                };
                return Ok(Some(XmlSlice::Comment { end: at + 4 + rel + 3 }));
            }
            if rest.len() < 9 && b"<![CDATA[".starts_with(rest) {
                return Ok(None);
            }
            if rest.starts_with(b"<![CDATA[") {
                let Some(rel) = find_subslice(&rest[9..], b"]]>") else {
                    return Ok(None);
                };
                return Ok(Some(XmlSlice::CData { end: at + 9 + rel + 3 }));
            }
            // DOCTYPE or other declaration
            let Some(rel) = simd_memchr(b'>', &rest[2..]) else {
                return Ok(None);
            };
            Ok(Some(XmlSlice::DeclOrPi { end: at + 2 + rel + 1 }))
        }
        b'?' => {
            let Some(rel) = find_subslice(&rest[2..], b"?>") else {
                return Ok(None);
            };
            Ok(Some(XmlSlice::DeclOrPi { end: at + 2 + rel + 2 }))
        }
        b'/' => {
            let mut i = 2;
            while i < rest.len() && !is_xml_ws(rest[i]) && rest[i] != b'>' {
                i += 1;
            }
            if i == rest.len() {
                return Ok(None);
            }
            let name_end = at + i;
            while i < rest.len() && is_xml_ws(rest[i]) {
                i += 1;
            }
            if i >= rest.len() {
                return Ok(None);
            }
            ensure!(rest[i] == b'>', "无效结束标签");
            ensure!(name_end > at + 2, "空结束标签");
            Ok(Some(XmlSlice::End {
                end: at + i + 1,
                name_start: at + 2,
                name_end,
            }))
        }
        _ => {
            let mut i = 1;
            while i < rest.len() && !is_xml_ws(rest[i]) && rest[i] != b'>' && rest[i] != b'/' {
                i += 1;
            }
            if i == rest.len() {
                return Ok(None);
            }
            let name_end = at + i;
            ensure!(name_end > at + 1, "无效起始标签");
            let mut quote = 0;
            if !advance_open_tag(rest, &mut i, &mut quote) {
                return Ok(None);
            }
            Ok(Some(XmlSlice::Start {
                end: at + i,
                name_start: at + 1,
                name_end,
                empty: rest[i - 2] == b'/',
            }))
        }
    }
}

/// Advance past an unquoted '>'. Carry the active quote across refills.
#[inline]
fn advance_open_tag(buf: &[u8], next: &mut usize, quote: &mut u8) -> bool {
    while *next < buf.len() {
        let tail = &buf[*next..];
        let marker = if *quote == 0 {
            simd_memchr3(b'>', b'"', b'\'', tail)
        } else {
            simd_memchr(*quote, tail)
        };
        let Some(rel) = marker else {
            *next = buf.len();
            return false;
        };
        *next += rel + 1;
        if *quote != 0 {
            *quote = 0;
        } else if tail[rel] == b'>' {
            return true;
        } else {
            *quote = tail[rel];
        }
    }
    false
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let first = needle[0];
    let mut pos = 0;
    while pos + needle.len() <= haystack.len() {
        let rel = simd_memchr(first, &haystack[pos..])?;
        pos += rel;
        if pos + needle.len() > haystack.len() {
            return None;
        }
        if &haystack[pos..pos + needle.len()] == needle {
            return Some(pos);
        }
        pos += 1;
    }
    None
}

/// The buffered record always starts at its opening '<', even when the window
/// moves. Offsets therefore survive refills without retaining a buffer pointer.
/// XML text and attributes cannot contain a literal '<'. Only comments, CDATA
/// and processing instructions can hide an apparent end tag inside a record.
pub(in crate::xlsx) struct RecordEnd {
    next: usize,
    name_end: usize,
    depth: usize,
    state: ScanState,
}

#[derive(Clone, Copy)]
enum ScanState {
    Content,
    Through(&'static [u8]),
    NestedStart(u8),
    EndTag,
}

impl RecordEnd {
    pub(in crate::xlsx) fn new(name_end: usize, open_end: usize) -> Self {
        debug_assert!(name_end > 1 && open_end > name_end);
        Self { next: open_end, name_end, depth: 1, state: ScanState::Content }
    }

    /// Return the exclusive end of this row or shared string. On None, append
    /// more bytes to the *same* record and resume with this cursor.
    pub(in crate::xlsx) fn find_matching_close(&mut self, buf: &[u8]) -> Result<Option<usize>> {
        #[cfg(test)]
        let start_next = self.next;
        let res = (|| -> Result<Option<usize>> {
            let name = &buf[1..self.name_end];
            let last = buf[self.name_end - 1];
            loop {
                match self.state {
                    ScanState::Through(marker) => {
                        let Some(rel) = find_subslice(&buf[self.next..], marker) else {
                            // Only the marker itself can straddle the next read.
                            self.next = self.next.max(buf.len().saturating_sub(marker.len() - 1));
                            return Ok(None);
                        };
                        self.next += rel + marker.len();
                        self.state = ScanState::Content;
                    }
                    ScanState::NestedStart(mut quote) => {
                        if !advance_open_tag(buf, &mut self.next, &mut quote) {
                            self.state = ScanState::NestedStart(quote);
                            return Ok(None);
                        }
                        if buf[self.next - 2] != b'/' {
                            self.depth += 1;
                        }
                        self.state = ScanState::Content;
                    }
                    ScanState::EndTag => {
                        while self.next < buf.len() && is_xml_ws(buf[self.next]) {
                            self.next += 1;
                        }
                        if self.next == buf.len() {
                            return Ok(None);
                        }
                        ensure!(buf[self.next] == b'>', "无效结束标签");
                        self.next += 1;
                        self.depth -= 1;
                        if self.depth == 0 {
                            return Ok(Some(self.next));
                        }
                        self.state = ScanState::Content;
                    }
                    ScanState::Content => {}
                }

                // Skip ordinary cell tags with one SIMD search per compact row.
                let Some(rel) = simd_memchr3(last, b'!', b'?', &buf[self.next..]) else {
                    self.next = buf.len();
                    return Ok(None);
                };
                let at = self.next + rel;
                self.next = at + 1;
                if buf[at] != last {
                    if buf[at - 1] != b'<' {
                        continue;
                    }
                    let start = &buf[at - 1..];
                    if buf[at] == b'?' {
                        self.state = ScanState::Through(b"?>");
                    } else if start.starts_with(b"<!--") {
                        self.next += 2;
                        self.state = ScanState::Through(b"-->");
                    } else if start.starts_with(b"<![CDATA[") {
                        self.next += 7;
                        self.state = ScanState::Through(b"]]>");
                    } else if b"<!--".starts_with(start) || b"<![CDATA[".starts_with(start) {
                        self.next = at;
                        return Ok(None);
                    } else {
                        anyhow::bail!("记录内存在无效 XML 声明");
                    }
                    continue;
                }

                let Some(before) = buf[..self.next].strip_suffix(name) else { continue };
                let Some(&sep) = buf.get(self.next) else {
                    self.next = at;
                    return Ok(None);
                };
                if sep != b'>' && !is_xml_ws(sep) && sep != b'/' {
                    continue;
                }
                if before.ends_with(b"</") {
                    if sep == b'>' && self.depth == 1 {
                        return Ok(Some(self.next + 1));
                    }
                    self.state = ScanState::EndTag;
                } else if before.ends_with(b"<") {
                    // An extension can locally rebind the same name. Never cut
                    // the enclosing record at its child's closing tag.
                    self.state = ScanState::NestedStart(0);
                }
            }
        })();
        #[cfg(test)]
        {
            let call_end = match &res {
                Ok(Some(end)) => *end,
                _ => buf.len(),
            };
            crate::capacity::expansion_cost::add(
                "xlsx.stream.nested_scan_bytes",
                call_end.saturating_sub(start_next),
            );
        }
        res
    }
}

/// Extract `r="123"` from a `<row ...>` start tag slice without allocating.
fn extract_row_attr(tag_bytes: &[u8]) -> Result<Option<u32>> {
    // Skip `<` + tag name
    let mut i = 1;
    while i < tag_bytes.len() && !is_xml_ws(tag_bytes[i]) && tag_bytes[i] != b'>' && tag_bytes[i] != b'/' {
        i += 1;
    }
    while i < tag_bytes.len() {
        while i < tag_bytes.len() && is_xml_ws(tag_bytes[i]) {
            i += 1;
        }
        if i >= tag_bytes.len() || tag_bytes[i] == b'>' || tag_bytes[i] == b'/' {
            break;
        }
        let key_start = i;
        while i < tag_bytes.len() && !is_xml_ws(tag_bytes[i]) && tag_bytes[i] != b'=' && tag_bytes[i] != b'>' {
            i += 1;
        }
        let key = &tag_bytes[key_start..i];
        while i < tag_bytes.len() && is_xml_ws(tag_bytes[i]) {
            i += 1;
        }
        if i >= tag_bytes.len() || tag_bytes[i] != b'=' {
            break;
        }
        i += 1;
        while i < tag_bytes.len() && is_xml_ws(tag_bytes[i]) {
            i += 1;
        }
        if i >= tag_bytes.len() || (tag_bytes[i] != b'"' && tag_bytes[i] != b'\'') {
            break;
        }
        let quote = tag_bytes[i];
        i += 1;
        let val_start = i;
        while i < tag_bytes.len() && tag_bytes[i] != quote {
            i += 1;
        }
        if i >= tag_bytes.len() {
            break;
        }
        let val = &tag_bytes[val_start..i];
        i += 1;
        if key == b"r" {
            if let Some(n) = parse_u32_ascii(val) {
                return Ok(Some(n.checked_sub(1).context("行号为零")?));
            }
            let s = std::str::from_utf8(val).context("无效行号编码")?;
            let n = s.parse::<u32>().context("无效行号")?;
            return Ok(Some(n.checked_sub(1).context("行号为零")?));
        }
    }
    Ok(None)
}

const SST_BATCH_BYTES: usize = 1024 * 1024;
const SST_PARALLEL_MIN_ITEMS: usize = 2048;

#[inline]
fn empty_shared_arc() -> std::sync::Arc<str> {
    crate::model::StringPool::empty_arc()
}

#[inline]
fn strip_open_exact<'a>(bytes: &'a [u8], prefix: &[u8], local: &[u8]) -> Option<&'a [u8]> {
    bytes
        .strip_prefix(b"<")?
        .strip_prefix(prefix)?
        .strip_prefix(local)?
        .strip_prefix(b">")
}

#[inline]
fn strip_close_exact<'a>(bytes: &'a [u8], prefix: &[u8], local: &[u8]) -> Option<&'a [u8]> {
    bytes
        .strip_suffix(b">")?
        .strip_suffix(local)?
        .strip_suffix(prefix)?
        .strip_suffix(b"</")
}

#[inline]
fn starts_with_open_tag<'a>(bytes: &'a [u8], prefix: &[u8], local: &[u8]) -> Option<&'a [u8]> {
    let rest = bytes
        .strip_prefix(b"<")?
        .strip_prefix(prefix)?
        .strip_prefix(local)?;
    let &next = rest.first()?;
    if is_xml_ws(next) || next == b'>' || next == b'/' {
        Some(rest)
    } else {
        None
    }
}

#[inline]
fn starts_with_close_tag(bytes: &[u8], prefix: &[u8], local: &[u8]) -> bool {
    bytes
        .strip_prefix(b"</")
        .and_then(|b| b.strip_prefix(prefix))
        .and_then(|b| b.strip_prefix(local))
        .is_some_and(|b| b.starts_with(b">"))
}

#[inline]
fn starts_with_empty_tag(bytes: &[u8], prefix: &[u8], local: &[u8]) -> bool {
    bytes
        .strip_prefix(b"<")
        .and_then(|b| b.strip_prefix(prefix))
        .and_then(|b| b.strip_prefix(local))
        .is_some_and(|b| b.starts_with(b"/>"))
}

#[inline]
fn is_empty_or_void_elem(bytes: &[u8], prefix: &[u8], local: &[u8]) -> bool {
    if let Some(rest) = bytes
        .strip_prefix(b"<")
        .and_then(|b| b.strip_prefix(prefix))
        .and_then(|b| b.strip_prefix(local))
    {
        if rest == b"/>" {
            return true;
        }
        if let Some(inner) = rest.strip_prefix(b">") {
            return strip_close_exact(inner, prefix, local) == Some(b"");
        }
    }
    false
}

/// Extract optional `prefix:` from `<prefix:local...` when `local` matches.
#[inline]
fn extract_tag_prefix<'a>(bytes: &'a [u8], local: &[u8]) -> Option<&'a [u8]> {
    let rest = bytes.strip_prefix(b"<")?;
    if rest.starts_with(local) {
        return Some(b"");
    }
    let max_scan = rest.len().min(24);
    for i in 1..max_scan {
        let b = rest[i];
        if b == b':' {
            let after = &rest[i + 1..];
            if after.starts_with(local) {
                return Some(&rest[..=i]);
            }
            return None;
        }
        if is_xml_ws(b) || b == b'>' || b == b'/' || b == b'<' || b == b'=' {
            return None;
        }
    }
    None
}

/// Fast decode for standard `<si><t>...</t></si>` and `<x:si><x:t xml:space="preserve">...</x:t></x:si>`
/// items that contain no nested XML tags, entities (`&`), or CR (`\r`).
#[inline]
fn try_fast_si_arc(
    si_bytes: &[u8],
    empty_arc: &std::sync::Arc<str>,
    root_space: bool,
) -> Result<Option<crate::model::CellText>> {
    let Some(prefix) = extract_tag_prefix(si_bytes, b"si") else {
        return Ok(None);
    };
    if is_empty_or_void_elem(si_bytes, prefix, b"si") {
        return Ok(Some(std::sync::Arc::clone(empty_arc).into()));
    }
    let Some(body) = strip_open_exact(si_bytes, prefix, b"si")
        .and_then(|b| strip_close_exact(b, prefix, b"si"))
    else {
        return Ok(None);
    };
    let body = trim_ascii_ws(body);
    if is_empty_or_void_elem(body, prefix, b"t") {
        return Ok(Some(std::sync::Arc::clone(empty_arc).into()));
    }
    let Some(after_t) = body
        .strip_prefix(b"<")
        .and_then(|b| b.strip_prefix(prefix))
        .and_then(|b| b.strip_prefix(b"t"))
    else {
        return Ok(None);
    };
    let (inner, preserve) = if let Some(rest) = after_t.strip_prefix(b">") {
        let Some(inner) = strip_close_exact(rest, prefix, b"t") else {
            return Ok(None);
        };
        (inner, root_space)
    } else if let Some(rest) = after_t.strip_prefix(b" xml:space=\"preserve\">") {
        let Some(inner) = strip_close_exact(rest, prefix, b"t") else {
            return Ok(None);
        };
        (inner, true)
    } else if let Some(rest) = after_t.strip_prefix(b" xml:space='preserve'>") {
        let Some(inner) = strip_close_exact(rest, prefix, b"t") else {
            return Ok(None);
        };
        (inner, true)
    } else {
        return Ok(None);
    };
    if simd_memchr3(b'<', b'&', b'\r', inner).is_some() {
        return Ok(None);
    }
    let raw = std::str::from_utf8(inner)?;
    let trimmed = if preserve {
        raw
    } else {
        raw.trim_matches([' ', '\t', '\r', '\n'])
    };
    if trimmed.is_empty() {
        return Ok(Some(std::sync::Arc::clone(empty_arc).into()));
    }
    Ok(Some(office_cell_text(trimmed)))
}

fn decode_si_slice(
    si_bytes: &[u8],
    empty_arc: &std::sync::Arc<str>,
    scope: &mut PartNamespace,
) -> Result<(crate::model::CellText, Vec<crate::richtext::RichRun>)> {
    if let Some(arc) = try_fast_si_arc(si_bytes, empty_arc, scope.root_space)? {
        return Ok((arc, Vec::new()));
    }
    let xml = std::str::from_utf8(si_bytes)?;
    let mut one = Reader::from_str(xml);
    let (text, runs) = match one.read_event()? {
        Event::Start(e) => string_item(&mut one, &e, scope)?,
        Event::Empty(_) => (std::sync::Arc::clone(empty_arc).into(), Vec::new()),
        _ => anyhow::bail!("无效共享字符串条目"),
    };
    ensure!(one.buffer_position() as usize == si_bytes.len(), "共享字符串条目边界不一致");
    let arc = if text.is_empty() {
        std::sync::Arc::clone(empty_arc).into()
    } else {
        text
    };
    Ok((arc, runs))
}

fn flush_si_batch(
    buf: &[u8],
    si_ranges: &mut Vec<(usize, usize)>,
    table: &mut Strings,
    empty_arc: &std::sync::Arc<str>,
    scope: &mut PartNamespace,
) -> Result<()> {
    if si_ranges.is_empty() {
        return Ok(());
    }
    let count = si_ranges.len();
    let workers = if count >= SST_PARALLEL_MIN_ITEMS {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
    } else {
        1
    };
    if workers <= 1 {
        table.text.reserve(count);
        for &(start, end) in si_ranges.iter() {
            let (arc, runs) = decode_si_slice(&buf[start..end], empty_arc, scope)?;
            if !runs.is_empty() {
                table.rich.insert(table.text.len(), runs);
            }
            table.text.push_text(arc);
        }
        si_ranges.clear();
        return Ok(());
    }

    let chunk_len = count.div_ceil(workers);
    let base_idx = table.text.len();
    type PartOut = Result<(
        Vec<crate::model::CellText>,
        Vec<(usize, Vec<crate::richtext::RichRun>)>,
    )>;
    let chunks: Vec<&[(usize, usize)]> = si_ranges.chunks(chunk_len).collect();
    let next_chunk = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<PartOut>>> = (0..chunks.len()).map(|_| Mutex::new(None)).collect();
    let root_scope = &*scope;
    crate::formula::pool::run_parallel(workers.min(chunks.len()), |_| loop {
        let chunk_idx = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(&sub) = chunks.get(chunk_idx) else {
            break;
        };
        let offset = base_idx + chunk_idx * chunk_len;
        let out = (|| -> PartOut {
            let mut arcs = Vec::with_capacity(sub.len());
            let mut rich = Vec::new();
            // Reuse the root's bindings across this batch, including rich runs.
            let mut scope = PartNamespace::clone(root_scope);
            for (local_i, &(start, end)) in sub.iter().enumerate() {
                let (arc, runs) = decode_si_slice(&buf[start..end], empty_arc, &mut scope)?;
                if !runs.is_empty() {
                    rich.push((offset + local_i, runs));
                }
                arcs.push(arc);
            }
            Ok((arcs, rich))
        })();
        *slots[chunk_idx].lock().unwrap() = Some(out);
    });
    let parts: Vec<PartOut> = slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().unwrap())
        .collect();
    si_ranges.clear();
    table.text.reserve(count);
    for part in parts {
        let (arcs, rich) = part?;
        for text in arcs { table.text.push_text(text); }
        for (idx, runs) in rich {
            table.rich.insert(idx, runs);
        }
    }
    Ok(())
}

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if is_xml_ws(first) { s = rest; } else { break; }
    }
    while let Some((&last, rest)) = s.split_last() {
        if is_xml_ws(last) { s = rest; } else { break; }
    }
    s
}

struct StreamBuf<R> {
    input: R,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    pending_err: Option<std::io::Error>,
    scratch: Vec<u8>,
}

impl<R: Read> StreamBuf<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            buf: Vec::with_capacity(READ_BUF_BYTES * 2),
            pos: 0,
            eof: false,
            pending_err: None,
            scratch: vec![0u8; READ_BUF_BYTES],
        }
    }

    fn compact(&mut self) {
        if self.pos > 0 && (self.pos >= READ_BUF_BYTES || self.pos * 2 >= self.buf.len()) {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn fill_more(&mut self) -> Result<bool> {
        if let Some(err) = self.pending_err.take() {
            return Err(err.into());
        }
        if self.eof {
            return Ok(false);
        }
        self.compact();
        let n = self.input.read(&mut self.scratch)?;
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.buf.extend_from_slice(&self.scratch[..n]);
        Ok(true)
    }

    /// Prefetch up to `target_rem` unread bytes without invalidating existing offsets unless
    /// `self.pos > 0` has already been flushed; defers any `io::Error` until buffered items
    /// have been consumed.
    fn prefetch_window(&mut self, target_rem: usize) {
        if self.eof || self.pending_err.is_some() {
            return;
        }
        self.compact();
        while self.rem().len() < target_rem {
            match self.input.read(&mut self.scratch) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&self.scratch[..n]);
                }
                Err(e) => {
                    self.pending_err = Some(e);
                    break;
                }
            }
        }
    }

    #[inline]
    fn rem(&self) -> &[u8] {
        &self.buf[self.pos..]
    }
}

pub(super) fn string_table(input: impl Read, table: &mut Strings) -> Result<()> {
    let mut sb = StreamBuf::new(input);
    let (mut opened, mut closed) = (false, false);
    let empty_arc = empty_shared_arc();
    let mut si_ranges: Vec<(usize, usize)> = Vec::new();
    let mut scope = PartNamespace::default();
    let mut native_si = String::new();

    loop {
        if opened && !closed && si_ranges.is_empty() && sb.rem().len() < READ_BUF_BYTES {
            sb.prefetch_window(SST_BATCH_BYTES);
        }
        let rel = loop {
            let rem = sb.rem();
            if rem.first() == Some(&b'<') {
                break Some(0);
            }
            if let Some(p) = simd_memchr(b'<', rem) {
                break Some(p);
            }
            let rem_str = std::str::from_utf8(sb.rem())?;
            ensure!(!closed || rem_str.trim().is_empty(), "sharedStrings.xml 根元素外存在内容");
            flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
            sb.pos = sb.buf.len();
            if !sb.fill_more()? {
                break None;
            }
            if opened && !closed && sb.rem().len() < READ_BUF_BYTES {
                sb.prefetch_window(SST_BATCH_BYTES);
            }
        };
        let Some(rel) = rel else { break };
        if rel > 0 {
            let lead = std::str::from_utf8(&sb.rem()[..rel])?;
            ensure!(!closed || lead.trim().is_empty(), "sharedStrings.xml 根元素外存在内容");
            sb.pos += rel;
        }
        let tok = loop {
            if let Some(tok) = parse_lt_at(&sb.buf, sb.pos)? {
                break tok;
            }
            flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
            ensure!(sb.fill_more()?, "sharedStrings.xml 标签未闭合");
        };
        match tok {
            XmlSlice::DeclOrPi { end } | XmlSlice::Comment { end } => {
                let _ = std::str::from_utf8(&sb.buf[sb.pos..end])?;
                sb.pos = end;
            }
            XmlSlice::CData { .. } => anyhow::bail!("无效共享字符串 CDATA"),
            XmlSlice::Start { end, name_start, name_end, empty } => {
                if opened && !closed && local_tag_name(&sb.buf[name_start..name_end]) == b"si" {
                    // A bare tag using the root prefix has no local declarations.
                    // Check aliases and local rebinding before assigning SST indices.
                    let start = &sb.buf[name_start..end - 1 - usize::from(empty)];
                    let native = start == native_si.as_bytes()
                        || scope.includes(&BytesStart::from_content(
                            std::str::from_utf8(start)?, name_end - name_start,
                        ))?;
                    let rel_end = end - sb.pos;
                    let rel_item_end = if empty {
                        rel_end
                    } else {
                        let mut scan = RecordEnd::new(name_end - sb.pos, rel_end);
                        loop {
                            if let Some(end) = scan.find_matching_close(sb.rem())? {
                                break end;
                            }
                            flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
                            ensure!(sb.fill_more()?, "sharedStrings.xml 条目未闭合");
                            sb.prefetch_window(SST_BATCH_BYTES);
                        }
                    };
                    let item_end = sb.pos + rel_item_end;
                    if native {
                        si_ranges.push((sb.pos, item_end));
                    }
                    sb.pos = item_end;
                    continue;
                }
                let raw_name = sb.buf[name_start..name_end].to_vec();
                let local = local_tag_name(&raw_name);
                if !opened {
                    ensure!(local == b"sst", "无效共享字符串根元素");
                    let head = std::str::from_utf8(&sb.buf[sb.pos..end])?;
                    scope.set_root(&BytesStart::from_content(
                        &head[1..head.len() - 1 - usize::from(empty)], raw_name.len(),
                    ))?;
                    native_si = format!("{}si", crate::xml_scope::tag_prefix(head));
                    if let Some(pos) = head.find("uniqueCount=") {
                        let rest = &head[pos + "uniqueCount=".len()..];
                        if let Some(q) = rest.as_bytes().first().copied().filter(|&b| b == b'"' || b == b'\'') {
                            let val = &rest[1..];
                            if let Some(end_q) = val.find(q as char) {
                                if let Ok(n) = val[..end_q].parse::<usize>() {
                                    table.text.reserve(n.min(2_000_000));
                                }
                            }
                        }
                    }
                    opened = true;
                    closed = empty;
                    sb.pos = end;
                } else {
                    ensure!(!closed, "共享字符串根元素重复");
                    flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
                    let rel_end = end - sb.pos;
                    let rel_item_end = if empty {
                        rel_end
                    } else {
                        let mut scan = RecordEnd::new(name_end - sb.pos, rel_end);
                        loop {
                            if let Some(n) = scan.find_matching_close(sb.rem())? {
                                break n;
                            }
                            ensure!(sb.fill_more()?, "sharedStrings.xml 子元素未闭合");
                        }
                    };
                    let item_end = sb.pos + rel_item_end;
                    let _ = std::str::from_utf8(&sb.buf[sb.pos..item_end])?;
                    sb.pos = item_end;
                }
            }
            XmlSlice::End { end, name_start, name_end } => {
                ensure!(opened && !closed, "sharedStrings.xml 结束标签无效");
                ensure!(local_tag_name(&sb.buf[name_start..name_end]) == b"sst", "sharedStrings.xml 根结束标签不匹配");
                flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
                closed = true;
                sb.pos = end;
            }
        }
    }
    flush_si_batch(&sb.buf, &mut si_ranges, table, &empty_arc, &mut scope)?;
    ensure!(opened && closed, "sharedStrings.xml 未正常结束");
    Ok(())
}

/// Pre-located `<row ...>...</row>` byte offsets inside `Chunk::bytes` recorded
/// during the initial streaming scan so workers never re-scan row boundaries.
#[derive(Clone, Copy)]
struct RowSpan {
    start: u32,
    open_end: u32,
    end: u32,
    prefix_len: u16,
    empty: bool,
}

#[derive(Default)]
struct Chunk {
    first_row: u32,
    bytes: Vec<u8>,
    rows: Vec<RowSpan>,
    has_non_ws_gaps: bool,
}

struct WorkerScratch {
    row_cells: Vec<((u32, u32), ParsedCell)>,
    row_styles: Vec<(crate::model::CellRef, u16)>,
    row_non_canon: Vec<(crate::model::CellRef, u16)>,
    render_buf: String,
    unesc_f_buf: String,
    unesc_v_buf: String,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            row_cells: Vec::with_capacity(64),
            row_styles: Vec::with_capacity(64),
            row_non_canon: Vec::new(),
            render_buf: String::with_capacity(128),
            unesc_f_buf: String::with_capacity(128),
            unesc_v_buf: String::with_capacity(64),
        }
    }
}

struct Rows {
    local: Loaded,
    cell_pages: Vec<LoadedPage>,
    style_pages: Vec<LoadedStylePage>,
    non_canon_pages: Vec<LoadedStylePage>,
    row_layout: RowLayout,
    shared: Formulas,
    shell: String,
    all_rows_clean: bool,
}

#[inline]
fn parse_u32_ascii(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 10 {
        return None;
    }
    let mut acc = 0u64;
    for &ch in b {
        let d = ch.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        acc = acc * 10 + u64::from(d);
    }
    u32::try_from(acc).ok()
}

#[inline]
fn parse_a1_bytes(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 0usize;
    let mut col = 0u32;
    while i < b.len() {
        let ch = b[i];
        if ch.is_ascii_uppercase() {
            col = col.checked_mul(26)?.checked_add(u32::from(ch - b'A' + 1))?;
            i += 1;
        } else {
            break;
        }
    }
    if i == 0 || i > 3 || i >= b.len() {
        return None;
    }
    let row = parse_u32_ascii(&b[i..])?;
    if row == 0 || row > 1_048_576 || col == 0 || col > 16_384 {
        return None;
    }
    Some((row - 1, col - 1))
}

#[inline]
/// 有效数字的前 17 位，以及去掉末尾零后的位数。
fn significant_digits(text: &[u8]) -> ([u8; 17], usize) {
    let (mut kept, mut seen, mut len) = ([0; 17], 0, 0);
    for &b in text {
        match b {
            b'0' if seen == 0 => {}
            b'0'..=b'9' => {
                if let Some(slot) = kept.get_mut(seen) {
                    *slot = b;
                }
                seen += 1;
                if b != b'0' {
                    len = seen;
                }
            }
            b'e' | b'E' => break,
            _ => {}
        }
    }
    (kept, len)
}

/// 按双精度写回时，原文里的数字会不会变少。Excel 用 17 位写普通小数，读回是同一个数，不算。
pub(super) fn loses_digits(text: &[u8], value: f64) -> bool {
    const EXACT_INTEGERS: f64 = 9_007_199_254_740_992.0;
    if text.len() <= 15 {
        return false;
    }
    let (digits, len) = significant_digits(text);
    if len <= 15 {
        return false;
    }
    if len > 17 {
        return true;
    }
    // 2^53 以下只有整数保证精确，金额的小数部分仍可能在解析时丢失。
    if value.abs() < EXACT_INTEGERS && !text.iter().any(|c| matches!(c, b'.' | b'e' | b'E')) {
        return false;
    }
    let same = |written: &str| {
        let (other, count) = significant_digits(written.as_bytes());
        count == len && digits[..len] == other[..len]
    };
    !same(&value.to_string()) && !(len == 17 && same(&format!("{value:.16e}")))
}

#[inline]
pub(crate) fn fast_parse_f64_bytes(b: &[u8]) -> Option<f64> {
    let b = trim_ascii_ws(b);
    if !b.is_empty() && b.len() <= 24 {
        let (neg, rest) = match b[0] {
            b'-' => (true, &b[1..]),
            b'+' => (false, &b[1..]),
            _ => (false, b),
        };
        if !rest.is_empty() {
            let mut mantissa: u64 = 0;
            let mut sig_digits: u32 = 0;
            let mut scale: usize = 0;
            let mut seen_dot = false;
            let mut any_digit = false;
            let mut fast = true;
            for &ch in rest {
                let d = ch.wrapping_sub(b'0');
                if d <= 9 {
                    any_digit = true;
                    if mantissa == 0 && d == 0 {
                        if seen_dot {
                            scale += 1;
                        }
                    } else {
                        sig_digits += 1;
                        if sig_digits > 15 {
                            fast = false;
                            break;
                        }
                        mantissa = mantissa * 10 + u64::from(d);
                        if seen_dot {
                            scale += 1;
                        }
                    }
                } else if ch == b'.' && !seen_dot {
                    seen_dot = true;
                } else {
                    fast = false;
                    break;
                }
            }
            if fast && any_digit && scale <= 22 {
                static POW10: [f64; 23] = [
                    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11,
                    1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
                ];
                let val = if scale == 0 {
                    mantissa as f64
                } else if mantissa == 0 {
                    0.0
                } else {
                    (mantissa as f64) / POW10[scale]
                };
                return Some(if neg { -val } else { val });
            }
        }
    }
    std::str::from_utf8(b).ok()?.parse::<f64>().ok()
}

#[inline]
fn fast_normalize_formula_arc(raw: &str) -> std::sync::Arc<str> {
    let body = raw.trim_start_matches('=');
    if body.len() < 255 {
        let mut stack = [0u8; 256];
        stack[0] = b'=';
        stack[1..1 + body.len()].copy_from_slice(body.as_bytes());
        let s = unsafe { std::str::from_utf8_unchecked(&stack[..1 + body.len()]) };
        crate::normalize_formula_cow(s).as_ref().into()
    } else {
        let mut with_eq = String::with_capacity(body.len() + 1);
        with_eq.push('=');
        with_eq.push_str(body);
        crate::normalize_formula_cow(&with_eq).as_ref().into()
    }
}

/// Zero-copy fast path for XML text/formula bytes with no `&` or `\r`, plus
/// inline unescaping for standard predefined entities (`&lt;`, `&gt;`, `&amp;`,
/// `&quot;`, `&apos;`) and XML `\r\n` / `\r` normalization. Returns `None` on
/// invalid UTF-8 or numeric/unknown entities so the caller can fall back to `quick-xml`.
#[inline]
fn fast_unescape_xml_bytes<'a>(raw: &'a [u8], scratch: &'a mut String) -> Option<&'a str> {
    if simd_memchr2(b'&', b'\r', raw).is_none() {
        return std::str::from_utf8(raw).ok();
    }
    let s = std::str::from_utf8(raw).ok()?;
    let b = s.as_bytes();
    scratch.clear();
    if scratch.capacity() < b.len() {
        scratch.reserve(b.len() - scratch.len());
    }
    let mut i = 0usize;
    let mut copied = 0usize;
    while i < b.len() {
        let Some(rel) = simd_memchr2(b'&', b'\r', &b[i..]) else {
            break;
        };
        i += rel;
        scratch.push_str(&s[copied..i]);
        if b[i] == b'\r' {
            scratch.push('\n');
            i += if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
            copied = i;
        } else {
            let rest = &b[i + 1..];
            if rest.starts_with(b"lt;") {
                scratch.push('<');
                i += 4;
            } else if rest.starts_with(b"gt;") {
                scratch.push('>');
                i += 4;
            } else if rest.starts_with(b"amp;") {
                scratch.push('&');
                i += 5;
            } else if rest.starts_with(b"quot;") {
                scratch.push('"');
                i += 6;
            } else if rest.starts_with(b"apos;") {
                scratch.push('\'');
                i += 6;
            } else {
                return None;
            }
            copied = i;
        }
    }
    scratch.push_str(&s[copied..]);
    Some(scratch.as_str())
}

pub(super) use crate::cell_text::SharedTextInterner;

const FAST_TEXT_INTERN_SETS: usize = 4096; // 4096 sets × 2 ways = 8192 `Option<Arc<str>>` slots (128 KB table)
const FAST_TEXT_INTERN_MAX_BYTES: usize = 256;

/// Two-level bounded string cache for non-SST `t="str"`, `t="inlineStr"`, and untyped text cells:
/// - L1: lock-free per-worker 2-way set-associative table of 8,192 `Option<Arc<str>>` slots
///   (`128 KB` slot table ceiling, lazily allocated on first eligible string; zero allocation when
///   a worksheet only references SST or numbers).
/// - L2: optional workbook-load-scoped bounded `SharedTextInterner` (64 mutex shards × 128 sets ×
///   4 ways = 32,768 slots, `512 KB` max slot table, dropped immediately after workbook load) so
///   parallel chunk workers and worksheets converge to the same `Arc<str>` for strings `<= 256 B`.
pub(super) struct FastTextInterner<'a> {
    inner: crate::cell_text::LocalTextInterner<'a>,
}

impl<'a> FastTextInterner<'a> {
    pub(super) fn new(shared: Option<&'a SharedTextInterner>) -> Self {
        Self {
            inner: crate::cell_text::LocalTextInterner::new(
                FAST_TEXT_INTERN_SETS,
                FAST_TEXT_INTERN_MAX_BYTES,
                shared,
            ),
        }
    }

    /// Intern a raw non-Office-escaped string (e.g., untyped non-numeric `<v>`).
    #[inline]
    pub(super) fn intern_raw(&mut self, s: &str) -> crate::model::CellText {
        if s.is_empty() {
            return crate::model::CellText::default();
        }
        self.inner.intern_str(s).into()
    }

    /// Intern an OOXML string that may contain `_xXXXX_` Office escapes (`t="str"` / `t="inlineStr"`).
    #[inline]
    pub(super) fn intern_office(&mut self, s: &str) -> crate::model::CellText {
        if s.is_empty() {
            return crate::model::CellText::default();
        }
        if !s.contains("_x") {
            return self.inner.intern_str(s).into();
        }
        let decoded = office_cell_text(s);
        self.inner.intern_cell_text(decoded)
    }

    /// Canonicalize an already-constructed `CellText` (e.g., multi-run rich `inlineStr` display text).
    #[inline]
    pub(super) fn intern_cell_text(&mut self, ct: crate::model::CellText) -> crate::model::CellText {
        self.inner.intern_cell_text(ct)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FastRow {
    Ok,
    /// Decoded cleanly on the fast path, but carries an unmodeled row attribute
    /// (such as uncustom `ht="..."`) so `clean_shell` must not be captured.
    OkNotClean,
    FallbackRow,
    FallbackChunk,
}

/// Fast raw-byte decoder for an individual `<row ...>...</row>` or `<p:row ...>...</p:row>`
/// (including real Excel attributes like `spans="1:20"` / `x14ac:dyDescent="0.25"`, plain
/// `<f>...</f>` formulas, standard XML entities, plain `t="inlineStr"` cells, and shared
/// `<f t="shared" ...>` masters/children). Returns `FallbackRow` on complex cells
/// (array/dataTable/volatile formulas, numeric entities, rich inline strings, rich SST)
/// so only that row uses `quick-xml`, or `FallbackChunk` if row numbering is implicit.
#[allow(clippy::too_many_arguments)]
fn try_fast_decode_row(
    row: &[u8],
    open_len: usize,
    row_empty: bool,
    prefix: &[u8],
    table: &Strings,
    lookup: &StyleLookup<'_>,
    col_has_xf: &[bool],
    default_row_ht_hint: Option<f32>,
    cells: &mut Vec<((u32, u32), ParsedCell)>,
    styles: &mut Vec<(crate::model::CellRef, u16)>,
    non_canon_xfs: &mut Vec<(crate::model::CellRef, u16)>,
    row_layout: &mut RowLayout,
    shared: &mut Formulas,
    shared_masters: &RwLock<SharedMasters>,
    row_full_calc: &mut bool,
    long_numbers: &mut bool,
    _render_buf: &mut String,
    unesc_f_buf: &mut String,
    unesc_v_buf: &mut String,
    text_interner: &mut FastTextInterner<'_>,
) -> FastRow {
    let min_open = 1 + prefix.len() + 3 + if row_empty { 2 } else { 1 };
    if open_len < min_open || open_len > row.len() {
        return FastRow::FallbackChunk;
    }

    // Parse `<{prefix}row ...>` open tag attributes within pre-located `open_len`.
    let attr_end = open_len - if row_empty { 2 } else { 1 };
    let mut i = 1 + prefix.len() + 3;
    let mut row_idx: Option<u32> = None;
    let mut ht = 0f32;
    let mut custom_ht = false;
    let mut hidden = false;
    let mut row_s = 0u32;
    let mut row_lv = 0u8;
    let open_end = open_len;
    while i < attr_end {
        while i < attr_end && is_xml_ws(row[i]) {
            i += 1;
        }
        if i >= attr_end {
            break;
        }
        let ks = i;
        while i < attr_end && !is_xml_ws(row[i]) && row[i] != b'=' && row[i] != b'>' && row[i] != b'/' {
            i += 1;
        }
        let key = &row[ks..i];
        while i < attr_end && is_xml_ws(row[i]) {
            i += 1;
        }
        if i >= attr_end || row[i] != b'=' {
            return FastRow::FallbackChunk;
        }
        i += 1;
        while i < attr_end && is_xml_ws(row[i]) {
            i += 1;
        }
        let Some(&q) = row.get(i).filter(|&&b| i < attr_end && (b == b'"' || b == b'\'')) else {
            return FastRow::FallbackChunk;
        };
        i += 1;
        let vs = i;
        while i < attr_end && row[i] != q {
            if row[i] == b'<' {
                return FastRow::FallbackChunk;
            }
            i += 1;
        }
        if i >= attr_end {
            return FastRow::FallbackChunk;
        }
        let val = &row[vs..i];
        i += 1;
        match key {
            b"r" => {
                let Some(n) = parse_u32_ascii(val).and_then(|v| v.checked_sub(1)) else {
                    return FastRow::FallbackChunk;
                };
                if n >= crate::sync::MAX_ROWS {
                    return FastRow::FallbackChunk;
                }
                row_idx = Some(n);
            }
            b"ht" => {
                ht = fast_parse_f64_bytes(val).map(|v| v as f32).unwrap_or(0.0);
            }
            b"customHeight" => {
                custom_ht = val == b"1" || val == b"true";
            }
            b"hidden" => {
                hidden = val == b"1" || val == b"true";
            }
            b"s" => {
                row_s = parse_u32_ascii(val).unwrap_or(0);
            }
            b"outlineLevel" => {
                row_lv = parse_u32_ascii(val).and_then(|v| u8::try_from(v).ok()).unwrap_or(0);
            }
            b"collapsed" | b"thickTop" | b"thickBot" | b"ph" => {
                return FastRow::FallbackRow;
            }
            _ => {}
        }
    }

    let Some(r_idx) = row_idx else {
        return FastRow::FallbackChunk;
    };
    let default_row_ht = default_row_ht_hint.unwrap_or(15.0f32);
    // Excel/WPS routinely auto-write `ht="<defaultRowHeight>"` without `customHeight="1"`.
    // When `ht` already matches the worksheet's `<sheetFormatPr defaultRowHeight="..."/>`
    // (or OOXML default 15pt), omitting it on clean-shell rewrites preserves exact row heights
    // while keeping non-default uncustom `ht` (e.g. wrapped-text auto-fit `ht="18"`) on `OkNotClean`.
    let row_not_clean = ht.is_finite()
        && ht > 0.0
        && !custom_ht
        && (default_row_ht == 0.0 || (ht - default_row_ht).abs() > 0.05);
    let row_has_xf = row_s > 0;
    if row_lv > 0 {
        row_layout.row_levels.push((r_idx, row_lv));
    }
    if row_s > 0 {
        row_layout.row_xfs.push((r_idx, row_s));
    }
    if hidden {
        row_layout.hidden_rows.push(r_idx);
    }
    if ht.is_finite() && ht > 0.0 {
        let px = crate::layout::pt_to_px(ht);
        let def_px = default_row_ht_hint
            .map(|h| {
                if h <= 0.0 {
                    0.0
                } else {
                    crate::layout::pt_to_px(h)
                }
            })
            .unwrap_or(crate::layout::DEFAULT_ROW_H);
        if custom_ht {
            if (px - def_px).abs() > 0.5 || (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5 {
                row_layout.row_heights.push((r_idx, px));
            }
        } else if row_not_clean && (px - def_px).abs() > 0.5 {
            row_layout.row_heights.push((r_idx, px));
            row_layout.auto_row_heights.push(r_idx);
        }
    }
    if row_empty {
        return if open_end == row.len() {
            if row_not_clean {
                FastRow::OkNotClean
            } else {
                FastRow::Ok
            }
        } else {
            FastRow::FallbackChunk
        };
    }
    let row_close_len = 6 + prefix.len();
    if row.len() < open_end + row_close_len
        || !starts_with_close_tag(&row[row.len() - row_close_len..], prefix, b"row")
    {
        return FastRow::FallbackChunk;
    }

    let c_open_len = 2 + prefix.len();
    let c_close_len = 4 + prefix.len();
    let f_open_len = 2 + prefix.len();
    let f_close_len = 4 + prefix.len();
    let v_open_len = 3 + prefix.len();
    let v_empty_len = 4 + prefix.len();
    let v_close_len = 4 + prefix.len();
    let is_open_len = 4 + prefix.len();
    let is_empty_len = 5 + prefix.len();
    let is_close_len = 5 + prefix.len();
    let t_open_len = 3 + prefix.len();
    let t_empty_len = 4 + prefix.len();
    let t_close_len = 4 + prefix.len();

    let mut row_masters: Vec<(u32, MasterSpec)> = Vec::new();
    let mut row_fc = false;
    let body = &row[open_end..row.len() - row_close_len];
    let mut p = 0usize;
    while p < body.len() {
        while p < body.len() && is_xml_ws(body[p]) {
            p += 1;
        }
        if p >= body.len() {
            break;
        }
        if starts_with_open_tag(&body[p..], prefix, b"c").is_none() {
            return FastRow::FallbackRow;
        }
        p += c_open_len;
        let mut here: Option<(u32, u32)> = None;
        let mut xf: Option<u16> = None;
        let mut typ: &[u8] = b"";
        let c_empty;
        loop {
            while p < body.len() && is_xml_ws(body[p]) {
                p += 1;
            }
            if p >= body.len() {
                return FastRow::FallbackRow;
            }
            if body[p] == b'>' {
                p += 1;
                c_empty = false;
                break;
            }
            if body[p] == b'/' {
                if body.get(p + 1) != Some(&b'>') {
                    return FastRow::FallbackRow;
                }
                p += 2;
                c_empty = true;
                break;
            }
            let ks = p;
            while p < body.len() && !is_xml_ws(body[p]) && body[p] != b'=' && body[p] != b'>' && body[p] != b'/' {
                p += 1;
            }
            let key = &body[ks..p];
            while p < body.len() && is_xml_ws(body[p]) {
                p += 1;
            }
            if body.get(p) != Some(&b'=') {
                return FastRow::FallbackRow;
            }
            p += 1;
            while p < body.len() && is_xml_ws(body[p]) {
                p += 1;
            }
            let Some(&q) = body.get(p).filter(|&&b| b == b'"' || b == b'\'') else {
                return FastRow::FallbackRow;
            };
            p += 1;
            let vs = p;
            while p < body.len() && body[p] != q {
                if body[p] == b'<' {
                    return FastRow::FallbackRow;
                }
                p += 1;
            }
            if p >= body.len() {
                return FastRow::FallbackRow;
            }
            let val = &body[vs..p];
            p += 1;
            match key {
                b"r" => {
                    let Some((cr, cc)) = parse_a1_bytes(val) else {
                        return FastRow::FallbackRow;
                    };
                    if cr >= crate::sync::MAX_ROWS || cc >= crate::sync::MAX_COLS {
                        return FastRow::FallbackRow;
                    }
                    here = Some((cr, cc));
                }
                b"s" => {
                    let Some(s) = parse_u32_ascii(val).and_then(|v| u16::try_from(v).ok()) else {
                        return FastRow::FallbackRow;
                    };
                    xf = Some(s);
                }
                b"t" => {
                    if !matches!(val, b"" | b"n" | b"s" | b"b" | b"str" | b"e" | b"inlineStr") {
                        return FastRow::FallbackRow;
                    }
                    typ = val;
                }
                b"cm" | b"vm" | b"ph" => return FastRow::FallbackRow,
                _ => {}
            }
        }
        let Some((cr, cc)) = here else {
            return FastRow::FallbackRow;
        };
        if let Some(raw_xf) = xf {
            let (id, is_non_canon) = lookup.resolve_with_flag(raw_xf);
            let col_styled = col_has_xf.get(cc as usize).copied().unwrap_or(false);
            let key = crate::model::CellRef::new(cr, cc);
            if raw_xf != 0 || id != 0 || row_has_xf || col_styled {
                styles.push((key, id));
            }
            if is_non_canon {
                non_canon_xfs.push((key, raw_xf));
            }
        }
        if c_empty {
            continue;
        }
        while p < body.len() && is_xml_ws(body[p]) {
            p += 1;
        }
        if starts_with_close_tag(&body[p..], prefix, b"c") {
            p += c_close_len;
            continue;
        }

        if typ == b"inlineStr" {
            let (is_raw, preserve): (&[u8], bool) = if starts_with_empty_tag(&body[p..], prefix, b"is") {
                p += is_empty_len;
                (b"", true)
            } else if strip_open_exact(&body[p..], prefix, b"is").is_some() {
                p += is_open_len;
                while p < body.len() && is_xml_ws(body[p]) {
                    p += 1;
                }
                if starts_with_close_tag(&body[p..], prefix, b"is") {
                    p += is_close_len;
                    (b"", true)
                } else if starts_with_empty_tag(&body[p..], prefix, b"t") {
                    p += t_empty_len;
                    while p < body.len() && is_xml_ws(body[p]) {
                        p += 1;
                    }
                    if !starts_with_close_tag(&body[p..], prefix, b"is") {
                        return FastRow::FallbackRow;
                    }
                    p += is_close_len;
                    (b"", true)
                } else if let Some(after_t) = body[p..]
                    .strip_prefix(b"<")
                    .and_then(|b| b.strip_prefix(prefix))
                    .and_then(|b| b.strip_prefix(b"t"))
                {
                    let (t_start, preserve) = if after_t.starts_with(b">") {
                        (p + t_open_len, false)
                    } else if after_t.starts_with(b" xml:space=\"preserve\">") {
                        (p + t_open_len + " xml:space=\"preserve\"".len(), true)
                    } else if after_t.starts_with(b" xml:space='preserve'>") {
                        (p + t_open_len + " xml:space='preserve'".len(), true)
                    } else {
                        return FastRow::FallbackRow;
                    };
                    let Some(lt_rel) = simd_memchr(b'<', &body[t_start..]) else {
                        return FastRow::FallbackRow;
                    };
                    let t_end = t_start + lt_rel;
                    if !starts_with_close_tag(&body[t_end..], prefix, b"t") {
                        return FastRow::FallbackRow;
                    }
                    p = t_end + t_close_len;
                    while p < body.len() && is_xml_ws(body[p]) {
                        p += 1;
                    }
                    if !starts_with_close_tag(&body[p..], prefix, b"is") {
                        return FastRow::FallbackRow;
                    }
                    p += is_close_len;
                    (&body[t_start..t_end], preserve)
                } else {
                    return FastRow::FallbackRow;
                }
            } else {
                return FastRow::FallbackRow;
            };
            while p < body.len() && is_xml_ws(body[p]) {
                p += 1;
            }
            if !starts_with_close_tag(&body[p..], prefix, b"c") {
                return FastRow::FallbackRow;
            }
            p += c_close_len;
            let Some(t_str) = fast_unescape_xml_bytes(is_raw, unesc_v_buf) else {
                return FastRow::FallbackRow;
            };
            let trimmed = if preserve {
                t_str
            } else {
                t_str.trim_matches([' ', '\t', '\r', '\n'])
            };
            let value = crate::model::Value::Text(text_interner.intern_office(trimmed));
            cells.push((
                (cr, cc),
                ParsedCell::Plain(crate::model::Cell {
                    value,
                    formula: None,
                }),
            ));
            continue;
        }

        let mut formula: Option<std::sync::Arc<str>> = None;
        let mut shared_tpl: Option<(std::sync::Arc<crate::refs::SharedFormulaTemplate>, i32, i32)> =
            None;
        let mut saw_formula = false;
        if starts_with_open_tag(&body[p..], prefix, b"f").is_some() {
            saw_formula = true;
            p += f_open_len;
            let mut f_type: Option<&[u8]> = None;
            let mut f_si: Option<u32> = None;
            let mut f_ref: Option<&[u8]> = None;
            let f_empty;
            loop {
                while p < body.len() && is_xml_ws(body[p]) {
                    p += 1;
                }
                if p >= body.len() {
                    return FastRow::FallbackRow;
                }
                if body[p] == b'>' {
                    p += 1;
                    f_empty = false;
                    break;
                }
                if body[p] == b'/' {
                    if body.get(p + 1) != Some(&b'>') {
                        return FastRow::FallbackRow;
                    }
                    p += 2;
                    f_empty = true;
                    break;
                }
                let ks = p;
                while p < body.len()
                    && !is_xml_ws(body[p])
                    && body[p] != b'='
                    && body[p] != b'>'
                    && body[p] != b'/'
                {
                    p += 1;
                }
                let key = &body[ks..p];
                while p < body.len() && is_xml_ws(body[p]) {
                    p += 1;
                }
                if body.get(p) != Some(&b'=') {
                    return FastRow::FallbackRow;
                }
                p += 1;
                while p < body.len() && is_xml_ws(body[p]) {
                    p += 1;
                }
                let Some(&q) = body.get(p).filter(|&&b| b == b'"' || b == b'\'') else {
                    return FastRow::FallbackRow;
                };
                p += 1;
                let vs = p;
                while p < body.len() && body[p] != q {
                    if body[p] == b'<' || body[p] == b'&' {
                        return FastRow::FallbackRow;
                    }
                    p += 1;
                }
                if p >= body.len() {
                    return FastRow::FallbackRow;
                }
                let val = &body[vs..p];
                p += 1;
                match key {
                    b"t" => f_type = Some(val),
                    b"si" => {
                        let Some(si) = parse_u32_ascii(trim_ascii_ws(val)) else {
                            return FastRow::FallbackRow;
                        };
                        f_si = Some(si);
                    }
                    b"ref" => f_ref = Some(val),
                    b"ca" => {
                        let tr = trim_ascii_ws(val);
                        if tr != b"0" && tr != b"false" {
                            return FastRow::FallbackRow;
                        }
                    }
                    _ => return FastRow::FallbackRow,
                }
            }

            let f_bytes: &[u8] = if f_empty {
                b""
            } else {
                let f_start = p;
                let Some(f_lt) = simd_memchr(b'<', &body[p..]) else {
                    return FastRow::FallbackRow;
                };
                let f_end = p + f_lt;
                if !starts_with_close_tag(&body[f_end..], prefix, b"f") {
                    return FastRow::FallbackRow;
                }
                p = f_end + f_close_len;
                &body[f_start..f_end]
            };

            match f_type {
                None | Some(b"normal") => {
                    if f_si.is_some() || f_ref.is_some() {
                        return FastRow::FallbackRow;
                    }
                    if !f_bytes.is_empty() {
                        let Some(f_str) = fast_unescape_xml_bytes(f_bytes, unesc_f_buf) else {
                            return FastRow::FallbackRow;
                        };
                        formula = Some(fast_normalize_formula_arc(f_str));
                    }
                }
                Some(b"shared") => {
                    let Some(si) = f_si else {
                        return FastRow::FallbackRow;
                    };
                    if let Some(ref_bytes) = f_ref {
                        if f_bytes.is_empty() {
                            return FastRow::FallbackRow;
                        }
                        let Ok(ref_str) = std::str::from_utf8(ref_bytes) else {
                            return FastRow::FallbackRow;
                        };
                        let Ok(rect) = formula_range(ref_str) else {
                            return FastRow::FallbackRow;
                        };
                        if !(rect.0..=rect.2).contains(&cr) || !(rect.1..=rect.3).contains(&cc) {
                            return FastRow::FallbackRow;
                        }
                        if shared.masters.contains_key(&si)
                            || row_masters.iter().any(|(rsi, _)| *rsi == si)
                        {
                            return FastRow::FallbackRow;
                        }
                        let Some(f_str) = fast_unescape_xml_bytes(f_bytes, unesc_f_buf) else {
                            return FastRow::FallbackRow;
                        };
                        let spec = MasterSpec::new((cr, cc), rect, f_str);
                        shared_tpl = Some((std::sync::Arc::clone(&spec.template), 0, 0));
                        row_masters.push((si, spec));
                    } else {
                        if !f_bytes.is_empty() {
                            return FastRow::FallbackRow;
                        }
                        let found_ref = row_masters
                            .iter()
                            .find(|(rsi, _)| *rsi == si)
                            .map(|(_, s)| s)
                            .or_else(|| shared.masters.get(&si))
                            .or_else(|| shared.cached_masters.get(&si));
                        if let Some(m) = found_ref {
                            let rect = m.rect;
                            if !(rect.0..=rect.2).contains(&cr) || !(rect.1..=rect.3).contains(&cc)
                            {
                                return FastRow::FallbackRow;
                            }
                            shared_tpl = Some((
                                std::sync::Arc::clone(&m.template),
                                cr as i32 - m.pos.0 as i32,
                                cc as i32 - m.pos.1 as i32,
                            ));
                        } else {
                            let global_hit = shared_masters.read().unwrap().map.get(&si).cloned();
                            if let Some(m) = global_hit {
                                let rect = m.rect;
                                if !(rect.0..=rect.2).contains(&cr)
                                    || !(rect.1..=rect.3).contains(&cc)
                                {
                                    return FastRow::FallbackRow;
                                }
                                shared_tpl = Some((
                                    std::sync::Arc::clone(&m.template),
                                    cr as i32 - m.pos.0 as i32,
                                    cc as i32 - m.pos.1 as i32,
                                ));
                                shared.cached_masters.insert(si, m);
                            } else {
                                shared.children.push(((cr, cc), si));
                            }
                        }
                    }
                }
                Some(_) => return FastRow::FallbackRow,
            }
            while p < body.len() && is_xml_ws(body[p]) {
                p += 1;
            }
        }

        if starts_with_close_tag(&body[p..], prefix, b"c") {
            p += c_close_len;
            if saw_formula {
                row_fc = true;
            }
            if let Some((template, dr, dc)) = shared_tpl {
                cells.push((
                    (cr, cc),
                    ParsedCell::Shared {
                        value: crate::model::Value::Empty,
                        template,
                        dr,
                        dc,
                    },
                ));
            } else if let Some(formula) = formula {
                cells.push((
                    (cr, cc),
                    ParsedCell::Plain(crate::model::Cell {
                        value: crate::model::Value::Empty,
                        formula: Some(formula),
                    }),
                ));
            }
            continue;
        }

        let v_raw_bytes: &[u8] = if starts_with_empty_tag(&body[p..], prefix, b"v") {
            p += v_empty_len;
            b""
        } else if strip_open_exact(&body[p..], prefix, b"v").is_some() {
            p += v_open_len;
            let v_start = p;
            let Some(lt_rel) = simd_memchr(b'<', &body[p..]) else {
                return FastRow::FallbackRow;
            };
            let v_end = p + lt_rel;
            if !starts_with_close_tag(&body[v_end..], prefix, b"v") {
                return FastRow::FallbackRow;
            }
            p = v_end + v_close_len;
            &body[v_start..v_end]
        } else {
            return FastRow::FallbackRow;
        };

        while p < body.len() && is_xml_ws(body[p]) {
            p += 1;
        }
        if !starts_with_close_tag(&body[p..], prefix, b"c") {
            return FastRow::FallbackRow;
        }
        p += c_close_len;

        let Some(v_str) = fast_unescape_xml_bytes(v_raw_bytes, unesc_v_buf) else {
            return FastRow::FallbackRow;
        };
        let v_bytes = v_str.as_bytes();
        let saw_cached_value = typ == b"str" || !trim_ascii_ws(v_bytes).is_empty();

        let mut value = match typ {
            b"s" if !v_bytes.is_empty() => {
                let trimmed = trim_ascii_ws(v_bytes);
                let Some(id) = parse_u32_ascii(trimmed).map(|v| v as usize) else {
                    return FastRow::FallbackRow;
                };
                if table.rich.contains_key(&id) {
                    return FastRow::FallbackRow;
                }
                let Some(value) = table.text.value(id) else { return FastRow::FallbackRow; };
                value
            }
            b"str" => crate::model::Value::Text(text_interner.intern_office(v_str)),
            b"e" if !v_bytes.is_empty() => match v_bytes {
                b"#N/A" => crate::model::Value::Error(crate::formula::ErrKind::Na),
                b"#VALUE!" => crate::model::Value::Error(crate::formula::ErrKind::Value),
                b"#REF!" => crate::model::Value::Error(crate::formula::ErrKind::Ref),
                b"#DIV/0!" => crate::model::Value::Error(crate::formula::ErrKind::Div0),
                b"#NUM!" => crate::model::Value::Error(crate::formula::ErrKind::Num),
                b"#NAME?" => crate::model::Value::Error(crate::formula::ErrKind::Name),
                b"#NULL!" => crate::model::Value::Error(crate::formula::ErrKind::Null),
                b"#SPILL!" => crate::model::Value::Error(crate::formula::ErrKind::Spill),
                _ => return FastRow::FallbackRow,
            },
            _ if v_bytes.is_empty() => crate::model::Value::Empty,
            b"" => match fast_parse_f64_bytes(v_bytes) {
                Some(n) => {
                    if !*long_numbers { *long_numbers = loses_digits(v_bytes, n); }
                    crate::model::Value::Number(n)
                }
                None if saw_formula => return FastRow::FallbackRow,
                None => crate::model::Value::Text(text_interner.intern_raw(v_str)),
            },
            b"n" => match fast_parse_f64_bytes(v_bytes) {
                Some(n) => {
                    if !*long_numbers { *long_numbers = loses_digits(v_bytes, n); }
                    crate::model::Value::Number(n)
                }
                None => return FastRow::FallbackRow,
            },
            b"b" => {
                let trimmed = trim_ascii_ws(v_bytes);
                if trimmed.is_empty() {
                    crate::model::Value::Empty
                } else if trimmed == b"1" || trimmed.eq_ignore_ascii_case(b"true") {
                    crate::model::Value::Bool(true)
                } else if trimmed == b"0" || trimmed.eq_ignore_ascii_case(b"false") {
                    crate::model::Value::Bool(false)
                } else {
                    return FastRow::FallbackRow;
                }
            }
            _ => return FastRow::FallbackRow,
        };
        if saw_formula {
            if typ == b"" && matches!(value, crate::model::Value::Text(_)) {
                value = crate::model::Value::Empty;
            }
            row_fc |= !saw_cached_value || value.is_empty();
        }
        if let Some((template, dr, dc)) = shared_tpl {
            cells.push((
                (cr, cc),
                ParsedCell::Shared {
                    value,
                    template,
                    dr,
                    dc,
                },
            ));
        } else {
            let cell = crate::model::Cell { value, formula };
            if !cell.is_blank() {
                cells.push(((cr, cc), ParsedCell::Plain(cell)));
            }
        }
    }
    if !row_masters.is_empty() {
        let mut g = shared_masters.write().unwrap();
        for (si, spec) in row_masters {
            g.map.entry(si).or_insert_with(|| spec.clone());
            shared.masters.insert(si, spec);
        }
    }
    *row_full_calc |= row_fc;
    if row_not_clean {
        FastRow::OkNotClean
    } else {
        FastRow::Ok
    }
}

impl Rows {
    #[allow(clippy::too_many_arguments)]
    fn decode(
        chunk: Chunk,
        table: &Strings,
        style_lookup: Option<&StyleLookup<'_>>,
        col_has_xf: &[bool],
        default_row_ht_hint: Option<f32>,
        shared_masters: &RwLock<SharedMasters>,
        name: &str,
        part: &str,
        text_interner: &mut FastTextInterner<'_>,
        scratch: &mut WorkerScratch,
    ) -> Result<Self> {
        let mut local = Loaded::empty(name, part);
        let hint_rows = if chunk.rows.len() >= 128 {
            crate::store::PAGE_ROWS as usize
        } else {
            chunk.rows.len().max(8)
        };
        let mut cell_builder = LoadedPagesBuilder::new(hint_rows);
        let mut style_builder = LoadedStylesBuilder::new(hint_rows);
        let mut non_canon_builder = LoadedStylesBuilder::new(8);
        let mut shared = Formulas::default();
        let mut shell = String::new();

        // Try fast raw-byte row decoding whenever `style_lookup` is active and pre-located
        // row spans cover the chunk with whitespace-only gaps. Any individual row containing
        // array/dataTable/volatile formulas, numeric entities, rich inline strings, rich SST items,
        // or implicit cell coordinates falls back seamlessly to `parse_section`.
        let can_fast =
            style_lookup.is_some() && !chunk.has_non_ws_gaps && !chunk.rows.is_empty();
        let mut used_fast = false;
        let mut had_fallback_row = false;
        if can_fast {
            let lookup = style_lookup.unwrap();
            let bytes = chunk.bytes.as_slice();
            let mut prev_end = 0usize;
            let mut fast_ok = true;
            let mut row_layout = RowLayout::default();
            for &span in &chunk.rows {
                let start = span.start as usize;
                let open_end = span.open_end as usize;
                let end = span.end as usize;
                if start > prev_end {
                    // Preserve any inter-row whitespace in `shell` just like `parse_section`.
                    let Ok(ws) = std::str::from_utf8(&bytes[prev_end..start]) else {
                        fast_ok = false;
                        break;
                    };
                    shell.push_str(ws);
                }
                let row_slice = &bytes[start..end];
                let open_len = open_end - start;
                let prefix = &row_slice[1..1 + span.prefix_len as usize];
                scratch.row_cells.clear();
                scratch.row_styles.clear();
                scratch.row_non_canon.clear();
                let saved_lens = (
                    row_layout.row_heights.len(),
                    row_layout.auto_row_heights.len(),
                    row_layout.hidden_rows.len(),
                    row_layout.row_levels.len(),
                    row_layout.row_xfs.len(),
                    shared.children.len(),
                );
                match try_fast_decode_row(
                    row_slice,
                    open_len,
                    span.empty,
                    prefix,
                    table,
                    lookup,
                    col_has_xf,
                    default_row_ht_hint,
                    &mut scratch.row_cells,
                    &mut scratch.row_styles,
                    &mut scratch.row_non_canon,
                    &mut row_layout,
                    &mut shared,
                    shared_masters,
                    &mut local.full_calc_on_load,
                    &mut local.long_numbers,
                    &mut scratch.render_buf,
                    &mut scratch.unesc_f_buf,
                    &mut scratch.unesc_v_buf,
                    text_interner,
                ) {
                    FastRow::Ok => {
                        for ((r, c), parsed) in scratch.row_cells.drain(..) {
                            match parsed {
                                ParsedCell::Plain(cell) => cell_builder.set(r, c, cell),
                                ParsedCell::Shared {
                                    value,
                                    template,
                                    dr,
                                    dc,
                                } => cell_builder.set_shared_formula(r, c, value, template, dr, dc),
                            }
                        }
                        for (k, id) in scratch.row_styles.drain(..) {
                            style_builder.set(k, id);
                        }
                        for (k, raw_xf) in scratch.row_non_canon.drain(..) {
                            non_canon_builder.set(k, raw_xf);
                        }
                    }
                    FastRow::OkNotClean => {
                        had_fallback_row = true;
                        for ((r, c), parsed) in scratch.row_cells.drain(..) {
                            match parsed {
                                ParsedCell::Plain(cell) => cell_builder.set(r, c, cell),
                                ParsedCell::Shared {
                                    value,
                                    template,
                                    dr,
                                    dc,
                                } => cell_builder.set_shared_formula(r, c, value, template, dr, dc),
                            }
                        }
                        for (k, id) in scratch.row_styles.drain(..) {
                            style_builder.set(k, id);
                        }
                        for (k, raw_xf) in scratch.row_non_canon.drain(..) {
                            non_canon_builder.set(k, raw_xf);
                        }
                    }
                    FastRow::FallbackChunk => {
                        fast_ok = false;
                        break;
                    }
                    FastRow::FallbackRow => {
                        had_fallback_row = true;
                        scratch.row_cells.clear();
                        scratch.row_styles.clear();
                        scratch.row_non_canon.clear();
                        row_layout.row_heights.truncate(saved_lens.0);
                        row_layout.auto_row_heights.truncate(saved_lens.1);
                        row_layout.hidden_rows.truncate(saved_lens.2);
                        row_layout.row_levels.truncate(saved_lens.3);
                        row_layout.row_xfs.truncate(saved_lens.4);
                        shared.children.truncate(saved_lens.5);
                        let row_xml = std::str::from_utf8(row_slice)?;
                        let row_shell = parse_section(
                            row_xml,
                            table,
                            style_lookup,
                            col_has_xf,
                            Some(shared_masters),
                            &mut local,
                            calamine::SheetType::WorkSheet,
                            &mut shared,
                            Some((&mut scratch.row_cells, &mut scratch.row_styles)),
                            chunk.first_row,
                            default_row_ht_hint,
                            Some(text_interner),
                        )?;
                        shell.push_str(&row_shell);
                        row_layout.extend(std::mem::take(&mut local.row_layout));
                        for ((r, c), parsed) in scratch.row_cells.drain(..) {
                            match parsed {
                                ParsedCell::Plain(cell) => cell_builder.set(r, c, cell),
                                ParsedCell::Shared {
                                    value,
                                    template,
                                    dr,
                                    dc,
                                } => cell_builder.set_shared_formula(r, c, value, template, dr, dc),
                            }
                        }
                        for (k, id) in scratch.row_styles.drain(..) {
                            style_builder.set(k, id);
                        }
                        if !local.non_canonical_xfs.is_empty() {
                            let ncx = std::mem::take(&mut local.non_canonical_xfs);
                            for (k, &raw_xf) in ncx.iter() {
                                non_canon_builder.set(k, raw_xf);
                            }
                        }
                    }
                }
                prev_end = end;
            }
            if fast_ok && prev_end < bytes.len() {
                if let Ok(ws) = std::str::from_utf8(&bytes[prev_end..]) {
                    shell.push_str(ws);
                } else {
                    fast_ok = false;
                }
            }
            if fast_ok {
                local.row_layout = row_layout;
                used_fast = true;
            } else {
                // Full clean rollback to `parse_section` for the whole chunk.
                cell_builder = LoadedPagesBuilder::new(hint_rows);
                style_builder = LoadedStylesBuilder::new(hint_rows);
                non_canon_builder = LoadedStylesBuilder::new(8);
                shared = Formulas::default();
                shell.clear();
                local = Loaded::empty(name, part);
            }
        }

        if !used_fast {
            scratch.row_cells.clear();
            scratch.row_styles.clear();
            let xml = std::str::from_utf8(&chunk.bytes)?;
            shell = parse_section(
                xml,
                table,
                style_lookup,
                col_has_xf,
                Some(shared_masters),
                &mut local,
                calamine::SheetType::WorkSheet,
                &mut shared,
                Some((&mut scratch.row_cells, &mut scratch.row_styles)),
                chunk.first_row,
                default_row_ht_hint,
                Some(text_interner),
            )?;
            for ((r, c), parsed) in scratch.row_cells.drain(..) {
                match parsed {
                    ParsedCell::Plain(cell) => cell_builder.set(r, c, cell),
                    ParsedCell::Shared {
                        value,
                        template,
                        dr,
                        dc,
                    } => cell_builder.set_shared_formula(r, c, value, template, dr, dc),
                }
            }
            for (k, id) in scratch.row_styles.drain(..) {
                style_builder.set(k, id);
            }
            if !local.non_canonical_xfs.is_empty() {
                let ncx = std::mem::take(&mut local.non_canonical_xfs);
                for (k, &raw_xf) in ncx.iter() {
                    non_canon_builder.set(k, raw_xf);
                }
            }
        }

        let row_layout = std::mem::take(&mut local.row_layout);
        let cell_pages = cell_builder.finish();
        let style_pages = style_builder.finish();
        let non_canon_pages = non_canon_builder.finish();
        Ok(Self {
            local,
            cell_pages,
            style_pages,
            non_canon_pages,
            row_layout,
            shared,
            shell,
            all_rows_clean: used_fast && !had_fallback_row,
        })
    }

    fn append(self, out: &mut Loaded, formulas: &mut Formulas, shell: &mut String) -> Result<()> {
        out.all_rows_clean &= self.all_rows_clean;
        out.full_calc_on_load |= self.local.full_calc_on_load;
        out.long_numbers |= self.local.long_numbers;
        out.dirty_formulas.extend(self.local.dirty_formulas);
        out.sheet.source_needs_dom_repair |= self.local.sheet.source_needs_dom_repair;
        if out.sheet.cells.install_loaded_pages(self.cell_pages) {
            out.sheet.bump_formula_revision();
        }
        out.sheet.styles.install_loaded_pages(self.style_pages);
        out.non_canonical_xfs
            .install_loaded_pages(self.non_canon_pages);
        if !self.local.non_canonical_xfs.is_empty() {
            for (key, &raw_xf) in self.local.non_canonical_xfs.iter() {
                out.non_canonical_xfs.insert(key, raw_xf);
            }
        }
        out.xfs.extend(self.local.xfs);
        out.row_layout.extend(self.row_layout);
        out.sheet.rich.extend(self.local.sheet.rich);
        out.sheet.rich_vm.extend(self.local.sheet.rich_vm);
        out.sheet.arrays.extend(self.local.sheet.arrays);
        out.sheet
            .declared_dynamic_formulas
            .extend(self.local.sheet.declared_dynamic_formulas);
        out.sheet.spill_shapes.extend(self.local.sheet.spill_shapes);
        for p in self.local.diag.problems {
            if !out.diag.problems.iter().any(|old| old.what == p.what) {
                out.diag.problems.push(p);
            }
        }
        for (index, master) in self.shared.masters {
            ensure!(
                formulas.masters.insert(index, master).is_none(),
                "共享公式序号重复"
            );
        }
        formulas.children.extend(self.shared.children);
        shell.push_str(&self.shell);
        Ok(())
    }
}

enum StreamItem {
    RowChunk(Chunk),
    Shell(String),
}

fn scan_worksheet_stream<R: Read>(
    input: R,
    chunk_size: usize,
    col_has_xf_out: &RwLock<Vec<bool>>,
    has_col_xf: &AtomicBool,
    default_row_ht_bits: &AtomicU32,
    mut emit: impl FnMut(StreamItem) -> Result<()>,
) -> Result<()> {
    let mut sb = StreamBuf::new(input);
    let (mut opened, mut closed, mut in_data, mut saw_data) = (false, false, false, false);
    let mut root_raw: Vec<u8> = Vec::new();
    let mut data_raw: Vec<u8> = Vec::new();
    let mut grid = super::WorksheetGrid::default();
    let mut next_row = 0u32;
    let mut chunk = Chunk::default();

    let flush_chunk = |chunk: &mut Chunk, emit: &mut dyn FnMut(StreamItem) -> Result<()>| -> Result<()> {
        if !chunk.bytes.is_empty() {
            emit(StreamItem::RowChunk(std::mem::take(chunk)))?;
        }
        Ok(())
    };

    loop {
        let rel = loop {
            let rem = sb.rem();
            if rem.first() == Some(&b'<') {
                break Some(0);
            }
            if let Some(p) = simd_memchr(b'<', rem) {
                break Some(p);
            }
            if sb.rem().is_empty() {
                if !sb.fill_more()? {
                    break None;
                }
                continue;
            }
            // A decoded metadata scalar may span two ZIP reads. Emit its valid
            // prefix and carry just the incomplete code point into the next read.
            let text = match std::str::from_utf8(rem) {
                Ok(text) => text,
                Err(e) if e.error_len().is_none() => std::str::from_utf8(&rem[..e.valid_up_to()])?,
                Err(e) => return Err(e.into()),
            };
            if closed {
                ensure!(text.trim().is_empty(), "工作表存在根外内容");
            } else if in_data {
                if !chunk.bytes.is_empty() {
                    if !text.as_bytes().iter().all(|&b| is_xml_ws(b)) {
                        chunk.has_non_ws_gaps = true;
                    }
                    chunk.bytes.extend_from_slice(text.as_bytes());
                } else if !text.trim().is_empty() {
                    anyhow::bail!("sheetData 含非法文本");
                } else {
                    emit(StreamItem::Shell(text.to_owned()))?;
                }
            } else {
                emit(StreamItem::Shell(text.to_owned()))?;
            }
            sb.pos += text.len();
            if !sb.fill_more()? {
                ensure!(sb.rem().is_empty(), "工作表含有不完整 UTF-8 字符");
                break None;
            }
        };
        let Some(rel) = rel else { break };
        if rel > 0 {
            let lead_bytes = &sb.rem()[..rel];
            let lead = std::str::from_utf8(lead_bytes)?;
            if closed {
                ensure!(lead.trim().is_empty(), "工作表存在根外内容");
            } else if in_data {
                if !chunk.bytes.is_empty() {
                    if !lead_bytes.iter().all(|&b| is_xml_ws(b)) {
                        chunk.has_non_ws_gaps = true;
                    }
                    chunk.bytes.extend_from_slice(lead_bytes);
                } else {
                    ensure!(lead.trim().is_empty(), "sheetData 含非法文本");
                    emit(StreamItem::Shell(lead.to_owned()))?;
                }
            } else {
                emit(StreamItem::Shell(lead.to_owned()))?;
            }
            sb.pos += rel;
        }

        let tok = loop {
            if let Some(tok) = parse_lt_at(&sb.buf, sb.pos)? {
                break tok;
            }
            ensure!(sb.fill_more()?, "工作表 XML 标签未闭合");
        };

        match tok {
            XmlSlice::DeclOrPi { end } => {
                let s = std::str::from_utf8(&sb.buf[sb.pos..end])?.to_owned();
                flush_chunk(&mut chunk, &mut emit)?;
                emit(StreamItem::Shell(s))?;
                sb.pos = end;
            }
            XmlSlice::Comment { end } => {
                let slice = &sb.buf[sb.pos..end];
                let s = std::str::from_utf8(slice)?;
                if in_data && !chunk.bytes.is_empty() {
                    chunk.has_non_ws_gaps = true;
                    chunk.bytes.extend_from_slice(slice);
                } else {
                    let s = s.to_owned();
                    flush_chunk(&mut chunk, &mut emit)?;
                    emit(StreamItem::Shell(s))?;
                }
                sb.pos = end;
            }
            XmlSlice::CData { .. } => anyhow::bail!("工作表顶层含非法 CDATA"),
            XmlSlice::Start { end, name_start, name_end, empty } => {
                // Fast zero-allocation branch for `<row>` / `<p:row>` inside `<sheetData>`.
                if opened && !closed && in_data && local_tag_name(&sb.buf[name_start..name_end]) == b"row"
                    && grid.native_row(&sb.buf[sb.pos..end], name_end - name_start)?
                {
                    let rel_end = end - sb.pos;
                    let raw_len = name_end - name_start;
                    let prefix_len = raw_len - 3;
                    let r_idx = extract_row_attr(&sb.buf[sb.pos..end])?.unwrap_or(next_row);
                    next_row = r_idx.saturating_add(1);
                    let rel_row_end = if empty {
                        rel_end
                    } else {
                        let mut scan = RecordEnd::new(name_end - sb.pos, rel_end);
                        loop {
                            if let Some(end) = scan.find_matching_close(sb.rem())? {
                                break end;
                            }
                            ensure!(sb.fill_more()?, "工作表 row 未闭合");
                        }
                    };
                    let row_end = sb.pos + rel_row_end;
                    if chunk.bytes.is_empty() {
                        chunk.first_row = r_idx;
                        chunk.bytes.reserve(chunk_size.saturating_add(65536));
                        chunk.rows.reserve(512);
                    }
                    let chunk_row_start = chunk.bytes.len();
                    chunk.bytes.extend_from_slice(&sb.buf[sb.pos..row_end]);
                    if let (Ok(start), Ok(open_end), Ok(end), Ok(plen)) = (
                        u32::try_from(chunk_row_start),
                        u32::try_from(chunk_row_start + rel_end),
                        u32::try_from(chunk_row_start + rel_row_end),
                        u16::try_from(prefix_len),
                    ) {
                        chunk.rows.push(RowSpan {
                            start,
                            open_end,
                            end,
                            prefix_len: plen,
                            empty,
                        });
                    } else {
                        chunk.has_non_ws_gaps = true;
                    }
                    sb.pos = row_end;
                    if chunk.bytes.len() >= chunk_size
                        && (next_row % crate::store::PAGE_ROWS == 0
                            || chunk.bytes.len() >= chunk_size.saturating_mul(2))
                    {
                        flush_chunk(&mut chunk, &mut emit)?;
                    }
                    continue;
                }
                let raw_name = sb.buf[name_start..name_end].to_vec();
                let local = local_tag_name(&raw_name);
                if !opened {
                    ensure!(local == b"worksheet", "工作表缺少 worksheet 根元素");
                    let s = std::str::from_utf8(&sb.buf[sb.pos..end])?.to_owned();
                    grid.set_root(&BytesStart::from_content(
                        &s[1..s.len() - 1 - usize::from(empty)], raw_name.len(),
                    ))?;
                    opened = true;
                    closed = empty;
                    root_raw = raw_name;
                    emit(StreamItem::Shell(s))?;
                    sb.pos = end;
                } else {
                    ensure!(!closed, "工作表存在多个根元素");
                    if !in_data && local == b"sheetData"
                        && grid.open(&BytesStart::from_content(
                            std::str::from_utf8(&sb.buf[name_start..end - 1 - usize::from(empty)])?,
                            raw_name.len(),
                        ), empty)?
                    {
                        ensure!(!saw_data, "重复的 sheetData");
                        let s = std::str::from_utf8(&sb.buf[sb.pos..end])?.to_owned();
                        saw_data = true;
                        in_data = !empty;
                        data_raw = raw_name;
                        emit(StreamItem::Shell(s))?;
                        sb.pos = end;
                    } else {
                        let rel_end = end - sb.pos;
                        let rel_elem_end = if empty {
                            rel_end
                        } else {
                            let unclosed_msg = if local == b"sheetData" || (in_data && local == b"row") {
                                "工作表扩展未闭合"
                            } else {
                                "工作表元素未闭合"
                            };
                            let mut scan = RecordEnd::new(name_end - sb.pos, rel_end);
                            loop {
                                if let Some(n) = scan.find_matching_close(sb.rem())? {
                                    break n;
                                }
                                ensure!(sb.fill_more()?, "{unclosed_msg}");
                            }
                        };
                        let elem_end = sb.pos + rel_elem_end;
                        let s = std::str::from_utf8(&sb.buf[sb.pos..elem_end])?.to_owned();
                        if !in_data && local == b"cols" {
                            record_col_xfs(&s, col_has_xf_out);
                            if !col_has_xf_out.read().unwrap().is_empty() {
                                has_col_xf.store(true, Ordering::Release);
                            }
                        } else if !in_data
                            && local == b"sheetFormatPr"
                            && let Some(ht) = parse_default_row_height(&s)
                        {
                            default_row_ht_bits.store(ht.to_bits(), Ordering::Release);
                        }
                        flush_chunk(&mut chunk, &mut emit)?;
                        emit(StreamItem::Shell(s))?;
                        sb.pos = elem_end;
                    }
                }
            }
            XmlSlice::End { end, name_start, name_end } => {
                ensure!(opened && !closed, "工作表 XML 标签不匹配");
                let raw_name = &sb.buf[name_start..name_end];
                if in_data {
                    ensure!(raw_name == data_raw.as_slice(), "sheetData 结束标签不匹配");
                    grid.close();
                    in_data = false;
                } else {
                    ensure!(raw_name == root_raw.as_slice(), "worksheet 结束标签不匹配");
                    closed = true;
                }
                let s = std::str::from_utf8(&sb.buf[sb.pos..end])?.to_owned();
                flush_chunk(&mut chunk, &mut emit)?;
                emit(StreamItem::Shell(s))?;
                sb.pos = end;
            }
        }
    }
    flush_chunk(&mut chunk, &mut emit)?;
    ensure!(opened && closed && saw_data && !in_data, "工作表 XML 不完整");
    Ok(())
}

const UNSET_DEFAULT_ROW_HT_BITS: u32 = (-1.0f32).to_bits();

#[inline]
fn decode_default_row_ht_hint(bits: u32) -> Option<f32> {
    let v = f32::from_bits(bits);
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn parse_default_row_height(xml: &str) -> Option<f32> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.local_name().as_ref() == "sheetFormatPr" =>
            {
                let mut default_ht: Option<f32> = None;
                for a in e.attributes().flatten() {
                    let key = a.key.as_ref();
                    if key == "zeroHeight" || key.ends_with(":zeroHeight") {
                        if a.value.as_ref() == "1" || a.value.eq_ignore_ascii_case("true") {
                            // ECMA-376 §18.3.1.81: under zeroHeight="1", rows without `ht`
                            // are hidden (0pt), so positive uncustom `ht` makes the row visible
                            // and must stay `OkNotClean` to preserve the attribute verbatim.
                            return Some(0.0);
                        }
                    } else if key == "defaultRowHeight" || key.ends_with(":defaultRowHeight") {
                        if let Ok(ht) = a.value.parse::<f32>()
                            && ht.is_finite()
                            && ht > 0.0
                        {
                            default_ht = Some(ht);
                        }
                    }
                }
                return default_ht;
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

pub(super) fn record_col_xfs(cols_xml: &str, col_has_xf_out: &RwLock<Vec<bool>>) {
    let mut reader = Reader::from_str(cols_xml);
    let mut flags = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) if e.local_name().as_ref() == "col" => {
                let mut min = 0u32;
                let mut max = 0u32;
                let mut style_xf = 0u32;
                for a in e.attributes().flatten() {
                    match a.key.as_ref() {
                        k if k.ends_with("min") => min = a.value.parse().unwrap_or(0),
                        k if k.ends_with("max") => max = a.value.parse().unwrap_or(0),
                        "style" => style_xf = a.value.parse().unwrap_or(0),
                        _ => {}
                    }
                }
                if style_xf > 0 && min >= 1 && max >= min {
                    let end = max.min(16_384) as usize;
                    if flags.len() < end {
                        flags.resize(end, false);
                    }
                    for c in (min as usize - 1)..end {
                        flags[c] = true;
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if !flags.is_empty() {
        let mut guard = col_has_xf_out.write().unwrap();
        if guard.len() < flags.len() {
            guard.resize(flags.len(), false);
        }
        for (i, on) in flags.into_iter().enumerate() {
            if on {
                guard[i] = true;
            }
        }
    }
}

fn collapse_empty_sheet_data(shell: &str) -> Option<String> {
    let trimmed = shell.trim_start_matches('\u{feff}').trim_start();
    let after_decl = if let Some(rest) = trimmed.strip_prefix("<?xml") {
        let end_decl = rest.find("?>")?;
        rest[end_decl + 2..].trim_start()
    } else {
        trimmed
    };
    let prefix_bytes = extract_tag_prefix(after_decl.as_bytes(), b"worksheet")?;
    let ws_tag_len = 1 + prefix_bytes.len() + "worksheet".len();
    if !after_decl
        .as_bytes()
        .get(ws_tag_len)
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    {
        return None;
    }
    let prefix = std::str::from_utf8(prefix_bytes).ok()?;
    let sd_empty = format!("<{prefix}sheetData/>");
    let span = super::super::delta::sheet_data_span(shell)?;
    let data = &shell[span.clone()];
    let sd_open = format!("<{prefix}sheetData");
    // Only normalize an attribute-free empty element or whitespace left after
    // stripping clean rows. Everything else must keep its original XML.
    let (attrs, body) = data.strip_prefix(&sd_open)?.split_once('>')?;
    if attrs.trim().is_empty() {
        let inner = body.strip_suffix(&format!("</{prefix}sheetData>"))?;
        if !inner.bytes().all(is_xml_ws) {
            return None;
        }
    } else if attrs.trim() != "/" || !body.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(shell.len() - data.len() + sd_empty.len());
    out.push_str(&shell[..span.start]);
    out.push_str(&sd_empty);
    out.push_str(&shell[span.end..]);
    Some(out)
}

#[cfg(test)]
pub(super) fn worksheet(
    input: impl Read,
    table: &Strings,
    out: &mut Loaded,
    workers: usize,
    chunk_size: usize,
) -> Result<String> {
    worksheet_with_styles(input, table, None, out, workers, chunk_size)
}

/// Wraps a non-`Send`/`Sync` reader strictly accessed on its creating thread (`tid == 0`)
/// inside `crate::formula::pool::run_parallel`.
struct OwnerThreadOnly<T> {
    owner: std::thread::ThreadId,
    inner: std::cell::RefCell<Option<T>>,
}

// Safety: `take()` enforces at runtime that `inner` is ONLY accessed on `owner`, and
// `run_parallel` joins all helper threads before `OwnerThreadOnly` can be dropped.
unsafe impl<T> Sync for OwnerThreadOnly<T> {}

impl<T> OwnerThreadOnly<T> {
    fn new(val: T) -> Self {
        Self {
            owner: std::thread::current().id(),
            inner: std::cell::RefCell::new(Some(val)),
        }
    }

    fn take(&self) -> T {
        assert_eq!(std::thread::current().id(), self.owner);
        self.inner
            .borrow_mut()
            .take()
            .expect("OwnerThreadOnly::take called more than once")
    }
}

#[cfg(test)]
pub(super) fn worksheet_with_styles(
    input: impl Read,
    table: &Strings,
    style_lookup: Option<&StyleLookup<'_>>,
    out: &mut Loaded,
    workers: usize,
    chunk_size: usize,
) -> Result<String> {
    worksheet_with_styles_shared(input, table, style_lookup, out, workers, chunk_size, None)
}

pub(super) fn worksheet_with_styles_shared(
    input: impl Read,
    table: &Strings,
    style_lookup: Option<&StyleLookup<'_>>,
    out: &mut Loaded,
    workers: usize,
    chunk_size: usize,
    shared_text: Option<&SharedTextInterner>,
) -> Result<String> {
    let mut shared = Formulas::default();
    let mut shell = String::new();
    let col_has_xf = RwLock::new(Vec::<bool>::new());
    let has_col_xf = AtomicBool::new(false);
    let default_row_ht_bits = AtomicU32::new(UNSET_DEFAULT_ROW_HT_BITS);
    let shared_masters = RwLock::new(SharedMasters::default());
    let name = out.sheet.name.clone();
    let part = out.sheet.source_part.clone().unwrap_or_default();
    let local_shared_text;
    let shared_text_ref: Option<&SharedTextInterner> = match shared_text {
        Some(s) => Some(s),
        None if workers > 1 => {
            local_shared_text = SharedTextInterner::new();
            Some(&local_shared_text)
        }
        None => None,
    };

    let decode_chunk = |chunk: Chunk,
                        text_interner: &mut FastTextInterner<'_>,
                        scratch: &mut WorkerScratch|
     -> Result<Rows> {
        let default_row_ht_hint =
            decode_default_row_ht_hint(default_row_ht_bits.load(Ordering::Acquire));
        if has_col_xf.load(Ordering::Acquire) {
            let cols = col_has_xf.read().unwrap();
            Rows::decode(
                chunk,
                table,
                style_lookup,
                &cols,
                default_row_ht_hint,
                &shared_masters,
                &name,
                &part,
                text_interner,
                scratch,
            )
        } else {
            Rows::decode(
                chunk,
                table,
                style_lookup,
                &[],
                default_row_ht_hint,
                &shared_masters,
                &name,
                &part,
                text_interner,
                scratch,
            )
        }
    };

    if workers <= 1 {
        let mut text_interner = FastTextInterner::new(shared_text_ref);
        let mut scratch = WorkerScratch::new();
        scan_worksheet_stream(
            input,
            chunk_size.max(1),
            &col_has_xf,
            &has_col_xf,
            &default_row_ht_bits,
            |item| match item {
                StreamItem::RowChunk(chunk) => {
                    let rows = decode_chunk(chunk, &mut text_interner, &mut scratch)?;
                    rows.append(out, &mut shared, &mut shell)
                }
                StreamItem::Shell(s) => {
                    shell.push_str(&s);
                    Ok(())
                }
            },
        )?;
        if out.all_rows_clean {
            out.clean_shell = collapse_empty_sheet_data(&shell).map(std::sync::Arc::from);
        }
        expand_shared(out, shared)?;
        return Ok(shell);
    }

    enum OrderedEvent {
        Rows(Result<Rows>),
        Shell(String),
    }

    struct WorkQueue {
        pending: VecDeque<(usize, Chunk)>,
        done: bool,
        failed: bool,
    }

    struct DoneGuard<'a> {
        mu: &'a Mutex<WorkQueue>,
        cv: &'a Condvar,
    }

    impl Drop for DoneGuard<'_> {
        fn drop(&mut self) {
            let mut q = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            q.done = true;
            self.cv.notify_all();
        }
    }

    let worker_count = workers.max(2);
    let work_mu = Mutex::new(WorkQueue {
        pending: VecDeque::with_capacity(worker_count * 2),
        done: false,
        failed: false,
    });
    let work_cv = Condvar::new();
    let helpers_started = AtomicUsize::new(0);
    let completed: Mutex<Vec<(usize, OrderedEvent)>> = Mutex::new(Vec::new());
    let scan_res_slot: Mutex<Option<Result<()>>> = Mutex::new(None);
    let input_owner = OwnerThreadOnly::new(input);
    let chunk_bytes = chunk_size.max(1);

    // Reuse the persistent `formula::pool` instead of spawning fresh OS threads per worksheet.
    // `tid == 0` streams/slices `input` on the caller thread, pushes bounded chunks for persistent
    // helpers, and decodes inline under backpressure (or when 0 helpers join), so this pipeline
    // is deadlock-free regardless of how many helpers the shared `parallel_budget` grants.
    crate::formula::pool::run_parallel(worker_count.saturating_add(1), |tid| {
        let mut text_interner = FastTextInterner::new(shared_text_ref);
        let mut scratch = WorkerScratch::new();
        if tid == 0 {
            let reader = input_owner.take();
            let done_guard = DoneGuard {
                mu: &work_mu,
                cv: &work_cv,
            };
            let mut seq = 0usize;
            let scan_res = scan_worksheet_stream(
                reader,
                chunk_bytes,
                &col_has_xf,
                &has_col_xf,
                &default_row_ht_bits,
                |item| {
                    let cur = seq;
                    seq += 1;
                    match item {
                        StreamItem::RowChunk(chunk) => {
                            let inline = {
                                let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                                if q.failed {
                                    return Err(anyhow::anyhow!("行块工作线程提前退出"));
                                }
                                let active = helpers_started.load(Ordering::Relaxed);
                                let cap = if active > 0 { (active * 2).max(4) } else { 2 };
                                if q.pending.len() < cap {
                                    q.pending.push_back((cur, chunk));
                                    work_cv.notify_one();
                                    None
                                } else {
                                    Some(chunk)
                                }
                            };
                            if let Some(chunk) = inline {
                                let res = decode_chunk(chunk, &mut text_interner, &mut scratch);
                                let is_err = res.is_err();
                                if is_err {
                                    let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                                    q.failed = true;
                                    work_cv.notify_all();
                                }
                                completed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((cur, OrderedEvent::Rows(res)));
                                if is_err {
                                    return Err(anyhow::anyhow!("行块工作线程提前退出"));
                                }
                            }
                        }
                        StreamItem::Shell(s) => {
                            completed
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((cur, OrderedEvent::Shell(s)));
                        }
                    }
                    Ok(())
                },
            );
            *scan_res_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(scan_res);
            drop(done_guard);

            // Help drain any tail chunks remaining in the queue (also handles 0-helper fallback).
            loop {
                let next = {
                    let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                    if q.failed {
                        None
                    } else {
                        q.pending.pop_front()
                    }
                };
                let Some((seq, chunk)) = next else { break };
                let res = decode_chunk(chunk, &mut text_interner, &mut scratch);
                if res.is_err() {
                    let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                    q.failed = true;
                    work_cv.notify_all();
                }
                completed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((seq, OrderedEvent::Rows(res)));
            }
        } else {
            helpers_started.fetch_add(1, Ordering::Relaxed);
            loop {
                let next = {
                    let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if q.failed {
                            break None;
                        }
                        if let Some(job) = q.pending.pop_front() {
                            break Some(job);
                        }
                        if q.done {
                            break None;
                        }
                        q = work_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Some((seq, chunk)) = next else { break };
                let res = decode_chunk(chunk, &mut text_interner, &mut scratch);
                if res.is_err() {
                    let mut q = work_mu.lock().unwrap_or_else(|e| e.into_inner());
                    q.failed = true;
                    work_cv.notify_all();
                }
                completed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((seq, OrderedEvent::Rows(res)));
            }
        }
    });

    let mut done_events = completed.into_inner().unwrap();
    done_events.sort_unstable_by_key(|(seq, _)| *seq);
    let mut merged = Loaded::empty(&name, &part);
    let mut formulas = Formulas::default();
    let mut merged_shell = String::new();
    for (_, ev) in done_events {
        match ev {
            OrderedEvent::Rows(res) => {
                res?.append(&mut merged, &mut formulas, &mut merged_shell)?;
            }
            OrderedEvent::Shell(s) => {
                merged_shell.push_str(&s);
            }
        }
    }
    *out = merged;
    shared = formulas;
    shell = merged_shell;
    scan_res_slot.into_inner().unwrap().unwrap_or(Ok(()))?;

    if out.all_rows_clean {
        out.clean_shell = collapse_empty_sheet_data(&shell).map(std::sync::Arc::from);
    }
    expand_shared(out, shared)?;
    Ok(shell)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    struct CutConnection;
    impl Read for CutConnection {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("connection interrupted"))
        }
    }

    #[test]
    fn shared_text_offsets_stay_valid_across_slabs_and_empty_items() {
        let mut table = Strings::default();
        let labels = [
            "a".repeat(62000),
            String::new(),
            "b".repeat(5000),
            "长".repeat(30000),
            String::new(),
            "尾".to_owned(),
        ];
        for label in &labels {
            table.text.push(label.clone());
        }
        for (i, label) in labels.iter().enumerate() {
            assert_eq!(table.text.get(i), Some(label.as_str()));
        }
        assert!(table.text.get(labels.len()).is_none());
    }

    #[test]
    fn decodes_complete_rows_and_string_items_before_the_end_of_the_entry() {
        let input = "<worksheet><sheetData><row><c><v>41</v></c></row>";
        let mut out = Loaded::empty("one", "sheet");
        let table = Strings::default();
        assert!(
            worksheet(
                input.as_bytes().chain(CutConnection),
                &table,
                &mut out,
                1,
                1
            )
            .is_err()
        );
        assert_eq!(out.sheet.value(0, 0), crate::Value::Number(41.));
        let input = "<sst><si><t>first</t></si><si/><si><t>third</t></si>";
        let mut table = Strings::default();
        assert!(string_table(input.as_bytes().chain(CutConnection), &mut table).is_err());
        assert_eq!(table.text.get(0), Some("first"));
        assert_eq!(table.text.get(1), Some(""));
        assert_eq!(table.text.get(2), Some("third"));
    }

    #[test]
    fn fast_parse_f64_bytes_matches_std_parse_bit_for_bit() {
        let samples = [
            "0",
            "-0",
            "0.0",
            "1",
            "-42",
            "0.1",
            "0.2",
            "0.3",
            "123456.789",
            "-987654321.125",
            "9007199254740991",
            "0.000000125",
            "3.141592653589793",
            "1.7976931348623157e308",
            "5e-324",
            "  25.5  ",
        ];
        for s in samples {
            let want = s.trim().parse::<f64>().unwrap();
            let got = fast_parse_f64_bytes(s.as_bytes()).unwrap();
            assert_eq!(got.to_bits(), want.to_bits(), "sample={s}");
        }
        assert!(fast_parse_f64_bytes(b"").is_none());
        assert!(fast_parse_f64_bytes(b"12a").is_none());
    }

    #[test]
    fn real_excel_dy_descent_cross_sheet_formula_and_parallel_sst_fast_path() {
        // 1. Parallel SST batch (>= 2048 <si> items)
        let mut sst_xml = String::from("<sst count=\"2500\" uniqueCount=\"2500\">");
        for i in 0..2500 {
            if i % 10 == 0 {
                sst_xml.push_str(&format!("<si><t>富文本 &amp; {i}</t></si>"));
            } else {
                sst_xml.push_str(&format!("<si><t>item_{i}</t></si>"));
            }
        }
        sst_xml.push_str("</sst>");
        let mut table = Strings::default();
        string_table(sst_xml.as_bytes(), &mut table).unwrap();
        assert_eq!(table.text.get(0), Some("富文本 & 0"));
        assert_eq!(table.text.get(2499), Some("item_2499"));

        // 2. Real Excel <row spans="..." x14ac:dyDescent="0.25"> + cross-sheet `!`, `&`, `\r\n`
        let ws_xml = concat!(
            "<worksheet xmlns:x14ac=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/ac\">\r\n",
            "<sheetData>\r\n",
            "<row r=\"1\" spans=\"1:4\" x14ac:dyDescent=\"0.25\">",
            "<c r=\"A1\" t=\"s\"><v>0</v></c>",
            "<c r=\"B1\"><f>Sheet2!A1+1.5</f><v>42.5</v></c>",
            "<c r=\"C1\" t=\"str\"><f>\"A\"&amp;\"B\"</f><v>AB</v></c>",
            "<c r=\"D1\" t=\"e\"><v>#DIV/0!</v></c>",
            "</row>\r\n",
            "</sheetData></worksheet>"
        );
        let mut out = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
        worksheet(ws_xml.as_bytes(), &table, &mut out, 1, 1).unwrap();
        assert_eq!(out.sheet.value(0, 0), crate::Value::Text("富文本 & 0".into()));
        assert_eq!(out.sheet.value(0, 1), crate::Value::Number(42.5));
        assert_eq!(
            out.sheet.get(0, 1).unwrap().formula.as_deref(),
            Some("=Sheet2!A1+1.5")
        );
        assert_eq!(out.sheet.value(0, 2), crate::Value::Text("AB".into()));
        assert_eq!(
            out.sheet.get(0, 2).unwrap().formula.as_deref(),
            Some("=\"A\"&\"B\"")
        );
        assert_eq!(
            out.sheet.value(0, 3),
            crate::Value::Error(crate::formula::ErrKind::Div0)
        );
    }

    fn make_test_style_lookup(styles_xml: &str) -> (super::super::ParsedStylesBook, crate::style::StyleTable, std::collections::HashMap<u16, u16>) {
        let parsed = super::super::ParsedStylesBook::parse_xml(styles_xml, None).unwrap();
        let mut table = crate::style::StyleTable::default();
        let mut ids = std::collections::HashMap::new();
        for xf in 0..parsed.xf_count() as u16 {
            let id = parsed.intern_xf(&mut table, xf);
            ids.insert(xf, id);
        }
        (parsed, table, ids)
    }

    fn assert_loaded_bit_for_bit_eq(a: &Loaded, b: &Loaded, label: &str) {
        assert_eq!(a.sheet.len(), b.sheet.len(), "{label}: len");
        assert_eq!(a.sheet.used_bounds(), b.sheet.used_bounds(), "{label}: used_bounds");
        assert_eq!(a.sheet.cells().formula_count(), b.sheet.cells().formula_count(), "{label}: formula_count");
        assert_eq!(a.sheet.cells().has_formulas(), b.sheet.cells().has_formulas(), "{label}: has_formulas");
        let a_cells: Vec<_> = a.sheet.iter().map(|(k, c)| (k, c.into_owned())).collect();
        let b_cells: Vec<_> = b.sheet.iter().map(|(k, c)| (k, c.into_owned())).collect();
        assert_eq!(a_cells.len(), b_cells.len(), "{label}: iter len");
        for ((ka, ca), (kb, cb)) in a_cells.iter().zip(b_cells.iter()) {
            assert_eq!(ka, kb, "{label}: coord mismatch");
            assert_eq!(ca.formula, cb.formula, "{label}: formula mismatch at {ka:?}");
            match (&ca.value, &cb.value) {
                (crate::Value::Number(na), crate::Value::Number(nb)) => {
                    assert_eq!(na.to_bits(), nb.to_bits(), "{label}: f64 bits at {ka:?}");
                }
                (va, vb) => assert_eq!(va, vb, "{label}: value mismatch at {ka:?}"),
            }
        }
        assert_eq!(a.sheet.styles.len(), b.sheet.styles.len(), "{label}: styles len");
        assert_eq!(a.sheet.styles, b.sheet.styles, "{label}: styles eq");
        assert_eq!(a.non_canonical_xfs, b.non_canonical_xfs, "{label}: non_canonical_xfs");
        assert_eq!(a.sheet.rich, b.sheet.rich, "{label}: rich");
        assert_eq!(a.sheet.rich_vm, b.sheet.rich_vm, "{label}: rich_vm");
        assert_eq!(a.sheet.arrays, b.sheet.arrays, "{label}: arrays");
        assert_eq!(
            a.sheet.declared_dynamic_formulas, b.sheet.declared_dynamic_formulas,
            "{label}: declared_dynamic_formulas"
        );
        assert_eq!(a.sheet.spill_shapes, b.sheet.spill_shapes, "{label}: spill_shapes");
        assert_eq!(a.row_layout.row_heights, b.row_layout.row_heights, "{label}: row_heights");
        assert_eq!(a.row_layout.hidden_rows, b.row_layout.hidden_rows, "{label}: hidden_rows");
        assert_eq!(a.row_layout.row_levels, b.row_layout.row_levels, "{label}: row_levels");
        assert_eq!(a.row_layout.row_xfs, b.row_layout.row_xfs, "{label}: row_xfs");
        assert_eq!(a.dirty_formulas, b.dirty_formulas, "{label}: dirty_formulas");
        assert_eq!(a.full_calc_on_load, b.full_calc_on_load, "{label}: full_calc_on_load");
    }

    #[test]
    fn direct_page_parallel_load_matches_serial_bit_for_bit_all_ooxml_features() {
        // Style book with XF 0 (default), XF 1 (bold), XF 2 (duplicate bold -> non-canonical!), XF 3 (italic).
        let styles_xml = concat!(
            r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<fonts count="3"><font><sz val="11"/><name val="Calibri"/></font>"#,
            r#"<font><b/><sz val="11"/><name val="Calibri"/></font>"#,
            r#"<font><i/><sz val="11"/><name val="Calibri"/></font></fonts>"#,
            r#"<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>"#,
            r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
            r#"<cellXfs count="4">"#,
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>"#,
            r#"<xf numFmtId="0" fontId="1" fillId="0" borderId="0"/>"#,
            r#"<xf numFmtId="0" fontId="1" fillId="0" borderId="0"/>"#,
            r#"<xf numFmtId="0" fontId="2" fillId="0" borderId="0"/>"#,
            r#"</cellXfs></styleSheet>"#
        );
        let (parsed, st, ids) = make_test_style_lookup(styles_xml);
        let lookup = StyleLookup::new(st, ids, &parsed);

        // Shared string table with plain SST entries + a rich SST item (index 2).
        let sst_xml = concat!(
            r#"<sst count="4" uniqueCount="4">"#,
            r#"<si><t>DeptA</t></si>"#,
            r#"<si><t>DeptB</t></si>"#,
            r#"<si><r><rPr><b/></rPr><t>Bold</t></r><r><t>Tail</t></r></si>"#,
            r#"<si><t xml:space="preserve"> spaced </t></si>"#,
            r#"</sst>"#
        );
        let mut table = Strings::default();
        string_table(sst_xml.as_bytes(), &mut table).unwrap();
        table.dynamic.insert(1);

        // Build 600-row worksheet spanning 3 pages (0..256, 256..512, 512..600) with every feature.
        let mut xml = String::from(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cols><col min="4" max="4" style="1"/></cols><sheetData>"#,
        );
        for row in 1..=600u32 {
            let row_attrs = match row {
                1 => r#" r="1" ht="24" customHeight="1""#,
                2 => r#" r="2" hidden="1" outlineLevel="2" s="3""#,
                _ => "",
            };
            if row_attrs.is_empty() {
                xml.push_str(&format!(r#"<row r="{row}">"#));
            } else {
                xml.push_str(&format!("<row{row_attrs}>"));
            }
            // Col A: uniform style XF=1 across all 600 rows, numbers including -0.0 and scientific
            let val_a = match row {
                1 => "-0.0".to_owned(),
                2 => "1.25e-4".to_owned(),
                _ => format!("{}.5", row),
            };
            xml.push_str(&format!(r#"<c r="A{row}" s="1"><v>{val_a}</v></c>"#));

            // Col B: SST strings (including rich SST on row 5 and preserved spaces on row 6)
            let sst_i = match row {
                5 => 2,
                6 => 3,
                _ => (row % 2) as usize,
            };
            xml.push_str(&format!(r#"<c r="B{row}" t="s"><v>{sst_i}</v></c>"#));

            // Col C: shared formula with master at row 1 (covering C1:C300) and late master at row 600 (covering C301:C600)
            let f_c = if row == 1 {
                r#"<f t="shared" si="0" ref="C1:C300">A1*2</f>"#
            } else if row <= 300 {
                r#"<f t="shared" si="0"/>"#
            } else if row == 600 {
                r#"<f t="shared" si="1" ref="C301:C600">A600+10</f>"#
            } else {
                r#"<f t="shared" si="1"/>"#
            };
            xml.push_str(&format!(r#"<c r="C{row}">{f_c}<v>{row}</v></c>"#));

            // Col D: column has XF -> explicit s="0" overrides on even rows, non-canonical XF=2 on odd rows, blank styled cells
            if row % 2 == 0 {
                xml.push_str(&format!(r#"<c r="D{row}" s="0"/>"#));
            } else if row % 3 == 0 {
                xml.push_str(&format!(r#"<c r="D{row}" s="2"></c>"#));
            } else {
                xml.push_str(&format!(r#"<c r="D{row}" s="2" t="b"><v>{}</v></c>"#, row % 2));
            }

            // Col E: inline strings (plain + preserve + rich), dates, errors, CSE array, dynamic array, cross-sheet formula
            match row {
                1 => xml.push_str(r#"<c r="E1" t="inlineStr"><is><t>plain &amp; inline</t></is></c>"#),
                2 => xml.push_str(r#"<c r="E2" t="inlineStr"><is><t xml:space="preserve">  keep  </t></is></c>"#),
                3 => xml.push_str(r#"<c r="E3" t="inlineStr"><is><r><rPr><i/></rPr><t>Rich</t></r><r><t>Inline</t></r></is></c>"#),
                4 => xml.push_str(r#"<c r="E4" t="d"><v>2026-01-15</v></c>"#),
                5 => xml.push_str(r#"<c r="E5" t="e"><v>#DIV/0!</v></c>"#),
                6 => xml.push_str(r#"<c r="E6"><f t="array" ref="E6:E7">SUM(A1:A5)</f><v>15</v></c>"#),
                8 => xml.push_str(r#"<c r="E8" cm="1"><f t="array" ref="E8:E9">A1:A2</f><v>1</v></c>"#),
                9 => xml.push_str(r#"<c r="E9"><v>2</v></c>"#),
                10 => xml.push_str(r#"<c r="E10"><f>Sheet2!A1+5</f><v>5</v></c>"#),
                _ => {}
            }
            xml.push_str("</row>\n");
        }
        xml.push_str("</sheetData></worksheet>");

        let mut serial = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
        let serial_shell = super::super::parse(
            &xml,
            &table,
            Some(&lookup),
            &mut serial,
            calamine::SheetType::WorkSheet,
        )
        .unwrap();

        for (label, workers, chunk_size) in [
            ("stream-serial-small-chunks", 1usize, 512usize),
            ("stream-parallel-small-chunks", 4usize, 512usize),
            ("stream-parallel-page-aligned", 4usize, 64 * 1024usize),
        ] {
            let mut got = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
            let got_shell = worksheet_with_styles(
                xml.as_bytes(),
                &table,
                Some(&lookup),
                &mut got,
                workers,
                chunk_size,
            )
            .unwrap();
            assert_eq!(got_shell, serial_shell, "{label}: shell");
            assert_loaded_bit_for_bit_eq(&got, &serial, label);
            // Verify uniform style page compression on col A (pages 0 and 1 are full 256 rows).
            assert!(got.sheet.styles.uniform_page_count() >= 2, "{label}: uniform styles");
            // Verify non-canonical XF=2 was tracked cleanly.
            assert!(!got.non_canonical_xfs.is_empty(), "{label}: non_canonical_xfs populated");
        }
    }

    #[test]
    fn out_of_order_rows_duplicate_coords_and_formula_count_cache_invariants() {
        let styles_xml = concat!(
            r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<fonts count="2"><font><sz val="11"/><name val="Calibri"/></font>"#,
            r#"<font><b/><sz val="11"/><name val="Calibri"/></font></fonts>"#,
            r#"<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>"#,
            r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
            r#"<cellXfs count="2">"#,
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>"#,
            r#"<xf numFmtId="0" fontId="1" fillId="0" borderId="0"/>"#,
            r#"</cellXfs></styleSheet>"#
        );
        let (parsed, st, ids) = make_test_style_lookup(styles_xml);
        let lookup = StyleLookup::new(st, ids, &parsed);
        let table = Strings::default();

        // 1) Pure formula-free clean sheet: verifies `has_formulas() == false`, `formula_count() == 0`,
        //    exact `used_bounds()`, and `clean_shell` capture.
        let mut clean_xml = String::from("<worksheet><sheetData>");
        for row in 1..=600u32 {
            clean_xml.push_str(&format!(
                r#"<row r="{row}"><c r="A{row}"><v>{row}</v></c><c r="B{row}" t="inlineStr"><is><t>R{}</t></is></c></row>"#,
                row % 16
            ));
        }
        clean_xml.push_str("</sheetData></worksheet>");
        let mut clean_out = Loaded::empty("Clean", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(
            clean_xml.as_bytes(),
            &table,
            Some(&lookup),
            &mut clean_out,
            4,
            1024,
        )
        .unwrap();
        assert_eq!(clean_out.sheet.len(), 1200);
        assert_eq!(clean_out.sheet.used_bounds(), Some((0, 0, 599, 1)));
        assert!(!clean_out.sheet.cells().has_formulas());
        assert_eq!(clean_out.sheet.cells().formula_count(), 0);
        assert!(clean_out.all_rows_clean);
        assert!(clean_out.clean_shell.is_some());

        // 2) Out-of-order rows + duplicate coordinates spanning across chunks (formula <-> number overwrites, style overrides).
        let ooo_xml = concat!(
            "<worksheet><sheetData>",
            r#"<row r="300"><c r="A300" s="1"><f>1+2</f><v>3</v></c><c r="B300"><v>10</v></c></row>"#,
            r#"<row r="1"><c r="A1" s="1"><v>100</v></c><c r="A1" s="0"><v>200</v></c></row>"#,
            r#"<row r="520"><c r="C520"><f>A1+B300</f><v>210</v></c></row>"#,
            r#"<row r="2"><c r="A2"><v>5</v></c></row>"#,
            r#"<row r="300"><c r="A300" s="0"><v>999</v></c><c r="B300"><f>A1*2</f><v>400</v></c></row>"#,
            r#"<row r="1"><c r="A1"><v>300</v></c></row>"#,
            "</sheetData></worksheet>"
        );
        let mut serial = Loaded::empty("Ooo", "xl/worksheets/sheet1.xml");
        super::super::parse(
            ooo_xml,
            &table,
            Some(&lookup),
            &mut serial,
            calamine::SheetType::WorkSheet,
        )
        .unwrap();
        for (label, workers, chunk_size) in [
            ("ooo-serial-tiny", 1usize, 64usize),
            ("ooo-parallel-tiny", 4usize, 64usize),
        ] {
            let mut got = Loaded::empty("Ooo", "xl/worksheets/sheet1.xml");
            worksheet_with_styles(
                ooo_xml.as_bytes(),
                &table,
                Some(&lookup),
                &mut got,
                workers,
                chunk_size,
            )
            .unwrap();
            assert_loaded_bit_for_bit_eq(&got, &serial, label);
            assert_eq!(got.sheet.value(0, 0), crate::Value::Number(300.0));
            assert_eq!(got.sheet.value(299, 0), crate::Value::Number(999.0));
            assert_eq!(got.sheet.get(299, 0).unwrap().formula, None);
            assert_eq!(got.sheet.get(299, 1).unwrap().formula.as_deref(), Some("=A1*2"));
            assert_eq!(got.sheet.cells().formula_count(), 2);
        }
    }

    #[test]
    fn find_matching_close_handles_bang_in_formulas_errors_and_comments() {
        // `!` inside error literals, cross-sheet formulas, and text must not break single-pass scan.
        let normal = br#"<row r="1"><c r="A1" t="e"><v>#DIV/0!</v></c><c r="B1"><f>Sheet2!A1+1</f><v>2</v></c><c r="C1" t="inlineStr"><is><t>Wow!</t></is></c></row><row r="2"/>"#;
        let open_end = normal.iter().position(|&b| b == b'>').unwrap() + 1;
        let end = RecordEnd::new(4, open_end).find_matching_close(normal).unwrap().unwrap();
        assert_eq!(&normal[..end], &normal[..normal.len() - br#"<row r="2"/>"#.len()]);

        // Comments and CDATA containing `</row>` must NOT prematurely terminate the row.
        let commented = br#"<row r="1"><!-- fake </row> --><c r="A1"><v>7</v></c></row><row r="2"/>"#;
        let c_open = commented.iter().position(|&b| b == b'>').unwrap() + 1;
        let c_end = RecordEnd::new(4, c_open).find_matching_close(commented).unwrap().unwrap();
        assert_eq!(&commented[..c_end], &commented[..commented.len() - br#"<row r="2"/>"#.len()]);

        let cdata = br#"<row r="1"><c r="A1" t="inlineStr"><is><t><![CDATA[a</row>b]]></t></is></c></row>"#;
        let d_open = cdata.iter().position(|&b| b == b'>').unwrap() + 1;
        let d_end = RecordEnd::new(4, d_open).find_matching_close(cdata).unwrap().unwrap();
        assert_eq!(d_end, cdata.len());
    }

    #[test]
    fn stream_close_retains_comment_cdata_pi_across_refills() {
        let head = r#"<p:row xmlns:p="urn:sheet" r="1">"#;
        let name_end = b"<p:row".len();
        let body = "x".repeat(16 * 1024);
        for (begin, end) in [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?test ", "?>")] {
            let row = format!(
                "{head}{begin}{body}</p:row>{end}<a:row xmlns:a='urn:other'></a:row>\
                 <p:row xmlns:p='urn:other' text='>{body}'></p:row><p:rowLabel/>\
                 </p:row \r\n\t{}>",
                " ".repeat(2048)
            );
            let mut scan = RecordEnd::new(name_end, head.len());
            let mut work = 0;
            // One byte at a time exercises every token split. Count the bytes
            // still eligible for scanning, including any overlap on each call.
            for n in head.len()..row.len() {
                work += n - scan.next;
                assert_eq!(scan.find_matching_close(&row.as_bytes()[..n]).unwrap(), None);
            }
            assert!(work <= 4 * row.len(), "{begin} rescanned {work} bytes");
            let with_next = format!("{row}<p:row></p:row>");
            assert_eq!(scan.find_matching_close(with_next.as_bytes()).unwrap(), Some(row.len()));
        }
        let mut invalid = RecordEnd::new(4, 5);
        assert!(invalid.find_matching_close(b"<row></row x><row></row>").is_err());
    }

    #[test]
    fn si_batches_resume_at_the_same_item_after_compaction() {
        let mut sst = String::from("<sst><si><!--");
        sst.push_str(&"s".repeat(READ_BUF_BYTES));
        sst.push_str("--><t>West</t></si><si><!--");
        // Fill the initial prefetch and split a comment in the second item.
        sst.push_str(&"s".repeat(SST_BATCH_BYTES + READ_BUF_BYTES - sst.len()));
        sst.push_str("</si> --><t>East</t></si \n><si><t>South</t></si></sst>");
        let mut table = Strings::default();
        string_table(sst.as_bytes(), &mut table).unwrap();
        for (i, expected) in ["West", "East", "South"].into_iter().enumerate() {
            assert_eq!(table.text.get(i), Some(expected));
        }
        assert!(table.text.get(3).is_none());
        let two = b"<si><t>West</t></si ><si><t>East</t></si>";
        assert!(decode_si_slice(two, &empty_shared_arc(), &mut PartNamespace::default()).is_err());
    }

    #[test]
    fn parallel_sst_batches_keep_rich_run_indices_across_namespace_shadows() {
        use std::fmt::Write as _;

        let mut sst = String::from(
            r#"<s:sst xmlns:s="urn:sheet" xmlns:q="urn:sheet" xmlns:v="urn:other">"#,
        );
        let count = SST_PARALLEL_MIN_ITEMS + 8;
        for i in 0..count {
            if i % 127 == 0 {
                write!(sst, r#"<v:si/><q:si xmlns:q="urn:other"><q:t>ignore</q:t></q:si>
                    <q:si><s:r><q:rPr><v:i/><q:b/></q:rPr><q:t>{i}</q:t></s:r>
                    <s:r xmlns:q="urn:other"><q:t>ignore</q:t><s:t>!</s:t></s:r>
                    <q:si xmlns:q="urn:other"></q:si></q:si >"#).unwrap();
            } else {
                write!(sst, "<s:si><s:t>{i}</s:t></s:si>").unwrap();
            }
        }
        sst.push_str("</s:sst>");
        let mut table = Strings::default();
        string_table(sst.as_bytes(), &mut table).unwrap();
        assert_eq!(table.text.len(), count);
        for i in 0..count {
            if i % 127 == 0 {
                assert_eq!(table.text.get(i).unwrap(), format!("{i}!"));
                let runs = &table.rich[&i];
                assert_eq!(runs.len(), 2);
                assert!(runs[0].bold && !runs[0].italic);
                assert_eq!(runs[1].text, "!");
            } else {
                assert_eq!(table.text.get(i).unwrap(), i.to_string());
                assert!(!table.rich.contains_key(&i));
            }
        }
    }

    #[test]
    fn parallel_pool_nested_inside_formula_pool_completes_without_deadlock() {
        let mut xml = String::from("<worksheet><sheetData>");
        for row in 1..=300u32 {
            xml.push_str(&format!(
                r#"<row r="{row}"><c r="A{row}"><v>{row}</v></c></row>"#
            ));
        }
        xml.push_str("</sheetData></worksheet>");
        let table = Strings::default();
        let results: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        crate::formula::pool::run_parallel(2, |_| {
            let mut out = Loaded::empty("Nested", "xl/worksheets/sheet1.xml");
            worksheet(xml.as_bytes(), &table, &mut out, 4, 256).unwrap();
            assert_eq!(out.sheet.len(), 300);
            assert_eq!(out.sheet.value(299, 0), crate::Value::Number(300.0));
            results.lock().unwrap().push(out.sheet.len());
        });
        assert!(!results.into_inner().unwrap().is_empty());
    }

    #[test]
    fn parallel_chunk_workers_share_arc_for_str_inline_str_untyped_and_fallback_rows() {
        use std::sync::Arc;
        let styles_xml = concat!(
            r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>"#,
            r#"<fills count="1"><fill><patternFill patternType="none"/></fill></fills>"#,
            r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
            r#"<cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellXfs>"#,
            r#"</styleSheet>"#,
        );
        let (parsed, st, ids) = make_test_style_lookup(styles_xml);
        let lookup = StyleLookup::new(st, ids, &parsed);
        let table = Strings::default();
        let long_str = "Z".repeat(300);

        let build_xml = |rows: u32| -> String {
            let mut xml = String::from(
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
            );
            for row in 1..=rows {
                let tag = if row % 2 == 1 { "华东-Approved" } else { "华北-Pending" };
                let esc = if row % 2 == 1 { "Code_x0020_A" } else { "Code_x0020_B" };
                // Force every 50th row onto `FastRow::FallbackRow` via `ph="1"` so `parse_section` is exercised too.
                let fallback_attr = if row % 50 == 0 { r#" ph="1""# } else { "" };
                let inline_cell = if row % 50 == 0 {
                    format!(
                        r#"<c r="B{row}" t="inlineStr"><is><r><rPr><b/></rPr><t>{tag}</t></r></is></c>"#
                    )
                } else {
                    format!(r#"<c r="B{row}" t="inlineStr"><is><t>{tag}</t></is></c>"#)
                };
                xml.push_str(&format!(
                    r#"<row r="{row}"{fallback_attr}><c r="A{row}" t="str"><f>"x"</f><v>{tag}</v></c>{inline_cell}<c r="C{row}"><v>{tag}</v></c><c r="D{row}" t="str"><f>"y"</f><v>{esc}</v></c><c r="E{row}" t="str"><f>"z"</f><v>{long_str}</v></c></row>"#,
                ));
            }
            xml.push_str("</sheetData></worksheet>");
            xml
        };

        let xml_a = build_xml(240);
        let xml_b = build_xml(120);

        // 1. Shared workbook-scoped L2 across two worksheets decoded with 4 parallel workers & tiny chunks
        let shared_text = SharedTextInterner::new();
        let mut sheet_a = Loaded::empty("SheetA", "xl/worksheets/sheet1.xml");
        let mut sheet_b = Loaded::empty("SheetB", "xl/worksheets/sheet2.xml");
        worksheet_with_styles_shared(
            xml_a.as_bytes(),
            &table,
            Some(&lookup),
            &mut sheet_a,
            4,
            512,
            Some(&shared_text),
        )
        .unwrap();
        worksheet_with_styles_shared(
            xml_b.as_bytes(),
            &table,
            Some(&lookup),
            &mut sheet_b,
            4,
            512,
            Some(&shared_text),
        )
        .unwrap();

        let text_arc = |sh: &crate::model::Sheet, r: u32, c: u32| -> Arc<str> {
            match sh.value(r, c) {
                crate::Value::Text(ct) => Arc::clone(&ct),
                other => panic!("expected Text at ({r},{c}), got {other:?}"),
            }
        };

        // Fast-path rows (0, 238) + FallbackRow (49, 99, 199 -> 1-based row 50, 100, 200)
        // Even rows (1-based 2, 50, 100, 200 -> 0-based 1, 49, 99, 199) all hold "华北-Pending" / "Code B"
        // across t="str" (col 0), t="inlineStr" (col 1), untyped <v> (col 2), and Office-escaped (col 3).
        let base_pending = text_arc(&sheet_a.sheet, 1, 0);
        assert_eq!(base_pending.as_ref(), "华北-Pending");
        for &(r, c) in &[
            (1, 1),
            (1, 2),
            (49, 0),  // FallbackRow t="str"
            (49, 1),  // FallbackRow rich t="inlineStr"
            (49, 2),  // FallbackRow untyped <v>
            (199, 0), // Late chunk FallbackRow
            (239, 0), // Tail chunk fast path
            (239, 1),
            (239, 2),
        ] {
            let cur = text_arc(&sheet_a.sheet, r, c);
            assert!(
                Arc::ptr_eq(&base_pending, &cur),
                "SheetA ({r},{c}) must share Arc<str> across parallel chunks and FallbackRow"
            );
        }
        // Cross-worksheet sharing between SheetA and SheetB
        for &(r, c) in &[(1, 0), (1, 1), (1, 2), (49, 0), (49, 1), (119, 0)] {
            let cur = text_arc(&sheet_b.sheet, r, c);
            assert!(
                Arc::ptr_eq(&base_pending, &cur),
                "SheetB ({r},{c}) must share Arc<str> with SheetA via SharedTextInterner"
            );
        }

        // Office-escaped `_x0020_` strings share Arc<str> across chunks and sheets
        let base_esc = text_arc(&sheet_a.sheet, 0, 3);
        assert_eq!(base_esc.as_ref(), "Code A");
        assert!(Arc::ptr_eq(&base_esc, &text_arc(&sheet_a.sheet, 238, 3)));
        assert!(Arc::ptr_eq(&base_esc, &text_arc(&sheet_b.sheet, 118, 3)));

        // Long (> 256 B) strings decode accurately without interning
        let long_a = text_arc(&sheet_a.sheet, 0, 4);
        let long_b = text_arc(&sheet_a.sheet, 238, 4);
        assert_eq!(long_a.as_ref(), long_str);
        assert_eq!(long_b.as_ref(), long_str);
        assert!(!Arc::ptr_eq(&long_a, &long_b));

        // 2. Standalone `worksheet_with_styles(..., workers = 4)` (shared_text = None) also creates a local L2
        let mut standalone = Loaded::empty("Solo", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(
            xml_a.as_bytes(),
            &table,
            Some(&lookup),
            &mut standalone,
            4,
            512,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &text_arc(&standalone.sheet, 0, 0),
            &text_arc(&standalone.sheet, 238, 0)
        ));
    }

    #[test]
    fn stream_and_buffered_row_heights_match_for_zero_height_15pt_and_omitted_sheet_format_pr() {
        let styles_xml = concat!(
            r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>"#,
            r#"<fills count="1"><fill><patternFill patternType="none"/></fill></fills>"#,
            r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
            r#"<cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellXfs>"#,
            r#"</styleSheet>"#,
        );
        let (parsed, st, ids) = make_test_style_lookup(styles_xml);
        let lookup = StyleLookup::new(st, ids, &parsed);
        let table = Strings::default();

        // Case 1: explicit defaultRowHeight="15" with 13.5pt custom/uncustom rows (including FallbackRow).
        let xml_15 = concat!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<sheetFormatPr defaultRowHeight="15"/>"#,
            r#"<sheetData>"#,
            r#"<row r="1" ht="15"><c r="A1"><v>1</v></c></row>"#,
            r#"<row r="5" ht="13.5" customHeight="1"><c r="A5"><v>5</v></c></row>"#,
            r#"<row r="6" ht="13.5"><c r="A6"><v>6</v></c></row>"#,
            r#"<row r="7" ht="13.5" customHeight="1" ph="1"><c r="A7"><v>7</v></c></row>"#,
            r#"<row r="8" ht="13.5" ph="1"><c r="A8"><v>8</v></c></row>"#,
            r#"</sheetData></worksheet>"#,
        );
        let mut ser15 = Loaded::empty("S15", "xl/worksheets/sheet1.xml");
        super::super::parse(
            xml_15,
            &table,
            Some(&lookup),
            &mut ser15,
            calamine::SheetType::WorkSheet,
        )
        .unwrap();
        let mut str15 = Loaded::empty("S15", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(xml_15.as_bytes(), &table, Some(&lookup), &mut str15, 2, 128)
            .unwrap();
        assert_loaded_bit_for_bit_eq(&str15, &ser15, "defaultRowHeight=15");
        assert_eq!(
            str15.row_layout.row_heights,
            vec![(4, 18.0), (5, 18.0), (6, 18.0), (7, 18.0)]
        );
        assert_eq!(str15.row_layout.auto_row_heights, vec![5, 7]);
        assert!(str15.clean_shell.is_none());

        // Case 2: explicit defaultRowHeight="15" with only matching uncustom ht="15" keeps clean_shell.
        let xml_clean_15 = concat!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<sheetFormatPr defaultRowHeight="15"/>"#,
            r#"<sheetData><row r="1" ht="15"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#,
        );
        let mut str_c15 = Loaded::empty("C15", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(
            xml_clean_15.as_bytes(),
            &table,
            Some(&lookup),
            &mut str_c15,
            2,
            128,
        )
        .unwrap();
        assert!(str_c15.clean_shell.is_some());
        assert!(str_c15.row_layout.row_heights.is_empty());

        // Case 3: zeroHeight="1" with defaultRowHeight="14.25" keeps every positive ht row and disables clean_shell.
        let xml_zh = concat!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<sheetFormatPr defaultRowHeight="14.25" zeroHeight="1"/>"#,
            r#"<sheetData>"#,
            r#"<row r="1" ht="14.25"><c r="A1"><v>1</v></c></row>"#,
            r#"<row r="2" ht="13.5" customHeight="1"><c r="A2"><v>2</v></c></row>"#,
            r#"<row r="3" ht="13.5" ph="1"><c r="A3"><v>3</v></c></row>"#,
            r#"<row r="4"><c r="A4"><v>4</v></c></row>"#,
            r#"</sheetData></worksheet>"#,
        );
        let mut ser_zh = Loaded::empty("ZH", "xl/worksheets/sheet1.xml");
        super::super::parse(
            xml_zh,
            &table,
            Some(&lookup),
            &mut ser_zh,
            calamine::SheetType::WorkSheet,
        )
        .unwrap();
        let mut str_zh = Loaded::empty("ZH", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(xml_zh.as_bytes(), &table, Some(&lookup), &mut str_zh, 2, 128)
            .unwrap();
        assert_loaded_bit_for_bit_eq(&str_zh, &ser_zh, "zeroHeight=1");
        assert_eq!(
            str_zh.row_layout.row_heights,
            vec![(0, 19.0), (1, 18.0), (2, 18.0)]
        );
        assert_eq!(str_zh.row_layout.auto_row_heights, vec![0, 2]);
        assert!(str_zh.clean_shell.is_none());

        // Case 4: omitted sheetFormatPr + uncustom ht="15" preserves clean_shell.
        let xml_omit = concat!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<sheetData><row r="1" ht="15"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#,
        );
        let mut str_omit = Loaded::empty("Omit", "xl/worksheets/sheet1.xml");
        worksheet_with_styles(
            xml_omit.as_bytes(),
            &table,
            Some(&lookup),
            &mut str_omit,
            2,
            128,
        )
        .unwrap();
        assert!(str_omit.clean_shell.is_some());
        assert!(str_omit.row_layout.row_heights.is_empty());
    }
}

#[cfg(test)]
mod xml12_stream {
    use super::*;


    // #196
    #[test]
    fn short_reads_preserve_first_utf8_bytes_and_never_duplicate_bom() {
        struct Short<'a>(&'a [u8], usize);
        impl std::io::Read for Short<'_> {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                let n = dst.len().min(self.1);
                self.0.read(&mut dst[..n])
            }
        }
        use crate::xlsx::delta::stream::{Window, xml_input};
        for width in [1, 2, 3, 31] {
            for marker in ["", "\u{feff}"] {
                let body = format!(r#"{marker}<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>金额</t></is></c></row></sheetData></worksheet>"#);
                let mut out = Loaded::empty("First", "xl/worksheets/sheet1.xml");
                xml_input(Short(body.as_bytes(), width), "sheet1.xml", |r| {
                    worksheet(r, &Strings::default(), &mut out, 1, 256)
                }).unwrap();
                assert_eq!(out.sheet.value(0, 0), crate::Value::Text("金额".into()));
                let mut leading = Vec::new();
                let mut reader = Window::start(Short(body.as_bytes(), width), &mut leading).unwrap();
                let mut buf = Vec::new();
                let first = reader.read_event_into(&mut buf).unwrap();
                assert!(matches!(first, quick_xml::events::Event::Start(e) if e.name().as_ref() == "worksheet"));
                assert_eq!(leading, marker.as_bytes(), "short read width={width}");
            }
        }
    }

    // #173
    #[test]
    fn sst_space_is_lexical_per_item_and_rich_run_across_batches() {
        use std::fmt::Write as _;
        let count = SST_PARALLEL_MIN_ITEMS + 17;
        let mut xml = String::from(r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xml:space="preserve">"#);
        for i in 0..count {
            match i % 4 {
                0 => write!(xml, r#"<si><t> {i} </t></si>"#).unwrap(),
                1 => write!(xml, r#"<si xml:space="default"><t> {i} </t></si>"#).unwrap(),
                2 => write!(xml, r#"<si xml:space="default"><r xml:space="preserve"><rPr><b/></rPr><t> {i} </t></r><r><t> X </t></r></si>"#).unwrap(),
                _ => write!(xml, r#"<si><r xml:space="default"><rPr><i/></rPr><t> {i} </t></r><r><t> Y </t></r></si>"#).unwrap(),
            }
        }
        xml.push_str("</sst>");
        let mut table = Strings::default();
        string_table(xml.as_bytes(), &mut table).unwrap();
        assert_eq!(table.text.len(), count);
        for i in 0..count {
            let expected = match i % 4 {
                0 => format!(" {i} "),
                1 => i.to_string(),
                2 => format!(" {i} X"),
                _ => format!("{i} Y "),
            };
            assert_eq!(table.text.get(i).unwrap(), expected);
            if i % 4 >= 2 {
                let runs = &table.rich[&i];
                assert_eq!(runs.len(), 2);
                assert_eq!(runs[0].bold, i % 4 == 2);
                assert_eq!(runs[0].italic, i % 4 == 3);
                assert_eq!(runs[1].text, if i % 4 == 2 { "X" } else { " Y " });
            }
        }
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::{Loaded, Strings, string_table, worksheet};
    use std::fmt::Write as _;
    use std::io::{self, Read};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ChunkedCancelReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk_limit: usize,
        cancel_after: Option<usize>,
        bytes_read: Arc<AtomicUsize>,
    }

    impl Read for ChunkedCancelReader<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if let Some(limit) = self.cancel_after
                && self.pos >= limit
            {
                return Err(io::Error::other(crate::xlsx::LOAD_CANCELLED_ERR));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = out.len().min(self.chunk_limit).min(self.data.len() - self.pos);
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            self.bytes_read.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
    }

    // #183: Multi-chunk metadata elements outside sheetData (mergeCells, dataValidations,
    // hyperlinks, nested extLst) and non-si SST elements must parse identically across small
    // refills and stop promptly on cancellation. (Phase 2 adds deterministic O(N) scan-byte
    // counter assertion via `crate::capacity::expansion_cost::observe`.)
    #[test]
    fn m5p3b_183_stream_metadata_elements_across_chunks_and_cancel() {
        let mut xml = String::from(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData><row r="1"><c r="A1"><v>42</v></c></row></sheetData><mergeCells count="128">"#,
        );
        for i in 1..=64u32 {
            write!(xml, r#"<mergeCell ref="A{i}:B{i}"/>"#).unwrap();
        }
        xml.push_str("<!-- literal </mergeCells> inside comment -->");
        for i in 65..=128u32 {
            write!(xml, r#"<mergeCell ref="A{i}:B{i}"/>"#).unwrap();
        }
        xml.push_str(r#"</mergeCells><dataValidations count="64">"#);
        for i in 1..=64u32 {
            write!(
                xml,
                r#"<dataValidation type="list" sqref="C{i}:C{i}"><formula1>"Yes,No"</formula1></dataValidation>"#
            )
            .unwrap();
        }
        xml.push_str("</dataValidations><hyperlinks>");
        for i in 1..=64u32 {
            write!(
                xml,
                r#"<hyperlink ref="D{i}" location="Sheet1!A{i}" display="Row {i}"/>"#
            )
            .unwrap();
        }
        xml.push_str(
            r#"</hyperlinks><extLst><ext uri="{OUTER}"><extLst><ext uri="{INNER}">"#,
        );
        xml.push_str(&"x".repeat(2048));
        xml.push_str("</ext></extLst></ext></extLst></worksheet>");

        let mut single_out = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
        let single_shell = worksheet(
            xml.as_bytes(),
            &Strings::default(),
            &mut single_out,
            1,
            256,
        )
        .unwrap();

        let read_bytes = Arc::new(AtomicUsize::new(0));
        let mut chunked_out = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
        let (chunked_res, readings) = crate::capacity::expansion_cost::observe(None, || {
            worksheet(
                ChunkedCancelReader {
                    data: xml.as_bytes(),
                    pos: 0,
                    chunk_limit: 256,
                    cancel_after: None,
                    bytes_read: Arc::clone(&read_bytes),
                },
                &Strings::default(),
                &mut chunked_out,
                1,
                256,
            )
        });
        let chunked_shell = chunked_res.unwrap();
        let scanned_ws = readings.get("xlsx.stream.nested_scan_bytes");
        assert!(
            scanned_ws > 0 && scanned_ws <= xml.len() * 2,
            "chunked metadata scan must be O(N): scanned={scanned_ws}, xml_len={}",
            xml.len()
        );
        assert_eq!(chunked_out.sheet.value(0, 0), crate::Value::Number(42.0));
        assert_eq!(chunked_shell, single_shell);
        assert!(chunked_shell.contains(r#"<mergeCell ref="A128:B128"/>"#));
        assert!(chunked_shell.contains(r#"<dataValidation type="list" sqref="C64:C64">"#));
        assert!(chunked_shell.contains(r#"<hyperlink ref="D64""#));
        assert!(chunked_shell.contains(r#"<ext uri="{INNER}">"#));

        // Cancellation mid-<mergeCells> must abort immediately without consuming the rest of the stream.
        let cancel_bytes = Arc::new(AtomicUsize::new(0));
        let mut cancel_out = Loaded::empty("Sheet1", "xl/worksheets/sheet1.xml");
        let err = worksheet(
            ChunkedCancelReader {
                data: xml.as_bytes(),
                pos: 0,
                chunk_limit: 256,
                cancel_after: Some(1024),
                bytes_read: Arc::clone(&cancel_bytes),
            },
            &Strings::default(),
            &mut cancel_out,
            1,
            256,
        )
        .expect_err("mid-metadata cancellation must abort streaming worksheet read");
        assert!(
            crate::xlsx::is_load_cancelled_err(&err),
            "expected cancellation error, got: {err:#}"
        );
        assert!(
            cancel_bytes.load(Ordering::Relaxed) <= 1280,
            "reader kept reading after cancellation: {} bytes",
            cancel_bytes.load(Ordering::Relaxed)
        );

        // Non-<si> multi-chunk metadata element inside sharedStrings.xml.
        let mut sst = String::from(
            r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Alpha</t></si><extLst><ext uri="{SST}"><!-- </extLst> -->"#,
        );
        sst.push_str(&"y".repeat(2048));
        sst.push_str("</ext></extLst><si><t>Beta</t></si></sst>");
        let mut table = Strings::default();
        let (sst_res, sst_readings) = crate::capacity::expansion_cost::observe(None, || {
            string_table(
                ChunkedCancelReader {
                    data: sst.as_bytes(),
                    pos: 0,
                    chunk_limit: 128,
                    cancel_after: None,
                    bytes_read: Arc::new(AtomicUsize::new(0)),
                },
                &mut table,
            )
        });
        sst_res.unwrap();
        let scanned_sst = sst_readings.get("xlsx.stream.nested_scan_bytes");
        assert!(
            scanned_sst > 0 && scanned_sst <= sst.len() * 2,
            "chunked SST non-si scan must be O(N): scanned={scanned_sst}, sst_len={}",
            sst.len()
        );
        assert_eq!(table.text.get(0), Some("Alpha"));
        assert_eq!(table.text.get(1), Some("Beta"));
        assert_eq!(table.text.len(), 2);
    }
}
