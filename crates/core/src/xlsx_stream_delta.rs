//! Stream source XML directly into the private output ZIP. Keep only the bytes
//! of the current row so unedited markup can be copied with its original spelling.
use super::{
    Changes, SharedFormulaState, StyleChanges, attr, expanded_tag, merge_edit, new_cell, row_edits,
    write_spans,
};
use crate::{CellRef, Sheet, store::Store};
use anyhow::{Context, Result};
use quick_xml::{Reader, events::Event};
use std::{
    collections::{BTreeSet,BTreeMap},
    io::{self, BufRead, BufReader, Read, Write},
};

#[path = "xlsx_utf16_stream.rs"]
mod utf16;
#[cfg(test)]
#[path = "xlsx_sst_merge.rs"]
pub(in crate::xlsx) mod sst;

/// Read a source part as UTF-8, without characters that would later fail the saved-package check.
pub(in crate::xlsx) fn xml_input<T>(
    input: impl Read,
    part: &str,
    process: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    xml_input_as_is(input, part, |xml| process(&mut crate::xml_legal::LegalXml::new(xml)))
}

/// [`xml_input`] without removing anything, for checking what was written.
pub(in crate::xlsx) fn xml_input_as_is<T>(
    mut input: impl Read,
    part: &str,
    process: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    let mut prefix = Vec::with_capacity(2);
    input.by_ref().take(2).read_to_end(&mut prefix)?;
    let encoding = super::super::sheets::utf16_encoding(&prefix);
    let mut stream = io::Cursor::new(prefix).chain(input);
    if let Some(encoding) = encoding {
        utf16::process(BufReader::new(stream), encoding, part, process)
    } else {
        process(&mut stream)
    }
}

pub(in crate::xlsx) struct Window<R> {
    input: BufReader<R>,
    bytes: Vec<u8>,
    first: usize,
    offset: u64,
}

impl<R: Read> Window<R> {
    pub(in crate::xlsx) fn start(input: R, out: &mut impl Write) -> Result<Reader<Self>> {
        let mut input = BufReader::with_capacity(256 * 1024, input);
        if input.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
            out.write_all(b"\xef\xbb\xbf")?;
            input.consume(3);
        }
        Ok(Reader::from_reader(Self {
            input,
            bytes: Vec::with_capacity(64 * 1024),
            first: 0,
            offset: 0,
        }))
    }

    pub(in crate::xlsx) fn through(&mut self, end: u64) -> Result<&[u8]> {
        let len = usize::try_from(end.checked_sub(self.offset).context("XML 读取位置倒退")?)?;
        let start = self.first;
        self.first = start.checked_add(len).context("XML 位置溢出")?;
        self.offset = end;
        self.bytes
            .get(start..self.first)
            .context("XML 字节范围无效")
    }

    fn copy_rest(mut self, out: &mut impl Write) -> Result<()> {
        if self.first < self.bytes.len() {
            out.write_all(&self.bytes[self.first..])?;
        }
        // Stream directly in 256 KiB BufReader chunks instead of std::io::copy's 8 KiB stack buffer.
        loop {
            let chunk = self.input.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            out.write_all(chunk)?;
            let n = chunk.len();
            self.input.consume(n);
        }
        Ok(())
    }
}

impl<R: Read> BufRead for Window<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.input.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        if self.first == self.bytes.len() {
            self.bytes.clear();
            self.first = 0;
        } else if self.first >= 128 * 1024 {
            self.bytes.drain(..self.first);
            self.first = 0;
        }
        self.bytes.extend_from_slice(&self.input.buffer()[..amount]);
        self.input.consume(amount);
    }
}

impl<R: Read> Read for Window<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.input.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

/// Split a source worksheet into its metadata shell and optional portable
/// sheetData. Retain the namespace bindings inherited from its original root.
#[cfg(test)]
fn inherited_attribute(key: &str) -> bool {
    key == "xmlns" || key.starts_with("xmlns:") || key.starts_with("xml:")
}

