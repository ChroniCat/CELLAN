//! BIFF8 AutoFilter records:
//! - Globals built-in `NAME (0x0018)` `_FilterDatabase` (`grbit = 0x0021`, `code = 0x0D`)
//! - Sheet `FILTERMODE (0x009B)` (0 bytes, present iff filter has active criteria)
//! - Sheet `AUTOFILTERINFO (0x009D)` (`cEntries: u16` = column count of filter range)
//! - Sheet `AUTOFILTER (0x009E)` (`iEntry: u16`, `grbit: u16`, `doper1: [u8; 10]`, `doper2: [u8; 10]`, trailing `XLUnicodeStringNoCch` strings)
//! - Sheet `AUTOFILTER12 (0x087E)` with its `ContinueFrt12 (0x087F)` criteria: three or more
//!   ticked values, or ticked years, months and days. Colours, dynamic filters and table filters stay unmodeled.
//!
//! Note on row hidden-bit semantics (MS-XLS §2.4.221 `ROW.fDyZero`):
//! Unlike OOXML (which can distinguish manual `hidden` from AutoFilter-hidden rows),
//! BIFF8 `ROW` carries only a single hidden bit (`fDyZero`). Within an active AutoFilter
//! range, overlapping manual-hidden and filter-hidden rows therefore follow standard
//! Excel/WPS/BIFF8 single-bit semantics (`hidden_rows` inside the filter band,
//! `hidden_rows_user` outside it).

use std::collections::{BTreeSet, HashSet};

use crate::model::{Sheet, Value, Workbook};
use crate::sort_filter::{
    CmpOp, Criterion, DateGroupItem, Filter, TopFilter, normalize_wildcard_op, pattern_has_wildcard,
};
use crate::xls_formula::{DecodedExternSheet, DecodedSupBook, Externs};
use crate::xls_print_names::{
    BIFF8_MAX_COL, BIFF8_MAX_ROW, BUILTIN_FILTER_DATABASE, BuiltinNameKind, encode_area3d_ptg,
    encode_builtin_name_body, inspect_builtin_name_kind, parse_area3d_list,
    parse_builtin_name_strict, verify_internal_ixti,
};

pub(crate) const FILTERMODE: u16 = 0x009B;
pub(crate) const AUTOFILTERINFO: u16 = 0x009D;
pub(crate) const AUTOFILTER: u16 = 0x009E;
pub(crate) const AUTOFILTER12: u16 = 0x087E;
pub(crate) const CONTINUEFRT12: u16 = 0x087F;

/// FrtRefHeader with the filtered range.
const FRT_HEADER: usize = 12;
/// `fWorksheetAutoFilter`: not the filter of a table.
const AF12_WORKSHEET: u16 = 0x0008;
/// Excel shows and stores at most this many distinct values per column.
const MAX_TICKED: usize = 10_000;

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;

const DOPER_UNUSED: u8 = 0x00;
const DOPER_RK: u8 = 0x02;
const DOPER_IEEE: u8 = 0x04;
const DOPER_STR: u8 = 0x06;
const DOPER_BOOLERR: u8 = 0x08;
const DOPER_BLANK: u8 = 0x0C;
const DOPER_NONBLANK: u8 = 0x0E;

#[inline]
fn u16le(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

#[inline]
fn u32le(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(i)?,
        *b.get(i + 1)?,
        *b.get(i + 2)?,
        *b.get(i + 3)?,
    ]))
}

#[inline]
fn decode_rk(rk: u32) -> f64 {
    let v = if (rk & 2) != 0 {
        ((rk as i32) >> 2) as f64
    } else {
        f64::from_bits(((rk & 0xFFFF_FFFC) as u64) << 32)
    };
    if (rk & 1) != 0 { v / 100.0 } else { v }
}

fn biff_error_text(code: u8) -> Option<&'static str> {
    Some(match code {
        0x00 => "#NULL!",
        0x07 => "#DIV/0!",
        0x0F => "#VALUE!",
        0x17 => "#REF!",
        0x1D => "#NAME?",
        0x24 => "#NUM!",
        0x2A => "#N/A",
        _ => return None,
    })
}

fn biff_error_code(text: &str) -> Option<u8> {
    Some(match text {
        "#NULL!" => 0x00,
        "#DIV/0!" => 0x07,
        "#VALUE!" => 0x0F,
        "#REF!" => 0x17,
        "#NAME?" => 0x1D,
        "#NUM!" => 0x24,
        "#N/A" => 0x2A,
        _ => return None,
    })
}

fn sgn_to_op(sgn: u8) -> Option<CmpOp> {
    Some(match sgn {
        1 => CmpOp::Lt,
        2 => CmpOp::Eq,
        3 => CmpOp::Le,
        4 => CmpOp::Gt,
        5 => CmpOp::Ne,
        6 => CmpOp::Ge,
        _ => return None,
    })
}

fn op_to_sgn(op: CmpOp) -> Option<u8> {
    Some(match op {
        CmpOp::Lt => 1,
        CmpOp::Eq => 2,
        CmpOp::Le => 3,
        CmpOp::Gt => 4,
        CmpOp::Ne => 5,
        CmpOp::Ge => 6,
        _ => return None,
    })
}

/// Returns `true` if `body` is a `_FilterDatabase (0x0D)` `NAME (0x0018)` record
/// (regardless of whether its formula is modeled).
pub(crate) fn is_any_filter_database_name(body: &[u8]) -> bool {
    matches!(
        inspect_builtin_name_kind(body),
        Some((BuiltinNameKind::FilterDatabase, _, _))
    )
}

/// Fast single-record predicate for `office_compat::preflight_biff`: returns `true` iff `body`
/// is a cleanly modeled sheet-scoped `_FilterDatabase` `NAME (0x0018)` record.
pub(crate) fn is_modeled_filter_database_name(body: &[u8]) -> bool {
    let Some((kind, itab, rgce)) = parse_builtin_name_strict(body) else {
        return false;
    };
    kind == BuiltinNameKind::FilterDatabase
        && itab > 0
        && parse_area3d_list(rgce).is_some_and(|a| a.len() == 1)
}

/// Decode a `_FilterDatabase` `NAME (0x0018)` record into `(ws_idx, (r1, c1, r2, c2))`.
///
/// - `None`: not a `_FilterDatabase` name.
/// - `Some(Ok((ws_idx, range)))`: modeled internal sheet-scoped range.
/// - `Some(Err(()))`: `_FilterDatabase` name with an unmodeled shape or invalid sheet reference.
pub(crate) fn decode_filter_database_name(
    body: &[u8],
    extern_sheets: &[DecodedExternSheet],
    supbooks: &[DecodedSupBook],
    bof_order_ws_idx: &[Option<usize>],
) -> Option<Result<(usize, (u32, u32, u32, u32)), ()>> {
    if !is_any_filter_database_name(body) {
        return None;
    }
    let Some((BuiltinNameKind::FilterDatabase, itab, rgce)) = parse_builtin_name_strict(body) else {
        return Some(Err(()));
    };
    if itab == 0 {
        return Some(Err(()));
    }
    let bof_idx = usize::from(itab - 1);
    let Some(ws_idx) = bof_order_ws_idx.get(bof_idx).copied().flatten() else {
        return Some(Err(()));
    };
    let Some(areas) = parse_area3d_list(rgce) else {
        return Some(Err(()));
    };
    if areas.len() != 1 {
        return Some(Err(()));
    }
    let (ixti, r1, c1, r2, c2) = areas[0];
    if !verify_internal_ixti(ixti, bof_idx, extern_sheets, supbooks) {
        return Some(Err(()));
    }
    Some(Ok((ws_idx, (r1, c1, r2, c2))))
}

#[derive(Clone, Debug, PartialEq)]
enum DecodedOper {
    Unused,
    Blank,
    NonBlank,
    Number(CmpOp, f64),
    Cmp {
        op: CmpOp,
        val: String,
        is_str: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct ParsedAutoFilterRec {
    i_entry: u16,
    is_or: bool,
    simple: [bool; 2],
    top_filter: Option<TopFilter>,
    oper1: DecodedOper,
    oper2: DecodedOper,
}

fn decode_trailing_str(body: &[u8], pos: &mut usize, cch: usize) -> Option<String> {
    if cch == 0 {
        return Some(String::new());
    }
    let flags = *body.get(*pos)?;
    if (flags & !1) != 0 {
        return None;
    }
    *pos += 1;
    let wide = (flags & 1) != 0;
    if wide {
        let byte_len = cch.checked_mul(2)?;
        let slice = body.get(*pos..*pos + byte_len)?;
        *pos += byte_len;
        let units: Vec<u16> = slice
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units))
    } else {
        let slice = body.get(*pos..*pos + cch)?;
        *pos += cch;
        Some(slice.iter().map(|&b| b as char).collect())
    }
}

