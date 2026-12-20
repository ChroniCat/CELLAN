use super::{Sheet, Structural};
use crate::style::{Border, StyleTable};
use crate::sync::{MAX_COLS, MAX_ROWS};

type Edges = [Border; 4];

/// Border changes for an inserted band. Whole-axis defaults stay compressed and
/// explicit exceptions are grouped by the runs on either side of the insertion.
pub(crate) struct InsertedBorders {
    pub(super) at: u32,
    n: u32,
    rows: bool,
    axis_edges: Edges,
    runs: Vec<(u32, u32, u16, Edges)>,
}

impl InsertedBorders {
    pub(crate) fn plan(sh: &Sheet, styles: &StyleTable, op: &Structural) -> Option<Self> {
        let (rows, at, n, limit) = match *op {
            Structural::InsertRows { at, n } => (true, at, n, MAX_COLS),
            Structural::InsertCols { at, n } => (false, at, n, MAX_ROWS),
            _ => return None,
        };
        if at == 0 || n == 0 {
            return None;
        }
        Self::plan_inner(sh, styles, rows, at - 1, at, at, n, limit)
    }

    /// Column plan for one inserted column at `at`, continuing borders between the
    /// `left` and `right` neighbors in the current coordinates. When `at == MAX_COLS - 1`
    /// and the original right neighbor was pushed past the sheet edge (which preflight
    /// only allows when that column carries no column/cell styles beyond `row_styles`),
    /// `right` may equal `at` (blank column inheriting `row_styles`).
    pub(crate) fn plan_between(sh: &Sheet, styles: &StyleTable, left: u32, right: u32, at: u32) -> Option<Self> {
        if right >= MAX_COLS || !(left < at && (at < right || (at == MAX_COLS - 1 && right == at))) {
            return None;
        }
        Self::plan_inner(sh, styles, false, left, right, at, 1, MAX_ROWS)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_inner(
        sh: &Sheet,
        styles: &StyleTable,
        rows: bool,
        left: u32,
        right: u32,
        at: u32,
        n: u32,
        limit: u32,
    ) -> Option<Self> {
        let (axis, cross) = if rows {
            (&sh.row_styles, &sh.col_styles)
        } else {
            (&sh.col_styles, &sh.row_styles)
        };
        // Only edges parallel to the insert direction can change owner along their length:
        // the right edge of B and the left edge of C describe the same vertical line.
        let (far, near) = if rows { (1, 0) } else { (3, 2) };
        let edges = |a_id: u16, b_id: u16, neighbor: Option<(u16, u16)>| {
            let (a, b) = (&styles.get(a_id).border, &styles.get(b_id).border);
            let mut result = std::array::from_fn(|i| {
                if a[i] == b[i] {
                    a[i]
                } else {
                    Border::default()
                }
            });
            if let Some((next_a, next_b)) = neighbor {
                let other_a = styles.get(next_a).border[near];
                let other_b = styles.get(next_b).border[near];
                if !a[far].is_none() && a[far] == other_b && b[far].is_none() && other_a.is_none() {
                    result[far] = a[far];
                } else if !b[far].is_none()
                    && b[far] == other_a
                    && a[far].is_none()
                    && other_b.is_none()
                {
                    result[far] = b[far];
                }
            }
            result
        };
        let first = axis.get(&left).copied().unwrap_or(0);
        let second = axis.get(&right).copied().unwrap_or(0);
        let axis_edges: Edges = edges(first, second, Some((first, second)));
        let axis_fill = axis_edges.iter().any(|e| !e.is_none());
        let mut cuts = vec![0, limit];
        for span in cross.spans() {
            cuts.extend([span.start, span.end + 1]);
        }
        if rows {
            sh.styles.visit_rect_style_runs((left, 0, right, limit - 1), |col, _, _, _| {
                cuts.extend([col, col + 1]);
                std::ops::ControlFlow::Continue(())
            });
        } else {
            sh.styles.visit_rect_style_runs((0, left, limit - 1, left), |_, lo, hi, _| {
                cuts.extend([lo, hi + 1]);
                std::ops::ControlFlow::Continue(())
            });
            if right != left {
                sh.styles.visit_rect_style_runs((0, right, limit - 1, right), |_, lo, hi, _| {
                    cuts.extend([lo, hi + 1]);
                    std::ops::ControlFlow::Continue(())
                });
            }
        }
        // A change at x also changes the shared edge of x-1 with x. One extra boundary
        // per run keeps evaluation sparse, including the outermost grid edge.
        let cut_count = cuts.len();
        for i in 0..cut_count {
            if cuts[i] > 0 {
                cuts.push(cuts[i] - 1);
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut runs: Vec<(u32, u32, u16, Edges)> = Vec::new();
        for bounds in cuts.windows(2) {
            let (lo, hi) = (bounds[0], bounds[1] - 1);
            let cross_id = cross.get(&lo).copied();
            let base = cross_id.unwrap_or(0);
            let inherited = if axis_fill && (rows || cross_id.is_none()) {
                (0, axis_edges)
            } else {
                (base, styles.get(base).border)
            };
            let neighbors = |x| {
                if rows {
                    (sh.style_of(left, x), sh.style_of(right, x))
                } else {
                    (sh.style_of(x, left), sh.style_of(x, right))
                }
            };
            let (a, b) = neighbors(lo);
            let wanted = edges(a, b, (lo + 1 < limit).then(|| neighbors(lo + 1)));
            if (base, wanted) == inherited {
                continue;
            }
            if let Some((_, end, prev_base, prev_edges)) = runs.last_mut()
                && *end + 1 == lo
                && *prev_base == base
                && *prev_edges == wanted
            {
                *end = hi;
            } else {
                runs.push((lo, hi, base, wanted));
            }
        }
        let mut axis_edges = axis_edges;
        if cross.is_empty()
            && let [(0, last, 0, borders)] = runs.as_slice()
            && *last == limit - 1
        {
            axis_edges = *borders;
            runs.clear();
        }
        (axis_edges.iter().any(|e| !e.is_none()) || !runs.is_empty()).then_some(Self {
            at,
            n,
            rows,
            axis_edges,
            runs,
        })
    }

    pub(crate) fn explicit_count(&self) -> u64 {
        self.runs
            .iter()
            .map(|(lo, hi, _, _)| u64::from(hi - lo + 1) * u64::from(self.n))
            .sum()
    }

    pub(crate) fn apply(self, sheet: &mut Sheet, styles: &mut StyleTable) {
        let mut style_id = |base: u16, border: Edges| {
            let mut st = styles.get(base).clone();
            st.border = border;
            styles.intern_derived(base, st)
        };
        let end = self.at + self.n - 1;
        if self.axis_edges.iter().any(|e| !e.is_none()) {
            let sid = style_id(0, self.axis_edges);
            if self.rows {
                sheet.set_row_style_range(self.at, end, sid);
            } else {
                sheet.set_col_style_range(self.at, end, sid);
            }
        }
        for (lo, hi, base, border) in self.runs {
            let sid = style_id(base, border);
            if self.rows {
                sheet.set_style_rect(self.at, lo, end, hi, sid);
            } else {
                sheet.set_style_rect(lo, self.at, hi, end, sid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Workbook, style::CellStyle, tx::AxisStructuralPatch};

    #[test]
    fn insert_rows_and_columns_continue_outline_and_grid_without_copying_caps() {
        let edge = Border {
            style: 5,
            color: [1, 80, 96],
        };
        for rows in [true, false] {
            let mut wb = Workbook::new_blank();
            for index in 0..4 {
                let mut st = CellStyle::default();
                st.bold = index == 0;
                let (parallel1, parallel2, cap) = if rows { (0, 1, 2) } else { (2, 3, 0) };
                st.border[parallel1] = edge;
                st.border[parallel2] = edge;
                if index == 0 {
                    st.border[cap] = edge;
                }
                let sid = wb.styles.intern(st);
                let (r, c) = if rows { (index, 2) } else { (2, index) };
                wb.sheets[0].set_style(r, c, sid);
            }
            let op = if rows {
                Structural::InsertRows { at: 1, n: 3 }
            } else {
                Structural::InsertCols { at: 1, n: 3 }
            };
            let patch = AxisStructuralPatch::prepare_with_inserted_borders(&wb, 0, op).unwrap();
            for forward in [true, false, true] {
                assert!(patch.apply(&mut wb, forward));
                if !forward {
                    continue;
                }
                for index in 1..4 {
                    let (r, c) = if rows { (index, 2) } else { (2, index) };
                    let inserted = wb.styles.get(wb.sheets[0].style_of(r, c));
                    let none = Border::default();
                    assert_eq!(
                        inserted.border,
                        if rows {
                            [edge, edge, none, none]
                        } else {
                            [none, none, edge, edge]
                        }
                    );
                    assert!(!inserted.bold);
                }
            }
        }
    }

    #[test]
    fn calculated_column_keeps_template_number_format_and_continues_only_matching_borders() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].tables.push(crate::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 2, 0),
            columns: vec!["Total".into()],
            column_ids: vec![1],
            header_row: true,
            ..Default::default()
        });
        let edge = Border {
            style: 4,
            color: [50, 10, 20],
        };
        wb.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: crate::model::Value::Empty,
                formula: Some("=1".into()),
            },
        );
        let mut template = CellStyle {
            format: "#,##0.00".into(),
            bold: true,
            ..Default::default()
        };
        template.border[0] = edge;
        template.border[2] = edge;
        let sid = wb.styles.intern(template.clone());
        wb.sheets[0].set_style(1, 0, sid);
        template.border[2] = Border::default();
        let expected = template.clone();
        template.bold = false;
        let sid = wb.styles.intern(template);
        wb.sheets[0].set_style(2, 0, sid);
        wb.sheets[0].set(
            2,
            0,
            crate::model::Cell {
                value: crate::model::Value::Empty,
                formula: Some("=2".into()),
            },
        );
        for (at, source_row) in [(1, 1), (3, 2)] {
            let op = Structural::InsertRows { at, n: 1 };
            let template = wb.styles.get(wb.sheets[0].style_of(source_row, 0));
            let patch =
                AxisStructuralPatch::prepare_with_inserted_borders(&wb, 0, op.clone()).unwrap();
            let mut local = wb.clone();
            let mut replica = wb.clone();
            crate::structural::apply_axis_edit(&mut local, 0, &op, true);
            assert!(patch.apply(&mut replica, true));
            for book in [&local, &replica] {
                assert_eq!(
                    book.styles.get(book.sheets[0].style_of(at, 0)),
                    template,
                    "first-body and append inserts must preserve their full template style"
                );
            }
        }
        let op = Structural::InsertRows { at: 2, n: 1 };
        let patch = AxisStructuralPatch::prepare_with_inserted_borders(&wb, 0, op.clone()).unwrap();
        let mut local = wb.clone();
        crate::structural::apply_axis_edit(&mut local, 0, &op, true);
        assert!(patch.apply(&mut wb, true));
        for book in [&wb, &local] {
            assert_eq!(book.sheets[0].formula_of(2, 0), Some("=1"));
            assert_eq!(book.styles.get(book.sheets[0].style_of(2, 0)), &expected);
        }
    }

