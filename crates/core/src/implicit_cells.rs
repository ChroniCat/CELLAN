//! Formulas that Excel reduces to one cell (`=B:B*2` uses the cell of its own row).
//!
//! Excel 2019 and older, WPS and every `.xls` file store them as ordinary formulas, while a
//! formula calculated over the whole range is stored as an array. CELLAN always calculates over
//! the whole range, so on load the reduced operands get the explicit `@` that current Excel shows
//! too, and on save such an `@` is dropped again.

use crate::formula::{ErrKind, Node};
use crate::model::{CellRef, Value, Workbook};
use crate::xls_array::RangeNames;
use crate::xls_formula::{TokenClass, arg_class, bare_func_name};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Cells evaluated per formula shape before the whole shape is decided.
const SAMPLES: usize = 8;

/// Add `@` to the ordinary formulas just read from a file.
///
/// `needs_cache`: a formula without a stored result (written by a generator, never calculated) is
/// left alone. `.xls` always stores a result.
pub(crate) fn mark_loaded(wb: &mut Workbook, needs_cache: bool) {
    let names = RangeNames::new(wb);
    for si in 0..wb.sheets.len() {
        let edits = sheet_edits(wb, &names, si, needs_cache);
        if edits.is_empty() {
            continue;
        }
        let sheet = &mut wb.sheets[si];
        let loading = std::mem::replace(&mut sheet.loading, true);
        for (at, text) in edits {
            sheet.set_formula_in_place(at.row, at.col, text);
        }
        sheet.loading = loading;
    }
}

/// Formulas of one shape whose text alone does not tell how they were calculated.
#[derive(Default)]
struct Undecided {
    cells: Vec<(CellRef, Arc<str>)>,
    evaluated: usize,
    whole_range: bool,
    one_cell: bool,
}

fn sheet_edits(
    wb: &Workbook,
    names: &RangeNames,
    si: usize,
    needs_cache: bool,
) -> Vec<(CellRef, Arc<str>)> {
    let sheet = &wb.sheets[si];
    let mut edits = Vec::new();
    if !sheet.has_formulas() {
        return edits;
    }
    let arrays: HashSet<CellRef> = sheet.arrays.iter().map(|&(anchor, _)| anchor).collect();
    let mut shapes = Shapes::new();
    let mut templates: HashMap<usize, Option<Arc<Marks>>> = HashMap::new();
    let mut undecided: HashMap<Box<str>, Undecided> = HashMap::new();
    let mut shape = String::new();
    for (at, cell) in sheet.formula_cells() {
        let marks = match cell.formula_ref() {
            Some(crate::store::FormulaRef::Arc(text)) => {
                shape_marks(names, si, &mut shapes, &mut shape, text)
            }
            Some(crate::store::FormulaRef::Shared { template, .. }) => {
                let master = template.master_arc();
                templates
                    .entry(Arc::as_ptr(master).cast::<u8>() as usize)
                    .or_insert_with(|| shape_marks(names, si, &mut shapes, &mut shape, master))
                    .clone()
            }
            None => None,
        };
        let Some(marks) = marks else { continue };
        if arrays.contains(&at)
            || sheet.declared_dynamic_formulas.contains(&at)
            || sheet.spill_shapes.contains_key(&at)
        {
            continue;
        }
        let shown = cell.value();
        if matches!(shown.as_ref(), Value::Error(ErrKind::Spill))
            || (needs_cache && matches!(shown.as_ref(), Value::Empty))
        {
            continue;
        }
        let Some(text) = cell.formula() else { continue };
        let Some(marked) = insert_at_signs(text, &marks.before) else {
            continue;
        };
        if marks.spans {
            // Over the whole range it would have filled several cells: only `@` explains the file.
            edits.push((at, marked.into()));
            continue;
        }
        // `=SUM(B1:B3*C1:C3)`: older CELLAN versions stored the whole-range result this way.
        if !crate::canonicalize_dynamic_meta_shape(body(text), &mut shape) {
            shape.clear();
            shape.push_str(text);
        }
        let group = undecided.entry(shape.as_str().into()).or_default();
        if group.evaluated < SAMPLES
            && !group.whole_range
            && let Some((array, ordinary)) = readings(names, si, text)
        {
            group.evaluated += 1;
            let same = |node: &Node| {
                crate::formula::eval_scalar_on_cached_cells(wb, si, (at.row, at.col), node)
                    .is_some_and(|value| crate::xls_array::same_result(&value, shown.as_ref()))
            };
            match (same(&array), same(&ordinary)) {
                (true, false) => group.whole_range = true,
                // An ordinary record, not an ARRAY or a declared dynamic
                // formula, requests single-cell evaluation even on a numeric
                // tie. A whole-only cache is still evidence for old files.
                (false, true) => group.one_cell = true,
                (true, true) if matches!(shown.as_ref(), Value::Number(_)) => group.one_cell = true,
                _ => {}
            }
        }
        group.cells.push((at, marked.into()));
    }
    for group in undecided.into_values() {
        if group.one_cell && !group.whole_range {
            edits.extend(group.cells);
        }
    }
    edits
}