fn decode_doper(doper: &[u8], body: &[u8], str_pos: &mut usize) -> Option<DecodedOper> {
    if doper.len() != 10 {
        return None;
    }
    let vt = doper[0];
    let sgn = doper[1];
    match vt {
        DOPER_UNUSED => Some(DecodedOper::Unused),
        DOPER_RK => {
            let op = sgn_to_op(sgn)?;
            let rk = u32le(doper, 2)?;
            let v = decode_rk(rk);
            if !v.is_finite() {
                return None;
            }
            Some(DecodedOper::Number(op, v))
        }
        DOPER_IEEE => {
            let op = sgn_to_op(sgn)?;
            let bytes: [u8; 8] = doper[2..10].try_into().ok()?;
            let v = f64::from_le_bytes(bytes);
            if !v.is_finite() {
                return None;
            }
            Some(DecodedOper::Number(op, v))
        }
        DOPER_STR => {
            let op = sgn_to_op(sgn)?;
            let cch = usize::from(doper[6]);
            let s = decode_trailing_str(body, str_pos, cch)?;
            Some(DecodedOper::Cmp {
                op,
                val: s,
                is_str: true,
            })
        }
        DOPER_BOOLERR => {
            let op = sgn_to_op(sgn)?;
            let val_byte = doper[2];
            let f_err = doper[3];
            let text = match f_err {
                0 => match val_byte {
                    0 => "FALSE".to_owned(),
                    1 => "TRUE".to_owned(),
                    _ => return None,
                },
                1 => biff_error_text(val_byte)?.to_owned(),
                _ => return None,
            };
            Some(DecodedOper::Cmp {
                op,
                val: text,
                is_str: false,
            })
        }
        DOPER_BLANK => {
            if sgn != 0 && sgn != 2 {
                return None;
            }
            Some(DecodedOper::Blank)
        }
        DOPER_NONBLANK => {
            if sgn != 0 && sgn != 5 {
                return None;
            }
            Some(DecodedOper::NonBlank)
        }
        _ => None,
    }
}

fn parse_autofilter_record(body: &[u8]) -> Option<ParsedAutoFilterRec> {
    if body.len() < 24 {
        return None;
    }
    let i_entry = u16le(body, 0)?;
    let grbit = u16le(body, 2)?;
    let w_join = grbit & 0x0003;
    if w_join > 1 {
        return None;
    }
    let is_or = w_join == 1;
    let f_top_n = (grbit & 0x0010) != 0;
    let f_top = (grbit & 0x0020) != 0;
    let f_percent = (grbit & 0x0040) != 0;
    let w_top_n = (grbit >> 7) & 0x01FF;

    let mut str_pos = 24usize;
    let oper1 = decode_doper(&body[4..14], body, &mut str_pos)?;
    let oper2 = decode_doper(&body[14..24], body, &mut str_pos)?;
    if str_pos != body.len() {
        return None;
    }

    let top_filter = if f_top_n {
        if w_top_n == 0 || w_top_n > 500 || (f_percent && w_top_n > 100) {
            return None;
        }
        Some(TopFilter {
            top: f_top,
            count: u32::from(w_top_n),
            percent: f_percent,
        })
    } else {
        None
    };

    Some(ParsedAutoFilterRec {
        i_entry,
        is_or,
        simple: [grbit & 4 != 0, grbit & 8 != 0],
        top_filter,
        oper1,
        oper2,
    })
}

/// Fast single-record predicate for `office_compat::preflight_biff`.
///
/// - `FILTERMODE (0x009B)`: modeled iff body is empty (0 bytes).
/// - `AUTOFILTERINFO (0x009D)`: modeled iff body is 2 bytes with `cEntries > 0`.
/// - `AUTOFILTER (0x009E)`: modeled iff binary structure and operators decode cleanly.
/// - `AUTOFILTER12 (0x087E)`: modeled iff it is a list of ticked values and dates.
pub(crate) fn is_modeled_filter_record(tag: u16, body: &[u8]) -> bool {
    match tag {
        FILTERMODE => body.is_empty(),
        AUTOFILTERINFO => body.len() == 2 && u16le(body, 0).is_some_and(|n| n > 0),
        AUTOFILTER => parse_autofilter_record(body).is_some(),
        AUTOFILTER12 => parse_autofilter12(body).is_some(),
        _ => false,
    }
}

/// The ticked values and dates of one column, read from `AUTOFILTER12` and the records behind it.
struct TickedColumn {
    i_entry: u16,
    values_left: u32,
    dates_left: u32,
    values: HashSet<String>,
    dates: Vec<DateGroupItem>,
}

fn parse_autofilter12(body: &[u8]) -> Option<TickedColumn> {
    if body.len() != 60 || u16le(body, 0)? != AUTOFILTER12 {
        return None;
    }
    let (hide_arrow, ft, cft) = (u32le(body, 14)?, u32le(body, 18)?, u32le(body, 22)?);
    let (values, dates) = (u32le(body, 26)?, u32le(body, 30)?);
    let (flags, list) = (u16le(body, 34)?, u32le(body, 40)?);
    if hide_arrow != 0
        || (ft, cft) != (0, 0)
        || flags != AF12_WORKSHEET
        || list != u32::MAX
        || (values, dates) == (0, 0)
        || values as usize > MAX_TICKED
        || dates as usize > MAX_TICKED
    {
        return None;
    }
    Some(TickedColumn {
        i_entry: u16le(body, 12)?,
        values_left: values,
        dates_left: dates,
        values: HashSet::new(),
        dates: Vec::new(),
    })
}

impl TickedColumn {
    fn done(&self) -> bool {
        (self.values_left, self.dates_left) == (0, 0)
    }

    /// Reads one `ContinueFrt12`: all values come before the dates.
    fn read(&mut self, body: &[u8]) -> Option<()> {
        let data = body.get(FRT_HEADER..)?;
        if self.values_left > 0 {
            self.values_left -= 1;
            let (oper, sgn) = (*data.first()?, *data.get(1)?);
            let value = match oper {
                DOPER_BLANK if data.len() == 10 => String::new(),
                DOPER_STR if sgn == 2 => {
                    let mut pos = 10;
                    let text = decode_trailing_str(data, &mut pos, usize::from(*data.get(2)?))?;
                    (pos == data.len()).then_some(text)?
                }
                DOPER_BOOLERR if sgn == 2 && data.len() == 10 => {
                    let mut pos = 10;
                    match decode_doper(data, data, &mut pos)? {
                        DecodedOper::Cmp { val, .. } => val,
                        _ => return None,
                    }
                }
                _ => return None,
            };
            self.values.insert(value);
            return Some(());
        }
        self.dates_left = self.dates_left.checked_sub(1)?;
        if data.len() != 24 {
            return None;
        }
        let (year, month, day) = (u16le(data, 0)?, u32::from(u16le(data, 2)?), u32le(data, 4)?);
        let level = u32le(data, 20)?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) || level > 2 {
            return None;
        }
        self.dates.push(DateGroupItem {
            year: i32::from(year),
            month: (level >= 1).then_some(month),
            day: (level == 2).then_some(day),
            clock: Default::default(),
        });
        Some(())
    }

    fn apply(self, filter: &mut Filter, abs_col: u32) -> bool {
        if filter.top_filters.contains_key(&abs_col)
            || filter.allows.contains_key(&abs_col)
            || filter.criteria.contains_key(&abs_col)
            || filter.date_groups.contains_key(&abs_col)
        {
            return false;
        }
        if !self.values.is_empty() {
            filter.allows.insert(abs_col, self.values);
        }
        if !self.dates.is_empty() {
            filter.date_groups.insert(abs_col, self.dates);
        }
        true
    }
}

fn date_group_ok(date: &DateGroupItem) -> bool {
    date.clock.is_unspecified()
        && (1900..=9999).contains(&date.year)
        && date.month.is_none_or(|m| (1..=12).contains(&m))
        && date.day.is_none_or(|d| date.month.is_some() && (1..=31).contains(&d))
}

/// Whether the column needs `AUTOFILTER12`: the older record holds two values at most.
fn needs_autofilter12(filter: &Filter, col: u32) -> bool {
    filter.date_groups.get(&col).is_some_and(|dates| !dates.is_empty())
        || filter.allows.get(&col).is_some_and(|set| set.len() > 2 || set.iter().any(|v| pattern_has_wildcard(v)))
}