    #[test]
    fn mixed_edge_owners_continue_once_across_inserted_rows_and_columns() {
        for rows in [true, false] {
            let mut wb = Workbook::new_blank();
            let edge = Border {
                style: 4,
                color: [11, 22, 33],
            };
            let (far, near) = if rows { (1, 0) } else { (3, 2) };
            let cell = |axis, cross| if rows { (axis, cross) } else { (cross, axis) };
            for (axis, cross, side) in [(1, 4, far), (2, 5, near), (1, 8, near), (2, 7, far)] {
                let mut style = CellStyle::default();
                style.border[side] = edge;
                let sid = wb.styles.intern(style);
                let (r, c) = cell(axis, cross);
                wb.sheets[0].set_style(r, c, sid);
            }
            let op = if rows {
                Structural::InsertRows { at: 2, n: 2 }
            } else {
                Structural::InsertCols { at: 2, n: 2 }
            };
            crate::structural::apply_axis_edit(&mut wb, 0, &op, true);
            for axis in 2..4 {
                for cross in 2..=9 {
                    let (r, c) = cell(axis, cross);
                    let mut expected = [Border::default(); 4];
                    if cross == 4 || cross == 7 {
                        expected[far] = edge;
                    }
                    assert_eq!(wb.styles.get(wb.sheets[0].style_of(r, c)).border, expected);
                }
            }
        }
    }

