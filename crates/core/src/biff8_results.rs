//! Stored results of formulas in an original `.xls` that is saved in place.
//!
//! An edit rewrites the edited cells only. Every formula that depends on them has a new result in
//! memory, while its record still holds the old one. Excel recalculates on opening, but programs
//! that just read the file would take the old total. This last step brings the records up to date
//! and leaves a workbook whose results did not change byte for byte as it was.

use crate::biff8_reloc::{DBCELL, WorkbookLayout};
use crate::biff8_rowblock::{emit_string_rec, encode_formula_cached};
use crate::formula::ErrKind;
use crate::model::{Value, Workbook};
use anyhow::{Context, Result, ensure};
use std::ops::Range;

type Edit = (Range<usize>, Vec<u8>);

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const FORMULA: u16 = 0x0006;
const STRING: u16 = 0x0207;
const CONTINUE: u16 = 0x003C;
const SHRFMLA: u16 = 0x04BC;
const ARRAY: u16 = 0x0221;
const TABLE: u16 = 0x0236;

#[derive(Default)]
pub(crate) struct ResultEdits {
    /// Fixed-size result fields and unchanged-length STRING records, overwritten in place.
    pub(crate) fields: Vec<Edit>,
    /// The `STRING` records after a formula, whose length may change, with its result field.
    texts: Vec<(Edit, Option<Edit>)>,
}

impl ResultEdits {
    pub(crate) fn changes_length(&self) -> bool {
        !self.texts.is_empty()
    }
}

struct Rec {
    id: u16,
    start: usize,
    end: usize,
}

fn record(data: &[u8], at: usize) -> Result<Rec> {
    let head = data.get(at..at + 4).context("BIFF8 记录头截断")?;
    let end = at + 4 + usize::from(u16::from_le_bytes([head[2], head[3]]));
    ensure!(end <= data.len(), "BIFF8 记录截断");
    Ok(Rec { id: u16::from_le_bytes([head[0], head[1]]), start: at, end })
}

/// Records of a worksheet, without those of the charts embedded in it.
fn for_each_record(
    data: &[u8],
    sheet: &Range<usize>,
    mut visit: impl FnMut(&Rec) -> Result<()>,
) -> Result<()> {
    let mut depth = 0usize;
    let mut at = sheet.start;
    while at < sheet.end {
        let rec = record(data, at)?;
        at = rec.end;
        match rec.id {
            BOF => depth += 1,
            EOF => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            _ if depth == 1 => visit(&rec)?,
            _ => {}
        }
    }
    Ok(())
}

const TEXT: u8 = 0;

/// A result that is not a number: 0 text, 1 logical, 2 error, 3 empty text.
fn is_special(field: &[u8], kind: u8) -> bool {
    field[6..] == [0xFF, 0xFF] && field[0] == kind
}

/// Writers leave anything in the unused bytes, and 0 may be stored as -0.
fn same_result(a: &[u8], b: &[u8]) -> bool {
    let special = |field: &[u8]| field[6..] == [0xFF, 0xFF];
    let number = |field: &[u8]| f64::from_le_bytes(field.try_into().expect("8 bytes"));
    match (special(a), special(b)) {
        (true, true) => a[0] == b[0] && (!matches!(a[0], 1 | 2) || a[2] == b[2]),
        (false, false) => number(a) == number(b),
        _ => false,
    }
}

/// Text of a `STRING` record and its `CONTINUE`s.
fn string_text(data: &[u8], span: &Range<usize>) -> Option<String> {
    let mut units = Vec::new();
    let mut at = span.start;
    let mut count = 0;
    while at < span.end {
        let rec = record(data, at).ok()?;
        let mut body = &data[rec.start + 4..rec.end];
        if rec.id == STRING {
            count = usize::from(u16::from_le_bytes(body.get(..2)?.try_into().ok()?));
            body = &body[2..];
        }
        if let Some((flags, chars)) = body.split_first() {
            if flags & 1 != 0 {
                units.extend(chars.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])));
            } else {
                units.extend(chars.iter().map(|&b| u16::from(b)));
            }
        }
        at = rec.end;
    }
    (units.len() == count).then(|| String::from_utf16_lossy(&units))
}

/// Where the results stored in `data` differ from those in `wb`.
pub(crate) fn plan(data: &[u8], layout: &WorkbookLayout, wb: &Workbook) -> Result<ResultEdits> {
    let mut edits = ResultEdits::default();
    for sheet in &wb.sheets {
        let Some(&sub) = layout.sheet_by_name.get(&sheet.name) else {
            continue;
        };
        let range = &layout.substreams[sub].range;
        for_each_record(data, range, |rec| {
            if rec.id != FORMULA || rec.end - rec.start < 26 {
                return Ok(());
            }
            let field = rec.start + 10..rec.start + 18;
            let word = |at: usize| u32::from(u16::from_le_bytes([data[at], data[at + 1]]));
            let value = match sheet.value(word(rec.start + 4), word(rec.start + 6)) {
                Value::Empty => return Ok(()),
                // Error values newer than the format, as in a complete rewrite.
                Value::Error(
                    ErrKind::Spill | ErrKind::Calc | ErrKind::Field | ErrKind::Circular,
                ) => Value::Error(ErrKind::Value),
                value => value,
            };
            let (stored, text) = match &value {
                Value::Text(text) if text.is_empty() => encode_formula_cached(&Value::Empty),
                value => encode_formula_cached(value),
            }.context("公式计算结果超出旧版 .xls 缓存的编码范围")?;
            let was = &data[field.clone()];
            // Behind the shared, array or table definition that belongs to the formula.
            let mut at = rec.end;
            let mut old = at..at;
            if is_special(was, TEXT) || text.is_some() {
                while at < range.end
                    && let next = record(data, at)?
                    && matches!(next.id, SHRFMLA | ARRAY | TABLE | CONTINUE)
                {
                    at = next.end;
                }
                old = at..at;
                if at < range.end && record(data, at)?.id == STRING {
                    old.end = record(data, at)?.end;
                    while old.end < range.end && record(data, old.end)?.id == CONTINUE {
                        old.end = record(data, old.end)?.end;
                    }
                }
            }
            if is_special(was, TEXT) {
                // Unreadable text stays as it is.
                let Some(shown) = string_text(data, &old) else { return Ok(()) };
                if matches!(&value, Value::Text(text) if text.as_ref() == shown) {
                    return Ok(());
                }
            }
            let mut records = Vec::new();
            if let Some(text) = text {
                emit_string_rec(&mut records, text)?;
            }
            let result = (!same_result(was, &stored)).then(|| (field, stored.to_vec()));
            if old.len() == records.len() {
                edits.fields.extend(result);
                if !records.is_empty() {
                    edits.fields.push((old, records));
                }
            } else {
                edits.texts.push(((old, records), result));
            }
            Ok(())
        })?;
    }
    Ok(edits)
}