/// True iff an `AUTOFILTER12` column is within Excel's `MAX_TICKED` (10,000) limits and carries
/// only valid date groups so the emitted record is accepted by Excel and `parse_autofilter12`.
fn autofilter12_within_limits(filter: &Filter, col: u32) -> bool {
    let val_count = filter.allows.get(&col).map_or(0, HashSet::len);
    let date_count = filter.date_groups.get(&col).map_or(0, Vec::len);
    let dates_ok = filter
        .date_groups
        .get(&col)
        .is_none_or(|dates| dates.iter().all(date_group_ok));
    (val_count > 0 || date_count > 0)
        && val_count <= MAX_TICKED
        && date_count <= MAX_TICKED
        && dates_ok
}

fn emit_autofilter12(filter: &Filter, col: u32, emit: &mut dyn FnMut(u16, &[u8])) {
    if !autofilter12_within_limits(filter, col) {
        return;
    }
    let (r1, c1, r2, c2) = filter.range;
    let header = |tag: u16| {
        let mut out = Vec::with_capacity(60);
        for word in [tag, 1, r1 as u16, r2 as u16, c1 as u16, c2 as u16] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    };
    let mut values: Vec<&str> = filter.allows.get(&col).into_iter().flatten().map(String::as_str).collect();
    // Excel lists the blank last.
    values.sort_unstable_by_key(|v| (v.is_empty(), *v));
    let dates = filter.date_groups.get(&col).map_or(&[][..], Vec::as_slice);

    // Older programs see a column with a filter but without a condition.
    let entry = (col - c1) as u16;
    let mut old = [0u8; 24];
    old[..2].copy_from_slice(&entry.to_le_bytes());
    old[2] = 1;
    old[5] = 2;
    emit(AUTOFILTER, &old);

    let mut body = header(AUTOFILTER12);
    body.extend_from_slice(&entry.to_le_bytes());
    for number in [0, 0, 0, values.len() as u32, dates.len() as u32] {
        body.extend_from_slice(&number.to_le_bytes());
    }
    body.extend_from_slice(&AF12_WORKSHEET.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&u32::MAX.to_le_bytes());
    body.resize(60, 0);
    emit(AUTOFILTER12, &body);

    for value in values {
        let mut body = header(CONTINUEFRT12);
        let at = body.len();
        body.extend_from_slice(&[0; 10]);
        body[at + 1] = 2;
        if value.is_empty() {
            body[at] = DOPER_BLANK;
        } else {
            body[at] = DOPER_STR;
            body[at + 2] = encode_unicode_no_cch(value, &mut body);
            body[at + 3] = 1;
        }
        emit(CONTINUEFRT12, &body);
    }
    for date in dates {
        let mut body = header(CONTINUEFRT12);
        body.extend_from_slice(&(date.year as u16).to_le_bytes());
        body.extend_from_slice(&(date.month.unwrap_or(1) as u16).to_le_bytes());
        body.extend_from_slice(&date.day.unwrap_or(1).to_le_bytes());
        body.extend_from_slice(&[0; 12]);
        let level = u32::from(date.month.is_some()) + u32::from(date.day.is_some());
        body.extend_from_slice(&level.to_le_bytes());
        emit(CONTINUEFRT12, &body);
    }
}

fn long_integer_text(val: &str) -> bool {
    let text = val.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    digits.len() > 15 && digits.bytes().all(|b| b.is_ascii_digit())
}

fn oper_to_parts(oper: DecodedOper, simple: bool) -> Option<(CmpOp, String, Option<String>)> {
    match oper {
        DecodedOper::Unused => None,
        DecodedOper::Blank => Some((CmpOp::Eq, String::new(), Some(String::new()))),
        DecodedOper::NonBlank => Some((CmpOp::Ne, String::new(), None)),
        // A numeric comparison also matches numeric text such as "01". A
        // checkbox key tests the display string, so it cannot stand in for Eq.
        DecodedOper::Number(op, n) => Some((op, crate::sort_filter::filter_number_text(op, n), None)),
        DecodedOper::Cmp { op, val, is_str } => {
            // A non-simple string Eq may be a custom text comparison,
            // unlike a checkbox key based on the formatted display.
            if op == CmpOp::Eq && (!is_str || (simple && !pattern_has_wildcard(&val)))
            {
                Some((CmpOp::Eq, val.clone(), Some(val)))
            } else {
                let (norm_op, norm_val) = normalize_wildcard_op(op, val, is_str);
                Some((norm_op, norm_val, None))
            }
        }
    }
}

fn apply_parsed_record(filter: &mut Filter, abs_col: u32, rec: ParsedAutoFilterRec) -> bool {
    if let Some(tf) = rec.top_filter {
        if filter.top_filters.contains_key(&abs_col)
            || filter.allows.contains_key(&abs_col)
            || filter.criteria.contains_key(&abs_col)
        {
            return false;
        }
        filter.top_filters.insert(abs_col, tf);
        return true;
    }

    let p1 = oper_to_parts(rec.oper1, rec.simple[0]);
    let p2 = oper_to_parts(rec.oper2, rec.simple[1]);
    match (p1, p2) {
        (None, None) => true, // Empty/inactive column record
        (Some(a), None) | (None, Some(a)) => {
            if filter.top_filters.contains_key(&abs_col)
                || filter.allows.contains_key(&abs_col)
                || filter.criteria.contains_key(&abs_col)
            {
                return false;
            }
            let (op, val, simple_eq) = a;
            if let Some(exact) = simple_eq {
                filter
                    .allows
                    .insert(abs_col, HashSet::from([exact]));
            } else {
                filter.criteria.insert(abs_col, Criterion::new(op, val));
            }
            true
        }
        (Some(a), Some(b)) => {
            if filter.top_filters.contains_key(&abs_col)
                || filter.allows.contains_key(&abs_col)
                || filter.criteria.contains_key(&abs_col)
            {
                return false;
            }
            let (op1, val1, simple1) = a;
            let (op2, val2, simple2) = b;
            // Two exact equality / blank values joined by OR -> checkbox `allows` set!
            if rec.is_or
                && let (Some(v1), Some(v2)) = (simple1, simple2)
            {
                let mut set = HashSet::with_capacity(2);
                set.insert(v1);
                set.insert(v2);
                filter.allows.insert(abs_col, set);
                return true;
            }
            let criterion = Criterion::from_custom_pair(op1, val1, !rec.is_or, op2, val2);
            filter.criteria.insert(abs_col, criterion);
            true
        }
    }
}

