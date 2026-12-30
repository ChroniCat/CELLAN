//! Writing a matrix of pasted cells. A large one can be written into a snapshot of its sheet on a
//! worker and installed in one step if nothing changed meanwhile.

use crate::model::{Cell, Sheet};
use crate::style::StyleTable;
use crate::transfer::MappedRows;
use crate::undo::CellDelta;

/// Where the matrix goes and what it replaces there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatrixTarget {
    pub sheet: usize,
    /// Row and column of the first cell.
    pub at: (u32, u32),
    /// The styles in the matrix replace those of the cells.
    pub writes_styles: bool,
    /// `settle` decides about each cell once the style of its target is known.
    pub settles: bool,
}

/// What changed, for the version history.
#[derive(Default)]
pub struct MatrixChanges {
    pub sample: Vec<CellDelta>,
    pub count: usize,
}

/// Writes `rows` and reports the changes.
///
/// `settle` may adapt a cell to the style of its target and return another style for it.
/// `declared` tells whether a formula was declared dynamic.
pub fn write_matrix(
    sh: &mut Sheet,
    styles: &mut StyleTable,
    target: &MatrixTarget,
    rows: &[Vec<(Cell, u16)>],
    settle: impl Fn((usize, usize), &mut Cell, u16, &mut StyleTable) -> Option<u16>,
    declared: impl Fn(usize, usize) -> bool,
) -> MatrixChanges {
    write_matrix_mapped(sh, styles, target, None, rows, settle, declared)
}

/// Use the same compact physical row map as the validated transfer plan.
/// The source offsets passed to settle and declared remain logical.
pub fn write_matrix_mapped(
    sh: &mut Sheet,
    styles: &mut StyleTable,
    target: &MatrixTarget,
    mapping: Option<&MappedRows>,
    rows: &[Vec<(Cell, u16)>],
    settle: impl Fn((usize, usize), &mut Cell, u16, &mut StyleTable) -> Option<u16>,
    declared: impl Fn(usize, usize) -> bool,
) -> MatrixChanges {
    debug_assert!(mapping.is_none_or(|m| m.len() as usize == rows.len()));
    let (r, c) = target.at;
    let mut out = MatrixChanges {
        sample: Vec::with_capacity(crate::revision::MAX_CELLS),
        count: 0,
    };
    let keeps_protection = target.writes_styles && is_protected(sh);
    let mut prot_cache = std::collections::HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let rr = mapping.map_or_else(|| r + i as u32, |m| m.at(i as u32));
        for (j, (cell, st)) in row.iter().enumerate() {
            let cc = c + j as u32;
            let sampled = out.sample.len() < crate::revision::MAX_CELLS;
            // The count covers style changes past the sample too.
            let before_style = if target.settles || target.writes_styles || sampled {
                sh.style_of(rr, cc)
            } else {
                0
            };
            let mut cell = cell.clone();
            let settled = if target.settles {
                settle((i, j), &mut cell, before_style, styles)
            } else {
                None
            };
            let (changed, before) = {
                let old = sh.get(rr, cc);
                let changed = old
                    .as_deref()
                    .map_or(!cell.is_blank(), |old| *old != cell || !old.same_input(&cell));
                (changed, sampled.then(|| old.map(|old| old.into_owned()).unwrap_or_default()))
            };
            let style = settled.or_else(|| {
                target.writes_styles.then(|| {
                    if keeps_protection {
                        styles.protected_format_id(before_style, *st, &mut prot_cache)
                    } else {
                        *st
                    }
                })
            });
            let after_style = style.unwrap_or(before_style);
            if changed || (style.is_some() && before_style != after_style) {
                out.count += 1;
                if let Some(before) = before {
                    out.sample.push(CellDelta {
                        dynamic: None,
                        sheet: target.sheet,
                        row: rr,
                        col: cc,
                        before,
                        after: cell.clone(),
                        before_style,
                        after_style,
                    });
                }
            }
            sh.set_with_dynamic_declaration(rr, cc, cell, declared(i, j));
            if let Some(style) = style {
                sh.set_style(rr, cc, style);
            }
        }
    }
    out
}

fn is_protected(sh: &Sheet) -> bool {
    sh.protection.as_ref().is_some_and(|p| p.sheet)
}

/// A matrix written into a snapshot of its sheet.
pub struct StagedMatrix {
    mapping: Option<MappedRows>,
    target: MatrixTarget,
    before: Sheet,
    before_styles: StyleTable,
    sheet: Sheet,
    styles: StyleTable,
    changes: MatrixChanges,
}

impl StagedMatrix {
    /// Same as [`write_matrix`] on copies of `before` and `styles`.
    pub fn write(
        before: Sheet,
        before_styles: StyleTable,
        target: MatrixTarget,
        rows: &[Vec<(Cell, u16)>],
        settle: impl Fn((usize, usize), &mut Cell, u16, &mut StyleTable) -> Option<u16>,
        declared: impl Fn(usize, usize) -> bool,
    ) -> Self {
        Self::write_mapped(before, before_styles, target, None, rows, settle, declared)
    }

