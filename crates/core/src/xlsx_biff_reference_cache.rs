use crate::formula::{Node, RefExpr};
use crate::xlinks::{self, BookFilter, ExternalBook};
use crate::xls_formula::{self, DecodedSupBook};
use crate::{Value, Workbook};
use std::collections::HashSet;

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = bytes.split_at_checked(n)?;
    *bytes = tail;
    Some(head)
}

fn word(bytes: &mut &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(take(bytes, 2)?.try_into().ok()?))
}

fn record<'a>(bytes: &mut &'a [u8]) -> Option<(u16, &'a [u8])> {
    let kind = word(bytes)?;
    let len = usize::from(word(bytes)?);
    Some((kind, take(bytes, len)?))
}

// MS-XLS SerAr in a CRN. A split string in a CONTINUE record is outside this reader.
fn cached_value(bytes: &mut &[u8]) -> Option<Value> {
    let kind = take(bytes, 1)?[0];
    if kind == 2 {
        let count = usize::from(word(bytes)?);
        let text = match take(bytes, 1)?[0] {
            0 => take(bytes, count)?
                .iter()
                .copied()
                .map(char::from)
                .collect(),
            1 => {
                let units = take(bytes, count * 2)?
                    .chunks_exact(2)
                    .map(|p| u16::from_le_bytes([p[0], p[1]]));
                char::decode_utf16(units)
                    .collect::<Result<String, _>>()
                    .ok()?
            }
            _ => return None,
        };
        return Some(Value::Text(text.into()));
    }
    let body = take(bytes, 8)?;
    match kind {
        0 => Some(Value::Empty),
        1 => {
            let number = f64::from_le_bytes(body.try_into().ok()?);
            number.is_finite().then_some(Value::Number(number))
        }
        4 if body[0] <= 1 => Some(Value::Bool(body[0] != 0)),
        0x10 => crate::xls_read::err_kind_from_biff(body[0]).map(Value::Error),
        _ => None,
    }
}

fn cache_row(book: &mut ExternalBook, sheet: usize, mut body: &[u8]) -> Option<()> {
    let last = take(&mut body, 1)?[0];
    let first = take(&mut body, 1)?[0];
    let row = u32::from(word(&mut body)?);
    if first > last {
        return None;
    }
    for col in first..=last {
        let val = cached_value(&mut body)?;
        if book
            .cache
            .insert((sheet, row, u32::from(col)), val)
            .is_some()
        {
            return None;
        }
    }
    body.is_empty().then_some(())
}

fn read_books(mut bytes: &[u8]) -> Option<Vec<ExternalBook>> {
    let (bof, header) = record(&mut bytes)?;
    if bof != 0x0809 || !header.starts_with(&[0, 6, 5, 0]) {
        return None;
    }
    let mut books = Vec::<ExternalBook>::new();
    let mut filenames = HashSet::new();
    let mut cached_sheets = HashSet::new();
    let mut current = None;
    loop {
        let (kind, body) = record(&mut bytes)?;
        match kind {
            0x000a if body.is_empty() => return Some(books),
            0x0809 | 0x000a | 0x005a => return None, // Nested globals or orphan CRN.
            0x01ae => {
                current = None;
                if !xls_formula::is_preservable_supbook(body) {
                    continue;
                }
                let DecodedSupBook::External { file, sheets } = xls_formula::parse_supbook(body)
                else {
                    continue;
                };
                if file == " " {
                    continue;
                } // An unused supporting link.
                if file.trim() != file
                    || file.is_empty()
                    || file.parse::<usize>().is_ok()
                    || file.contains(['/', '\\', ':', '[', ']', '%'])
                    || file.chars().any(char::is_control)
                    || sheets.is_empty()
                    || !filenames.insert(file.to_ascii_lowercase())
                {
                    return None;
                }
                let mut sheet_keys = HashSet::new();
                if sheets
                    .iter()
                    .any(|s| s.trim() != s || !sheet_keys.insert(s.to_ascii_lowercase()))
                {
                    return None;
                }
                current = Some(books.len());
                books.push(ExternalBook {
                    index: books.len() + 1,
                    // Use a reserved invalid domain, never the source URL or local directory.
                    // The open worker uses these objects only in memory. Safe local refresh
                    // also rejects the synthetic target before attempting filename discovery.
                    target: format!("https://biff-cache.invalid/{file}"),
                    sheets,
                    ..Default::default()
                });
            }
            0x0059 => {
                let mut fields = body;
                let count = i16::from_le_bytes(take(&mut fields, 2)?.try_into().ok()?);
                if count < 0 {
                    return None;
                } // Excel marked this cache invalid.
                let sheet = usize::from(word(&mut fields)?);
                let book_index = current?;
                let book = books.get_mut(book_index)?;
                if !fields.is_empty()
                    || sheet >= book.sheets.len()
                    || !cached_sheets.insert((book_index, sheet))
                {
                    return None;
                }
                for _ in 0..count {
                    let (tag, row) = record(&mut bytes)?;
                    if tag != 0x005a {
                        return None;
                    }
                    cache_row(book, sheet, row)?;
                }
                if bytes.starts_with(&0x003cu16.to_le_bytes()) {
                    return None;
                }
            }
            _ => {}
        }
    }
}