/// Decode all AutoFilter records (`FILTERMODE`, `AUTOFILTERINFO`, `AUTOFILTER`, `AUTOFILTER12`)
/// from a single worksheet BIFF8 substream (`sheet_stream` starting at sheet `BOF` through `EOF`).
///
/// Returns `(Option<Filter>, all_modeled)`:
/// - `all_modeled == false` whenever an unmodeled `AUTOFILTER12`, malformed records, mismatched column counts,
///   or an orphaned `_FilterDatabase` (e.g. Advanced Filter without `AUTOFILTERINFO`) is seen.
pub(crate) fn decode_sheet_autofilter(
    sheet_stream: &[u8],
    filter_db_range: Option<(u32, u32, u32, u32)>,
) -> (Option<Filter>, bool) {
    let mut pos = 0usize;
    let mut bof_depth = 0u32;
    let mut saw_filter_mode = false;
    let mut af_info_cols: Option<u16> = None;
    let mut parsed_recs: Vec<ParsedAutoFilterRec> = Vec::new();
    let mut ticked: Vec<TickedColumn> = Vec::new();
    let mut all_modeled = true;

    while pos + 4 <= sheet_stream.len() {
        let tag = u16::from_le_bytes([sheet_stream[pos], sheet_stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([
            sheet_stream[pos + 2],
            sheet_stream[pos + 3],
        ]));
        let body_start = pos + 4;
        let Some(body_end) = body_start.checked_add(len) else {
            break;
        };
        let Some(body) = sheet_stream.get(body_start..body_end) else {
            break;
        };
        pos = body_end;

        if tag == BOF {
            bof_depth += 1;
            continue;
        }
        if tag == EOF {
            if bof_depth <= 1 {
                break;
            }
            bof_depth -= 1;
            continue;
        }
        if bof_depth != 1 {
            continue;
        }
        if let Some(column) = ticked.last_mut().filter(|column| !column.done()) {
            if tag == CONTINUEFRT12 && column.read(body).is_some() {
                continue;
            }
            all_modeled = false;
            column.values_left = 0;
            column.dates_left = 0;
        }

        match tag {
            FILTERMODE => {
                saw_filter_mode = true;
                if !body.is_empty() {
                    all_modeled = false;
                }
            }
            AUTOFILTERINFO => {
                if body.len() == 2 {
                    let c_entries = u16::from_le_bytes([body[0], body[1]]);
                    if c_entries == 0 || af_info_cols.replace(c_entries).is_some() {
                        all_modeled = false;
                    }
                } else {
                    all_modeled = false;
                }
            }
            AUTOFILTER => {
                if let Some(rec) = parse_autofilter_record(body) {
                    parsed_recs.push(rec);
                } else {
                    all_modeled = false;
                }
            }
            AUTOFILTER12 => match parse_autofilter12(body) {
                Some(column) => ticked.push(column),
                None => all_modeled = false,
            },
            _ => {}
        }
    }

    let saw_any_sheet_rec = saw_filter_mode || af_info_cols.is_some() || !parsed_recs.is_empty();
    let Some((r1, c1, r2, c2)) = filter_db_range else {
        // Sheet had AutoFilter records without a valid `_FilterDatabase` name!
        if saw_any_sheet_rec {
            return (None, false);
        }
        return (None, all_modeled);
    };

    if !saw_any_sheet_rec {
        // `_FilterDatabase` without `AUTOFILTERINFO` (e.g. Advanced Filter): don't silently drop.
        return (None, false);
    }

    let width = c2.saturating_sub(c1).saturating_add(1);
    match af_info_cols {
        Some(c_entries) if u32::from(c_entries) == width => {}
        _ => all_modeled = false,
    }

    let mut filter = Filter::new(r1, c1, r2, c2);
    for rec in parsed_recs {
        let col_offset = u32::from(rec.i_entry);
        let Some(abs_col) = c1.checked_add(col_offset) else {
            all_modeled = false;
            continue;
        };
        if abs_col > c2 || !apply_parsed_record(&mut filter, abs_col, rec) {
            all_modeled = false;
        }
    }
    for column in ticked {
        let abs_col = c1 + u32::from(column.i_entry);
        if !column.done() || abs_col > c2 || !column.apply(&mut filter, abs_col) {
            all_modeled = false;
        }
    }

    (Some(filter), all_modeled)
}

fn encoded_custom_len_ok(op: CmpOp, val: &str) -> bool {
    match op {
        CmpOp::Contains | CmpOp::NotContains => val.encode_utf16().count() + 2 <= 255,
        CmpOp::Begins | CmpOp::Ends => val.encode_utf16().count() + 1 <= 255,
        CmpOp::Between => false, // Handled at Criterion level
        CmpOp::Eq | CmpOp::Ne | CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le => {
            if let Ok(n) = val.trim().parse::<f64>()
                && n.is_finite()
                && !matches!(op, CmpOp::Eq | CmpOp::Ne)
            {
                return true;
            }
            val.encode_utf16().count() <= 255
        }
    }
}

/// True iff this sheet's AutoFilter (if any) can be represented losslessly in BIFF8.
pub(crate) fn can_write_sheet(sheet: &Sheet) -> bool {
    let Some(f) = &sheet.filter else {
        return true;
    };
    let (r1, c1, r2, c2) = f.range;
    if r1 > r2 || c1 > c2 || r2 > BIFF8_MAX_ROW || c2 > BIFF8_MAX_COL {
        return false;
    }
    if !f.color_filters.is_empty()
        || !f.multi_color_filters.is_empty()
        || !f.dynamic_filters.is_empty()
    {
        return false;
    }

    let mut seen_cols: HashSet<u32> = HashSet::new();

    for (&col, set) in f.allows.iter() {
        if col < c1 || col > c2 || !seen_cols.insert(col) {
            return false;
        }
        if set.is_empty() || set.len() > MAX_TICKED || set.iter().any(|v| v.encode_utf16().count() > 255) {
            return false;
        }
    }
    for (&col, dates) in &f.date_groups {
        // Values and dates ticked in the same column belong together.
        seen_cols.insert(col);
        if col < c1 || col > c2 || dates.is_empty() || dates.len() > MAX_TICKED || !dates.iter().all(date_group_ok) {
            return false;
        }
    }

    for (&col, crit) in &f.criteria {
        if col < c1 || col > c2 || !seen_cols.insert(col) {
            return false;
        }
        if crit.op == CmpOp::Between {
            if crit.second.is_some() {
                return false;
            }
            let Some(hi) = crit.val2.as_deref() else {
                return false;
            };
            if !encoded_custom_len_ok(CmpOp::Ge, &crit.val)
                || !encoded_custom_len_ok(CmpOp::Le, hi)
            {
                return false;
            }
        } else {
            if !encoded_custom_len_ok(crit.op, &crit.val) {
                return false;
            }
            if let Some((_, op2, val2)) = &crit.second {
                if *op2 == CmpOp::Between || !encoded_custom_len_ok(*op2, val2) {
                    return false;
                }
            }
        }
    }

    for (&col, tf) in &f.top_filters {
        if col < c1 || col > c2 || !seen_cols.insert(col) {
            return false;
        }
        if tf.count == 0 || tf.count > TopFilter::max_count(tf.percent) {
            return false;
        }
    }

    true
}

/// True iff every worksheet's AutoFilter in `wb` can be written losslessly to BIFF8.
pub(crate) fn can_write(wb: &Workbook) -> bool {
    wb.sheets.iter().all(can_write_sheet)
}

/// Emit built-in `_FilterDatabase (0x0D)` `NAME (0x0018)` record bodies for every sheet with
/// a BIFF8-compatible `sheet.filter`. Registers required self-workbook entries into `externs`.
///
/// IMPORTANT: Caller MUST emit these built-in `NAME` records AFTER user-defined and `_xlfn.*`
/// `NAME` records so 1-based `PtgName` indices in formulas stay unchanged.
pub(crate) fn encode_filter_database_names(wb: &Workbook, externs: &mut Externs) -> Vec<Vec<u8>> {
    let mut records = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        let Some(f) = &sheet.filter else {
            continue;
        };
        let (r1, c1, r2, c2) = f.range;
        if r1 > r2 || c1 > c2 || r2 > BIFF8_MAX_ROW || c2 > BIFF8_MAX_COL {
            continue;
        }
        let ixti = externs.add(0, si as u16, si as u16);
        let rgce = encode_area3d_ptg(ixti, r1 as u16, r2 as u16, c1 as u16, c2 as u16);
        records.push(encode_builtin_name_body(
            0x0021, // fHidden | fBuiltin
            (si + 1) as u16,
            BUILTIN_FILTER_DATABASE,
            &rgce,
        ));
    }
    records
}

fn encode_unicode_no_cch(s: &str, out: &mut Vec<u8>) -> u8 {
    let mut units = Vec::new();
    let mut buf = [0u16; 2];
    for ch in s.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if units.len() + encoded.len() > 255 {
            break;
        }
        units.extend_from_slice(encoded);
    }
    if units.is_empty() {
        return 0;
    }
    let wide = units.iter().any(|&u| u > 0xFF);
    if wide {
        out.push(1);
        for u in &units {
            out.extend_from_slice(&u.to_le_bytes());
        }
    } else {
        out.push(0);
        for &u in &units {
            out.push(u as u8);
        }
    }
    units.len() as u8
}

#[derive(Clone, Copy, Default)]
struct ColValueHints {
    has_text: bool,
    has_number: bool,
    has_bool: bool,
    has_err: bool,
}

fn inspect_col_hints(sheet: &Sheet, r1: u32, r2: u32, col: u32) -> ColValueHints {
    let mut h = ColValueHints::default();
    if r1 >= r2 {
        return h;
    }
    for (_, cell) in sheet.iter_rect_views((r1 + 1, col, r2, col)) {
        match cell.value().as_ref() {
            Value::Text(_) => h.has_text = true,
            Value::Bool(_) => h.has_bool = true,
            Value::Error(_) => h.has_err = true,
            Value::Number(_) => h.has_number = true,
            Value::Empty => {}
        }
    }
    h
}

fn compute_top_threshold(sheet: &Sheet, r1: u32, r2: u32, col: u32, tf: TopFilter) -> Option<f64> {
    if r1 >= r2 {
        return None;
    }
    let mut vals: Vec<f64> = Vec::new();
    for (_, cell) in sheet.iter_rect_views((r1 + 1, col, r2, col)) {
        if let Value::Number(n) = cell.value().as_ref()
            && n.is_finite()
        {
            vals.push(*n);
        }
    }
    if vals.is_empty() {
        return None;
    }
    let count = TopFilter::clamped_count(tf.percent, tf.count);
    let k = if tf.percent {
        ((vals.len() as f64) * (count as f64) / 100.0)
            .ceil()
            .max(1.0) as usize
    } else {
        count as usize
    }
    .min(vals.len());
    let idx = if tf.top { vals.len() - k } else { k - 1 };
    let (_, &mut thr, _) = vals.select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
    Some(thr)
}