#[cfg(test)]
pub(in crate::xlsx) fn split_grid(
    input: impl Read,
    shell: &mut dyn Write,
    mut grid: Option<&mut dyn Write>,
) -> Result<(bool, Option<String>)> {
    let mut reader = Window::start(input, &mut &mut *shell)?;
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut inside = false;
    let mut found = false;
    let mut portable = true;
    let mut dimension = None;
    let mut inherited = Vec::new();
    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf)?;
        let end = reader.buffer_position();
        let raw = reader.get_mut().through(end)?;
        let mut copy = true;
        match &event {
            Event::Start(e) if depth == 0 => {
                for a in e.attributes() {
                    let a = a?;
                    if inherited_attribute(a.key.as_ref()) {
                        inherited.push((a.key.as_ref().to_owned(), a.value.into_owned()));
                    }
                }
            }
            Event::Start(e) | Event::Empty(e)
                if depth == 1 && e.local_name().as_ref() == "dimension" =>
            {
                dimension = attr(e, "ref").filter(|s| crate::arr::parse_a1_range(s).is_some());
            }
            Event::Start(e) | Event::Empty(e)
                if depth == 1 && e.local_name().as_ref() == "sheetData" =>
            {
                anyhow::ensure!(!found, "重复的 sheetData");
                found = true;
                inside = matches!(event, Event::Start(_));
                quick_xml::Writer::new(&mut *shell).write_event(Event::Empty(e.clone()))?;
                if let Some(out) = grid.as_deref_mut() {
                    let mut tag = e.to_owned();
                    for (k, v) in &inherited {
                        if !e.attributes().flatten().any(|a| a.key.as_ref() == k) {
                            tag.push_attribute((
                                k.as_str(),
                                quick_xml::escape::unescape(v)?.as_ref(),
                            ));
                        }
                    }
                    quick_xml::Writer::new(out).write_event(if inside {
                        Event::Start(tag)
                    } else {
                        Event::Empty(tag)
                    })?;
                }
                copy = false;
            }
            Event::Start(e) | Event::Empty(e)
                if inside && e.local_name().as_ref() == "c" => {
                if e.attributes().flatten().any(|a| matches!(a.key.as_ref(), "cm" | "vm")) {
                    portable = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
        if copy {
            if inside {
                if let Some(out) = grid.as_deref_mut() {
                    out.write_all(raw)?;
                }
            } else {
                shell.write_all(raw)?;
            }
        }
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                depth = depth.checked_sub(1).context("工作表 XML 深度无效")?;
                if depth == 1 {
                    inside = false;
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(found && depth == 0, "工作表缺少完整的 sheetData");
    Ok((portable, dimension))
}

const SHEET_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const STRICT_NS: &str = "http://purl.oclc.org/ooxml/spreadsheetml/main";

/// Translate element names while retaining values, attribute spelling and
/// comments. Mixed namespaces in a changed row require the general writer.
fn rebind(xml: &str, from: &str, to: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut output = String::with_capacity(xml.len());
    let mut copied = 0;
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event().ok()?;
        let (offset, name) = match &event {
            Event::Start(e) | Event::Empty(e) => {
                for attribute in e.attributes() {
                    let attribute = attribute.ok()?;
                    if attribute.key.as_ref() == "xmlns" || attribute.key.as_ref().starts_with("xmlns:") {
                        return None;
                    }
                }
                (1,e.name())
            }
            Event::End(e) => (2,e.name()),
            Event::Eof => break,
            _ => continue,
        };
        let local = name.as_ref().strip_prefix(from)?;
        if local.contains(':') { return None; }
        let at = start + offset;
        output.push_str(xml.get(copied..at)?);
        output.push_str(to);
        copied = at + from.len();
    }
    output.push_str(&xml[copied..]);
    Some(output)
}

#[allow(clippy::too_many_arguments)]
fn missing_rows(
    out: &mut impl Write,
    prefix: &str,
    before: u32,
    keys: &mut BTreeSet<CellRef>,
    rows: &mut BTreeMap<u32, Option<u16>>,
    layout_rows: &mut BTreeMap<u32, crate::patch::layout_xml::Change>,
    sheet: &Sheet,
    base: &Store,
    styles: &StyleChanges,
    shared_state: &SharedFormulaState,
) -> Result<bool> {
    loop {
        let row = keys
            .first()
            .map_or(u32::MAX, |k| k.row)
            .min(rows.first_key_value().map_or(u32::MAX, |(&r, _)| r))
            .min(layout_rows.first_key_value().map_or(u32::MAX, |(&r, _)| r));
        if row >= before {
            break;
        }
        let style = rows.remove(&row);
        let mut lchg = layout_rows.remove(&row);
        if let Some(s) = style {
            lchg.get_or_insert_with(Default::default).style = Some(s);
        }
        let has_cells = keys.first().is_some_and(|k| k.row == row);
        if !has_cells {
            if let Some(ch) = lchg {
                if ch.needs_record() {
                    let row_name = format!("{prefix}row");
                    let rec = crate::patch::layout_xml::new_row_record(&row_name, row, &ch)?;
                    out.write_all(rec.as_bytes())?;
                }
            }
            continue;
        }
        let mut tag = format!("<{prefix}row r=\"{}\"/>", row + 1);
        if let Some(ch) = lchg {
            let Ok(updated) = crate::patch::layout_xml::update_row_tag(&tag, &ch) else {
                return Ok(false);
            };
            tag = updated;
        }
        let Some(open) = tag.strip_suffix("/>") else {
            return Ok(false);
        };
        out.write_all(open.as_bytes())?;
        out.write_all(b">")?;
        while let Some(k) = keys.first().copied().filter(|k| k.row == row) {
            if shared_state.promote_master.contains_key(&k) || shared_state.unshare.contains(&k) {
                return Ok(false);
            }
            let Some(cell) = new_cell(k, sheet, base, styles) else {
                return Ok(false);
            };
            if prefix.is_empty() {
                out.write_all(cell.as_bytes())?;
            } else if let Some(tagged) = rebind(&cell, "", prefix) {
                out.write_all(tagged.as_bytes())?;
            } else {
                return Ok(false);
            }
            keys.pop_first();
        }
        write!(out, "</{prefix}row>")?;
    }
    Ok(true)
}

fn has_comment_or_cdata(slice: &[u8]) -> bool {
    let mut i = 0usize;
    while let Some(rel) = super::super::sheets::stream::simd_memchr(b'!', &slice[i..]) {
        let pos = i + rel;
        if pos > 0 && slice[pos - 1] == b'<' {
            let tail = &slice[pos - 1..];
            if tail.starts_with(b"<!--") || tail.starts_with(b"<![C") {
                return true;
            }
        }
        i = pos + 1;
        if i >= slice.len() {
            break;
        }
    }
    false
}

/// Fast-forward raw worksheet bytes from inside `<sheetData>` up through `</{prefix}sheetData>`,
/// writing everything through `</{prefix}sheetData>` to `out` and appending the remaining suffix
/// bytes after `</{prefix}sheetData>` into `suffix_out`. Declines (`Ok(false)`) if comments/CDATA
/// or non-canonical closing tags appear inside `<sheetData>`.
fn fast_forward_sheet_data_end<R: Read>(
    mut win: Window<R>,
    out: &mut impl Write,
    suffix_out: &mut Vec<u8>,
    prefix: &str,
) -> Result<bool> {
    let needle_s = format!("</{prefix}sheetData>");
    let needle = needle_s.as_bytes();
    let close_prefix_s = format!("</{prefix}sheetData");
    let close_prefix = close_prefix_s.as_bytes();
    let d_off = needle.len() - 5; // offset of 'D' in `</{prefix}sheetData>`
    let mut carry = Vec::with_capacity(256 * 1024 + 64);
    carry.extend_from_slice(&win.bytes[win.first..]);
    win.bytes.clear();
    win.first = 0;

    loop {
        let chunk = win.input.fill_buf()?;
        let eof = chunk.is_empty();
        carry.extend_from_slice(chunk);
        let consumed = chunk.len();
        win.input.consume(consumed);

        // Search for rare 'D' (from `</...sheetData>`) rather than every '<' (millions per sheet).
        let mut search = 0usize;
        while let Some(rel) = super::super::sheets::stream::simd_memchr(b'D', &carry[search..]) {
            let d = search + rel;
            if d >= d_off {
                let p = d - d_off;
                if carry[p..].starts_with(needle) {
                    if has_comment_or_cdata(&carry[..p]) {
                        return Ok(false);
                    }
                    let end_sd = p + needle.len();
                    out.write_all(&carry[..end_sd])?;
                    suffix_out.extend_from_slice(&carry[end_sd..]);
                    io::copy(&mut win.input, suffix_out)?;
                    return Ok(true);
                }
                if eof && carry[p..].starts_with(close_prefix) {
                    return Ok(false);
                }
            }
            search = d + 1;
            if search >= carry.len() {
                break;
            }
        }
        if eof {
            return Ok(false);
        }
        let keep = carry.len().min(needle.len() + 4);
        let flush_len = carry.len() - keep;
        if flush_len > 0 {
            if has_comment_or_cdata(&carry[..(flush_len + 4).min(carry.len())]) {
                return Ok(false);
            }
            out.write_all(&carry[..flush_len])?;
            carry.drain(..flush_len);
        }
    }
}

/// Removing indexed references changes only two optional root attributes. All
/// <si> records (including rich/phonetic runs) retain their original bytes.
pub(super) fn shared_strings(input: impl Read, out: &mut impl Write) -> Result<bool> {
    let mut reader = Window::start(input, out)?;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf)?;
        let end = reader.buffer_position();
        match event {
            Event::Start(ref e) | Event::Empty(ref e) if e.local_name().as_ref() == "sst" => {
                let mut tag = quick_xml::events::BytesStart::new(e.name().as_ref().to_owned());
                for attr in e.attributes() {
                    let attr = attr?;
                    if !matches!(attr.key.as_ref(), "count" | "uniqueCount") {
                        tag.push_attribute(attr);
                    }
                }
                let root = if matches!(event, Event::Empty(_)) {
                    Event::Empty(tag)
                } else {
                    Event::Start(tag)
                };
                quick_xml::Writer::new(&mut *out).write_event(root)?;
                reader.get_mut().through(end)?;
                reader.into_inner().copy_rest(out)?;
                return Ok(true);
            }
            Event::Start(_) | Event::Empty(_) | Event::Eof => return Ok(false),
            _ => out.write_all(reader.get_mut().through(end)?)?,
        }
    }
}