    /// Move the physical row map into the receipt for the installation check.
    pub fn write_mapped(
        before: Sheet,
        before_styles: StyleTable,
        target: MatrixTarget,
        mapping: Option<MappedRows>,
        rows: &[Vec<(Cell, u16)>],
        settle: impl Fn((usize, usize), &mut Cell, u16, &mut StyleTable) -> Option<u16>,
        declared: impl Fn(usize, usize) -> bool,
    ) -> Self {
        let (mut sheet, mut styles) = (before.clone(), before_styles.clone());
        let changes = write_matrix_mapped(
            &mut sheet,
            &mut styles,
            &target,
            mapping.as_ref(),
            rows,
            settle,
            declared,
        );
        Self {
            mapping,
            target,
            before,
            before_styles,
            sheet,
            styles,
            changes,
        }
    }

    /// Whether writing into `sh` now would give the same cells.
    pub fn fits(&self, sh: &Sheet, styles: &StyleTable, target: &MatrixTarget) -> bool {
        self.fits_mapped(sh, styles, target, None)
    }

    pub fn fits_mapped(
        &self,
        sh: &Sheet,
        styles: &StyleTable,
        target: &MatrixTarget,
        mapping: Option<&MappedRows>,
    ) -> bool {
        self.target == *target
            && self.mapping.as_ref() == mapping
            && styles.ptr_eq(&self.before_styles)
            && is_protected(sh) == is_protected(&self.before)
            && sh.matches_reorder_source(&self.before)
            && sh.spill_shapes == self.before.spill_shapes
            && sh.dynamic_formula_declarations() == self.before.dynamic_formula_declarations()
    }

    /// Installs the written cells into a sheet they fit. What is left holds the replaced pages
    /// and can be large, so drop it on a worker.
    pub fn install(&mut self, sh: &mut Sheet, styles: &mut StyleTable) -> MatrixChanges {
        sh.take_pasted_cells(&mut self.sheet);
        std::mem::swap(styles, &mut self.styles);
        std::mem::take(&mut self.changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Value;
    use crate::protection::SheetProtection;
    use crate::style::CellStyle;

    const TARGET: MatrixTarget =
        MatrixTarget { sheet: 0, at: (1, 1), writes_styles: true, settles: true };

    fn cell(value: Value, formula: Option<&str>) -> Cell {
        Cell { value, formula: formula.map(Into::into) }
    }

    fn settle(
        (i, _): (usize, usize),
        cell: &mut Cell,
        base: u16,
        styles: &mut StyleTable,
    ) -> Option<u16> {
        if i != 0 {
            return None;
        }
        cell.value = Value::Number(9.0);
        styles.derive_format(base, "0.00").ok()
    }

    fn sheet_and_rows() -> (Sheet, StyleTable, Vec<Vec<(Cell, u16)>>) {
        let mut styles = StyleTable::new();
        let bold = styles.intern(CellStyle { bold: true, ..Default::default() });
        let mut sh = crate::Workbook::new_blank().sheet(0).clone();
        sh.set(1, 1, cell(Value::Text("old".into()), None));
        sh.set(2, 1, cell(Value::Empty, Some("=1+1")));
        sh.set_style(2, 2, bold);
        let rows = vec![
            vec![(cell(Value::Number(1.0), None), 0), (Cell::default(), bold)],
            vec![(cell(Value::Number(2.0), None), 0), (cell(Value::Empty, Some("=B2")), 0)],
        ];
        (sh, styles, rows)
    }

    #[test]
    fn a_staged_matrix_gives_the_same_sheet_as_writing_it_in_place() {
        for protected in [false, true] {
            let (mut sh, mut styles, rows) = sheet_and_rows();
            sh.protection = protected.then(|| SheetProtection { sheet: true, ..Default::default() });
            let (mut live, mut live_styles) = (sh.clone(), styles.clone());
            let mut staged =
                StagedMatrix::write(live.clone(), live_styles.clone(), TARGET, &rows, settle, |_, _| false);
            assert!(staged.fits(&live, &live_styles, &TARGET));
            let revision = live.formula_revision();
            let installed = staged.install(&mut live, &mut live_styles);
            let written = write_matrix(&mut sh, &mut styles, &TARGET, &rows, settle, |_, _| false);
            assert_eq!(installed.count, written.count);
            assert_eq!(installed.sample.len(), written.sample.len());
            assert_ne!(live.formula_revision(), revision);
            for r in 0..5 {
                for c in 0..5 {
                    assert_eq!(live.get(r, c), sh.get(r, c), "{r} {c}");
                    assert_eq!(
                        live_styles.get(live.style_of(r, c)),
                        styles.get(sh.style_of(r, c)),
                        "{r} {c}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_staged_matrix_does_not_fit_after_any_relevant_change() {
        let (live, styles, rows) = sheet_and_rows();
        let staged =
            StagedMatrix::write(live.clone(), styles.clone(), TARGET, &rows, settle, |_, _| false);
        assert!(staged.fits(&live, &styles, &TARGET));
        let mut edited = live.clone();
        edited.set(400, 7, cell(Value::Number(1.0), None));
        assert!(!staged.fits(&edited, &styles, &TARGET));
        let mut restyled = live.clone();
        restyled.set_style(400, 7, 1);
        assert!(!staged.fits(&restyled, &styles, &TARGET));
        let mut protected = live.clone();
        protected.protection = Some(SheetProtection { sheet: true, ..Default::default() });
        assert!(!staged.fits(&protected, &styles, &TARGET));
        let mut more_styles = styles.clone();
        more_styles.intern(CellStyle { italic: true, ..Default::default() });
        assert!(!staged.fits(&live, &more_styles, &TARGET));
        assert!(!staged.fits(&live, &styles, &MatrixTarget { at: (1, 2), ..TARGET }));
    }
}