#[derive(Clone, Copy)]
enum FilterOperand {
    Checkbox,
    Custom(CmpOp),
}

/// Encodes an AFDOper and appends any string constant. The second return
/// value is fSimple (MS-XLS §2.4.7), an optimization for non-pattern
/// strings, blank and nonblank tests.
fn encode_single_oper(
    operand: FilterOperand,
    val: &str,
    hints: ColValueHints,
    str_buf: &mut Vec<u8>,
) -> ([u8; 10], bool) {
    let op = match operand {
        FilterOperand::Checkbox => CmpOp::Eq,
        FilterOperand::Custom(op) => op,
    };
    let mut doper = [0u8; 10];
    match op {
        CmpOp::Contains => {
            // `sort_filter` evaluates `Contains`/`NotContains`/`Begins`/`Ends` with Excel
            // wildcard syntax (`*val*`, where `~*` matches literal `*`), so preserve escapes
            // verbatim rather than double-escaping `~`.
            let pat = format!("*{val}*");
            doper[0] = DOPER_STR;
            doper[1] = 2; // Eq
            doper[6] = encode_unicode_no_cch(&pat, str_buf);
            return (doper, false);
        }
        CmpOp::NotContains => {
            let pat = format!("*{val}*");
            doper[0] = DOPER_STR;
            doper[1] = 5; // Ne
            doper[6] = encode_unicode_no_cch(&pat, str_buf);
            return (doper, false);
        }
        CmpOp::Begins => {
            let pat = format!("{val}*");
            doper[0] = DOPER_STR;
            doper[1] = 2; // Eq
            doper[6] = encode_unicode_no_cch(&pat, str_buf);
            return (doper, false);
        }
        CmpOp::Ends => {
            let pat = format!("*{val}");
            doper[0] = DOPER_STR;
            doper[1] = 2; // Eq
            doper[6] = encode_unicode_no_cch(&pat, str_buf);
            return (doper, false);
        }
        CmpOp::Eq if val.is_empty() => {
            doper[0] = DOPER_BLANK;
            doper[1] = 0;
            return (doper, true);
        }
        CmpOp::Ne if val.is_empty() => {
            doper[0] = DOPER_NONBLANK;
            doper[1] = 0;
            return (doper, true);
        }
        _ => {}
    }

    let sgn = op_to_sgn(op).unwrap_or(2);

    // Keep long IDs in text columns as strings even when this particular
    // integer fits in an IEEE operand. Excel otherwise rounds adjacent IDs
    // together on reapply. A custom comparison is not a checkbox selection.
    let id_comparison = matches!(operand, FilterOperand::Custom(CmpOp::Eq | CmpOp::Ne))
        && long_integer_text(val);

    // The engine compares custom numeric operands by value (including
    // numeric text), but a selected checkbox represents its exact display key.
    if matches!(operand, FilterOperand::Custom(_))
        && !(id_comparison && hints.has_text && !hints.has_number)
        && let Some(n) = crate::sort_filter::filter_operand_number(op, val)
        && n.is_finite()
    {
        doper[0] = DOPER_IEEE;
        doper[1] = sgn;
        doper[2..10].copy_from_slice(&n.to_le_bytes());
        return (doper, false);
    }

    // Exact Eq/Ne on Bool / Error when the column holds them (not text).
    if matches!(op, CmpOp::Eq | CmpOp::Ne) && !pattern_has_wildcard(val) {
        if hints.has_bool && !hints.has_text && (val == "TRUE" || val == "FALSE") {
            doper[0] = DOPER_BOOLERR;
            doper[1] = sgn;
            doper[2] = u8::from(val == "TRUE");
            doper[3] = 0;
            return (doper, false);
        }
        if hints.has_err
            && !hints.has_text
            && let Some(code) = biff_error_code(val)
        {
            doper[0] = DOPER_BOOLERR;
            doper[1] = sgn;
            doper[2] = code;
            doper[3] = 1;
            return (doper, false);
        }
    }

    doper[0] = DOPER_STR;
    doper[1] = sgn;
    doper[6] = encode_unicode_no_cch(val, str_buf);
    let simple = matches!(operand, FilterOperand::Checkbox) && !pattern_has_wildcard(val);
    (doper, simple)
}

