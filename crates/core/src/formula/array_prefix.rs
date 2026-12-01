//! Evaluate large pointwise expressions on a shared prefix measured relative to
//! each range's origin. One genuinely empty trailing row/column represents the
//! unused remainder of that axis, even when the operands start on different rows.
use super::*;

type Dims = (usize, usize);

impl Calc<'_> {
    fn prefix_for_pointwise(
        &mut self,
        n: &Node,
        si: usize,
        shape: Dims,
        prefix: &mut Dims,
    ) -> Option<()> {
        match n {
            Node::Range(..) | Node::Name(_) | Node::ScopedName { .. } => {
                let rr = self.resolve_range_node(n, si)?;
                if rr.is_ext() || rr.is_3d() || rr.r1() < 0 || rr.c1() < 0 {
                    return None;
                }
                let sheet = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
                let (r1, c1, rows, cols) = (
                    rr.r1(),
                    rr.c1(),
                    rr.r2() - rr.r1() + 1,
                    rr.c2() - rr.c1() + 1,
                );
                let (mut r, mut c) = self.sheet_bounds(sheet);
                if rows > 256 && cols <= 256 {
                    r = (c1..c1 + cols)
                        .map(|c| self.col_max_row(sheet, c as u32))
                        .max()?;
                }
                if cols > 256 && rows <= 256 {
                    c = (r1..r1 + rows)
                        .filter_map(|r| {
                            self.wb.sheets[sheet].next_occupied_in_row(r as u32, c + 1, false)
                        })
                        .max()
                        .unwrap_or(0);
                }
                let used = |end: u32, start: i64, len: i64| {
                    (i64::from(end) - start + 2).clamp(1, len) as usize
                };
                // A shorter non-scalar axis switches from blank to #N/A at its
                // endpoint during broadcasting. Preserve that boundary.
                let needed = |size, extent, end, start| {
                    if size > 1 && size < extent {
                        size + 1
                    } else {
                        used(end, start, size as i64)
                    }
                };
                prefix.0 = prefix.0.max(needed(rows as usize, shape.0, r, r1));
                prefix.1 = prefix.1.max(needed(cols as usize, shape.1, c, c1));
            }
            Node::Array(r, c, _) => {
                prefix.0 = prefix.0.max(*r + usize::from(*r > 1 && *r < shape.0));
                prefix.1 = prefix.1.max(*c + usize::from(*c > 1 && *c < shape.1));
            }
            Node::Binary(_, l, r) => {
                self.prefix_for_pointwise(l, si, shape, prefix)?;
                self.prefix_for_pointwise(r, si, shape, prefix)?;
            }
            Node::Unary(_, n) | Node::Percent(n) => {
                self.prefix_for_pointwise(n, si, shape, prefix)?
            }
            Node::Func(f, args) => {
                if self
                    .env_stack
                    .iter()
                    .any(|env| env.contains_key(f.as_str()))
                {
                    return None;
                }
                for a in args {
                    self.prefix_for_pointwise(a, si, shape, prefix)?;
                }
            }
            Node::Empty | Node::Ref(_) | Node::Number(_) | Node::Text(_) | Node::Bool(_) => {}
            _ => return None,
        }
        Some(())
    }

    fn truncate_pointwise(&self, n: &mut Node, si: usize, prefix: Dims) {
        match n {
            Node::Range(..) | Node::Name(_) | Node::ScopedName { .. } => {
                let Some(rr) = self.resolve_range_node(n, si) else {
                    return;
                };
                let end_row = rr.r2().min(rr.r1() + prefix.0 as i64 - 1);
                let end_col = rr.c2().min(rr.c1() + prefix.1 as i64 - 1);
                let start = RefExpr {
                    row: rr.r1(),
                    col: rr.c1(),
                    row_abs: true,
                    col_abs: true,
                    sheet: rr.sheet.map(Cow::into_owned),
                    sheet2: None,
                    book: None,
                };
                let end = RefExpr {
                    row: end_row,
                    col: end_col,
                    ..start.clone()
                };
                *n = Node::Range(start, end);
            }
            Node::Binary(_, l, r) => {
                self.truncate_pointwise(l, si, prefix);
                self.truncate_pointwise(r, si, prefix);
            }
            Node::Unary(_, n) | Node::Percent(n) => self.truncate_pointwise(n, si, prefix),
            Node::Func(_, args) => {
                for a in args {
                    self.truncate_pointwise(a, si, prefix);
                }
            }
            _ => {}
        }
    }

    pub(super) fn filter_large_reference(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        let rr = self.resolve_range_node(&nodes[0], si)?;
        if rr.is_ext() || rr.is_3d() || rr.r1() < 0 || rr.c1() < 0 {
            return None;
        }
        let rows = (rr.r2() - rr.r1() + 1) as usize;
        let cols = (rr.c2() - rr.c1() + 1) as usize;
        if rows.saturating_mul(cols) <= MAX_ARRAY_CELLS {
            return None;
        }
        let source = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
        let (first_row, first_col) = (rr.r1() as u32, rr.c1() as u32);

        // Only the one-dimensional include argument needs materialization. The
        // bounds on the spill apply to the selected output, not the input range.
        let (mask, dims) = match self.compact_array_args(id, &nodes[1..2], si) {
            Some((mut args, dims)) => (args.pop()?, dims[0]),
            None => {
                let floor = self
                    .crop_floor
                    .replace(((MAX_ARRAY_ROWS - 1) as u32, (MAX_ARRAY_COLS - 1) as u32));
                let cap = self.crop_exact_rows.take();
                let arg = self.operand_block(&nodes[1], si);
                self.crop_exact_rows = cap;
                self.crop_floor = floor;
                let dims = functions::range_dims(&arg);
                (arg, dims)
            }
        };
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        let out = array::select_filter_cells((rows, cols), dims, &mask, |row, col| {
            self.range_reads += 1;
            self.cell_value(source, first_row + row as u32, first_col + col as u32)
                .scalar()
        });
        Some(match out {
            Ok(Some(value)) => value,
            Ok(None) => nodes
                .get(2)
                .map_or(FValue::Error(ErrKind::Calc), |fallback| {
                    self.eval_node(fallback, si)
                }),
            Err(e) => FValue::Error(e),
        })
    }

    pub(super) fn compact_array_args(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Option<(Vec<Arg>, Vec<Dims>)> {
        let dims: Vec<Dims> = nodes
            .iter()
            .map(|n| self.node_uncropped_dims(n, si))
            .collect::<Option<_>>()?;
        let mut shrink_rows = false;
        let mut shrink_cols = false;
        for &(r, c) in &dims {
            let area = r.saturating_mul(c);
            shrink_rows |= r == MAX_ARRAY_ROWS || r > 200_000 || (r > 256 && area > 4_000_000);
            shrink_cols |= c == MAX_ARRAY_COLS || (c > 256 && area > 200_000);
        }
        if !shrink_rows && !shrink_cols {
            return None;
        }

        // Keep at least two entries on a non-scalar axis so evaluation preserves
        // array semantics (e.g. the omitted branch of an array IF).
        let mut prefix = (2, 2);
        for (n, &shape) in nodes.iter().zip(&dims) {
            self.prefix_for_pointwise(n, si, shape, &mut prefix)?;
        }
        if !shrink_rows {
            prefix.0 = MAX_ARRAY_ROWS;
        }
        if !shrink_cols {
            prefix.1 = MAX_ARRAY_COLS;
        }
        let mut bounded = nodes.to_vec();
        for n in &mut bounded {
            self.truncate_pointwise(n, si, prefix);
        }
        let old_floor = self
            .crop_floor
            .replace(((MAX_ARRAY_ROWS - 1) as u32, (MAX_ARRAY_COLS - 1) as u32));
        let old_cap = self.crop_exact_rows.take();
        let args = self.function_args(id, &bounded, si);
        self.crop_exact_rows = old_cap;
        self.crop_floor = old_floor;
        Some((args, dims))
    }
}