fn body(text: &str) -> &str {
    text.trim().trim_start_matches('=')
}

/// Where a formula shape gets its `@`.
struct Marks {
    /// One entry per operand in reading order: does an `@` precede it?
    before: Vec<bool>,
    /// See [`spans_cells`].
    spans: bool,
}

/// Decided once per shape: a column of 100,000 formulas is parsed once.
type Shapes = HashMap<Box<str>, Option<Arc<Marks>>>;

fn shape_marks(
    names: &RangeNames,
    si: usize,
    shapes: &mut Shapes,
    shape: &mut String,
    text: &str,
) -> Option<Arc<Marks>> {
    // `OFFSET(A1,0,0,5,1)` is a range without a colon.
    let offset = || text.as_bytes().contains(&b'(') && crate::formula_call_names(text).any(|n| n.eq_ignore_ascii_case("OFFSET"));
    if !text.contains(':') && !offset() && !names.mentioned_in(text) {
        return None;
    }
    let decide = || {
        let (_, ordinary) = readings(names, si, text)?;
        let before = at_signs(&ordinary);
        let marked = insert_at_signs(text, &before)?;
        (crate::formula::parse(body(&marked)).as_ref() == Ok(&ordinary))
            .then(|| Arc::new(Marks { before, spans: spans_cells(&ordinary) }))
    };
    if !crate::canonicalize_dynamic_meta_shape(body(text), shape) {
        return decide();
    }
    if let Some(known) = shapes.get(shape.as_str()) {
        return known.clone();
    }
    let found = decide();
    shapes.insert(shape.as_str().into(), found.clone());
    found
}

/// The formula calculated over whole ranges and as an ordinary formula, if these differ.
fn readings(names: &RangeNames, si: usize, text: &str) -> Option<(Node, Node)> {
    let array = crate::formula::parse(body(text)).ok()?;
    if uses_dynamic_function(&array) {
        return None; // `FILTER` and friends have no single-cell past.
    }
    let mut ordinary = array.clone();
    crate::xls_formula::intersect_operands(&mut ordinary, &|sheet, name| names.contains(si, sheet, name)).then_some((array, ordinary))
}

fn uses_dynamic_function(node: &Node) -> bool {
    matches!(node, Node::Func(name, _) if crate::is_native_dynamic_fn_name(bare_func_name(&name.to_ascii_uppercase())))
        || children(node).any(uses_dynamic_function)
}

/// Would the formula without `@` fill several cells? Not when an aggregate takes the range.
fn spans_cells(node: &Node) -> bool {
    match node {
        Node::Implicit(_) => true,
        Node::Unary(..) | Node::Percent(_) | Node::Binary(..) => children(node).any(spans_cells),
        Node::Func(name, args) => {
            let upper = name.to_ascii_uppercase();
            let bare = bare_func_name(&upper);
            args.iter().enumerate().any(|(i, arg)| {
                arg_class(bare, i, TokenClass::Value) == TokenClass::Value && spans_cells(arg)
            })
        }
        _ => false,
    }
}

fn children(node: &Node) -> impl Iterator<Item = &Node> {
    let (pair, list): ([Option<&Node>; 2], &[Node]) = match node {
        Node::Unary(_, a) | Node::Percent(a) | Node::Implicit(a) => ([Some(a), None], &[]),
        Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
            ([Some(a), Some(b)], &[])
        }
        Node::Func(_, items) | Node::Union(items) => ([None, None], items),
        _ => ([None, None], &[]),
    };
    pair.into_iter().flatten().chain(list)
}