    #[test]
    fn insert_column_inherits_compressed_axis_borders_and_explicit_zero_exception() {
        let mut wb = Workbook::new_blank();
        let mut st = wb.styles.get(0).clone();
        st.set_all_borders(3, [13, 14, 15]);
        let sid = wb.styles.intern(st);
        wb.sheets[0].set_col_style_range(1, 3, sid);
        wb.sheets[0].set_style(400, 1, 0);
        let patch = AxisStructuralPatch::prepare_with_inserted_borders(
            &wb,
            0,
            Structural::InsertCols { at: 2, n: 2 },
        )
        .unwrap();
        assert_eq!(
            patch.forward_cells.len(),
            2,
            "only the two explicit zero exceptions need cell records"
        );
        // A replay must use the host's resolved styles even if adjacent columns differ here.
        let encoded = serde_json::to_string(&patch).unwrap();
        let patch: AxisStructuralPatch = serde_json::from_str(&encoded).unwrap();
        wb.sheets[0].set_col_style(1, 0);
        wb.sheets[0].set_col_style(2, 0);
        assert!(patch.apply(&mut wb, true));
        let sh = &wb.sheets[0];
        for col in 2..4 {
            assert_eq!(sh.style_of(MAX_ROWS - 1, col), sid);
            assert_eq!(sh.explicit_style_of(400, col), Some(0));
        }
        wb.sheets[0].set_col_style(2, 0);
        assert!(
            !patch.apply(&mut wb, false),
            "a peer changed an inserted column's default"
        );
        wb.sheets[0].set_col_style(2, sid);
        assert!(patch.apply(&mut wb, false));
    }
}