enum FastSheetOutcome<R> {
    FinishedSheetData(Window<R>),
    DoneEarly(Window<R>),
    Declined,
}

#[inline]
fn parse_row_r_attr(tag_inner: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    let len = tag_inner.len();
    while i < len {
        while i < len && tag_inner[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || tag_inner[i] == b'/' || tag_inner[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < len && !matches!(tag_inner[i], b'=' | b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
            i += 1;
        }
        let name = &tag_inner[name_start..i];
        while i < len && tag_inner[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || tag_inner[i] != b'=' {
            return None;
        }
        i += 1;
        while i < len && tag_inner[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || !matches!(tag_inner[i], b'"' | b'\'') {
            return None;
        }
        let quote = tag_inner[i];
        i += 1;
        let val_start = i;
        while i < len && tag_inner[i] != quote {
            i += 1;
        }
        if i >= len {
            return None;
        }
        if name == b"r" {
            let mut val: u32 = 0;
            let digits = &tag_inner[val_start..i];
            if digits.is_empty() {
                return None;
            }
            for &d in digits {
                if !d.is_ascii_digit() {
                    return None;
                }
                val = val.checked_mul(10)?.checked_add(u32::from(d - b'0'))?;
            }
            return val.checked_sub(1);
        }
        i += 1;
    }
    None
}

/// Fast-path row close finder when the entire active buffer is known to contain zero `'!'` bytes
/// (hence zero XML comments `<!--` and zero CDATA `<![CDATA[` sections).
#[inline]
fn find_row_close_no_bang(
    slice: &[u8],
    scan_from: usize,
    close_tag: &[u8],
) -> Option<usize> {
    let w_off = close_tag.len() - 2; // index of 'w' inside `</{prefix}row>`
    let mut search = scan_from;
    while let Some(rel) = super::super::sheets::stream::simd_memchr(b'w', &slice[search..]) {
        let w = search + rel;
        if w >= w_off
            && w + 1 < slice.len()
            && &slice[w - w_off..w + 2] == close_tag
        {
            return Some(w + 2);
        }
        search = w + 1;
    }
    None
}

/// Fast-path parser for canonical `<row r="12345">` open tags (the overwhelmingly common case
/// on large sheets). Returns `(open_end, row_0based)` when immediately closed after `r="..."`.
#[inline]
fn try_parse_simple_row_open(buf: &[u8], attr_start: usize) -> Option<(usize, u32)> {
    // Expect ` r="<digits>">`
    if attr_start + 5 > buf.len()
        || buf[attr_start] != b' '
        || buf[attr_start + 1] != b'r'
        || buf[attr_start + 2] != b'='
    {
        return None;
    }
    let quote = buf[attr_start + 3];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = attr_start + 4;
    let mut val = 0u32;
    let digits_start = i;
    while i < buf.len() {
        let b = buf[i];
        if b == quote {
            break;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
        i += 1;
    }
    if i == digits_start || i + 1 >= buf.len() || buf[i] != quote {
        return None;
    }
    if buf[i + 1] == b'>' {
        return Some((i + 2, val.checked_sub(1)?));
    }
    None
}

/// Find the end offset (exclusive, right after `</row>`) inside `slice` (which starts immediately
/// after `<row ...>`). Returns `Ok(Some(end))` when found, `Ok(None)` if more bytes are needed,
/// or `Err(())` if malformed/nested markup is encountered.
fn find_row_close(
    slice: &[u8],
    scan_from: usize,
    open_tag: &[u8],
    close_tag: &[u8],
) -> std::result::Result<Option<usize>, ()> {
    let w_off = close_tag.len() - 2; // index of 'w' inside `</{prefix}row>`
    let mut search = scan_from;
    while let Some(rel) = super::super::sheets::stream::simd_memchr(b'w', &slice[search..]) {
        let w = search + rel;
        if w >= w_off
            && w + 1 < slice.len()
            && &slice[w - w_off..w + 2] == close_tag
        {
            let end = w + 2;
            // Fast path: if no '!' appears in the row body, neither comments nor CDATA exist.
            if super::super::sheets::stream::simd_memchr(b'!', &slice[..w - w_off]).is_none() {
                return Ok(Some(end));
            }
            return find_row_close_aware(slice, open_tag, close_tag);
        }
        search = w + 1;
    }
    if let Some(mut excl) = super::super::sheets::stream::simd_memchr(b'!', slice) {
        loop {
            if excl > 0 && slice[excl - 1] == b'<' {
                return find_row_close_aware(slice, open_tag, close_tag);
            }
            let next = excl + 1;
            if next >= slice.len() {
                break;
            }
            let Some(rel) = super::super::sheets::stream::simd_memchr(b'!', &slice[next..]) else {
                break;
            };
            excl = next + rel;
        }
    }
    Ok(None)
}

fn find_row_close_aware(
    slice: &[u8],
    open_tag: &[u8],
    close_tag: &[u8],
) -> std::result::Result<Option<usize>, ()> {
    let mut i = 0usize;
    let len = slice.len();
    let clen = close_tag.len();
    let olen = open_tag.len();
    while i < len {
        let Some(rel) = super::super::sheets::stream::simd_memchr(b'<', &slice[i..]) else {
            return Ok(None);
        };
        i += rel;
        if i + clen <= len && &slice[i..i + clen] == close_tag {
            return Ok(Some(i + clen));
        }
        if slice[i..].starts_with(b"<!--") {
            if let Some(end_rel) = slice[i + 4..].windows(3).position(|w| w == b"-->") {
                i = i + 4 + end_rel + 3;
                continue;
            }
            return Ok(None);
        }
        if slice[i..].starts_with(b"<![CDATA[") {
            if let Some(end_rel) = slice[i + 9..].windows(3).position(|w| w == b"]]>") {
                i = i + 9 + end_rel + 3;
                continue;
            }
            return Ok(None);
        }
        if slice[i..].starts_with(open_tag)
            && slice
                .get(i + olen)
                .is_some_and(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'))
        {
            return Err(());
        }
        i += 1;
    }
    Ok(None)
}

use super::super::fresh::XmlCheckState;

struct FragmentCheckWriter<'a, W: ?Sized> {
    inner: &'a mut W,
    check: XmlCheckState,
}

impl<'a, W: Write + ?Sized> FragmentCheckWriter<'a, W> {
    fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            check: XmlCheckState::new_fragment(),
        }
    }

    fn finish_ok(self) -> bool {
        self.check.finish_fragment()
    }
}

impl<W: Write + ?Sized> Write for FragmentCheckWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write_all(buf)?;
        self.check.feed(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn check_emitted_fragment(ok: &mut Option<&mut bool>, bytes: &[u8]) {
    if let Some(flag) = ok.as_deref_mut()
        && *flag
    {
        let mut st = XmlCheckState::new_fragment();
        st.feed(bytes);
        *flag = st.finish_fragment();
    }
}

fn check_emitted_doc(ok: &mut Option<&mut bool>, parts: &[&[u8]], expected_root: &str) {
    if let Some(flag) = ok.as_deref_mut()
        && *flag
    {
        let mut st = XmlCheckState::new_document();
        for p in parts {
            st.feed(p);
        }
        *flag = st.finish_document(Some(expected_root));
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_sheet_data_fast<R: Read>(
    mut win: Window<R>,
    out: &mut impl Write,
    prefix: &str,
    sheet: &Sheet,
    base: &Store,
    keys: &mut BTreeSet<CellRef>,
    axis_rows: &mut BTreeMap<u32, Option<u16>>,
    layout_rows: &mut BTreeMap<u32, crate::patch::layout_xml::Change>,
    styles: &StyleChanges,
    changed_sst: &mut bool,
    shared_state: &mut SharedFormulaState,
    mut emitted_xml_ok: Option<&mut bool>,
) -> Result<FastSheetOutcome<R>> {
    let sd_close_s = format!("</{prefix}sheetData>");
    let row_open_s = format!("<{prefix}row");
    let row_close_s = format!("</{prefix}row>");
    let sd_close = sd_close_s.as_bytes();
    let row_open = row_open_s.as_bytes();
    let row_close = row_close_s.as_bytes();
    let min_peek = sd_close.len().max(row_open.len() + 1);

    let mut buf = Vec::with_capacity(1024 * 1024);
    buf.extend_from_slice(&win.bytes[win.first..]);
    win.bytes.clear();
    win.first = 0;
    let mut buf_has_bang = super::super::sheets::stream::simd_memchr(b'!', &buf).is_some();

    let mut pos = 0usize;
    let mut copy_start = 0usize;
    let mut last_row: Option<u32> = None;

    let refill = |buf: &mut Vec<u8>,
                  buf_has_bang: &mut bool,
                  pos: &mut usize,
                  copy_start: &mut usize,
                  win: &mut Window<R>,
                  out: &mut dyn Write|
     -> Result<bool> {
        if *pos > *copy_start {
            out.write_all(&buf[*copy_start..*pos])?;
            *copy_start = *pos;
        }
        if *copy_start > 0 {
            if *copy_start == buf.len() {
                buf.clear();
                *pos = 0;
                *copy_start = 0;
                *buf_has_bang = false;
            } else {
                let rem = buf.len() - *copy_start;
                buf.copy_within(*copy_start.., 0);
                buf.truncate(rem);
                *pos -= *copy_start;
                *copy_start = 0;
                if *buf_has_bang {
                    *buf_has_bang = super::super::sheets::stream::simd_memchr(b'!', buf).is_some();
                }
            }
        }
        let chunk = win.input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(false);
        }
        if !*buf_has_bang && super::super::sheets::stream::simd_memchr(b'!', chunk).is_some() {
            *buf_has_bang = true;
        }
        buf.extend_from_slice(chunk);
        let n = chunk.len();
        win.input.consume(n);
        Ok(true)
    };

    loop {
        loop {
            while pos < buf.len() && buf[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if buf.len() - pos >= min_peek {
                break;
            }
            if !refill(&mut buf, &mut buf_has_bang, &mut pos, &mut copy_start, &mut win, out)? {
                break;
            }
        }
        if pos >= buf.len() {
            return Ok(FastSheetOutcome::Declined);
        }
        if buf[pos..].starts_with(sd_close) {
            if pos > copy_start {
                out.write_all(&buf[copy_start..pos])?;
            }
            let added_ok = if let Some(flag) = emitted_xml_ok.as_deref_mut() {
                let mut fw = FragmentCheckWriter::new(out);
                let ok = missing_rows(
                    &mut fw,
                    prefix,
                    u32::MAX,
                    keys,
                    axis_rows,
                    layout_rows,
                    sheet,
                    base,
                    styles,
                    shared_state,
                )?;
                *flag &= fw.finish_ok();
                ok
            } else {
                missing_rows(
                    out,
                    prefix,
                    u32::MAX,
                    keys,
                    axis_rows,
                    layout_rows,
                    sheet,
                    base,
                    styles,
                    shared_state,
                )?
            };
            if !added_ok {
                return Ok(FastSheetOutcome::Declined);
            }
            out.write_all(sd_close)?;
            pos += sd_close.len();
            win.bytes.extend_from_slice(&buf[pos..]);
            win.first = 0;
            return Ok(FastSheetOutcome::FinishedSheetData(win));
        }
        if buf_has_bang && buf[pos..].starts_with(b"<!--") {
            let mut search = pos + 4;
            loop {
                if let Some(rel) = buf[search..].windows(3).position(|w| w == b"-->") {
                    pos = search + rel + 3;
                    break;
                }
                let advance_to = buf.len().saturating_sub(3).max(pos);
                pos = advance_to;
                if !refill(&mut buf, &mut buf_has_bang, &mut pos, &mut copy_start, &mut win, out)? {
                    return Ok(FastSheetOutcome::Declined);
                }
                search = pos;
            }
            continue;
        }
        if !(buf[pos..].starts_with(row_open)
            && matches!(
                buf.get(pos + row_open.len()).copied(),
                Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
            ))
        {
            return Ok(FastSheetOutcome::Declined);
        }

        // Find end of `<row ...>` / `<x:row ...>` open tag and parse `r="..."`
        let (open_end, r, is_empty) =
            if let Some((oe, row_idx)) = try_parse_simple_row_open(&buf, pos + row_open.len()) {
                (oe, row_idx, false)
            } else {
                let oe = {
                    let mut scan = pos + row_open.len();
                    let mut quote: Option<u8> = None;
                    loop {
                        let mut found = None;
                        while scan < buf.len() {
                            let b = buf[scan];
                            if let Some(q) = quote {
                                if b == q {
                                    quote = None;
                                } else if b == b'<' {
                                    return Ok(FastSheetOutcome::Declined);
                                }
                            } else {
                                match b {
                                    b'"' | b'\'' => quote = Some(b),
                                    b'>' => {
                                        found = Some(scan + 1);
                                        break;
                                    }
                                    b'<' => return Ok(FastSheetOutcome::Declined),
                                    _ => {}
                                }
                            }
                            scan += 1;
                        }
                        if let Some(e) = found {
                            break e;
                        }
                        let scan_off = scan - pos;
                        if !refill(&mut buf, &mut buf_has_bang, &mut pos, &mut copy_start, &mut win, out)? {
                            return Ok(FastSheetOutcome::Declined);
                        }
                        scan = pos + scan_off;
                    }
                };
                let empty = buf[oe - 2] == b'/';
                let Some(row_idx) = parse_row_r_attr(&buf[pos + row_open.len()..oe]) else {
                    return Ok(FastSheetOutcome::Declined);
                };
                (oe, row_idx, empty)
            };
        if last_row.is_some_and(|p| p >= r) {
            return Ok(FastSheetOutcome::Declined);
        }

        let need_missing = keys.first().is_some_and(|k| k.row < r)
            || axis_rows.first_key_value().is_some_and(|(&ar, _)| ar < r)
            || layout_rows.first_key_value().is_some_and(|(&lr, _)| lr < r);
        if need_missing {
            if pos > copy_start {
                out.write_all(&buf[copy_start..pos])?;
                copy_start = pos;
            }
            let added_ok = if let Some(flag) = emitted_xml_ok.as_deref_mut() {
                let mut fw = FragmentCheckWriter::new(out);
                let ok = missing_rows(
                    &mut fw,
                    prefix,
                    r,
                    keys,
                    axis_rows,
                    layout_rows,
                    sheet,
                    base,
                    styles,
                    shared_state,
                )?;
                *flag &= fw.finish_ok();
                ok
            } else {
                missing_rows(
                    out,
                    prefix,
                    r,
                    keys,
                    axis_rows,
                    layout_rows,
                    sheet,
                    base,
                    styles,
                    shared_state,
                )?
            };
            if !added_ok {
                return Ok(FastSheetOutcome::Declined);
            }
        }
        last_row = Some(r);

        let is_dirty = keys.first().is_some_and(|k| k.row == r)
            || axis_rows.contains_key(&r)
            || layout_rows.contains_key(&r);

        let tag_len = open_end - pos;
        let row_end = if is_empty {
            open_end
        } else {
            let mut scan_rel = 0usize;
            loop {
                if !buf_has_bang {
                    if let Some(rel_end) =
                        find_row_close_no_bang(&buf[pos + tag_len..], scan_rel, row_close)
                    {
                        break pos + tag_len + rel_end;
                    }
                    let body_len = buf.len() - (pos + tag_len);
                    scan_rel = body_len.saturating_sub(row_close.len());
                    if !refill(&mut buf, &mut buf_has_bang, &mut pos, &mut copy_start, &mut win, out)? {
                        return Ok(FastSheetOutcome::Declined);
                    }
                } else {
                    match find_row_close(&buf[pos + tag_len..], scan_rel, row_open, row_close) {
                        Ok(Some(rel_end)) => break pos + tag_len + rel_end,
                        Ok(None) => {
                            let body_len = buf.len() - (pos + tag_len);
                            scan_rel = body_len.saturating_sub(row_close.len());
                            if !refill(&mut buf, &mut buf_has_bang, &mut pos, &mut copy_start, &mut win, out)? {
                                return Ok(FastSheetOutcome::Declined);
                            }
                        }
                        Err(()) => return Ok(FastSheetOutcome::Declined),
                    }
                }
            }
        };

        if !is_dirty {
            pos = row_end;
            if pos - copy_start >= 512 * 1024 {
                out.write_all(&buf[copy_start..pos])?;
                copy_start = pos;
            }
            continue;
        }

        // Flush untouched bytes before this dirty row
        if pos > copy_start {
            out.write_all(&buf[copy_start..pos])?;
        }
        let raw_slice = &buf[pos..row_end];
        let axis_xf = axis_rows.remove(&r);
        let mut lchg = layout_rows.remove(&r);
        if let Some(xf) = axis_xf {
            lchg.get_or_insert_with(Default::default).style = Some(xf);
        }
        let styled;
        let raw = if let Some(ch) = lchg {
            let (tag, body) = raw_slice.split_at(tag_len);
            let Ok(styled_tag) =
                crate::patch::layout_xml::update_row_tag(std::str::from_utf8(tag)?, &ch)
            else {
                return Ok(FastSheetOutcome::Declined);
            };
            let mut bytes = styled_tag.into_bytes();
            bytes.extend_from_slice(body);
            styled = bytes;
            styled.as_slice()
        } else {
            raw_slice
        };

        if keys.first().is_some_and(|k| k.row == r) {
            let mut row_keys = BTreeSet::new();
            while keys.first().is_some_and(|k| k.row == r) {
                row_keys.insert(keys.pop_first().unwrap());
            }
            let raw_xml = std::str::from_utf8(raw)?;
            let normalized;
            let xml = if prefix.is_empty() && !raw_xml.contains("xmlns") {
                raw_xml
            } else {
                let Some(adapted) = rebind(raw_xml, prefix, "") else {
                    return Ok(FastSheetOutcome::Declined);
                };
                normalized = adapted;
                &normalized
            };
            let Some(edits) = row_edits(
                xml,
                sheet,
                base,
                row_keys,
                styles,
                changed_sst,
                shared_state,
                keys,
            ) else {
                return Ok(FastSheetOutcome::Declined);
            };
            if prefix.is_empty() {
                if let Some(flag) = emitted_xml_ok.as_deref_mut() {
                    let mut fw = FragmentCheckWriter::new(out);
                    write_spans(&mut fw, xml, &edits)?;
                    *flag &= fw.finish_ok();
                } else {
                    write_spans(out, xml, &edits)?;
                }
            } else {
                let mut row = Vec::new();
                write_spans(&mut row, xml, &edits)?;
                let Some(tagged) = rebind(std::str::from_utf8(&row)?, "", prefix) else {
                    return Ok(FastSheetOutcome::Declined);
                };
                check_emitted_fragment(&mut emitted_xml_ok, tagged.as_bytes());
                out.write_all(tagged.as_bytes())?;
            }
        } else {
            check_emitted_fragment(&mut emitted_xml_ok, raw);
            out.write_all(raw)?;
        }

        pos = row_end;
        copy_start = pos;

        if keys.is_empty()
            && axis_rows.is_empty()
            && layout_rows.is_empty()
            && shared_state.promote_master.is_empty()
            && shared_state.unshare.is_empty()
        {
            win.bytes.extend_from_slice(&buf[pos..]);
            win.first = 0;
            return Ok(FastSheetOutcome::DoneEarly(win));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_worksheet_tail<R: Read>(
    win: Window<R>,
    out: &mut impl Write,
    sheet: &Sheet,
    prefix: &str,
    root_open_tag: &str,
    root_uri: &str,
    need_suffix_patch: bool,
    fast_forward_suffix: bool,
    filter_xml: Option<&str>,
    page_edit: bool,
    shared_state: &SharedFormulaState,
    mut emitted_xml_ok: Option<&mut bool>,
) -> Result<bool> {
    if !shared_state.promote_master.is_empty() || !shared_state.unshare.is_empty() {
        return Ok(false);
    }
    if need_suffix_patch {
        if !prefix.is_empty() {
            if page_edit || root_open_tag.is_empty() || (filter_xml.is_some() && root_uri != SHEET_NS) {
                return Ok(false);
            }
            if sheet.merges_dirty {
                let mut ranges = BTreeSet::new();
                for &(r, c, z, d) in &sheet.merges {
                    if !ranges.insert((r, c, z, d))
                        || r > z
                        || c > d
                        || z >= 1_048_576
                        || d >= 16_384
                    {
                        return Ok(false);
                    }
                }
            }
            let mut suffix = Vec::new();
            if fast_forward_suffix {
                if !fast_forward_sheet_data_end(win, out, &mut suffix, prefix)? {
                    return Ok(false);
                }
            } else {
                win.copy_rest(&mut suffix)?;
            }
            let mut footer = std::str::from_utf8(&suffix)?.to_owned();
            let wrapped = format!("{root_open_tag}{footer}");
            let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
                return Ok(false);
            };
            if sheet.merges_dirty {
                let root = doc.root_element();
                let main_ns = root.tag_name().namespace();
                for ch in root.children().filter(|n| n.is_element()) {
                    if ch.tag_name().name() == "mergeCells" && ch.tag_name().namespace() == main_ns {
                        if ch.attributes().any(|a| a.name() != "count") {
                            return Ok(false);
                        }
                        for mc in ch.children().filter(|n| n.is_element()) {
                            if mc.tag_name().name() != "mergeCell"
                                || mc.tag_name().namespace() != main_ns
                                || mc
                                    .attribute("ref")
                                    .and_then(crate::arr::parse_a1_range)
                                    .is_none()
                            {
                                return Ok(false);
                            }
                        }
                    }
                }
            }
            if let Some(af) = filter_xml {
                footer = super::super::fresh::patch_auto_filter(root_open_tag, &footer, af, prefix);
            }
            if sheet.merges_dirty {
                footer = super::super::fresh::patch_merge_cells(
                    root_open_tag,
                    &footer,
                    &sheet.merges,
                    prefix,
                );
            }
            check_emitted_doc(
                &mut emitted_xml_ok,
                &[root_open_tag.as_bytes(), footer.as_bytes()],
                "worksheet",
            );
            out.write_all(footer.as_bytes())?;
            return Ok(true);
        }
        let wrapper_prefix = b"<worksheet><sheetPr/><sheetData/>";
        let mut suffix = wrapper_prefix.to_vec();
        if fast_forward_suffix {
            if !fast_forward_sheet_data_end(win, out, &mut suffix, "")? {
                return Ok(false);
            }
        } else {
            win.copy_rest(&mut suffix)?;
        }
        let mut xml = std::str::from_utf8(&suffix)?.to_owned();
        if let Some(af) = filter_xml {
            xml = crate::patch::insert_auto_filter(&xml, af);
        }
        if sheet.merges_dirty {
            let Some(edit) = merge_edit(&xml, sheet) else {
                return Ok(false);
            };
            let mut next = String::with_capacity(xml.len() + edit.text.len());
            next.push_str(&xml[..edit.from]);
            next.push_str(&edit.text);
            next.push_str(&xml[edit.to..]);
            xml = next;
        }
        if page_edit {
            xml = crate::patch::set_page_xml(&xml, &sheet.page);
            xml = crate::patch::set_page_setup(&xml, &sheet.page);
        }
        let Some(sd_pos) = xml.find("<sheetData/>") else {
            return Ok(false);
        };
        check_emitted_doc(&mut emitted_xml_ok, &[xml.as_bytes()], "worksheet");
        out.write_all(&xml.as_bytes()[sd_pos + "<sheetData/>".len()..])?;
    } else {
        win.copy_rest(out)?;
    }
    Ok(true)
}

pub(super) fn worksheet(
    input: impl Read,
    out: &mut impl Write,
    sheet: &Sheet,
    base: &Store,
    changes: Changes,
    changed_sst: &mut bool,
) -> Result<bool> {
    worksheet_inner(input, out, sheet, base, changes, changed_sst, None, None)
}

/// Surgical streaming worksheet delta that skips re-lexing untouched verbatim passthrough slices
/// while running `XmlCheckState` verification over every newly generated/modified XML fragment.
/// `*emitted_xml_ok` is set to `false` if any newly emitted fragment fails XML well-formedness.
#[allow(clippy::too_many_arguments)]
pub(super) fn worksheet_verified(
    input: impl Read,
    out: &mut impl Write,
    sheet: &Sheet,
    base: &Store,
    changes: Changes,
    changed_sst: &mut bool,
    emitted_xml_ok: &mut bool,
    shell_out: Option<&mut Option<std::sync::Arc<str>>>,
) -> Result<bool> {
    *emitted_xml_ok = true;
    worksheet_inner(
        input,
        out,
        sheet,
        base,
        changes,
        changed_sst,
        Some(emitted_xml_ok),
        shell_out,
    )
}

#[allow(clippy::too_many_arguments)]
fn worksheet_inner(
    input: impl Read,
    out: &mut impl Write,
    sheet: &Sheet,
    base: &Store,
    changes: Changes,
    changed_sst: &mut bool,
    mut emitted_xml_ok: Option<&mut bool>,
    shell_out: Option<&mut Option<std::sync::Arc<str>>>,
) -> Result<bool> {
    let Changes {
        mut keys,
        mut styles,
        layout,
        freeze_edit,
        filter_xml,
        page_edit,
        ..
    } = changes;
    let mut shared_state = SharedFormulaState::default();
    let mut axis_rows = std::mem::take(&mut styles.rows);
    let (mut layout_rows, layout_cols) = match layout {
        Some(l) => (l.rows, l.cols),
        None => (BTreeMap::new(), BTreeMap::new()),
    };
    let need_header_patch =
        !styles.cols.is_empty() || !layout_cols.is_empty() || freeze_edit || page_edit;
    let need_suffix_patch = sheet.merges_dirty || filter_xml.is_some() || page_edit;
    let mut additions: Option<(u32, u32, u32, u32)> = None;
    let merge_corners = sheet
        .merges
        .iter()
        .filter(|_| sheet.merges_dirty)
        .flat_map(|&(r, c, z, d)| [CellRef::new(r, c), CellRef::new(z, d)]);
    for k in keys
        .iter()
        .filter(|k| base.get(k.row, k.col).is_none())
        .copied()
        .chain(merge_corners)
    {
        if k.row >= crate::sync::MAX_ROWS || k.col >= crate::sync::MAX_COLS {
            return Ok(false);
        }
        let (top, left, bottom, right) = additions.get_or_insert((k.row, k.col, k.row, k.col));
        *top = (*top).min(k.row);
        *left = (*left).min(k.col);
        *bottom = (*bottom).max(k.row);
        *right = (*right).max(k.col);
    }
    // When the suffix is copied verbatim, retain the header emitted by this
    // pass. Ordinary value edits need no extra buffer or second ZIP inflate.
    let mut shell = shell_out
        .filter(|_| !need_suffix_patch)
        .zip(sheet.source_cells.as_ref().and_then(|s| s.clean_shell.as_ref()));
    let mut header = (need_header_patch || (shell.is_some() && additions.is_some())).then(Vec::new);
    let mut reader = Window::start(input, out)?;
    let mut buf = Vec::new();
    let mut fast_forward_suffix = false;
    let mut prefix = String::new();
    let mut binding = String::from("xmlns");
    let mut root_uri = String::new();
    let mut root_open_tag = String::new();
    let mut depth = 0usize;
    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf)?;
        let start = matches!(event, Event::Start(_));
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(ref e) | Event::Empty(ref e)
                if depth == 0 =>
            {
                if e.local_name().as_ref() != "worksheet" { return Ok(false); }
                if let Some((p,_)) = e.name().as_ref().split_once(':') {
                    prefix = format!("{p}:");
                    binding = format!("xmlns:{p}");
                    if page_edit {
                        return Ok(false);
                    }
                    if need_suffix_patch {
                        let Some(tag) = expanded_tag(e, "") else {
                            return Ok(false);
                        };
                        root_open_tag = tag;
                    }
                }
                match attr(e,&binding) {
                    Some(uri) if uri == SHEET_NS || uri == STRICT_NS => root_uri = uri,
                    None if prefix.is_empty() => {}
                    _ => return Ok(false),
                }
                if !prefix.is_empty() && filter_xml.is_some() && root_uri != SHEET_NS {
                    return Ok(false);
                }
            }
            Event::Start(ref e) | Event::Empty(ref e)
                if depth == 1 && e.name().as_ref().strip_prefix(prefix.as_str()) == Some("dimension") && additions.is_some() =>
            {
                if attr(e,&binding).is_some_and(|uri| uri != root_uri) { return Ok(false); }
                let Some(bounds) = attr(e, "ref").and_then(|s| crate::arr::parse_a1_range(&s))
                else {
                    return Ok(false);
                };
                let (r, c, z, d) = additions.unwrap();
                let expanded = (
                    r.min(bounds.0),
                    c.min(bounds.1),
                    z.max(bounds.2),
                    d.max(bounds.3),
                );
                if expanded != bounds {
                    let Some(mut tag) = expanded_tag(e, "ref") else {
                        return Ok(false);
                    };
                    tag.pop();
                    let dim_str = format!(
                        "{tag} ref=\"{}\"{}",
                        crate::arr::a1_range(expanded),
                        if empty { "/>" } else { ">" }
                    );
                    if let Some(bytes) = &mut header {
                        bytes.extend_from_slice(dim_str.as_bytes());
                    } else {
                        if empty {
                            check_emitted_fragment(&mut emitted_xml_ok, dim_str.as_bytes());
                        } else if let Some(flag) = emitted_xml_ok.as_deref_mut()
                            && *flag
                        {
                            let mut st = XmlCheckState::new_fragment();
                            st.feed(dim_str.as_bytes());
                            st.feed(b"</");
                            st.feed(prefix.as_bytes());
                            st.feed(b"dimension>");
                            *flag = st.finish_fragment();
                        }
                        out.write_all(dim_str.as_bytes())?;
                    }
                    let end = reader.buffer_position();
                    reader.get_mut().through(end)?;
                    depth += usize::from(start);
                    continue;
                }
            }
            Event::Start(ref e) | Event::Empty(ref e)
                if depth == 1 && e.name().as_ref().strip_prefix(prefix.as_str()) == Some("sheetData") =>
            {
                if attr(e,&binding).is_some_and(|uri| uri != root_uri) { return Ok(false); }
                if let Some(header_bytes) = header.take() {
                    let mut hdr = std::str::from_utf8(&header_bytes)?.to_owned();
                    let root_qname = format!("{prefix}worksheet");
                    if !styles.cols.is_empty() {
                        let Ok(styled) = crate::patch::layout_xml::styled_columns_root(
                            &hdr,
                            &root_qname,
                            &styles.cols,
                        ) else {
                            return Ok(false);
                        };
                        hdr = styled;
                    }
                    if !layout_cols.is_empty() {
                        let Ok(updated) = crate::patch::layout_xml::apply_header_root(
                            &hdr,
                            &root_qname,
                            &layout_cols,
                        ) else {
                            return Ok(false);
                        };
                        hdr = updated;
                    }
                    if freeze_edit {
                        let sentinel = format!("<{prefix}sheetData/></{root_qname}>");
                        let wrapped = format!("{hdr}{sentinel}");
                        let updated = crate::patch::set_freeze_xml(&wrapped, sheet.freeze);
                        let Some(stripped) = updated.strip_suffix(&sentinel) else {
                            return Ok(false);
                        };
                        hdr = stripped.to_owned();
                    }
                    if page_edit {
                        let sd_empty = format!("<{prefix}sheetData/>");
                        let wrapped = format!("{hdr}{sd_empty}</{root_qname}>");
                        let updated = crate::patch::set_page_setup(&wrapped, &sheet.page);
                        let Some(pos) = super::placeholder_offset(&updated, &sd_empty) else {
                            return Ok(false);
                        };
                        hdr = updated[..pos].to_owned();
                    }
                    let sentinel = format!("<{prefix}sheetData/></{root_qname}>");
                    check_emitted_doc(
                        &mut emitted_xml_ok,
                        &[hdr.as_bytes(), sentinel.as_bytes()],
                        "worksheet",
                    );
                    out.write_all(hdr.as_bytes())?;
                    if let Some((slot, old)) = shell.take()
                        && let Some((_, footer, old_prefix)) = super::split_verified_shell(old)
                        && old_prefix == prefix
                    {
                        let bom = if old.starts_with('\u{feff}') { "\u{feff}" } else { "" };
                        *slot = Some(format!("{bom}{hdr}<{prefix}sheetData/>{footer}").into());
                    }
                } else if let Some((slot, old)) = shell.take() {
                    *slot = Some(std::sync::Arc::clone(old));
                }
                if empty {
                    let Some(tag) = expanded_tag(e, "") else {
                        return Ok(false);
                    };
                    let ok = if let Some(flag) = emitted_xml_ok.as_deref_mut() {
                        let mut fw = FragmentCheckWriter::new(out);
                        fw.write_all(tag.as_bytes())?;
                        let res = missing_rows(
                            &mut fw,
                            &prefix,
                            u32::MAX,
                            &mut keys,
                            &mut axis_rows,
                            &mut layout_rows,
                            sheet,
                            base,
                            &styles,
                            &shared_state,
                        )?;
                        write!(fw, "</{prefix}sheetData>")?;
                        *flag &= fw.finish_ok();
                        res
                    } else {
                        out.write_all(tag.as_bytes())?;
                        let res = missing_rows(
                            out,
                            &prefix,
                            u32::MAX,
                            &mut keys,
                            &mut axis_rows,
                            &mut layout_rows,
                            sheet,
                            base,
                            &styles,
                            &shared_state,
                        )?;
                        write!(out, "</{prefix}sheetData>")?;
                        res
                    };
                    if !ok {
                        return Ok(false);
                    }
                    let end = reader.buffer_position();
                    reader.get_mut().through(end)?;
                    break;
                }
                if keys.is_empty()
                    && axis_rows.is_empty()
                    && layout_rows.is_empty()
                    && shared_state.promote_master.is_empty()
                    && shared_state.unshare.is_empty()
                {
                    let end = reader.buffer_position();
                    out.write_all(reader.get_mut().through(end)?)?;
                    if !need_suffix_patch {
                        break;
                    } else {
                        fast_forward_suffix = true;
                        break;
                    }
                } else {
                    let end = reader.buffer_position();
                    out.write_all(reader.get_mut().through(end)?)?;
                    return match stream_sheet_data_fast(
                        reader.into_inner(),
                        out,
                        &prefix,
                        sheet,
                        base,
                        &mut keys,
                        &mut axis_rows,
                        &mut layout_rows,
                        &styles,
                        changed_sst,
                        &mut shared_state,
                        emitted_xml_ok.as_deref_mut(),
                    )? {
                        FastSheetOutcome::FinishedSheetData(win) => finish_worksheet_tail(
                            win,
                            out,
                            sheet,
                            &prefix,
                            &root_open_tag,
                            &root_uri,
                            need_suffix_patch,
                            false,
                            filter_xml.as_deref(),
                            page_edit,
                            &shared_state,
                            emitted_xml_ok,
                        ),
                        FastSheetOutcome::DoneEarly(win) => finish_worksheet_tail(
                            win,
                            out,
                            sheet,
                            &prefix,
                            &root_open_tag,
                            &root_uri,
                            need_suffix_patch,
                            true,
                            filter_xml.as_deref(),
                            page_edit,
                            &shared_state,
                            emitted_xml_ok,
                        ),
                        FastSheetOutcome::Declined => Ok(false),
                    };
                }
            }
            Event::End(_) => depth = depth.checked_sub(1).context("无效的工作表 XML 层次")?,
            Event::Eof => return Ok(false),
            _ => {}
        }
        depth += usize::from(start);
        let end = reader.buffer_position();
        let raw = reader.get_mut().through(end)?;
        if let Some(bytes) = &mut header { bytes.extend_from_slice(raw); }
        else { out.write_all(raw)?; }
    }
    finish_worksheet_tail(
        reader.into_inner(),
        out,
        sheet,
        &prefix,
        &root_open_tag,
        &root_uri,
        need_suffix_patch,
        fast_forward_suffix,
        filter_xml.as_deref(),
        page_edit,
        &shared_state,
        emitted_xml_ok,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value};
    use std::cell::Cell as Counter;

    struct Source<'a> {
        rest: &'a [u8],
        read: &'a Counter<usize>,
    }
    impl Read for Source<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(512);
            let n = self.rest.read(&mut out[..n])?;
            self.read.set(self.read.get() + n);
            Ok(n)
        }
    }
    struct Sink<'a> {
        bytes: Vec<u8>,
        read: &'a Counter<usize>,
        tail: usize,
        wrote_cell: bool,
    }
    impl Write for Sink<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.windows(10).any(|w| w == b"<v>123</v>") {
                assert!(
                    self.read.get() < self.tail,
                    "modified row waited for the opaque suffix"
                );
                self.wrote_cell = true;
            }
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn edited_rows_with_locally_rebound_names_decline_the_prefix_adapter() {
        let row = r#"<x:row r="1"><x:c r="A1"><x:v xmlns:x="urn:other">2</x:v></x:c></x:row>"#;
        assert!(rebind(row,"x:","").is_none());
        let row = r#"<row r="1"><c r="A1"><v xmlns="urn:other">2</v></c></row>"#;
        assert!(rebind(row,"","").is_none());
        let row = r#"<x:row r='1'><!-- <x:c/> --><x:c r='A1'><x:f>"x:c"</x:f><x:v>1</x:v></x:c></x:row>"#;
        let local = rebind(row,"x:","").unwrap();
        assert_eq!(rebind(&local,"","x:").as_deref(),Some(row));
    }

    #[test]
    fn writes_the_modified_row_before_reading_the_trailing_cells_and_copies_original_bytes() {
        let mut sheet = Sheet::new("Sheet1");
        let number = |v| Cell {
            value: Value::Number(v),
            formula: None,
        };
        sheet.set(0, 0, number(1.0));
        let base = sheet.cells().clone();
        sheet.set(0, 0, number(123.0));
        let raw = format!(
            "\u{feff}<?xml version=\"1.0\"?><worksheet><!-- header --><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row>{}</sheetData><extLst><!-- keep --></extLst></worksheet>",
            (2..2000)
                .map(|r| format!("<row r='{r}'><c r='A{r}' t='n'><v>02.0</v></c></row>"))
                .collect::<String>()
        );
        let changes = Changes {
            keys: BTreeSet::from([CellRef::new(0, 0)]),
            ..Default::default()
        };
        let read = Counter::new(0);
        let mut sink = Sink {
            bytes: Vec::new(),
            read: &read,
            tail: raw.len() / 2,
            wrote_cell: false,
        };
        assert!(
            worksheet(
                Source {
                    rest: raw.as_bytes(),
                    read: &read
                },
                &mut sink,
                &sheet,
                &base,
                changes,
                &mut false
            )
            .unwrap()
        );
        assert!(sink.wrote_cell);
        assert_eq!(
            String::from_utf8(sink.bytes).unwrap(),
            raw.replacen("<v>1</v>", "<v>123</v>", 1)
        );
    }
}