fn children_mut(node: &mut Node) -> Vec<&mut Node> {
    match node {
        Node::Unary(_, a) | Node::Percent(a) | Node::Implicit(a) => vec![a],
        Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => vec![a, b],
        Node::Func(_, items) | Node::Union(items) => items.iter_mut().collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn has_implicit(node: &Node) -> bool {
    matches!(node, Node::Implicit(_)) || children(node).any(has_implicit)
}

/// `node` without the `@` accepted by `drop`.
fn unwrap_implicit(node: &mut Node, drop: &dyn Fn(&Node) -> bool) {
    while let Node::Implicit(inner) = node {
        if !drop(inner) {
            break;
        }
        *node = std::mem::replace(inner.as_mut(), Node::Empty);
    }
    for child in children_mut(node) {
        unwrap_implicit(child, drop);
    }
}

/// Same formula apart from `@`, also where the file has `SINGLE` for it?
pub(crate) fn same_without_implicit(a: &Node, b: &Node) -> bool {
    fn plain(node: &Node) -> Node {
        fn unwrap_single(node: &mut Node) {
            if let Node::Func(name, args) = node
                && name.eq_ignore_ascii_case("SINGLE")
                && args.len() == 1
            {
                *node = args.remove(0);
            }
            children_mut(node).into_iter().for_each(unwrap_single);
        }
        let mut node = node.clone();
        unwrap_implicit(&mut node, &|_| true);
        unwrap_single(&mut node);
        node
    }
    plain(a) == plain(b)
}

/// The formula to store in an ordinary formula record: `node` without `@`, provided Excel reduces
/// exactly the operands that carry one.
pub(crate) fn ordinary_form(node: &Node) -> Option<Node> {
    fn reduced_names(node: &Node, out: &mut HashSet<String>) {
        if let Node::Implicit(inner) = node
            && let Node::Name(name) = inner.as_ref()
        {
            out.insert(name.to_lowercase());
        }
        children(node).for_each(|child| reduced_names(child, out));
    }
    if uses_dynamic_function(node) {
        return None;
    }
    let mut wanted = node.clone();
    unwrap_implicit(&mut wanted, &|inner| matches!(inner, Node::Ref(_)));
    let mut names = HashSet::new();
    reduced_names(&wanted, &mut names);
    let mut plain = wanted.clone();
    unwrap_implicit(&mut plain, &|_| true);
    let mut read_back = plain.clone();
    crate::xls_formula::intersect_operands(&mut read_back, &|sheet, name| {
        sheet.is_none() && names.contains(&name.to_lowercase())
    });
    (read_back == wanted).then_some(plain)
}

/// Every `@` as a call of `SINGLE`, the function Excel stores for it.
pub(crate) fn with_single_calls(node: &mut Node) {
    if let Node::Implicit(inner) = node {
        let operand = std::mem::replace(inner.as_mut(), Node::Empty);
        *node = Node::Func("SINGLE".into(), vec![operand]);
    }
    children_mut(node).into_iter().for_each(with_single_calls);
}

/// `text` as an ordinary OOXML formula: without the `@` that Excel adds by itself on opening.
/// Any other `@` stays; Excel reads it as written.
pub(crate) fn ooxml_text(text: &str) -> Cow<'_, str> {
    fn on_single_cell(node: &Node) -> bool {
        matches!(node, Node::Implicit(inner) if matches!(inner.as_ref(), Node::Ref(_)))
            || children(node).any(on_single_cell)
    }
    if !text.contains('@') {
        return Cow::Borrowed(text);
    }
    let ats = scan(text).ats;
    if ats.is_empty() {
        return Cow::Borrowed(text);
    }
    match crate::formula::parse(body(text)) {
        Ok(node) if !on_single_cell(&node) && ordinary_form(&node).is_some() => {
            let mut out = text.to_owned();
            for &at in ats.iter().rev() {
                out.remove(at);
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(text),
    }
}

fn is_operand_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'$' | b'_' | b'.' | b'!' | b':' | b'\\' | b'?') || b >= 0x80
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) != Some(&quote) {
                return i + 1;
            }
            i += 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_brackets(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    for (i, b) in bytes.iter().enumerate().skip(start) {
        match b {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return i + 1;
        }
    }
    bytes.len()
}

struct Scan {
    /// Where each reference, name or call starts, left to right.
    operands: Vec<usize>,
    /// `@` operators, not the ones in strings, sheet names or `Table[@Column]`.
    ats: Vec<usize>,
}

fn scan(text: &str) -> Scan {
    let bytes = text.as_bytes();
    let mut found = Scan { operands: Vec::new(), ats: Vec::new() };
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            i = skip_quoted(bytes, i, b);
        } else if b == b'#' {
            // An error value such as `#N/A`.
            i += 1;
            while i < bytes.len() && (is_operand_byte(bytes[i]) || bytes[i] == b'/') {
                i += 1;
            }
        } else if b == b'\'' || b == b'[' || is_operand_byte(b) {
            let start = i;
            while i < bytes.len() {
                match bytes[i] {
                    b'\'' => i = skip_quoted(bytes, i, b'\''),
                    b'[' => i = skip_brackets(bytes, i),
                    b if is_operand_byte(b) => i += 1,
                    _ => break,
                }
            }
            if text[start..i].parse::<f64>().is_err() && !is_mantissa(&text[start..i]) {
                found.operands.push(start);
            }
        } else {
            if b == b'@' {
                found.ats.push(i);
            }
            i += 1;
        }
    }
    found
}