/// 每次只提交整批缓存，避免同一次重算混存新版数字和旧版文本。
pub(crate) fn apply(mut data: Vec<u8>, layout: &WorkbookLayout, edits: ResultEdits) -> Result<Vec<u8>> {
    let write = |data: &mut [u8], fields: Vec<Edit>| {
        for (span, bytes) in fields {
            data[span].copy_from_slice(&bytes);
        }
    };
    write(&mut data, edits.fields);
    if edits.texts.is_empty() {
        return Ok(data);
    }
    let (texts, fields): (Vec<Edit>, Vec<Option<Edit>>) = edits.texts.into_iter().unzip();
    write(&mut data, fields.into_iter().flatten().collect());
    splice_cells(&data, layout, texts)
}

pub(crate) fn refresh(data: Vec<u8>, layout: &WorkbookLayout, wb: &Workbook) -> Result<Vec<u8>> {
    let edits = plan(&data, layout, wb)?;
    apply(data, layout, edits)
}

/// Replace whole records inside cell tables, including the distances kept in `DBCELL`.
pub(crate) fn splice_cells(
    data: &[u8],
    layout: &WorkbookLayout,
    mut edits: Vec<Edit>,
) -> Result<Vec<u8>> {
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    let mut shifts = Vec::with_capacity(edits.len());
    let mut total = 0i64;
    for (span, bytes) in &edits {
        total += bytes.len() as i64 - span.len() as i64;
        shifts.push((span.start, total));
    }
    let moved = |old: usize| -> i64 {
        let n = shifts.partition_point(|&(start, _)| start <= old);
        old as i64 + if n == 0 { 0 } else { shifts[n - 1].1 }
    };
    let mut blocks = Vec::new();
    for sub in &layout.substreams {
        let first = shifts.partition_point(|&(start, _)| start < sub.range.start);
        if shifts.get(first).is_none_or(|&(start, _)| start >= sub.range.end) {
            continue;
        }
        for_each_record(data, &sub.range, |rec| {
            if rec.id != DBCELL || rec.end - rec.start < 8 {
                return Ok(());
            }
            let mut body = data[rec.start + 4..rec.end].to_vec();
            let back = u32::from_le_bytes(body[..4].try_into()?) as usize;
            // Some writers leave a distance that points nowhere. Keep it.
            let Some(row) = rec.start.checked_sub(back).filter(|&at| at >= sub.range.start) else {
                return Ok(());
            };
            body[..4].copy_from_slice(&u32::try_from(moved(rec.start) - moved(row))?.to_le_bytes());
            let mut from = record(data, row)?.end;
            for slot in body[4..].chunks_exact_mut(2) {
                let to = from + usize::from(u16::from_le_bytes([slot[0], slot[1]]));
                if to > rec.start {
                    break;
                }
                let distance = u16::try_from(moved(to) - moved(from))
                    .context("单行公式缓存超过 .xls 的 DBCELL 65535 字节限制，未保存。请缩短该行的公式结果，或在确认无需保留旧版对象后另存为 .xlsx")?;
                slot.copy_from_slice(&distance.to_le_bytes());
                from = to;
            }
            if body != data[rec.start + 4..rec.end] {
                blocks.push((rec.start + 4..rec.end, body));
            }
            Ok(())
        })?;
    }
    edits.extend(blocks);
    crate::biff8_added_sheets::relocate(data, layout, edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn workbooks(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                workbooks(&path, out);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls")) {
                out.push(path);
            }
        }
    }

    fn stream(path: &Path) -> Option<Vec<u8>> {
        let mut file = cfb::open(path).ok()?;
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut file.open_stream("/Workbook").ok()?, &mut data).ok()?;
        Some(data)
    }

    /// Opening a workbook does not change results, so nothing may be rewritten.
    #[test]
    fn freshly_opened_workbooks_have_no_new_results() {
        let mut paths = Vec::new();
        workbooks(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")), &mut paths);
        let mut checked = 0;
        for path in paths {
            let Some(data) = stream(&path) else { continue };
            let Ok(layout) = WorkbookLayout::parse(&data) else { continue };
            let Ok(wb) = crate::xls_read::load(&path) else { continue };
            let edits = plan(&data, &layout, &wb).unwrap();
            assert!(edits.fields.is_empty() && edits.texts.is_empty(), "{}", path.display());
            checked += 1;
        }
        assert!(checked > 5);
    }
}
