//! Which formulas an `.xls` file must store as array formulas (`ARRAY`, 0x0221).
//!
//! An ordinary BIFF8 formula reduces a range used as a single value to one cell, so
//! `=SUM(B1:B3*C1:C3)` stored that way opens in Excel with a different number. CELLAN always
//! evaluates such formulas over the whole range, and an `ARRAY` record says the same to Excel.

use crate::formula::Node;
use crate::model::{CellRef, Sheet, Value, Workbook};
use std::collections::{HashMap, HashSet};

pub(crate) type Rect = (u32, u32, u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayCell {
    /// Holds the formula of the array covering this range.
    Anchor(Rect),
    /// Shows one element of the array anchored at `(row, col)`.
    Member(u32, u32),
}

/// Shape of a name, including local scalars that shadow a global range.
#[derive(Default)]
struct NameShape {
    global: bool,
    local: HashMap<usize, bool>,
}

#[derive(Default)]
pub(crate) struct RangeNames {
    shapes: HashMap<String, NameShape>,
    sheets: HashMap<String, usize>,
}

impl RangeNames {
    pub(crate) fn new(wb: &Workbook) -> Self {
        use crate::formula::{NameIndex, NameScope};
        if wb.names.is_empty() {
            return Self::default();
        }
        let sheets: HashMap<_, _> = wb.sheets.iter().enumerate()
            .map(|(si, s)| (s.name.to_ascii_lowercase(), si)).collect();
        let index = NameIndex::build_if_needed(wb);
        // A direct alias has one outgoing edge. Propagate the range bit
        // backwards once, so chains and cycles never recurse per formula.
        let mut aliases: Vec<Vec<usize>> = vec![Vec::new(); wb.names.len()];
        let mut ranges = vec![false; wb.names.len()];
        let mut ready = Vec::new();
        for (i, (_, owner, body)) in wb.names.iter().enumerate() {
            let scope = NameScope::Definition(*owner);
            let alias = match crate::formula::parse(body.trim().trim_start_matches('=')) {
                Ok(Node::Name(name)) => scope.resolve(wb, index.as_ref(), &name, owner.unwrap_or(0), false),
                Ok(Node::ScopedName { name, sheet: Some(sheet), book: None }) =>
                    sheets.get(&sheet.to_ascii_lowercase())
                        .and_then(|&si| scope.resolve(wb, index.as_ref(), &name, si, true)),
                Ok(Node::Range(a, b)) if a.row != b.row || a.col != b.col => {
                    ranges[i] = true;
                    ready.push(i);
                    None
                }
                _ => None,
            };
            if let Some(target) = alias {
                aliases[target].push(i);
            }
        }
        while let Some(source) = ready.pop() {
            for &i in &aliases[source] {
                if !ranges[i] {
                    ranges[i] = true;
                    ready.push(i);
                }
            }
        }
        let mut shapes = HashMap::new();
        for ((name, _, _), &range) in wb.names.iter().zip(&ranges) {
            if range {
                shapes.entry(name.to_ascii_lowercase()).or_insert_with(NameShape::default);
            }
        }
        for ((name, owner, _), range) in wb.names.iter().zip(ranges) {
            let Some(entry) = shapes.get_mut(&name.to_ascii_lowercase()) else { continue };
            if let Some(si) = owner {
                entry.local.entry(*si).or_insert(range);
            } else {
                entry.global = range;
            }
        }
        Self { shapes, sheets }
    }

    pub(crate) fn contains(&self, si: usize, sheet: Option<&str>, name: &str) -> bool {
        if self.shapes.is_empty() { return false; }
        let Some(shape) = self.shapes.get(&name.to_ascii_lowercase()) else { return false };
        let target = if let Some(sheet) = sheet {
            let Some(&target) = self.sheets.get(&sheet.to_ascii_lowercase()) else { return false };
            target
        } else { si };
        shape.local.get(&target).copied().unwrap_or(shape.global)
    }

    #[cfg(test)]
    pub(crate) fn from_names(names: &[&str]) -> Self {
        let shapes = names.iter().map(|name| (
            name.to_ascii_lowercase(), NameShape { global: true, ..Default::default() },
        )).collect();
        Self { shapes, ..Default::default() }
    }

    pub(crate) fn mentioned_in(&self, formula: &str) -> bool {
        !self.shapes.is_empty() && formula.split(|c| !crate::formula_id_char(c))
            .any(|word| !word.is_empty() && self.shapes.contains_key(&word.to_ascii_lowercase()))
    }
}

fn as_ordinary_formula(names: &RangeNames, si: usize, formula: &str) -> Option<(Node, Node)> {
    // Without a range, a range name or a function that builds an array there is nothing to reduce.
    if !formula.contains(':')
        && !names.mentioned_in(formula)
        && !crate::formula_needs_dynamic_meta(formula)
        && !crate::formula_call_names(formula).any(|f| f.eq_ignore_ascii_case("OFFSET"))
    {
        return None;
    }
    let array = crate::formula::parse(formula.trim().trim_start_matches('=')).ok()?;
    let mut ordinary = array.clone();
    crate::xls_formula::intersect_operands(&mut ordinary, &|sheet, name| names.contains(si, sheet, name))
        .then_some((array, ordinary))
}

/// Whether the one-cell result `shown` of `formula` needs an array record.
///
/// Files from Excel 2003 rely on the single-cell reading (`=VLOOKUP(A:A,…)` looks up its own
/// row). Until such a cell is recalculated it still shows that result, and it must stay an
/// ordinary formula.
pub(crate) fn scalar_needs_array(
    wb: &Workbook,
    names: &RangeNames,
    si: usize,
    at: (u32, u32),
    formula: &str,
    shown: &Value,
) -> bool {
    if matches!(shown, Value::Error(crate::formula::ErrKind::Spill)) {
        return false;
    }
    let Some((array, ordinary)) = as_ordinary_formula(names, si, formula) else {
        return false;
    };
    let Some(value) = crate::formula::eval_scalar_on_cached_cells(wb, si, at, &array) else {
        return false; // Several cells, yet nothing spilled: only the single-cell reading fits.
    };
    same_result(&value, shown)
        || !crate::formula::eval_scalar_on_cached_cells(wb, si, at, &ordinary)
            .is_some_and(|value| same_result(&value, shown))
}

pub(crate) fn same_result(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1e-9)
        }
        // A formula that returns an empty cell shows 0.
        (Value::Empty, Value::Number(n)) | (Value::Number(n), Value::Empty) => *n == 0.0,
        _ => a == b,
    }
}

