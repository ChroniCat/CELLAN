//! Generated totals cover every record of their table, also when rows are inserted before the
//! first record or right above the totals row, where a plain range would stay behind.

use crate::model::{Cell, Sheet, cell_name};

struct Footer {
    table: String,
    offset: u32,
    code: u8,
    locked: bool,
}

pub(super) struct Footers(Vec<Footer>);

fn records(t: &crate::table::Table) -> Option<(u32, u32)> {
    let first = t.range.0 + u32::from(t.header_row);
    let last = t.range.2.checked_sub(1)?;
    (t.totals_row && first <= last).then_some((first, last))
}

fn total(code: u8, first: u32, last: u32, col: u32) -> String {
    format!("=SUBTOTAL({code},{}:{})", cell_name(first, col), cell_name(last, col))
}

impl Footers {
    /// `positions` are the rows, in the sheet as it is now, before which a row is inserted.
    /// Only a total over exactly the current records counts as generated. A formula the user
    /// wrote for part of the table keeps its own range.
    pub(super) fn plan(sheet: &Sheet, positions: &[u32]) -> Self {
        let mut out = Vec::new();
        for t in &sheet.tables {
            let Some((first, last)) = records(t) else { continue };
            if !positions.contains(&first) && !positions.contains(&(last + 1)) {
                continue;
            }
            for col in t.range.1..=t.range.3 {
                let Some(formula) = sheet.formula_of(t.range.2, col) else { continue };
                let plain = formula.replace('$', "").to_ascii_uppercase();
                let Some(code) = plain
                    .strip_prefix("=SUBTOTAL(")
                    .and_then(|rest| rest.split(',').next())
                    .and_then(|code| code.trim().parse().ok())
                else {
                    continue;
                };
                if plain.replace(' ', "") == total(code, first, last, col) {
                    out.push(Footer {
                        table: t.name.clone(),
                        offset: col - t.range.1,
                        code,
                        locked: formula.contains('$'),
                    });
                }
            }
        }
        Self(out)
    }

    /// Put back the ranges a plain shift of the formulas gives for `n` rows inserted at `at`.
    /// The binary writer moves formulas that way and then has to write the wider totals.
    pub(super) fn leave_plain(self, sheet: &mut Sheet, at: u32, n: u32) {
        for f in self.0 {
            let Some((first, last, row, col)) = sheet
                .tables
                .iter()
                .find(|t| t.name == f.table)
                .and_then(|t| records(t).map(|(a, b)| (a, b, t.range.2, t.range.1 + f.offset)))
            else {
                continue;
            };
            let (first, last) = if at == first { (first + n, last) } else { (first, last - n) };
            let value = sheet.value(row, col);
            let formula = Some(total(f.code, first, last, col).into());
            sheet.set(row, col, Cell { value, formula });
        }
    }

    pub(super) fn apply(self, sheet: &mut Sheet) {
        for f in self.0 {
            let Some((first, last, row, col)) = sheet
                .tables
                .iter()
                .find(|t| t.name == f.table)
                .and_then(|t| records(t).map(|(a, b)| (a, b, t.range.2, t.range.1 + f.offset)))
            else {
                continue;
            };
            let mut formula = total(f.code, first, last, col);
            if f.locked {
                let name = &crate::model::col_label(col);
                formula = format!("=SUBTOTAL({},${name}${}:${name}${})", f.code, first + 1, last + 1);
            }
            if sheet.formula_of(row, col) != Some(formula.as_str()) {
                let value = sheet.value(row, col);
                sheet.set(row, col, Cell { value, formula: Some(formula.into()) });
            }
        }
    }
}