/// Emit worksheet AutoFilter records (`FILTERMODE`, `AUTOFILTERINFO`, and `AUTOFILTER*`)
/// into `emit(record_id, body)`.
///
/// Placement in worksheet stream: after page setup (`SETUP`) and before `DIMENSIONS`.
pub(crate) fn encode_sheet_autofilter(
    sheet: &Sheet,
    emit: &mut dyn FnMut(u16, &[u8]),
) {
    use FilterOperand::{Checkbox, Custom};

    let Some(f) = &sheet.filter else {
        return;
    };
    let (r1, c1, r2, c2) = f.range;
    if r1 > r2 || c1 > c2 || r2 > BIFF8_MAX_ROW || c2 > BIFF8_MAX_COL {
        return;
    }

    let mut active_cols: BTreeSet<u32> = BTreeSet::new();
    for (&col, set) in f.allows.iter() {
        if col >= c1
            && col <= c2
            && !set.is_empty()
            && (!needs_autofilter12(f, col) || autofilter12_within_limits(f, col))
        {
            active_cols.insert(col);
        }
    }
    for (&col, dates) in &f.date_groups {
        if col >= c1 && col <= c2 && !dates.is_empty() && autofilter12_within_limits(f, col) {
            active_cols.insert(col);
        }
    }
    for &col in f.criteria.keys() {
        if col >= c1 && col <= c2 {
            active_cols.insert(col);
        }
    }
    for (&col, tf) in &f.top_filters {
        if col >= c1 && col <= c2 && tf.count >= 1 && tf.count <= 500 {
            active_cols.insert(col);
        }
    }

    if !active_cols.is_empty() {
        emit(FILTERMODE, &[]);
    }
    let c_entries = (c2 - c1 + 1) as u16;
    emit(AUTOFILTERINFO, &c_entries.to_le_bytes());

    for col in active_cols {
        if needs_autofilter12(f, col) {
            emit_autofilter12(f, col, emit);
            continue;
        }
        let i_entry = (col - c1) as u16;
        let mut body = Vec::with_capacity(48);
        body.extend_from_slice(&i_entry.to_le_bytes());

        if let Some(&tf) = f.top_filters.get(&col) {
            let count = TopFilter::clamped_count(tf.percent, tf.count) as u16;
            let mut grbit = 0x0010u16 | (count << 7);
            if tf.top {
                grbit |= 0x0020;
            }
            if tf.percent {
                grbit |= 0x0040;
            }
            let mut doper1 = [0u8; 10];
            if let Some(thr) = compute_top_threshold(sheet, r1, r2, col, tf) {
                doper1[0] = DOPER_IEEE;
                doper1[1] = if tf.top { 6 } else { 3 }; // >= for Top, <= for Bottom
                doper1[2..10].copy_from_slice(&thr.to_le_bytes());
            }
            let doper2 = [0u8; 10];
            body.extend_from_slice(&grbit.to_le_bytes());
            body.extend_from_slice(&doper1);
            body.extend_from_slice(&doper2);
            emit(AUTOFILTER, &body);
            continue;
        }

        let hints = inspect_col_hints(sheet, r1, r2, col);
        let mut str_buf = Vec::new();
        let mut grbit = 0u16;
        let doper1;
        let doper2;

        if let Some(crit) = f.criteria.get(&col) {
            if crit.op == CmpOp::Between {
                let (lo, hi) = crit.ordered_between_bounds();
                let (d1, s1) = encode_single_oper(Custom(CmpOp::Ge), lo, hints, &mut str_buf);
                let (d2, s2) = encode_single_oper(Custom(CmpOp::Le), hi, hints, &mut str_buf);
                doper1 = d1;
                doper2 = d2;
                grbit |= (u16::from(s1) << 2) | (u16::from(s2) << 3);
                // wJoin = 0 (AND)
            } else {
                let (d1, s1) = encode_single_oper(Custom(crit.op), &crit.val, hints, &mut str_buf);
                doper1 = d1;
                if s1 {
                    grbit |= 0x0004;
                }
                if let Some((is_and, op2, val2)) = &crit.second {
                    let (d2, s2) = encode_single_oper(Custom(*op2), val2, hints, &mut str_buf);
                    doper2 = d2;
                    if !*is_and {
                        grbit |= 0x0001; // OR
                    }
                    if s2 {
                        grbit |= 0x0008;
                    }
                } else {
                    doper2 = [0u8; 10];
                }
            }
        } else if let Some(set) = f.allows.get(&col) {
            let mut vals: Vec<&String> = set.iter().collect();
            vals.sort();
            match vals.as_slice() {
                [v1] => {
                    let (d1, s1) = encode_single_oper(Checkbox, v1, hints, &mut str_buf);
                    doper1 = d1;
                    doper2 = [0u8; 10];
                    if s1 {
                        grbit |= 0x0004;
                    }
                }
                [v1, v2] => {
                    let (d1, s1) = encode_single_oper(Checkbox, v1, hints, &mut str_buf);
                    let (d2, s2) = encode_single_oper(Checkbox, v2, hints, &mut str_buf);
                    doper1 = d1;
                    doper2 = d2;
                    grbit |= 0x0001; // OR
                    if s1 {
                        grbit |= 0x0004;
                    }
                    if s2 {
                        grbit |= 0x0008;
                    }
                }
                _ => continue,
            }
        } else {
            continue;
        }

        body.extend_from_slice(&grbit.to_le_bytes());
        body.extend_from_slice(&doper1);
        body.extend_from_slice(&doper2);
        body.extend_from_slice(&str_buf);
        emit(AUTOFILTER, &body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Workbook};
    use crate::sort_filter::{ColorFilter, DateGroupItem, DynamicFilter};

    fn txt(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn wrap_sheet_records(recs: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        // Minimal BOF (0x0809, 16B)
        out.extend_from_slice(&BOF.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(&[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for (tag, body) in recs {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        }
        out.extend_from_slice(&EOF.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn roundtrip_allows_criteria_between_wildcards_blanks_and_top10() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("状态"));
        sh.set(0, 1, txt("金额"));
        sh.set(0, 2, txt("备注"));
        sh.set(0, 3, txt("区间"));
        sh.set(0, 4, txt("排名"));
        sh.set(0, 5, txt("空白测试"));
        for r in 1..=5u32 {
            sh.set(r, 1, num((r * 100) as f64));
            sh.set(r, 4, num((r * 10) as f64));
        }

        let mut f = Filter::new(0, 0, 5, 5);
        f.allows.insert(
            0,
            HashSet::from(["未对账".to_owned(), "异常".to_owned()]),
        );
        f.criteria.insert(1, Criterion::new(CmpOp::Ge, "200"));
        f.criteria.insert(2, Criterion::new(CmpOp::Contains, "发票"));
        f.criteria.insert(3, Criterion::between("10", "50"));
        f.top_filters.insert(
            4,
            TopFilter {
                top: true,
                count: 3,
                percent: false,
            },
        );
        f.allows.insert(5, HashSet::from([String::new()])); // blanks only
        sh.filter = Some(f.clone());

        assert!(can_write(&wb));

        let mut externs = Externs::default();
        let name_recs = encode_filter_database_names(&wb, &mut externs);
        assert_eq!(name_recs.len(), 1);
        assert!(is_modeled_filter_database_name(&name_recs[0]));

        let supbooks = vec![DecodedSupBook::SelfBook];
        let decoded_externs: Vec<DecodedExternSheet> = externs
            .entries
            .iter()
            .map(|&(supbook, f, l)| DecodedExternSheet {
                supbook,
                first_sheet: f as i16,
                last_sheet: l as i16,
            })
            .collect();
        let (ws_idx, range) =
            decode_filter_database_name(&name_recs[0], &decoded_externs, &supbooks, &[Some(0)])
                .unwrap()
                .unwrap();
        assert_eq!(ws_idx, 0);
        assert_eq!(range, (0, 0, 5, 5));

        let mut emitted = Vec::new();
        encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
            assert!(is_modeled_filter_record(tag, body), "record 0x{tag:04X} must be modeled");
            emitted.push((tag, body.to_vec()));
        });
        assert_eq!(emitted[0].0, FILTERMODE);
        assert_eq!(emitted[1].0, AUTOFILTERINFO);
        assert_eq!(emitted.len(), 2 + 6);

        let stream = wrap_sheet_records(&emitted);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some(range));
        assert!(all_modeled);
        let decoded = decoded.expect("filter should decode");
        assert_eq!(decoded.range, f.range);
        assert_eq!(decoded.allows.get(&0), f.allows.get(&0));
        assert_eq!(decoded.allows.get(&5), f.allows.get(&5));
        assert_eq!(decoded.criteria.get(&1), f.criteria.get(&1));
        assert_eq!(decoded.criteria.get(&2), f.criteria.get(&2));
        assert_eq!(decoded.criteria.get(&3), f.criteria.get(&3));
        assert_eq!(decoded.top_filters.get(&4), f.top_filters.get(&4));
    }

    #[test]
    fn decodes_wps_recon_attendance_exact_36b_autofilter_bytes() {
        // Exact 36-byte AUTOFILTER record verified on wps_recon_attendance.xls @34756:
        // iEntry=6, grbit=0x000D (wJoin=1 OR, fSimple1=1, fSimple2=1),
        // doper1=(vt=6 Str, op=2 '=', cch=3), doper2=(vt=6 Str, op=2 '=', cch=2),
        // str1 = flags=1 + UTF-16LE "未对账", str2 = flags=1 + UTF-16LE "异常"
        let mut af = Vec::new();
        af.extend_from_slice(&6u16.to_le_bytes());
        af.extend_from_slice(&0x000Du16.to_le_bytes());
        af.extend_from_slice(&[6, 2, 0, 0, 0, 0, 3, 0, 0, 0]);
        af.extend_from_slice(&[6, 2, 0, 0, 0, 0, 2, 0, 0, 0]);
        af.push(1);
        for u in "未对账".encode_utf16() {
            af.extend_from_slice(&u.to_le_bytes());
        }
        af.push(1);
        for u in "异常".encode_utf16() {
            af.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(af.len(), 36);
        assert!(is_modeled_filter_record(AUTOFILTER, &af));

        let stream = wrap_sheet_records(&[
            (FILTERMODE, vec![]),
            (AUTOFILTERINFO, 8u16.to_le_bytes().to_vec()),
            (AUTOFILTER, af),
        ]);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((3, 0, 21, 7)));
        assert!(all_modeled);
        let decoded = decoded.unwrap();
        assert_eq!(decoded.range, (3, 0, 21, 7));
        assert_eq!(
            decoded.allows.get(&6),
            Some(&HashSet::from(["未对账".to_owned(), "异常".to_owned()]))
        );
    }

    #[test]
    fn unmodeled_ooxml_and_autofilter12_are_honestly_flagged() {
        assert!(!is_modeled_filter_record(AUTOFILTER12, &[0x7E, 0x08, 0, 0]));

        // A value longer than a BIFF8 string -> cannot write losslessly
        let mut wb = Workbook::new_blank();
        let mut f = Filter::new(0, 0, 5, 2);
        f.allows.insert(0, HashSet::from(["A".into(), "B".into(), "长".repeat(256)]));
        wb.sheets[0].filter = Some(f);
        assert!(!can_write(&wb));

        // Color filter -> cannot write losslessly
        let mut f2 = Filter::new(0, 0, 5, 2);
        f2.color_filters.insert(0, ColorFilter::Fill(Some([255, 0, 0])));
        wb.sheets[0].filter = Some(f2);
        assert!(!can_write(&wb));

        // A day without a month -> cannot write losslessly
        let mut f3 = Filter::new(0, 0, 5, 2);
        f3.date_groups.insert(
            0,
            vec![DateGroupItem {
                year: 2026,
                month: None,
                day: Some(1),
                clock: Default::default(),
            }],
        );
        wb.sheets[0].filter = Some(f3);
        assert!(!can_write(&wb));

        // Dynamic filter -> cannot write losslessly
        let mut f4 = Filter::new(0, 0, 5, 2);
        f4.dynamic_filters.insert(0, DynamicFilter::AboveAverage);
        wb.sheets[0].filter = Some(f4);
        assert!(!can_write(&wb));

        // Simultaneous allows + criteria on same column -> cannot write losslessly
        let mut f5 = Filter::new(0, 0, 5, 2);
        f5.allows.insert(0, HashSet::from(["A".into()]));
        f5.criteria.insert(0, Criterion::new(CmpOp::Ne, "B"));
        wb.sheets[0].filter = Some(f5);
        assert!(!can_write(&wb));

        // AUTOFILTER12 in sheet stream flags all_modeled = false
        let stream = wrap_sheet_records(&[
            (AUTOFILTERINFO, 3u16.to_le_bytes().to_vec()),
            (AUTOFILTER12, vec![0x7E, 0x08, 0, 0, 0, 0]),
        ]);
        let (_, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 5, 2)));
        assert!(!all_modeled);
    }

    /// Bytes as Excel writes them for three ticked values, a blank and three ticked dates.
    #[test]
    fn ticked_values_and_dates_match_the_records_of_excel() {
        let mut wb = Workbook::new_blank();
        let mut f = Filter::new(0, 0, 30, 2);
        f.allows.insert(0, HashSet::from(["品1".into(), "a*b".into(), "".into()]));
        f.allows.insert(2, HashSet::from(["".into()]));
        f.date_groups.insert(
            2,
            vec![
                DateGroupItem {
                    year: 2026,
                    month: Some(3),
                    day: None,
                    clock: Default::default(),
                },
                DateGroupItem {
                    year: 2026,
                    month: Some(7),
                    day: Some(7),
                    clock: Default::default(),
                },
                DateGroupItem {
                    year: 2025,
                    month: None,
                    day: None,
                    clock: Default::default(),
                },
            ],
        );
        wb.sheets[0].filter = Some(f.clone());
        assert!(can_write(&wb));
        let mut records = Vec::new();
        encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| records.push((tag, body.to_vec())));
        let tags: Vec<u16> = records.iter().map(|r| r.0).collect();
        assert_eq!(
            tags,
            [0x9B, 0x9D, 0x9E, 0x87E, 0x87F, 0x87F, 0x87F, 0x9E, 0x87E, 0x87F, 0x87F, 0x87F, 0x87F]
        );
        let header = [1, 0, 0, 0, 0x1E, 0, 0, 0, 2, 0];
        let with = |tag: u8, rest: &[u8]| [&[tag, 8][..], &header, rest].concat();
        assert_eq!(records[3].1, with(0x7E, &[&[0; 14][..], &[3, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 255, 255, 255, 255], &[0; 16]].concat()));
        assert_eq!(records[5].1, with(0x7F, &[6, 2, 2, 1, 0, 0, 0, 0, 0, 0, 1, 0xC1, 0x54, 0x31, 0]));
        assert_eq!(records[6].1, with(0x7F, &[0x0C, 2, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(records[11].1, with(0x7F, &[0xEA, 7, 7, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0]));

        let stream = wrap_sheet_records(&records);
        assert_eq!(decode_sheet_autofilter(&stream, Some((0, 0, 30, 2))), (Some(f), true));
        // A list that breaks off is not taken for the whole filter.
        let stream = wrap_sheet_records(&records[..5]);
        assert!(!decode_sheet_autofilter(&stream, Some((0, 0, 30, 2))).1);
    }

    #[test]
    fn numeric_eq_uses_typed_operands_and_checkbox_keys_stay_literal() {
        let mut strings = Vec::new();
        let hints = ColValueHints { has_text: true, ..Default::default() };
        let (numeric, simple) = encode_single_oper(
            FilterOperand::Custom(CmpOp::Eq), "01", hints, &mut strings,
        );
        assert_eq!(numeric[0], DOPER_IEEE);
        assert!(!simple);
        assert!(strings.is_empty());
        let (checkbox, simple) = encode_single_oper(FilterOperand::Checkbox, "1", hints, &mut strings);
        assert_eq!(checkbox[0], DOPER_STR);
        assert!(simple);
        assert!(!strings.is_empty());
        for (value, has_number, expected) in [
            ("9007199254740992", false, DOPER_STR),
            ("9007199254740992", true, DOPER_IEEE),
            ("9007199254740993", true, DOPER_STR),
        ] {
            let hints = ColValueHints { has_number, ..hints };
            let (operand, simple) = encode_single_oper(
                FilterOperand::Custom(CmpOp::Eq), value, hints, &mut Vec::new(),
            );
            assert_eq!(operand[0], expected);
            assert!(!simple);
            let (checkbox, simple) = encode_single_oper(
                FilterOperand::Checkbox, value, hints, &mut Vec::new(),
            );
            assert_eq!(checkbox[0], DOPER_STR);
            assert!(simple);
        }

        // Excel may also encode an exact numeric comparison as an RK integer.
        let mut body = [0u8; 24];
        body[4] = DOPER_RK;
        body[5] = 2;
        body[6..10].copy_from_slice(&((1u32 << 2) | 2).to_le_bytes());
        let mut filter = Filter::new(0, 0, 3, 0);
        assert!(apply_parsed_record(&mut filter, 0, parse_autofilter_record(&body).unwrap()));
        assert!(filter.allows.is_empty());
        assert_eq!(filter.criteria[&0], Criterion::new(CmpOp::Eq, "1"));
    }

    #[test]
    fn rk_nonblank_and_compound_or_criteria_decode_cleanly() {
        // Test RK (100 -> (100 << 2) | 2 = 0x192) and NonBlank (0x0E)
        let rk_100 = ((100i32 << 2) as u32) | 2;
        let mut af1 = vec![0u8; 24];
        af1[0..2].copy_from_slice(&0u16.to_le_bytes()); // iEntry=0
        af1[2..4].copy_from_slice(&0x0001u16.to_le_bytes()); // wJoin=1 (OR)
        af1[4] = DOPER_RK;
        af1[5] = 4; // Gt
        af1[6..10].copy_from_slice(&rk_100.to_le_bytes());
        af1[14] = DOPER_NONBLANK;
        af1[15] = 0;

        let stream = wrap_sheet_records(&[
            (FILTERMODE, vec![]),
            (AUTOFILTERINFO, 2u16.to_le_bytes().to_vec()),
            (AUTOFILTER, af1),
        ]);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 10, 1)));
        assert!(all_modeled);
        let decoded = decoded.unwrap();
        assert_eq!(
            decoded.criteria.get(&0),
            Some(&Criterion::compound(CmpOp::Gt, "100", false, CmpOp::Ne, ""))
        );
    }

    #[test]
    fn literal_wildcard_patterns_preserve_escapes_across_encode_and_decode() {
        for (op, pat) in [
            (CmpOp::Eq, "*~**"),
            (CmpOp::Ne, "*~**"),
            (CmpOp::Eq, "*~?*"),
            (CmpOp::Eq, "*~~*"),
            (CmpOp::Eq, "~**"),
            (CmpOp::Eq, "*~*"),
            (CmpOp::Eq, "*a?b*"),
        ] {
            let mut wb = Workbook::new_blank();
            let mut f = Filter::new(0, 0, 5, 1);
            f.criteria.insert(0, Criterion::new(op, pat));
            wb.sheets[0].filter = Some(f);
            assert!(can_write(&wb), "pattern `{pat}` must be writable");

            let mut emitted = Vec::new();
            encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
                emitted.push((tag, body.to_vec()));
            });
            let stream = wrap_sheet_records(&emitted);
            let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 5, 1)));
            assert!(all_modeled);
            let decoded = decoded.unwrap();
            assert_eq!(
                decoded.criteria.get(&0),
                Some(&Criterion::new(op, pat)),
                "escaped wildcard `{pat}` must survive BIFF8 roundtrip verbatim"
            );
        }
    }

    #[test]
    fn inverted_ge_le_and_conditions_do_not_collapse_into_swapped_between() {
        for (crit, label) in [
            (
                Criterion::compound(CmpOp::Ge, "20", true, CmpOp::Le, "10"),
                "numeric Ge 20 AND Le 10",
            ),
            (
                Criterion::compound(CmpOp::Le, "10", true, CmpOp::Ge, "20"),
                "numeric Le 10 AND Ge 20",
            ),
            (
                Criterion::compound(CmpOp::Ge, "z", true, CmpOp::Le, "a"),
                "text Ge z AND Le a",
            ),
            (
                Criterion::compound(CmpOp::Ge, "10", true, CmpOp::Le, "abc"),
                "mixed Ge 10 AND Le abc",
            ),
        ] {
            let mut wb = Workbook::new_blank();
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, txt("Val"));
            sh.set(1, 0, num(5.0));
            sh.set(2, 0, num(15.0));
            sh.set(3, 0, num(25.0));
            let mut f = Filter::new(0, 0, 3, 0);
            f.criteria.insert(0, crit.clone());
            sh.filter = Some(f);

            let mut emitted = Vec::new();
            encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
                assert!(is_modeled_filter_record(tag, body));
                emitted.push((tag, body.to_vec()));
            });
            let stream = wrap_sheet_records(&emitted);
            let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 3, 0)));
            assert!(all_modeled, "{label} must decode cleanly");
            let decoded = decoded.unwrap();
            assert_eq!(
                decoded.criteria.get(&0),
                Some(&crit),
                "{label} must remain compound (never swapped into Between)"
            );
            if label.starts_with("numeric") {
                assert_eq!(
                    decoded.hidden_rows(&wb.sheets[0]),
                    HashSet::from([1, 2, 3]),
                    "{label} must reject all rows including 15"
                );
            }
        }

        // Valid ordered `Ge 10 AND Le 20` and `Le 20 AND Ge 10` still collapse into `Between(10, 20)`.
        for crit in [
            Criterion::compound(CmpOp::Ge, "10", true, CmpOp::Le, "20"),
            Criterion::compound(CmpOp::Le, "20", true, CmpOp::Ge, "10"),
        ] {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, txt("Val"));
            wb.sheets[0].set(1, 0, num(15.0));
            let mut f = Filter::new(0, 0, 1, 0);
            f.criteria.insert(0, crit);
            wb.sheets[0].filter = Some(f);
            let mut emitted = Vec::new();
            encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
                emitted.push((tag, body.to_vec()));
            });
            let stream = wrap_sheet_records(&emitted);
            let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 1, 0)));
            assert!(all_modeled);
            assert_eq!(
                decoded.unwrap().criteria.get(&0),
                Some(&Criterion::between("10", "20"))
            );
        }

        // Swapped `Criterion::between("50", "10")` (which means [10, 50]) writes ordered `Ge 10 AND Le 50`.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, txt("Val"));
        wb.sheets[0].set(1, 0, num(30.0));
        let mut f = Filter::new(0, 0, 1, 0);
        f.criteria.insert(0, Criterion::between("50", "10"));
        wb.sheets[0].filter = Some(f);
        let mut emitted = Vec::new();
        encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
            emitted.push((tag, body.to_vec()));
        });
        let stream = wrap_sheet_records(&emitted);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 1, 0)));
        assert!(all_modeled);
        let decoded = decoded.unwrap();
        assert_eq!(decoded.criteria.get(&0), Some(&Criterion::between("10", "50")));
        assert!(decoded.hidden_rows(&wb.sheets[0]).is_empty());

        // Numeric order 5..25 and lexicographic order "25".."5" disagree on mixed columns.
        let sh = &mut wb.sheets[0];
        sh.set(1, 0, num(15.0));
        sh.set(2, 0, txt("3x"));
        sh.set(3, 0, txt("3号"));
        let mut f = Filter::new(0, 0, 3, 0);
        f.criteria.insert(0, Criterion::compound(CmpOp::Ge, "5", true, CmpOp::Le, "25"));
        assert_eq!(f.hidden_rows(sh), HashSet::from([2, 3]));
        sh.filter = Some(f);
        let mut emitted = Vec::new();
        encode_sheet_autofilter(sh, &mut |tag, body| emitted.push((tag, body.to_vec())));
        let stream = wrap_sheet_records(&emitted);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 3, 0)));
        assert!(all_modeled);
        let decoded = decoded.unwrap();
        assert_eq!(decoded.criteria.get(&0), Some(&Criterion::between("5", "25")));
        assert_eq!(decoded.hidden_rows(sh), HashSet::from([2, 3]));
    }

    #[test]
    fn l4_autofilter_surrogate_safe_truncation_and_max_ticked_guard() {
        // 1) encode_unicode_no_cch must never split a surrogate pair at the 255 UTF-16 limit.
        let ascii_surrogate = format!("{}😀", "a".repeat(254));
        let mut out_ascii = Vec::new();
        let cch_ascii = encode_unicode_no_cch(&ascii_surrogate, &mut out_ascii);
        assert_eq!(cch_ascii, 254);
        assert_eq!(out_ascii[0], 0, "dropped emoji leaves pure compressed ASCII");
        assert_eq!(out_ascii.len(), 1 + 254);

        let cjk_surrogate = format!("{}😀", "中".repeat(254));
        let mut out_cjk = Vec::new();
        let cch_cjk = encode_unicode_no_cch(&cjk_surrogate, &mut out_cjk);
        assert_eq!(cch_cjk, 254);
        assert_eq!(out_cjk[0], 1);
        assert_eq!(out_cjk.len(), 1 + 254 * 2);
        let units_cjk: Vec<u16> = out_cjk[1..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(
            String::from_utf16(&units_cjk).expect("must be valid UTF-16 without orphan surrogate"),
            "中".repeat(254)
        );

        let exact_fit = format!("{}😀", "a".repeat(253));
        let mut out_fit = Vec::new();
        let cch_fit = encode_unicode_no_cch(&exact_fit, &mut out_fit);
        assert_eq!(cch_fit, 255);
        assert_eq!(out_fit[0], 1);
        let units_fit: Vec<u16> = out_fit[1..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units_fit).expect("valid surrogate pair"), exact_fit);

        // 2) Columns exceeding MAX_TICKED (10_000) must be skipped rather than emitting invalid AUTOFILTER12.
        let over_vals: HashSet<String> = (0..=MAX_TICKED).map(|i| format!("V{i}")).collect();
        assert_eq!(over_vals.len(), MAX_TICKED + 1);

        let mut wb = Workbook::new_blank();
        let mut f = Filter::new(0, 0, 5, 1);
        f.allows.insert(0, over_vals.clone());
        f.allows.insert(
            1,
            HashSet::from(["Alpha".into(), "Beta".into(), "Gamma".into()]),
        );
        wb.sheets[0].filter = Some(f.clone());
        assert!(!can_write_sheet(&wb.sheets[0]));

        // Direct emit_autofilter12 on the oversized column emits nothing.
        let mut direct_emitted = Vec::new();
        emit_autofilter12(&f, 0, &mut |tag, body| {
            direct_emitted.push((tag, body.to_vec()));
        });
        assert!(direct_emitted.is_empty(), "oversized AUTOFILTER12 column must emit zero records");

        // encode_sheet_autofilter skips col 0 cleanly and still emits col 1's valid AUTOFILTER12.
        let mut emitted = Vec::new();
        encode_sheet_autofilter(&wb.sheets[0], &mut |tag, body| {
            if tag != CONTINUEFRT12 {
                assert!(
                    is_modeled_filter_record(tag, body),
                    "emitted record 0x{tag:04X} must be valid and modeled"
                );
            }
            emitted.push((tag, body.to_vec()));
        });
        let stream = wrap_sheet_records(&emitted);
        let (decoded, all_modeled) = decode_sheet_autofilter(&stream, Some((0, 0, 5, 1)));
        assert!(all_modeled, "emitted AutoFilter stream must decode cleanly");
        let decoded = decoded.expect("filter present");
        assert!(!decoded.allows.contains_key(&0), "oversized col 0 must be omitted");
        assert_eq!(
            decoded.allows.get(&1),
            Some(&HashSet::from(["Alpha".into(), "Beta".into(), "Gamma".into()]))
        );

        // When the only filtered column exceeds MAX_TICKED, no FILTERMODE/AUTOFILTER/AUTOFILTER12 is emitted.
        let mut only_over = Workbook::new_blank();
        let mut f_only = Filter::new(0, 0, 5, 0);
        f_only.allows.insert(0, over_vals);
        only_over.sheets[0].filter = Some(f_only);
        let mut tags = Vec::new();
        encode_sheet_autofilter(&only_over.sheets[0], &mut |tag, _| tags.push(tag));
        assert_eq!(tags, vec![AUTOFILTERINFO]);
    }

    #[test]
    fn formatted_text_equal_and_checkbox_have_distinct_roundtrips() {
        use crate::sort_filter::{CmpOp, Criterion, Filter};
        let hints = ColValueHints {
            has_text: true,
            has_number: true,
            ..Default::default()
        };
        for label in ["50%", "0.50 USD", "abc"] {
            let mut keys = Vec::new();
            let (check, simple) =
                encode_single_oper(FilterOperand::Checkbox, label, hints, &mut keys);
            assert_eq!(check[0], DOPER_STR);
            assert!(simple);
            let mut custom = Vec::new();
            let (eq, simple) =
                encode_single_oper(FilterOperand::Custom(CmpOp::Eq), label, hints, &mut custom);
            assert_eq!(eq[0], DOPER_STR);
            assert!(!simple);
            for checked in [false, true] {
                let mut wb = crate::Workbook::new_blank();
                let mut filter = Filter::new(0, 0, 3, 0);
                if checked {
                    filter
                        .allows
                        .insert(0, [label.to_owned()].into_iter().collect());
                } else {
                    filter.criteria.insert(0, Criterion::new(CmpOp::Eq, label));
                }
                wb.sheets[0].filter = Some(filter.clone());
                let mut out = Vec::new();
                encode_sheet_autofilter(&wb.sheets[0], &mut |t, b| out.push((t, b.to_vec())));
                let stream = wrap_sheet_records(&out);
                let (decoded, supported) = decode_sheet_autofilter(&stream, Some(filter.range));
                assert!(supported);
                let decoded = decoded.unwrap();
                assert_eq!(decoded.allows.get(&0), filter.allows.get(&0));
                assert_eq!(decoded.criteria.get(&0), filter.criteria.get(&0));
            }
        }
    }
}