/// Can `rect` be stored as one array: anchored by a compilable formula, with a plain value in
/// every other cell.
fn storable(sheet: &Sheet, anchor: CellRef, rect: Rect) -> bool {
    let (r1, c1, r2, c2) = rect;
    (anchor.row, anchor.col) == (r1, c1)
        && r1 <= r2
        && c1 <= c2
        && r2 <= u32::from(u16::MAX)
        && c2 <= u32::from(u8::MAX)
        && sheet
            .formula_of(r1, c1)
            .is_some_and(|f| crate::formula::parse_table_formula(f).is_none())
        && (r1..=r2).all(|r| {
            (c1..=c2).all(|c| {
                (r, c) == (r1, c1)
                    || sheet.get_view(r, c).is_some_and(|cell| !cell.has_formula())
            })
        })
}

/// True when every legacy array formula of `sheet` survives a rewrite.
pub(crate) fn arrays_storable(sheet: &Sheet) -> bool {
    sheet.arrays.iter().all(|&(anchor, rect)| storable(sheet, anchor, rect))
}

/// Did the user (or the file) enter the formula at `at` as a one-cell array?
pub(crate) fn is_single_cell_array(sheet: &Sheet, (r, c): (u32, u32)) -> bool {
    sheet.arrays.iter().any(|&(_, rect)| rect == (r, c, r, c))
}

/// Compare arrays covering several cells. A one-cell array record is also how this module stores
/// ordinary formulas such as `=SUM(B1:B3*C1:C3)`, so it may exist on disk only.
pub(crate) fn same_multi_cell_arrays(a: &Sheet, b: &Sheet) -> bool {
    let multi = |sheet: &Sheet| -> Vec<(CellRef, Rect)> {
        let is_multi = |&(_, (r1, c1, r2, c2)): &(CellRef, Rect)| (r1, c1) != (r2, c2);
        sheet.arrays.iter().copied().filter(is_multi).collect()
    };
    a.arrays == b.arrays || multi(a) == multi(b)
}