/// Read only the first BIFF8 globals substream. Invalid groups discard the entire
/// candidate cache so later blocks cannot be assigned to the wrong external book.
pub(super) fn offline_reference_books(stream: &[u8]) -> Vec<ExternalBook> {
    read_books(stream).unwrap_or_default()
}

fn static_inputs(wb: &Workbook, node: &Node) -> bool {
    let known = |r: &RefExpr| {
        r.book.as_deref().is_none_or(|name| {
            name.parse::<usize>().is_err()
                && xlinks::resolve_book(wb, name).is_some()
                && (0..=65535).contains(&r.row)
                && (0..=255).contains(&r.col)
        })
    };
    match node {
        Node::Ref(r) => known(r),
        Node::Range(a, b) => {
            known(a)
                && known(b)
                && (a.book.is_none() || b.book.is_none() || a.book == b.book)
                && (a.sheet.is_none() || b.sheet.is_none() || a.sheet == b.sheet)
        }
        Node::Func(f, args) => {
            f != "INDIRECT"
                && f != "OFFSET"
                && (!(f == "SUMIF" || f == "AVERAGEIF")
                    || args.len() != 3
                    || crate::formula::sumif_amount_range(args).is_some())
                && args.iter().all(|n| static_inputs(wb, n))
        }
        Node::Binary(_, a, b) => static_inputs(wb, a) && static_inputs(wb, b),
        Node::Unary(_, a) | Node::Percent(a) | Node::Implicit(a) => static_inputs(wb, a),
        Node::Empty
        | Node::Number(_)
        | Node::Bool(_)
        | Node::Text(_)
        | Node::Err(_)
        | Node::Array(..) => true,
        // Names, spills, computed ranges, unions and intersections are not proven by BookFilter.
        _ => false,
    }
}

fn fully_covered(book: &ExternalBook, filter: &BookFilter) -> bool {
    let sheet_exists =
        |name: &str| name.is_empty() || book.sheets.iter().any(|s| s.eq_ignore_ascii_case(name));
    if filter.fallback_all
        || !filter.names.is_empty()
        || !filter.by_sheet.keys().all(|s| sheet_exists(s))
        || !filter
            .three_d
            .iter()
            .all(|(a, b, _)| sheet_exists(a) && sheet_exists(b))
    {
        return false;
    }
    let resolved = filter.resolve(&book.sheets, &[]);
    resolved.by_slot.iter().all(|(sid, rects)| {
        rects.iter().all(|&(r1, c1, r2, c2)| {
            let rows = u64::from(r2) - u64::from(r1) + 1;
            let cols = u64::from(c2) - u64::from(c1) + 1;
            rows.checked_mul(cols)
                .is_some_and(|area| area <= book.cache.len() as u64)
                && (r1..=r2).all(|r| (c1..=c2).all(|c| book.cache.contains_key(&(*sid, r, c))))
        })
    }) && (!filter.any_ref || !resolved.by_slot.is_empty())
}