/// The part of `1.5E+3` before its sign.
fn is_mantissa(run: &str) -> bool {
    run.strip_suffix(['E', 'e']).is_some_and(|digits| digits.parse::<f64>().is_ok())
}

/// One entry per operand of `marked` in reading order: does an `@` precede it?
fn at_signs(marked: &Node) -> Vec<bool> {
    fn walk(node: &Node, at: bool, out: &mut Vec<bool>) {
        match node {
            Node::Implicit(inner) => walk(inner, true, out),
            Node::Func(_, args) => {
                out.push(at);
                args.iter().for_each(|arg| walk(arg, false, out));
            }
            Node::Ref(_) | Node::Range(..) | Node::Name(_) | Node::ScopedName { .. }
            | Node::Spill(_) | Node::Bool(_) => out.push(at),
            _ => {
                for (i, child) in children(node).enumerate() {
                    walk(child, at && i == 0, out);
                }
            }
        }
    }
    let mut flags = Vec::new();
    walk(marked, false, &mut flags);
    flags
}

/// `text` with those `@`. The rest keeps the author's spelling.
fn insert_at_signs(text: &str, before: &[bool]) -> Option<String> {
    let operands = scan(text).operands;
    if operands.len() != before.len() {
        return None;
    }
    let mut out = text.to_owned();
    for (&start, _) in operands.iter().zip(before).rev().filter(|(_, at)| **at) {
        out.insert(start, '@');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(text: &str) -> Option<String> {
        let names = RangeNames::from_names(&["区域"]);
        readings(&names, 0, text)?;
        let marks = shape_marks(&names, 0, &mut Shapes::new(), &mut String::new(), text).expect(text);
        insert_at_signs(text, &marks.before)
    }

    /// Expected texts are what Excel 365 shows for the same `.xls` and `.xlsx` records.
    #[test]
    fn at_signs_match_excel_and_are_dropped_again() {
        for (stored, shown) in [
            ("=B:B*2", "=@B:B*2"),
            ("=VLOOKUP(A:A,A1:C5,3,FALSE)", "=VLOOKUP(@A:A,A1:C5,3,FALSE)"),
            ("A1:A5 + B1:B5", "@A1:A5 + @B1:B5"),
            ("=SUM(IF(A1:A5>2,B1:B5))", "=SUM(IF(@A1:A5>2,B1:B5))"),
            ("=IF('a (1)'!A1:A9>1.5E+3,\"@A1:A2\",#N/A)", "=IF(@'a (1)'!A1:A9>1.5E+3,\"@A1:A2\",#N/A)"),
            ("=-区域", "=-@区域"),
            ("=ABS(B1:B5)+SUM(A1:A5)", "=ABS(@B1:B5)+SUM(A1:A5)"),
            ("=ROW(A1:A5)", "=@ROW(A1:A5)"),
            ("=INDEX(A1:C5,0,2)", "=@INDEX(A1:C5,0,2)"),
            ("=OFFSET(A1,0,0,5,1)*2", "=@OFFSET(A1,0,0,5,1)*2"),
        ] {
            assert_eq!(marked(stored).as_deref(), Some(shown));
            assert_eq!(ooxml_text(shown), stored);
        }
        for plain in [
            "=SUM(区域)", "=SUM(B:B)", "=INDEX(B1:B9,MATCH(A1,A1:A9,0))", "=SUMPRODUCT(A1:A3*B1:B3)",
            "=FILTER(A1:A9,B1:B9>1)", "=SINGLE(B:B)*2", "=COUNTIF(A:A,A1)", "=OFFSET(A1,1,1)",
        ] {
            assert_eq!(marked(plain), None, "{plain}");
        }
    }

    #[test]
    fn at_signs_that_excel_would_not_add_stay() {
        for text in [
            "=SUM(@A1:A5)", "=SUM(@A1:A5*B1:B5)", "=@A1+1", "=@A1#", "=\"a@b\"&A1", "=SUM(表1[@金额])",
            "=@FILTER(A1:A9,B1:B9>1)",
        ] {
            assert_eq!(ooxml_text(text), text);
        }
    }
}