/// Is `at` a calculated element of a fixed array range? Like the cached value of a formula cell, it
/// follows from the array's formula and is not user input.
pub(crate) fn is_array_result(sheet: &Sheet, (r, c): (u32, u32)) -> bool {
    !sheet.arrays.is_empty()
        && sheet.spilled.contains(&CellRef::new(r, c))
        && sheet.arrays.iter().any(|&(anchor, (r1, c1, r2, c2))| {
            (anchor.row, anchor.col) != (r, c) && (r1..=r2).contains(&r) && (c1..=c2).contains(&c)
        })
}

/// Does a formula spill outside the fixed array ranges? `.xls` has no record for that.
pub(crate) fn has_dynamic_spill(sheet: &Sheet) -> bool {
    sheet.spilled.iter().any(|at| !is_array_result(sheet, (at.row, at.col)))
}

/// Every cell of sheet `si` that belongs to an array formula in the written file.
pub(crate) fn plan(wb: &Workbook, names: &RangeNames, si: usize) -> HashMap<(u32, u32), ArrayCell> {
    let sheet = &wb.sheets[si];
    let mut cells = HashMap::new();
    if !sheet.has_formulas() {
        return cells;
    }
    let mut decided = HashSet::new();
    for (&anchor, &(rows, cols)) in &sheet.spill_shapes {
        if rows == 0
            || cols == 0
            || matches!(
                sheet.value(anchor.row, anchor.col),
                Value::Error(crate::formula::ErrKind::Spill)
            )
        {
            decided.insert((anchor.row, anchor.col));
        }
    }
    let spills = sheet.spill_shapes.iter().filter_map(|(&anchor, &(rows, cols))| {
        if rows == 0
            || cols == 0
            || matches!(
                sheet.value(anchor.row, anchor.col),
                Value::Error(crate::formula::ErrKind::Spill)
            )
        {
            return None;
        }
        let last_row = anchor.row.saturating_add(rows - 1);
        let last_col = anchor.col.saturating_add(cols - 1);
        Some((anchor, (anchor.row, anchor.col, last_row, last_col)))
    });
    for (anchor, rect) in sheet.arrays.iter().copied().chain(spills) {
        decided.insert((anchor.row, anchor.col));
        if !storable(sheet, anchor, rect) {
            continue;
        }
        let (r1, c1, r2, c2) = rect;
        let free = (r1..=r2).all(|r| (c1..=c2).all(|c| !cells.contains_key(&(r, c))));
        if !free {
            continue;
        }
        for r in r1..=r2 {
            for c in c1..=c2 {
                cells.insert((r, c), ArrayCell::Member(r1, c1));
            }
        }
        cells.insert((r1, c1), ArrayCell::Anchor(rect));
    }
    for (at, cell) in sheet.formula_cells() {
        let at = (at.row, at.col);
        if let Some(formula) = cell.formula()
            && !decided.contains(&at)
            && scalar_needs_array(wb, names, si, at, formula, cell.value().as_ref())
        {
            cells.insert(at, ArrayCell::Anchor((at.0, at.1, at.0, at.1)));
        }
    }
    cells
}

/// `PtgExp`: the body of every `FORMULA` record inside an array points at its anchor.
pub(crate) fn exp_token(row: u16, col: u16) -> [u8; 5] {
    let ([r0, r1], [c0, c1]) = (row.to_le_bytes(), col.to_le_bytes());
    [0x01, r0, r1, c0, c1]
}

/// Body of the `ARRAY` record that follows the anchor's `FORMULA` record.
pub(crate) fn array_record(
    (r1, c1, r2, c2): (u16, u8, u16, u8),
    rgce: &[u8],
    rgcb: &[u8],
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        14 + rgce.len() + rgcb.len() <= 8224,
        "数组公式太长，超出 .xls 单条记录 8224 字节上限"
    );
    let mut body = Vec::with_capacity(14 + rgce.len() + rgcb.len());
    body.extend_from_slice(&r1.to_le_bytes());
    body.extend_from_slice(&r2.to_le_bytes());
    body.extend_from_slice(&[c1, c2]);
    body.extend_from_slice(&[0; 6]); // grbit, chn
    body.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
    body.extend_from_slice(rgce);
    body.extend_from_slice(rgcb);
    Ok(body)
}