/// Check CRN coverage for a BIFF8 workbook whose `wb.links` was already populated by `xls_read`
/// from `SUPBOOK`/`XCT`/`CRN` records, without mutating `wb.links`.
pub(super) fn covered_biff_reference_inputs(wb: &mut Workbook, stream: &[u8]) -> Vec<ExternalBook> {
    let saved = std::mem::take(&mut wb.links);
    let out = covered_reference_inputs(wb, stream);
    wb.links = saved;
    out
}

/// Supply formula inputs only when each static external cell has an explicit CRN
/// value, including cells explicitly saved as blank. Nothing is attached to the caller.
pub(super) fn covered_reference_inputs(wb: &mut Workbook, stream: &[u8]) -> Vec<ExternalBook> {
    if !wb.links.is_empty() {
        return Vec::new();
    }
    let books = offline_reference_books(stream);
    if books.iter().all(|b| b.cache.is_empty()) {
        return Vec::new();
    }
    wb.links = books;
    let static_formulas = wb.sheets.iter().all(|sheet| {
        sheet.formula_cells().all(|(pos, cell)| {
            let f_cow = cell.formula_cow();
            let formula = f_cow.as_deref().unwrap_or_default().trim_start_matches('=');
            crate::formula::with_compiled_node(formula, pos.row, pos.col, |n| static_inputs(wb, n))
                .unwrap_or(false)
        })
    });
    let filters = if static_formulas {
        xlinks::build_book_filters(wb)
    } else {
        Vec::new()
    };
    let books = std::mem::take(&mut wb.links);
    if filters.iter().any(|f| f.any_ref)
        && filters.iter().zip(&books).all(|(f, b)| fully_covered(b, f))
    {
        books
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, formula::ErrKind};

    fn rec(tag: u16, body: &[u8]) -> Vec<u8> {
        [
            tag.to_le_bytes().as_slice(),
            &(body.len() as u16).to_le_bytes(),
            body,
        ]
        .concat()
    }

    fn book_record(file: &str) -> Vec<u8> {
        let mut body = vec![1, 0, file.len() as u8, 0, 0];
        body.extend_from_slice(file.as_bytes());
        body.extend_from_slice(b"\x05\0\0Rates");
        rec(0x01ae, &body)
    }

    fn globals(parts: &[Vec<u8>]) -> Vec<u8> {
        [rec(0x0809, &[0, 6, 5, 0]), parts.concat(), rec(0x000a, &[])].concat()
    }

    fn fixed(tag: u8, value: [u8; 8]) -> Vec<u8> {
        [&[tag][..], &value].concat()
    }

    fn row(first: u8, last: u8, values: &[Vec<u8>]) -> Vec<u8> {
        rec(0x005a, &[vec![last, first, 0, 0], values.concat()].concat())
    }

    #[test]
    fn offline_reference_books_decode_excel_cache_types_and_stop_at_globals_eof() {
        let data = globals(&[
            rec(0x01ae, &[1, 0, 1, 0x3a]),
            book_record("rates.xls"),
            rec(0x0059, &[1, 0, 0, 0]),
            row(
                0,
                5,
                &[
                    fixed(1, 42.0f64.to_le_bytes()),
                    fixed(0, [0; 8]),
                    fixed(4, [1, 0, 0, 0, 0, 0, 0, 0]),
                    fixed(16, [7, 0, 0, 0, 0, 0, 0, 0]),
                    vec![2, 1, 0, 0, 0xe9],
                    vec![2, 1, 0, 1, 0x2d, 0x4e],
                ],
            ),
        ]);
        let books = offline_reference_books(&[data, rec(0x005a, &[])].concat());
        assert_eq!(books.len(), 1);
        let b = &books[0];
        assert_eq!(b.file_name(), "rates.xls");
        assert!(b.abs.is_none() && !b.refreshed && xlinks::is_network_or_remote_target(&b.target));
        for (col, value) in [
            Value::Number(42.0),
            Value::Empty,
            Value::Bool(true),
            Value::Error(ErrKind::Div0),
            Value::Text("é".into()),
            Value::Text("中".into()),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(b.cache.get(&(0, 0, col as u32)), Some(&value));
        }
    }

    #[test]
    fn offline_reference_books_reject_incomplete_or_ambiguous_groups() {
        let book = book_record("rates.xls");
        let xct = rec(0x0059, &[1, 0, 0, 0]);
        let cell = row(0, 0, &[fixed(1, 42.0f64.to_le_bytes())]);
        for parts in [
            vec![xct.clone(), cell.clone()],
            vec![book.clone(), rec(0x0059, &[255, 255, 0, 0]), cell.clone()],
            vec![book.clone(), rec(0x0059, &[1, 0, 1, 0]), cell.clone()],
            vec![book.clone(), rec(0x0059, &[2, 0, 0, 0]), cell.clone()],
            vec![book.clone(), xct.clone(), row(0, 1, &[fixed(0, [0; 8])])],
            vec![book.clone(), xct.clone(), row(0, 0, &[vec![2, 1, 0, 1, 0]])],
            vec![
                book.clone(),
                xct.clone(),
                row(0, 0, &[vec![2, 1, 0, 1, 0, 0xd8]]),
            ],
            vec![
                book.clone(),
                xct.clone(),
                cell.clone(),
                xct.clone(),
                cell.clone(),
            ],
            vec![
                book.clone(),
                xct.clone(),
                cell.clone(),
                book_record("RATES.XLS"),
            ],
            vec![
                book.clone(),
                xct.clone(),
                cell.clone(),
                xct.clone(),
                row(1, 1, &[fixed(0, [0; 8])]),
            ],
            vec![book.clone(), xct.clone(), cell.clone(), rec(0x003c, &[0])],
            vec![book_record("1"), xct.clone(), cell.clone()],
            vec![book.clone(), rec(0x01ae, &[1, 0, 1, 0x3a]), xct, cell],
        ] {
            assert!(offline_reference_books(&globals(&parts)).is_empty())
        }
    }

    #[test]
    fn covered_reference_inputs_require_every_cell_and_keep_the_workbook_offline() {
        let data = globals(&[
            book_record("rates.xls"),
            rec(0x0059, &[1, 0, 0, 0]),
            row(0, 1, &[fixed(1, 42.0f64.to_le_bytes()), fixed(0, [0; 8])]),
        ]);
        let mut wb = Workbook::new_blank();
        for (formula, expected) in [
            ("=SUM('[rates.xls]Rates'!A1:B1)", true),
            ("=SUM('[rates.xls]Rates'!A1:C1)", false),
            ("=SUM('[rates.xls]Rates'!A:A)", false),
            ("=SUM('[rates.xls]Rates'!A1:A65537)", false),
            ("=SUMIF(INDEX(A5:A10,0),1,'[rates.xls]Rates'!A1)", false),
            ("='[rates.xls]Missing'!A1+'[rates.xls]Rates'!A1", false),
            ("='[missing.xls]Rates'!A1+'[rates.xls]Rates'!A1", false),
            ("=INDIRECT(A2)+'[rates.xls]Rates'!A1", false),
            ("='[rates.xls]Rates'!TaxRate+'[rates.xls]Rates'!A1", false),
        ] {
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    formula: Some(formula.into()),
                    value: Value::Empty,
                },
            );
            assert_eq!(
                !covered_reference_inputs(&mut wb, &data).is_empty(),
                expected,
                "{formula}"
            );
            assert!(wb.links.is_empty());
        }
        wb.links.push(ExternalBook::default());
        assert!(covered_reference_inputs(&mut wb, &data).is_empty());
        assert_eq!(wb.links.len(), 1);
    }
}
