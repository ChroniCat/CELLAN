//! Read ranges shared by background and room color/icon sort validation.
use super::{CfBlock, CfKind};
use crate::{Workbook, formula::{Node, RuleFormulas}};

type Rect = (u32, u32, u32, u32);

// RuleFormulas shifts relative references from the first sqref cell. The two
// endpoint offsets cover all reads of a scalar expression on a key span.
fn visit_refs(
    node: &Node,
    offsets: Rect,
    sheet: usize,
    book: &Workbook,
    visit: &mut impl FnMut(usize, Rect, bool) -> bool,
) -> bool {
    match node {
        Node::Number(_) | Node::Text(_) | Node::Bool(_) => true,
        Node::Unary(_, n) | Node::Percent(n) => visit_refs(n, offsets, sheet, book, visit),
        Node::Binary(_, a, b) => visit_refs(a, offsets, sheet, book, visit)
            && visit_refs(b, offsets, sheet, book, visit),
        Node::Ref(r) if r.book.is_none() && r.sheet2.is_none() => {
            let index = match &r.sheet {
                None => sheet,
                Some(name) => {
                    let Some(i) = book.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(name))
                    else { return false };
                    i
                }
            };
            let row = |dr| r.row + if r.row_abs { 0 } else { i64::from(dr) };
            let col = |dc| r.col + if r.col_abs { 0 } else { i64::from(dc) };
            let (r1, c1, r2, c2) = (row(offsets.0), col(offsets.1), row(offsets.2), col(offsets.3));
            if r1 < 0 || c1 < 0 || r2 >= i64::from(crate::sync::MAX_ROWS)
                || c2 >= i64::from(crate::sync::MAX_COLS)
            {
                return false;
            }
            visit(index, (r1 as u32, c1 as u32, r2 as u32, c2 as u32), true)
        }
        _ => false,
    }
}

impl CfBlock {
    /// Visit the statistical ranges and direct formula references for key spans
    /// already intersected with this block. The last argument is true for a
    /// formula read, where the caller must also exclude untracked formula chains.
    /// False means the dependency set cannot be verified, or the visitor stopped.
    pub fn visit_sort_inputs(
        &self,
        book: &Workbook,
        sheet: usize,
        spans: impl Iterator<Item = Rect> + Clone,
        mut visit: impl FnMut(usize, Rect, bool) -> bool,
    ) -> bool {
        let Some(&(ar, ac, _, _)) = self.ranges.first() else { return false };
        // An icon or scale can use statistics from disjoint areas outside the sort.
        if self.rules.iter().any(|rule| matches!(rule.kind,
            CfKind::Top { .. } | CfKind::Avg { .. } | CfKind::Dup { .. }
                | CfKind::Scale { .. } | CfKind::Bar { .. } | CfKind::IconSet { .. }))
            && !self.ranges.iter().all(|&r| visit(sheet, r, false))
        {
            return false;
        }
        let mut formulas = RuleFormulas::default();
        self.rules.iter().all(|rule| {
            let mut valid = true;
            rule.kind.visit_formulas(|_, text| {
                if !valid || text.is_empty() { return; }
                valid = formulas.shifted(text.trim(), 0, 0).is_ok_and(|node| {
                    if !matches!(rule.kind, CfKind::Expr { .. } | CfKind::CellIs { .. }) {
                        // Color-scale, bar and icon thresholds never shift.
                        return visit_refs(&node, (0, 0, 0, 0), sheet, book, &mut visit);
                    }
                    spans.clone().all(|(r1, c1, r2, c2)| r1 >= ar && c1 >= ac
                        && visit_refs(&node, (r1 - ar, c1 - ac, r2 - ar, c2 - ac), sheet, book, &mut visit))
                });
            });
            valid
        })
    }
}
