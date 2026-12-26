//! Evaluate large pointwise expressions on a shared prefix measured relative to
//! each range's origin. One genuinely empty trailing row/column represents the
//! unused remainder of that axis, even when the operands start on different rows.
use super::*;

type Dims = (usize, usize);

#[derive(Clone, Copy)]
enum SparseUnary {
    Pos,
    Neg,
    Percent,
}

enum SparseFuncKind {
    ScalarLift(FuncName),
    IfError,
    IfNa,
    If,
}

enum SparseVecExpr {
    /// Column or 2D rectangle leaf:
    /// - `row_stride == true`: varies along rows (`r1 + row_off`); `false`: fixed row `r1` (broadcast row).
    /// - `col_stride == true`: varies along cols (`c1 + col_off`); `false`: fixed col `c1` (1D col / broadcast col).
    RangeLeaf {
        sheet: usize,
        r1: u32,
        c1: u32,
        row_stride: bool,
        col_stride: bool,
    },
    RowSeq {
        r1: u32,
    },
    Scalar(FValue),
    Unary {
        kind: SparseUnary,
        inner: Box<SparseVecExpr>,
    },
    Binary {
        op: BinOp,
        left: Box<SparseVecExpr>,
        right: Box<SparseVecExpr>,
    },
    Func {
        kind: SparseFuncKind,
        args: Vec<SparseVecExpr>,
    },
}

#[inline]
fn eval_sparse_unary(kind: SparseUnary, v: &FValue) -> FValue {
    match kind {
        SparseUnary::Pos => v.to_number().map(FValue::number).unwrap_or_else(FValue::Error),
        SparseUnary::Neg => v
            .to_number()
            .map(|x| FValue::number(-x))
            .unwrap_or_else(FValue::Error),
        SparseUnary::Percent => v
            .to_number()
            .map(|x| FValue::number(x / 100.0))
            .unwrap_or_else(FValue::Error),
    }
}

#[inline]
fn flip_cmp_op(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        other => other,
    }
}

fn collect_col_leaves(expr: &SparseVecExpr, out: &mut Vec<(usize, u32, u32)>) {
    match expr {
        SparseVecExpr::RangeLeaf {
            sheet,
            r1,
            c1,
            row_stride: true,
            col_stride: false,
        } => {
            let key = (*sheet, *r1, *c1);
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SparseVecExpr::RangeLeaf { .. } | SparseVecExpr::RowSeq { .. } | SparseVecExpr::Scalar(_) => {}
        SparseVecExpr::Unary { inner, .. } => collect_col_leaves(inner, out),
        SparseVecExpr::Binary { left, right, .. } => {
            collect_col_leaves(left, out);
            collect_col_leaves(right, out);
        }
        SparseVecExpr::Func { args, .. } => {
            for a in args {
                collect_col_leaves(a, out);
            }
        }
    }
}

/// Collect all row-varying leaves `(sheet, r1, c1, col_count)` for active-row pruning across 1D/2D expressions.
fn collect_row_leaves(
    expr: &SparseVecExpr,
    expected_cols: usize,
    out: &mut Vec<(usize, u32, u32, u32)>,
) {
    match expr {
        SparseVecExpr::RangeLeaf {
            sheet,
            r1,
            c1,
            row_stride: true,
            col_stride,
        } => {
            let cnt = if *col_stride { expected_cols as u32 } else { 1 };
            let key = (*sheet, *r1, *c1, cnt);
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SparseVecExpr::RangeLeaf { .. } | SparseVecExpr::RowSeq { .. } | SparseVecExpr::Scalar(_) => {}
        SparseVecExpr::Unary { inner, .. } => collect_row_leaves(inner, expected_cols, out),
        SparseVecExpr::Binary { left, right, .. } => {
            collect_row_leaves(left, expected_cols, out);
            collect_row_leaves(right, expected_cols, out);
        }
        SparseVecExpr::Func { args, .. } => {
            for a in args {
                collect_row_leaves(a, expected_cols, out);
            }
        }
    }
}

fn eval_sparse_func_scalar(
    ctx: functions::EvalCtx,
    kind: &SparseFuncKind,
    vals: &[FValue],
) -> FValue {
    match kind {
        SparseFuncKind::ScalarLift(name) => {
            let cell_args: Vec<Arg> = vals.iter().cloned().map(Arg::Val).collect();
            match functions::call_id_in(ctx, name.id(), name.as_str(), &cell_args) {
                FValue::Array(sub) if sub.rows > 1 || sub.cols > 1 => FValue::Error(ErrKind::Calc),
                FValue::Array(sub) => sub.data.first().cloned().unwrap_or(FValue::Empty),
                other => other,
            }
        }
        SparseFuncKind::IfError => {
            let v = vals.first().cloned().unwrap_or(FValue::Empty);
            if v.is_error() {
                vals.get(1).cloned().unwrap_or(FValue::Empty)
            } else {
                v
            }
        }
        SparseFuncKind::IfNa => {
            let v = vals.first().cloned().unwrap_or(FValue::Empty);
            if matches!(v, FValue::Error(ErrKind::Na)) {
                vals.get(1).cloned().unwrap_or(FValue::Empty)
            } else {
                v
            }
        }
        SparseFuncKind::If => {
            let cond = vals.first().unwrap_or(&FValue::Empty);
            match cond.to_bool() {
                Ok(true) => vals.get(1).cloned().unwrap_or(FValue::Number(0.0)),
                Ok(false) => vals.get(2).cloned().unwrap_or(FValue::Bool(false)),
                Err(e) => FValue::Error(e),
            }
        }
    }
}

fn first_unoccupied_offset(sorted_occ: &[usize], len: usize) -> Option<usize> {
    if sorted_occ.len() >= len {
        return None;
    }
    let mut expected = 0usize;
    for &off in sorted_occ {
        if off > expected {
            return Some(expected);
        }
        expected = off + 1;
    }
    (expected < len).then_some(expected)
}

fn eval_row_seq_indices(expr: &SparseVecExpr, len: usize) -> Option<Result<Vec<usize>, ErrKind>> {
    match expr {
        SparseVecExpr::Unary { inner, .. } => eval_row_seq_indices(inner, len),
        SparseVecExpr::Binary {
            op: BinOp::Mul,
            left,
            right,
        } => {
            let lhs = eval_row_seq_indices(left, len)?;
            let rhs = eval_row_seq_indices(right, len)?;
            let lvec = match lhs {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let rvec = match rhs {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let mut inter = Vec::new();
            let (mut i, mut j) = (0usize, 0usize);
            while i < lvec.len() && j < rvec.len() {
                match lvec[i].cmp(&rvec[j]) {
                    std::cmp::Ordering::Equal => {
                        inter.push(lvec[i]);
                        i += 1;
                        j += 1;
                    }
                    std::cmp::Ordering::Less => i += 1,
                    std::cmp::Ordering::Greater => j += 1,
                }
            }
            Some(Ok(inter))
        }
        SparseVecExpr::Binary { op, left, right }
            if matches!(
                op,
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
            ) =>
        {
            let (r1, cmp_op, scalar) = match (left.as_ref(), right.as_ref()) {
                (SparseVecExpr::RowSeq { r1 }, SparseVecExpr::Scalar(s)) => (*r1, *op, s),
                (SparseVecExpr::Scalar(s), SparseVecExpr::RowSeq { r1 }) => {
                    (*r1, flip_cmp_op(*op), s)
                }
                _ => return None,
            };
            match scalar {
                FValue::Error(e) => Some(Err(*e)),
                FValue::Text(_) | FValue::Bool(_) => match cmp_op {
                    // Numbers are strictly less than Text and Bool in Excel comparison order.
                    BinOp::Eq | BinOp::Gt | BinOp::Ge => Some(Ok(Vec::new())),
                    BinOp::Lt | BinOp::Le | BinOp::Ne => {
                        (len <= 4_096).then(|| Ok((0..len).collect()))
                    }
                    _ => None,
                },
                FValue::Number(_) | FValue::Empty => {
                    let x = match scalar {
                        FValue::Number(n) => *n,
                        _ => 0.0,
                    };
                    if x.is_nan() {
                        return None;
                    }
                    let lo_row = i64::from(r1) + 1;
                    let hi_row = lo_row + len as i64 - 1;
                    let lo_f = lo_row as f64;
                    let hi_f = hi_row as f64;
                    let eq_row = if x.is_finite() && x >= lo_f - 1.0 && x <= hi_f + 1.0 {
                        let cand = x.round() as i64;
                        if cand >= lo_row
                            && cand <= hi_row
                            && cmp_f64_excel(cand as f64, x).is_eq()
                        {
                            Some(cand)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    match cmp_op {
                        BinOp::Eq => {
                            if let Some(r) = eq_row {
                                Some(Ok(vec![(r - lo_row) as usize]))
                            } else {
                                Some(Ok(Vec::new()))
                            }
                        }
                        BinOp::Ne => {
                            if len > 4_096 {
                                return None;
                            }
                            let skip = eq_row.map(|r| (r - lo_row) as usize);
                            Some(Ok((0..len).filter(|&i| Some(i) != skip).collect()))
                        }
                        BinOp::Lt | BinOp::Le => {
                            if x < lo_f - 1.0 {
                                return Some(Ok(Vec::new()));
                            }
                            let mut max_row = if x > hi_f + 1.0 {
                                hi_row
                            } else {
                                (x.floor() as i64).clamp(lo_row - 1, hi_row)
                            };
                            if cmp_op == BinOp::Lt {
                                while max_row >= lo_row && !cmp_f64_excel(max_row as f64, x).is_lt() {
                                    max_row -= 1;
                                }
                                while max_row + 1 <= hi_row
                                    && cmp_f64_excel((max_row + 1) as f64, x).is_lt()
                                {
                                    max_row += 1;
                                }
                            } else {
                                while max_row >= lo_row && cmp_f64_excel(max_row as f64, x).is_gt() {
                                    max_row -= 1;
                                }
                                while max_row + 1 <= hi_row
                                    && !cmp_f64_excel((max_row + 1) as f64, x).is_gt()
                                {
                                    max_row += 1;
                                }
                            }
                            if max_row < lo_row {
                                return Some(Ok(Vec::new()));
                            }
                            let count = (max_row - lo_row + 1) as usize;
                            (count <= 4_096).then(|| Ok((0..count).collect()))
                        }
                        BinOp::Gt | BinOp::Ge => {
                            if x > hi_f + 1.0 {
                                return Some(Ok(Vec::new()));
                            }
                            let mut min_row = if x < lo_f - 1.0 {
                                lo_row
                            } else {
                                (x.ceil() as i64).clamp(lo_row, hi_row + 1)
                            };
                            if cmp_op == BinOp::Gt {
                                while min_row <= hi_row && !cmp_f64_excel(min_row as f64, x).is_gt() {
                                    min_row += 1;
                                }
                                while min_row - 1 >= lo_row
                                    && cmp_f64_excel((min_row - 1) as f64, x).is_gt()
                                {
                                    min_row -= 1;
                                }
                            } else {
                                while min_row <= hi_row && cmp_f64_excel(min_row as f64, x).is_lt() {
                                    min_row += 1;
                                }
                                while min_row - 1 >= lo_row
                                    && !cmp_f64_excel((min_row - 1) as f64, x).is_lt()
                                {
                                    min_row -= 1;
                                }
                            }
                            if min_row > hi_row {
                                return Some(Ok(Vec::new()));
                            }
                            let start = (min_row - lo_row) as usize;
                            let count = len - start;
                            (count <= 4_096).then(|| Ok((start..len).collect()))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

impl Calc<'_> {
    fn eval_sparse_empty_at_col(&mut self, expr: &SparseVecExpr, col_off: usize) -> FValue {
        match expr {
            SparseVecExpr::RangeLeaf { row_stride: true, .. } => FValue::Empty,
            SparseVecExpr::RangeLeaf {
                sheet,
                r1,
                c1,
                row_stride: false,
                col_stride,
            } => {
                let col = if *col_stride { *c1 + col_off as u32 } else { *c1 };
                self.cell_value(*sheet, *r1, col).scalar()
            }
            SparseVecExpr::RowSeq { .. } => FValue::Error(ErrKind::Value),
            SparseVecExpr::Scalar(v) => v.clone(),
            SparseVecExpr::Unary { kind, inner } => {
                let v = self.eval_sparse_empty_at_col(inner, col_off);
                eval_sparse_unary(*kind, &v)
            }
            SparseVecExpr::Binary { op, left, right } => {
                let lv = self.eval_sparse_empty_at_col(left, col_off);
                let rv = self.eval_sparse_empty_at_col(right, col_off);
                bin_scalar(*op, &lv, &rv)
            }
            SparseVecExpr::Func { kind, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_sparse_empty_at_col(a, col_off));
                    if self.requested.is_some() {
                        return FValue::Error(ErrKind::Ref);
                    }
                }
                eval_sparse_func_scalar(self.ctx, kind, &vals)
            }
        }
    }

    fn sparse_vec_shape(
        &self,
        node: &Node,
        si: usize,
        expected_rows: usize,
        expected_cols: usize,
        allow_row_seq: bool,
    ) -> Option<(bool, bool)> {
        match node {
            Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Empty => Some((false, false)),
            Node::Ref(_) => Some((false, false)),
            Node::Range(..) | Node::Name(_) | Node::ScopedName { .. } => {
                if let Some(rr) = self.resolve_range_node(node, si) {
                    if rr.is_ext() || rr.is_3d() || rr.r1() < 0 || rr.c1() < 0 {
                        return None;
                    }
                    let rows = (rr.r2() - rr.r1() + 1) as usize;
                    let cols = (rr.c2() - rr.c1() + 1) as usize;
                    if rows == 1 && cols == 1 {
                        return Some((false, false));
                    }
                    if (rows == expected_rows && (cols == expected_cols || cols == 1))
                        || (rows == 1 && cols == expected_cols)
                    {
                        self.sheet_index(rr.sheet.as_deref(), si).ok()?;
                        return Some((true, false));
                    }
                    return None;
                }
                if matches!(node, Node::Name(_) | Node::ScopedName { .. })
                    && self.node_uncropped_dims(node, si) == Some((1, 1))
                {
                    return Some((false, false));
                }
                None
            }
            Node::Unary(_, inner) | Node::Percent(inner) => {
                self.sparse_vec_shape(inner, si, expected_rows, expected_cols, allow_row_seq)
            }
            Node::Binary(_, l, r) => {
                let (lhv, lhr) =
                    self.sparse_vec_shape(l, si, expected_rows, expected_cols, allow_row_seq)?;
                let (rhv, rhr) =
                    self.sparse_vec_shape(r, si, expected_rows, expected_cols, allow_row_seq)?;
                Some((lhv || rhv, lhr || rhr))
            }
            Node::Func(fname, args) => {
                if self.env_stack.iter().any(|e| e.contains_key(fname.as_str())) {
                    return None;
                }
                let id = fname.id();
                if allow_row_seq
                    && fname.as_str() == "ROW"
                    && args.len() == 1
                    && expected_cols == 1
                    && !is_3d_ref_node(&args[0])
                {
                    if let Some(rr) = self.resolve_range_node(&args[0], si)
                        && !rr.is_ext()
                        && !rr.is_3d()
                        && rr.r1() >= 0
                        && rr.c1() >= 0
                        && rr.r2() <= 1_048_575
                        && rr.c2() <= 16_383
                        && (rr.r2() - rr.r1() + 1) as usize == expected_rows
                        && self.sheet_index(rr.sheet.as_deref(), si).is_ok()
                    {
                        return Some((true, true));
                    }
                    return None;
                }
                if (supports_scalar_array_lift(id)
                    || supports_extra_scalar_array_lift(fname.as_str()))
                    && !id.is_nondeterministic_volatile()
                    && !id.is_position_or_layout()
                    && !id.is_volatile_ref()
                {
                    let mut any_vec = false;
                    let mut any_row_seq = false;
                    for a in args {
                        let (hv, hr) = self.sparse_vec_shape(
                            a,
                            si,
                            expected_rows,
                            expected_cols,
                            allow_row_seq,
                        )?;
                        any_vec |= hv;
                        any_row_seq |= hr;
                    }
                    return Some((any_vec, any_row_seq));
                }
                if matches!(id, FuncId::IfError | FuncId::IfNa) && args.len() == 2 {
                    let (hv0, hr0) = self.sparse_vec_shape(
                        &args[0],
                        si,
                        expected_rows,
                        expected_cols,
                        allow_row_seq,
                    )?;
                    let (hv1, hr1) = self.sparse_vec_shape(
                        &args[1],
                        si,
                        expected_rows,
                        expected_cols,
                        allow_row_seq,
                    )?;
                    if hv0 {
                        return Some((true, hr0 || hr1));
                    }
                    if !hv1 {
                        return Some((false, false));
                    }
                    return None;
                }
                if id == FuncId::If && (2..=3).contains(&args.len()) {
                    let (hv0, hr0) = self.sparse_vec_shape(
                        &args[0],
                        si,
                        expected_rows,
                        expected_cols,
                        allow_row_seq,
                    )?;
                    if hv0 {
                        let (_, hr1) = self.sparse_vec_shape(
                            &args[1],
                            si,
                            expected_rows,
                            expected_cols,
                            allow_row_seq,
                        )?;
                        let (_, hr2) = if let Some(a2) = args.get(2) {
                            self.sparse_vec_shape(
                                a2,
                                si,
                                expected_rows,
                                expected_cols,
                                allow_row_seq,
                            )?
                        } else {
                            (false, false)
                        };
                        return Some((true, hr0 || hr1 || hr2));
                    }
                    if self.node_uncropped_dims(node, si) == Some((1, 1)) {
                        return Some((false, false));
                    }
                    return None;
                }
                if self.node_uncropped_dims(node, si) == Some((1, 1)) {
                    return Some((false, false));
                }
                None
            }
            _ => None,
        }
    }

    fn build_sparse_vec_expr(
        &mut self,
        node: &Node,
        si: usize,
        expected_rows: usize,
        expected_cols: usize,
        allow_row_seq: bool,
    ) -> Option<SparseVecExpr> {
        match node {
            Node::Number(n) => Some(SparseVecExpr::Scalar(FValue::number(*n))),
            Node::Text(s) => Some(SparseVecExpr::Scalar(FValue::Text(s.clone().into()))),
            Node::Bool(b) => Some(SparseVecExpr::Scalar(FValue::Bool(*b))),
            Node::Empty => Some(SparseVecExpr::Scalar(FValue::Empty)),
            Node::Ref(_) => {
                let v = self.eval_node(node, si);
                if self.requested.is_some()
                    || matches!(v, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                {
                    return None;
                }
                Some(SparseVecExpr::Scalar(v.scalar()))
            }
            Node::Range(..) | Node::Name(_) | Node::ScopedName { .. } => {
                if let Some(rr) = self.resolve_range_node(node, si) {
                    let rows = (rr.r2() - rr.r1() + 1) as usize;
                    let cols = (rr.c2() - rr.c1() + 1) as usize;
                    if rows == 1 && cols == 1 {
                        let v = self.eval_node(node, si);
                        if self.requested.is_some()
                            || matches!(v, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                        {
                            return None;
                        }
                        return Some(SparseVecExpr::Scalar(v.scalar()));
                    }
                    let sheet = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
                    return Some(SparseVecExpr::RangeLeaf {
                        sheet,
                        r1: rr.r1() as u32,
                        c1: rr.c1() as u32,
                        row_stride: rows > 1,
                        col_stride: cols > 1,
                    });
                }
                let v = self.eval_node(node, si);
                if self.requested.is_some()
                    || matches!(v, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                {
                    return None;
                }
                Some(SparseVecExpr::Scalar(v.scalar()))
            }
            Node::Unary(neg, inner) => {
                let e = self.build_sparse_vec_expr(
                    inner,
                    si,
                    expected_rows,
                    expected_cols,
                    allow_row_seq,
                )?;
                let kind = if *neg {
                    SparseUnary::Neg
                } else {
                    SparseUnary::Pos
                };
                if let SparseVecExpr::Scalar(v) = e {
                    return Some(SparseVecExpr::Scalar(eval_sparse_unary(kind, &v)));
                }
                Some(SparseVecExpr::Unary {
                    kind,
                    inner: Box::new(e),
                })
            }
            Node::Percent(inner) => {
                let e = self.build_sparse_vec_expr(
                    inner,
                    si,
                    expected_rows,
                    expected_cols,
                    allow_row_seq,
                )?;
                if let SparseVecExpr::Scalar(v) = e {
                    return Some(SparseVecExpr::Scalar(eval_sparse_unary(
                        SparseUnary::Percent,
                        &v,
                    )));
                }
                Some(SparseVecExpr::Unary {
                    kind: SparseUnary::Percent,
                    inner: Box::new(e),
                })
            }
            Node::Binary(op, l, r) => {
                let le = self.build_sparse_vec_expr(
                    l,
                    si,
                    expected_rows,
                    expected_cols,
                    allow_row_seq,
                )?;
                let re = self.build_sparse_vec_expr(
                    r,
                    si,
                    expected_rows,
                    expected_cols,
                    allow_row_seq,
                )?;
                if let (SparseVecExpr::Scalar(lv), SparseVecExpr::Scalar(rv)) = (&le, &re) {
                    return Some(SparseVecExpr::Scalar(bin_scalar(*op, lv, rv)));
                }
                Some(SparseVecExpr::Binary {
                    op: *op,
                    left: Box::new(le),
                    right: Box::new(re),
                })
            }
            Node::Func(fname, args) => {
                if allow_row_seq
                    && fname.as_str() == "ROW"
                    && args.len() == 1
                    && expected_cols == 1
                    && !is_3d_ref_node(&args[0])
                    && let Some(rr) = self.resolve_range_node(&args[0], si)
                    && !rr.is_ext()
                    && !rr.is_3d()
                    && rr.r1() >= 0
                    && rr.c1() >= 0
                    && rr.r2() <= 1_048_575
                    && rr.c2() <= 16_383
                    && self.sheet_index(rr.sheet.as_deref(), si).is_ok()
                {
                    return Some(SparseVecExpr::RowSeq {
                        r1: rr.r1() as u32,
                    });
                }
                let id = fname.id();
                if (supports_scalar_array_lift(id)
                    || supports_extra_scalar_array_lift(fname.as_str()))
                    && !id.is_nondeterministic_volatile()
                    && !id.is_position_or_layout()
                    && !id.is_volatile_ref()
                {
                    let mut built_args = Vec::with_capacity(args.len());
                    let mut all_scalar = true;
                    for a in args {
                        let ba = self.build_sparse_vec_expr(
                            a,
                            si,
                            expected_rows,
                            expected_cols,
                            allow_row_seq,
                        )?;
                        if !matches!(ba, SparseVecExpr::Scalar(_)) {
                            all_scalar = false;
                        }
                        built_args.push(ba);
                    }
                    let kind = SparseFuncKind::ScalarLift(fname.clone());
                    if all_scalar {
                        let vals: Vec<FValue> = built_args
                            .into_iter()
                            .map(|e| match e {
                                SparseVecExpr::Scalar(v) => v,
                                _ => unreachable!(),
                            })
                            .collect();
                        return Some(SparseVecExpr::Scalar(eval_sparse_func_scalar(
                            self.ctx, &kind, &vals,
                        )));
                    }
                    return Some(SparseVecExpr::Func {
                        kind,
                        args: built_args,
                    });
                }
                if matches!(id, FuncId::IfError | FuncId::IfNa) && args.len() == 2 {
                    let a0 = self.build_sparse_vec_expr(
                        &args[0],
                        si,
                        expected_rows,
                        expected_cols,
                        allow_row_seq,
                    )?;
                    if !matches!(a0, SparseVecExpr::Scalar(_)) {
                        let a1 = self.build_sparse_vec_expr(
                            &args[1],
                            si,
                            expected_rows,
                            expected_cols,
                            allow_row_seq,
                        )?;
                        let kind = if id == FuncId::IfNa {
                            SparseFuncKind::IfNa
                        } else {
                            SparseFuncKind::IfError
                        };
                        return Some(SparseVecExpr::Func {
                            kind,
                            args: vec![a0, a1],
                        });
                    }
                }
                if id == FuncId::If && (2..=3).contains(&args.len()) {
                    let a0 = self.build_sparse_vec_expr(
                        &args[0],
                        si,
                        expected_rows,
                        expected_cols,
                        allow_row_seq,
                    )?;
                    if !matches!(a0, SparseVecExpr::Scalar(_)) {
                        let a1 = if matches!(args[1], Node::Empty) {
                            SparseVecExpr::Scalar(FValue::Number(0.0))
                        } else {
                            self.build_sparse_vec_expr(
                                &args[1],
                                si,
                                expected_rows,
                                expected_cols,
                                allow_row_seq,
                            )?
                        };
                        let a2 = match args.get(2) {
                            None => SparseVecExpr::Scalar(FValue::Bool(false)),
                            Some(Node::Empty) => SparseVecExpr::Scalar(FValue::Number(0.0)),
                            Some(n2) => self.build_sparse_vec_expr(
                                n2,
                                si,
                                expected_rows,
                                expected_cols,
                                allow_row_seq,
                            )?,
                        };
                        return Some(SparseVecExpr::Func {
                            kind: SparseFuncKind::If,
                            args: vec![a0, a1, a2],
                        });
                    }
                }
                let v = self.eval_node(node, si);
                if self.requested.is_some()
                    || matches!(v, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                {
                    return None;
                }
                Some(SparseVecExpr::Scalar(v.scalar()))
            }
            _ => None,
        }
    }

    fn collect_sparse_col_offsets(
        &self,
        leaves: &[(usize, u32, u32)],
        len: usize,
        max_sparse: usize,
    ) -> Option<Vec<usize>> {
        let mut offs = Vec::new();
        for &(sheet_idx, r1, col) in leaves {
            let r2 = r1 + len as u32 - 1;
            let sheet = self.wb.sheets.get(sheet_idx)?;
            for p in sheet.cf_pages((r1, col, r2, col)) {
                let base = p.page * crate::store::PAGE_ROWS;
                match p.cells.as_ref() {
                    crate::store::ColSlab::Numbers(n) => {
                        for ro in p.start..p.end {
                            if (n.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                offs.push((base + ro as u32 - r1) as usize);
                            }
                        }
                    }
                    crate::store::ColSlab::Values(vs) => {
                        for ro in p.start..p.end {
                            if (vs.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                offs.push((base + ro as u32 - r1) as usize);
                            }
                        }
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        let pm = cs.row_mask();
                        for ro in p.start..p.end {
                            if (pm[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                offs.push((base + ro as u32 - r1) as usize);
                            }
                        }
                    }
                }
                if offs.len() > max_sparse.saturating_mul(leaves.len().max(1)) {
                    return None;
                }
            }
        }
        if leaves.len() > 1 {
            offs.sort_unstable();
            offs.dedup();
        }
        (offs.len() <= max_sparse).then_some(offs)
    }

    fn eval_sparse_at(&mut self, expr: &SparseVecExpr, off: usize) -> FValue {
        match expr {
            SparseVecExpr::RangeLeaf {
                sheet,
                r1,
                c1,
                row_stride,
                ..
            } => {
                self.range_reads += 1;
                let row = if *row_stride { *r1 + off as u32 } else { *r1 };
                self.cell_value(*sheet, row, *c1).scalar()
            }
            SparseVecExpr::RowSeq { r1 } => FValue::number((*r1 as usize + off + 1) as f64),
            SparseVecExpr::Scalar(v) => v.clone(),
            SparseVecExpr::Unary { kind, inner } => {
                let v = self.eval_sparse_at(inner, off);
                if self.requested.is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
                eval_sparse_unary(*kind, &v)
            }
            SparseVecExpr::Binary { op, left, right } => {
                let lv = self.eval_sparse_at(left, off);
                if self.requested.is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
                let rv = self.eval_sparse_at(right, off);
                if self.requested.is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
                bin_scalar(*op, &lv, &rv)
            }
            SparseVecExpr::Func { kind, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_sparse_at(a, off));
                    if self.requested.is_some() {
                        return FValue::Error(ErrKind::Ref);
                    }
                }
                eval_sparse_func_scalar(self.ctx, kind, &vals)
            }
        }
    }

    fn try_sparse_filter_indices(
        &mut self,
        include_node: &Node,
        rows: usize,
        si: usize,
    ) -> Option<Result<Vec<usize>, ErrKind>> {
        if rows <= 256 || self.requested.is_some() {
            return None;
        }
        let (has_vec, has_row_seq) = self.sparse_vec_shape(include_node, si, rows, 1, true)?;
        if !has_vec {
            return None;
        }
        let expr = self.build_sparse_vec_expr(include_node, si, rows, 1, true)?;
        if has_row_seq {
            return eval_row_seq_indices(&expr, rows);
        }
        let mut leaves = Vec::new();
        collect_col_leaves(&expr, &mut leaves);
        if leaves.is_empty() {
            return None;
        }
        let occ = self.collect_sparse_col_offsets(&leaves, rows, rows / 4)?;
        let default_val = self.eval_sparse_empty_at_col(&expr, 0);
        if self.requested.is_some() {
            return Some(Err(ErrKind::Ref));
        }
        let first_empty = first_unoccupied_offset(&occ, rows);
        match default_val.to_bool() {
            Err(default_err) => {
                let scan_limit = first_empty.unwrap_or(rows);
                for &off in &occ {
                    if off >= scan_limit {
                        break;
                    }
                    let v = self.eval_sparse_at(&expr, off);
                    if self.requested.is_some() {
                        return Some(Err(ErrKind::Ref));
                    }
                    if let Err(e) = v.to_bool() {
                        return Some(Err(e));
                    }
                }
                if first_empty.is_some() {
                    Some(Err(default_err))
                } else {
                    Some(Ok(Vec::new()))
                }
            }
            Ok(true) => None,
            Ok(false) => {
                let mut keep = Vec::new();
                for &off in &occ {
                    let v = self.eval_sparse_at(&expr, off);
                    if self.requested.is_some() {
                        return Some(Err(ErrKind::Ref));
                    }
                    match v.to_bool() {
                        Ok(true) => keep.push(off),
                        Ok(false) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Some(Ok(keep))
            }
        }
    }
}

const CHUNK_MAX: usize = crate::store::PAGE_ROWS as usize;

#[inline]
fn chunk_valid_mask(n: usize) -> [u64; 4] {
    debug_assert!(n <= CHUNK_MAX);
    let mut m = [0u64; 4];
    for w in 0..4 {
        let bit_lo = w * 64;
        if bit_lo >= n {
            break;
        }
        let rem = n - bit_lo;
        m[w] = if rem >= 64 { !0u64 } else { (1u64 << rem) - 1 };
    }
    m
}

#[inline]
fn mask_and(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    [a[0] & b[0], a[1] & b[1], a[2] & b[2], a[3] & b[3]]
}

#[inline]
fn mask_is_zero(m: [u64; 4]) -> bool {
    (m[0] | m[1] | m[2] | m[3]) == 0
}

#[inline]
fn mask_count(m: [u64; 4]) -> u32 {
    m[0].count_ones() + m[1].count_ones() + m[2].count_ones() + m[3].count_ones()
}

#[inline]
fn shift_present_mask(present: &[u64; 4], s_off: usize, n: usize) -> [u64; 4] {
    if s_off == 0 {
        return mask_and(*present, chunk_valid_mask(n));
    }
    let word_shift = s_off >> 6;
    let bit_shift = s_off & 63;
    let mut out = [0u64; 4];
    for w in 0..4 {
        let src = w + word_shift;
        if src >= 4 {
            break;
        }
        let lo = present[src] >> bit_shift;
        let hi = if bit_shift != 0 && src + 1 < 4 {
            present[src + 1] << (64 - bit_shift)
        } else {
            0
        };
        out[w] = lo | hi;
    }
    mask_and(out, chunk_valid_mask(n))
}

#[inline]
fn cmp_f64_excel(x: f64, y: f64) -> std::cmp::Ordering {
    let scale = x.abs().max(y.abs());
    let both_exact_int = x.fract() == 0.0 && y.fract() == 0.0;
    if !both_exact_int && scale > 0.0 && (x - y).abs() <= scale * (2.0 * f64::EPSILON) {
        std::cmp::Ordering::Equal
    } else {
        x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
    }
}

#[inline]
fn cmp_ord_matches(op: BinOp, ord: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering::*;
    match op {
        BinOp::Eq => ord == Equal,
        BinOp::Ne => ord != Equal,
        BinOp::Lt => ord == Less,
        BinOp::Le => ord != Greater,
        BinOp::Gt => ord == Greater,
        _ => ord != Less,
    }
}

fn sparse_expr_depth(expr: &SparseVecExpr) -> usize {
    match expr {
        SparseVecExpr::RangeLeaf { .. }
        | SparseVecExpr::RowSeq { .. }
        | SparseVecExpr::Scalar(_) => 1,
        SparseVecExpr::Unary { inner, .. } => 1 + sparse_expr_depth(inner),
        SparseVecExpr::Binary { left, right, .. } => {
            1 + sparse_expr_depth(left).max(sparse_expr_depth(right))
        }
        SparseVecExpr::Func { args, .. } => {
            1 + args.iter().map(sparse_expr_depth).max().unwrap_or(0)
        }
    }
}

enum ChunkVal {
    AllEmpty,
    Scalar(FValue),
    /// Boolean vector (bit = true/false); ignored as 0 at top-level SUMPRODUCT, coerced to 1/0 in arithmetic.
    BoolMask([u64; 4]),
    /// Numeric 1.0 where bit=1, 0.0 where bit=0 (guaranteed finite, error-free).
    ZeroOneMask([u64; 4]),
    /// Numeric -1.0 where bit=1, 0.0 where bit=0 (guaranteed finite, error-free).
    NegZeroOneMask([u64; 4]),
    /// Every element `0..n` is a finite `FValue::Number`.
    AllNums([f64; CHUNK_MAX]),
    /// Elements with `present` bit=1 are finite `FValue::Number(vals[i])`; bit=0 are `FValue::Empty` (`vals[i] == 0.0`).
    SparseNums {
        vals: [f64; CHUNK_MAX],
        present: [u64; 4],
    },
    /// General fallback for mixed/text/error/cross-page chunks (len == n <= 256).
    Mixed(Vec<FValue>),
}

impl ChunkVal {
    #[inline]
    fn get_fvalue(&self, i: usize) -> FValue {
        match self {
            ChunkVal::AllEmpty => FValue::Empty,
            ChunkVal::Scalar(s) => s.clone(),
            ChunkVal::BoolMask(m) => FValue::Bool((m[i >> 6] & (1u64 << (i & 63))) != 0),
            ChunkVal::ZeroOneMask(m) => {
                FValue::Number(if (m[i >> 6] & (1u64 << (i & 63))) != 0 { 1.0 } else { 0.0 })
            }
            ChunkVal::NegZeroOneMask(m) => {
                FValue::Number(if (m[i >> 6] & (1u64 << (i & 63))) != 0 { -1.0 } else { 0.0 })
            }
            ChunkVal::AllNums(vals) => FValue::Number(vals[i]),
            ChunkVal::SparseNums { vals, present } => {
                if (present[i >> 6] & (1u64 << (i & 63))) != 0 {
                    FValue::Number(vals[i])
                } else {
                    FValue::Empty
                }
            }
            ChunkVal::Mixed(v) => v[i].clone(),
        }
    }

    #[inline]
    fn is_guaranteed_numeric_coercible(&self) -> bool {
        match self {
            ChunkVal::AllEmpty
            | ChunkVal::BoolMask(_)
            | ChunkVal::ZeroOneMask(_)
            | ChunkVal::NegZeroOneMask(_)
            | ChunkVal::AllNums(_)
            | ChunkVal::SparseNums { .. } => true,
            ChunkVal::Scalar(v) => {
                matches!(v, FValue::Empty | FValue::Bool(_))
                    || matches!(v, FValue::Number(x) if x.is_finite())
            }
            ChunkVal::Mixed(_) => false,
        }
    }

    /// Top-level SUMPRODUCT element value (`Error -> Err`, `Number(n) -> Ok(n)`, others -> `Ok(0.0)`).
    #[inline]
    fn sumproduct_cell_num(&self, i: usize) -> Result<f64, ErrKind> {
        match self {
            ChunkVal::AllEmpty | ChunkVal::BoolMask(_) => Ok(0.0),
            ChunkVal::Scalar(v) => match v {
                FValue::Error(e) => Err(*e),
                FValue::Number(x) => Ok(*x),
                _ => Ok(0.0),
            },
            ChunkVal::ZeroOneMask(m) => {
                Ok(if (m[i >> 6] & (1u64 << (i & 63))) != 0 { 1.0 } else { 0.0 })
            }
            ChunkVal::NegZeroOneMask(m) => {
                Ok(if (m[i >> 6] & (1u64 << (i & 63))) != 0 { -1.0 } else { 0.0 })
            }
            ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. } => Ok(vals[i]),
            ChunkVal::Mixed(v) => match &v[i] {
                FValue::Error(e) => Err(*e),
                FValue::Number(x) => Ok(*x),
                _ => Ok(0.0),
            },
        }
    }
}

fn eval_chunk_unary(kind: SparseUnary, val: ChunkVal, n: usize) -> ChunkVal {
    match val {
        ChunkVal::AllEmpty => ChunkVal::Scalar(eval_sparse_unary(kind, &FValue::Empty)),
        ChunkVal::Scalar(v) => ChunkVal::Scalar(eval_sparse_unary(kind, &v)),
        ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m) => match kind {
            SparseUnary::Pos => ChunkVal::ZeroOneMask(m),
            SparseUnary::Neg => ChunkVal::NegZeroOneMask(m),
            SparseUnary::Percent => {
                let mut vals = [0.0f64; CHUNK_MAX];
                for w in 0..4 {
                    let mut bits = m[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        vals[w * 64 + tz] = 0.01;
                    }
                }
                ChunkVal::AllNums(vals)
            }
        },
        ChunkVal::NegZeroOneMask(m) => match kind {
            SparseUnary::Pos => ChunkVal::NegZeroOneMask(m),
            SparseUnary::Neg => ChunkVal::ZeroOneMask(m),
            SparseUnary::Percent => {
                let mut vals = [0.0f64; CHUNK_MAX];
                for w in 0..4 {
                    let mut bits = m[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        vals[w * 64 + tz] = -0.01;
                    }
                }
                ChunkVal::AllNums(vals)
            }
        },
        ChunkVal::AllNums(mut vals) | ChunkVal::SparseNums { mut vals, .. } => match kind {
            SparseUnary::Pos => ChunkVal::AllNums(vals),
            SparseUnary::Neg => {
                for x in &mut vals[..n] {
                    *x = if *x == 0.0 { 0.0 } else { -*x };
                }
                ChunkVal::AllNums(vals)
            }
            SparseUnary::Percent => {
                for x in &mut vals[..n] {
                    let y = *x / 100.0;
                    *x = if y == 0.0 { 0.0 } else { y };
                }
                ChunkVal::AllNums(vals)
            }
        },
        ChunkVal::Mixed(mut vec) => {
            for v in &mut vec {
                *v = eval_sparse_unary(kind, v);
            }
            ChunkVal::Mixed(vec)
        }
    }
}

fn eval_chunk_mul(lhs: ChunkVal, rhs: ChunkVal, n: usize) -> ChunkVal {
    match (lhs, rhs) {
        (
            ChunkVal::BoolMask(a) | ChunkVal::ZeroOneMask(a),
            ChunkVal::BoolMask(b) | ChunkVal::ZeroOneMask(b),
        ) => ChunkVal::ZeroOneMask(mask_and(a, b)),
        (
            ChunkVal::NegZeroOneMask(a),
            ChunkVal::BoolMask(b) | ChunkVal::ZeroOneMask(b),
        )
        | (
            ChunkVal::BoolMask(b) | ChunkVal::ZeroOneMask(b),
            ChunkVal::NegZeroOneMask(a),
        ) => ChunkVal::NegZeroOneMask(mask_and(a, b)),
        (ChunkVal::NegZeroOneMask(a), ChunkVal::NegZeroOneMask(b)) => {
            ChunkVal::ZeroOneMask(mask_and(a, b))
        }
        (
            ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m),
            ChunkVal::AllNums(mut vals) | ChunkVal::SparseNums { mut vals, .. },
        )
        | (
            ChunkVal::AllNums(mut vals) | ChunkVal::SparseNums { mut vals, .. },
            ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m),
        ) => {
            if mask_is_zero(m) {
                return ChunkVal::Scalar(FValue::Number(0.0));
            }
            let valid = chunk_valid_mask(n);
            if m == valid {
                return ChunkVal::AllNums(vals);
            }
            for w in 0..4 {
                let mut zero_bits = (!m[w]) & valid[w];
                while zero_bits != 0 {
                    let tz = zero_bits.trailing_zeros() as usize;
                    zero_bits &= zero_bits - 1;
                    vals[w * 64 + tz] = 0.0;
                }
            }
            ChunkVal::AllNums(vals)
        }
        (
            ChunkVal::NegZeroOneMask(m),
            ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. },
        )
        | (
            ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. },
            ChunkVal::NegZeroOneMask(m),
        ) => {
            if mask_is_zero(m) {
                return ChunkVal::Scalar(FValue::Number(0.0));
            }
            let mut out = [0.0f64; CHUNK_MAX];
            for w in 0..4 {
                let mut bits = m[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let idx = w * 64 + tz;
                    let v = -vals[idx];
                    out[idx] = if v == 0.0 { 0.0 } else { v };
                }
            }
            ChunkVal::AllNums(out)
        }
        (
            ChunkVal::AllNums(a) | ChunkVal::SparseNums { vals: a, .. },
            ChunkVal::AllNums(b) | ChunkVal::SparseNums { vals: b, .. },
        ) => {
            let mut out = [0.0f64; CHUNK_MAX];
            let mut all_finite = true;
            for i in 0..n {
                let p = a[i] * b[i];
                if !p.is_finite() {
                    all_finite = false;
                    break;
                }
                out[i] = if p == 0.0 { 0.0 } else { p };
            }
            if all_finite {
                ChunkVal::AllNums(out)
            } else {
                let mut v = Vec::with_capacity(n);
                for i in 0..n {
                    v.push(FValue::number(a[i] * b[i]));
                }
                ChunkVal::Mixed(v)
            }
        }
        (ChunkVal::AllEmpty, other) if other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (other, ChunkVal::AllEmpty) if other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (ChunkVal::Scalar(s), other) if matches!(s, FValue::Empty | FValue::Bool(false)) && other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (other, ChunkVal::Scalar(s)) if matches!(s, FValue::Empty | FValue::Bool(false)) && other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (ChunkVal::Scalar(FValue::Number(x)), other) if x == 0.0 && other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (other, ChunkVal::Scalar(FValue::Number(x))) if x == 0.0 && other.is_guaranteed_numeric_coercible() => {
            ChunkVal::Scalar(FValue::Number(0.0))
        }
        (ChunkVal::Scalar(FValue::Number(x)), ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m))
        | (ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m), ChunkVal::Scalar(FValue::Number(x)))
            if x.is_finite() =>
        {
            if x == 1.0 {
                ChunkVal::ZeroOneMask(m)
            } else if x == -1.0 {
                ChunkVal::NegZeroOneMask(m)
            } else {
                let mut vals = [0.0f64; CHUNK_MAX];
                for w in 0..4 {
                    let mut bits = m[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        vals[w * 64 + tz] = x;
                    }
                }
                ChunkVal::AllNums(vals)
            }
        }
        (ChunkVal::Scalar(FValue::Bool(true)), ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m))
        | (ChunkVal::BoolMask(m) | ChunkVal::ZeroOneMask(m), ChunkVal::Scalar(FValue::Bool(true))) => {
            ChunkVal::ZeroOneMask(m)
        }
        (ChunkVal::Scalar(lv), ChunkVal::Scalar(rv)) => {
            ChunkVal::Scalar(bin_scalar(BinOp::Mul, &lv, &rv))
        }
        (l, r) => {
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                out.push(bin_scalar(BinOp::Mul, &l.get_fvalue(i), &r.get_fvalue(i)));
            }
            ChunkVal::Mixed(out)
        }
    }
}

fn eval_chunk_binary(op: BinOp, lhs: ChunkVal, rhs: ChunkVal, n: usize) -> ChunkVal {
    if op == BinOp::Mul {
        return eval_chunk_mul(lhs, rhs, n);
    }
    if let (ChunkVal::Scalar(lv), ChunkVal::Scalar(rv)) = (&lhs, &rhs) {
        return ChunkVal::Scalar(bin_scalar(op, lv, rv));
    }
    if matches!(op, BinOp::Add | BinOp::Sub)
        && let (
            ChunkVal::AllNums(a) | ChunkVal::SparseNums { vals: a, .. },
            ChunkVal::AllNums(b) | ChunkVal::SparseNums { vals: b, .. },
        ) = (&lhs, &rhs)
    {
        let mut out = [0.0f64; CHUNK_MAX];
        let mut all_finite = true;
        for i in 0..n {
            let v = if op == BinOp::Add { a[i] + b[i] } else { a[i] - b[i] };
            if !v.is_finite() {
                all_finite = false;
                break;
            }
            out[i] = if v == 0.0 { 0.0 } else { v };
        }
        if all_finite {
            return ChunkVal::AllNums(out);
        }
    }
    if op == BinOp::Add
        && let (
            ChunkVal::BoolMask(a) | ChunkVal::ZeroOneMask(a),
            ChunkVal::BoolMask(b) | ChunkVal::ZeroOneMask(b),
        ) = (&lhs, &rhs)
    {
        // `(cond1) + (cond2)` (common OR pattern in SUMPRODUCT): if disjoint -> ZeroOneMask, else AllNums (0/1/2).
        let overlap = mask_and(*a, *b);
        if mask_is_zero(overlap) {
            return ChunkVal::ZeroOneMask([a[0] | b[0], a[1] | b[1], a[2] | b[2], a[3] | b[3]]);
        }
        let mut out = [0.0f64; CHUNK_MAX];
        for w in 0..4 {
            let mut bits = a[w] | b[w];
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let bit = 1u64 << tz;
                let v = f64::from(u8::from((a[w] & bit) != 0) + u8::from((b[w] & bit) != 0));
                out[w * 64 + tz] = v;
            }
        }
        return ChunkVal::AllNums(out);
    }
    if matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    ) {
        let eval_nums_cmp_scalar =
            |vals: &[f64; CHUNK_MAX],
             present_opt: Option<&[u64; 4]>,
             scalar: &FValue,
             cmp_op: BinOp|
             -> Option<ChunkVal> {
                match scalar {
                    FValue::Error(_) => Some(ChunkVal::Scalar(scalar.clone())),
                    FValue::Number(_) | FValue::Empty => {
                        let is_empty_rhs = matches!(scalar, FValue::Empty);
                        let rhs_num = match scalar {
                            FValue::Number(x) => *x,
                            _ => 0.0,
                        };
                        if !rhs_num.is_finite() {
                            return None;
                        }
                        let mut bits = [0u64; 4];
                        if let Some(present) = present_opt {
                            let empty_match = cmp_ord_matches(
                                cmp_op,
                                if is_empty_rhs {
                                    std::cmp::Ordering::Equal
                                } else {
                                    0.0_f64
                                        .partial_cmp(&rhs_num)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                },
                            );
                            for i in 0..n {
                                let matched = if (present[i >> 6] & (1u64 << (i & 63))) != 0 {
                                    let ord = if is_empty_rhs {
                                        vals[i]
                                            .partial_cmp(&0.0)
                                            .unwrap_or(std::cmp::Ordering::Equal)
                                    } else {
                                        cmp_f64_excel(vals[i], rhs_num)
                                    };
                                    cmp_ord_matches(cmp_op, ord)
                                } else {
                                    empty_match
                                };
                                if matched {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                }
                            }
                        } else {
                            for i in 0..n {
                                let ord = if is_empty_rhs {
                                    vals[i]
                                        .partial_cmp(&0.0)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                } else {
                                    cmp_f64_excel(vals[i], rhs_num)
                                };
                                if cmp_ord_matches(cmp_op, ord) {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                }
                            }
                        }
                        Some(ChunkVal::BoolMask(bits))
                    }
                    FValue::Text(_) | FValue::Bool(_) => {
                        let num_match = matches!(
                            bin_scalar(cmp_op, &FValue::Number(0.0), scalar),
                            FValue::Bool(true)
                        );
                        if let Some(present) = present_opt {
                            let empty_match = matches!(
                                bin_scalar(cmp_op, &FValue::Empty, scalar),
                                FValue::Bool(true)
                            );
                            if num_match == empty_match {
                                return Some(ChunkVal::Scalar(FValue::Bool(num_match)));
                            }
                            let valid = chunk_valid_mask(n);
                            let bits = if num_match {
                                *present
                            } else {
                                [
                                    (!present[0]) & valid[0],
                                    (!present[1]) & valid[1],
                                    (!present[2]) & valid[2],
                                    (!present[3]) & valid[3],
                                ]
                            };
                            Some(ChunkVal::BoolMask(bits))
                        } else {
                            Some(ChunkVal::Scalar(FValue::Bool(num_match)))
                        }
                    }
                    _ => None,
                }
            };
        match (&lhs, &rhs) {
            (ChunkVal::AllNums(vals), ChunkVal::Scalar(s)) => {
                if let Some(cv) = eval_nums_cmp_scalar(vals, None, s, op) {
                    return cv;
                }
            }
            (ChunkVal::Scalar(s), ChunkVal::AllNums(vals)) => {
                if let Some(cv) = eval_nums_cmp_scalar(vals, None, s, flip_cmp_op(op)) {
                    return cv;
                }
            }
            (ChunkVal::SparseNums { vals, present }, ChunkVal::Scalar(s)) => {
                if let Some(cv) = eval_nums_cmp_scalar(vals, Some(present), s, op) {
                    return cv;
                }
            }
            (ChunkVal::Scalar(s), ChunkVal::SparseNums { vals, present }) => {
                if let Some(cv) = eval_nums_cmp_scalar(vals, Some(present), s, flip_cmp_op(op)) {
                    return cv;
                }
            }
            (ChunkVal::AllNums(a), ChunkVal::AllNums(b)) => {
                let mut bits = [0u64; 4];
                for i in 0..n {
                    if cmp_ord_matches(op, cmp_f64_excel(a[i], b[i])) {
                        bits[i >> 6] |= 1u64 << (i & 63);
                    }
                }
                return ChunkVal::BoolMask(bits);
            }
            (ChunkVal::BoolMask(m), ChunkVal::Scalar(FValue::Bool(b)))
            | (ChunkVal::Scalar(FValue::Bool(b)), ChunkVal::BoolMask(m))
                if matches!(op, BinOp::Eq | BinOp::Ne) =>
            {
                let keep_same = (*b && op == BinOp::Eq) || (!*b && op == BinOp::Ne);
                if keep_same {
                    return ChunkVal::BoolMask(*m);
                }
                let valid = chunk_valid_mask(n);
                return ChunkVal::BoolMask([
                    (!m[0]) & valid[0],
                    (!m[1]) & valid[1],
                    (!m[2]) & valid[2],
                    (!m[3]) & valid[3],
                ]);
            }
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(bin_scalar(op, &lhs.get_fvalue(i), &rhs.get_fvalue(i)));
    }
    ChunkVal::Mixed(out)
}

impl Calc<'_> {
    fn eval_col_cmp_scalar_chunk(
        &mut self,
        sheet_idx: usize,
        r1: u32,
        col: u32,
        op: BinOp,
        scalar: &FValue,
        scalar_on_left: bool,
        base_off: usize,
        n: usize,
    ) -> Option<ChunkVal> {
        if matches!(scalar, FValue::Array(_) | FValue::Lambda(_)) {
            return None;
        }
        if matches!(scalar, FValue::Error(_)) && scalar_on_left {
            return Some(ChunkVal::Scalar(scalar.clone()));
        }
        let abs_start = r1 + base_off as u32;
        let abs_end = abs_start + n as u32 - 1;
        let p0 = abs_start / crate::store::PAGE_ROWS;
        let p1 = abs_end / crate::store::PAGE_ROWS;
        if p0 != p1 {
            return None;
        }
        let s_off = (abs_start & (crate::store::PAGE_ROWS - 1)) as usize;
        let e_off = s_off + n;
        let slab = self
            .wb
            .sheets
            .get(sheet_idx)?
            .cells()
            .page(p0)
            .and_then(|p| p.cols.get(col))
            .map(std::sync::Arc::as_ref);

        let cmp_op = if scalar_on_left { flip_cmp_op(op) } else { op };
        let valid = chunk_valid_mask(n);
        match slab {
            None => {
                if matches!(scalar, FValue::Error(_)) {
                    return Some(ChunkVal::Scalar(scalar.clone()));
                }
                let res = bin_scalar(cmp_op, &FValue::Empty, scalar);
                Some(ChunkVal::Scalar(res))
            }
            Some(crate::store::ColSlab::Numbers(ns)) => {
                if matches!(scalar, FValue::Error(_)) {
                    return Some(ChunkVal::Scalar(scalar.clone()));
                }
                match scalar {
                    FValue::Number(_) | FValue::Empty => {
                        let is_empty_rhs = matches!(scalar, FValue::Empty);
                        let rhs_num = match scalar {
                            FValue::Number(x) => *x,
                            _ => 0.0,
                        };
                        if !rhs_num.is_finite() {
                            return None;
                        }
                        let empty_match = cmp_ord_matches(
                            cmp_op,
                            if is_empty_rhs {
                                std::cmp::Ordering::Equal
                            } else {
                                0.0_f64.partial_cmp(&rhs_num).unwrap_or(std::cmp::Ordering::Equal)
                            },
                        );
                        let mut bits = [0u64; 4];
                        if let Some(slice) = ns.contiguous_slice(s_off, e_off) {
                            for (i, &v) in slice.iter().enumerate() {
                                if !v.is_finite() {
                                    return None;
                                }
                                let ord = if is_empty_rhs {
                                    v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                } else {
                                    cmp_f64_excel(v, rhs_num)
                                };
                                if cmp_ord_matches(cmp_op, ord) {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                }
                            }
                        } else {
                            let present = shift_present_mask(&ns.present, s_off, n);
                            for i in 0..n {
                                let matched = if (present[i >> 6] & (1u64 << (i & 63))) != 0 {
                                    let v = ns.get_present(s_off + i);
                                    if !v.is_finite() {
                                        return None;
                                    }
                                    let ord = if is_empty_rhs {
                                        v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                    } else {
                                        cmp_f64_excel(v, rhs_num)
                                    };
                                    cmp_ord_matches(cmp_op, ord)
                                } else {
                                    empty_match
                                };
                                if matched {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                }
                            }
                        }
                        Some(ChunkVal::BoolMask(bits))
                    }
                    FValue::Text(_) | FValue::Bool(_) => {
                        let num_match =
                            matches!(bin_scalar(cmp_op, &FValue::Number(0.0), scalar), FValue::Bool(true));
                        let empty_match =
                            matches!(bin_scalar(cmp_op, &FValue::Empty, scalar), FValue::Bool(true));
                        if num_match == empty_match {
                            return Some(ChunkVal::Scalar(FValue::Bool(num_match)));
                        }
                        let present = shift_present_mask(&ns.present, s_off, n);
                        let bits = if num_match {
                            present
                        } else {
                            [
                                (!present[0]) & valid[0],
                                (!present[1]) & valid[1],
                                (!present[2]) & valid[2],
                                (!present[3]) & valid[3],
                            ]
                        };
                        Some(ChunkVal::BoolMask(bits))
                    }
                    _ => None,
                }
            }
            Some(crate::store::ColSlab::Values(vs)) => {
                if let Some((codes, dict)) = vs.dict_text() {
                    if matches!(scalar, FValue::Error(_)) {
                        return Some(ChunkVal::Scalar(scalar.clone()));
                    }
                    let mut table = [false; crate::store::DICT_TEXT_TABLE_LEN];
                    let dlen = dict.len().min(crate::store::DICT_TEXT_TABLE_LEN);
                    for (code, val) in dict.iter().enumerate().take(dlen) {
                        let fv = to_fvalue(val);
                        table[code] = matches!(bin_scalar(cmp_op, &fv, scalar), FValue::Bool(true));
                    }
                    let mut bits = [0u64; 4];
                    let clen = codes.len();
                    for i in 0..n {
                        let ro = s_off + i;
                        let code = if ro < clen { codes[ro] as usize } else { 0 };
                        if table[code] {
                            bits[i >> 6] |= 1u64 << (i & 63);
                        }
                    }
                    return Some(ChunkVal::BoolMask(bits));
                }
                if let Some(ex) = vs.numeric_with_exceptions() {
                    if matches!(scalar, FValue::Error(_)) {
                        if ex.exceptions.iter().any(|&(ro, ref v)| {
                            let r = ro as usize;
                            r >= s_off && r < e_off && matches!(v, crate::model::Value::Error(_))
                        }) {
                            return None;
                        }
                        return Some(ChunkVal::Scalar(scalar.clone()));
                    }
                    let mut bits = match scalar {
                        FValue::Number(_) | FValue::Empty => {
                            let is_empty_rhs = matches!(scalar, FValue::Empty);
                            let rhs_num = match scalar {
                                FValue::Number(x) => *x,
                                _ => 0.0,
                            };
                            if !rhs_num.is_finite() {
                                return None;
                            }
                            let empty_match = cmp_ord_matches(
                                cmp_op,
                                if is_empty_rhs {
                                    std::cmp::Ordering::Equal
                                } else {
                                    0.0_f64.partial_cmp(&rhs_num).unwrap_or(std::cmp::Ordering::Equal)
                                },
                            );
                            let mut b = [0u64; 4];
                            if let Some(slice) = ex.nums.contiguous_slice(s_off, e_off) {
                                for (i, &v) in slice.iter().enumerate() {
                                    if !v.is_finite() {
                                        return None;
                                    }
                                    let ord = if is_empty_rhs {
                                        v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                    } else {
                                        cmp_f64_excel(v, rhs_num)
                                    };
                                    if cmp_ord_matches(cmp_op, ord) {
                                        b[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                            } else {
                                let present = shift_present_mask(&ex.nums.present, s_off, n);
                                for i in 0..n {
                                    let matched = if (present[i >> 6] & (1u64 << (i & 63))) != 0 {
                                        let v = ex.nums.get_present(s_off + i);
                                        if !v.is_finite() {
                                            return None;
                                        }
                                        let ord = if is_empty_rhs {
                                            v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                        } else {
                                            cmp_f64_excel(v, rhs_num)
                                        };
                                        cmp_ord_matches(cmp_op, ord)
                                    } else {
                                        empty_match
                                    };
                                    if matched {
                                        b[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                            }
                            b
                        }
                        FValue::Text(_) | FValue::Bool(_) => {
                            let num_match = matches!(
                                bin_scalar(cmp_op, &FValue::Number(0.0), scalar),
                                FValue::Bool(true)
                            );
                            let empty_match = matches!(
                                bin_scalar(cmp_op, &FValue::Empty, scalar),
                                FValue::Bool(true)
                            );
                            if num_match == empty_match {
                                if num_match { valid } else { [0u64; 4] }
                            } else {
                                let present = shift_present_mask(&ex.nums.present, s_off, n);
                                if num_match {
                                    present
                                } else {
                                    [
                                        (!present[0]) & valid[0],
                                        (!present[1]) & valid[1],
                                        (!present[2]) & valid[2],
                                        (!present[3]) & valid[3],
                                    ]
                                }
                            }
                        }
                        _ => return None,
                    };
                    for &(ro, ref val) in &ex.exceptions {
                        let ro_u = ro as usize;
                        if ro_u < s_off || ro_u >= e_off {
                            continue;
                        }
                        let fv = to_fvalue(val);
                        match bin_scalar(cmp_op, &fv, scalar) {
                            FValue::Bool(m) => {
                                let i = ro_u - s_off;
                                if m {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                } else {
                                    bits[i >> 6] &= !(1u64 << (i & 63));
                                }
                            }
                            _ => return None,
                        }
                    }
                    return Some(ChunkVal::BoolMask(bits));
                }
                None
            }
            Some(crate::store::ColSlab::Mixed(cs)) => {
                if !cs.has_formula_in(s_off, e_off)
                    && let Some(ex) = cs.numeric_with_exceptions()
                {
                    if matches!(scalar, FValue::Error(_)) {
                        if ex.exceptions.iter().any(|&(ro, ref cell)| {
                            let r = ro as usize;
                            r >= s_off
                                && r < e_off
                                && matches!(cell.value, crate::model::Value::Error(_))
                        }) {
                            return None;
                        }
                        return Some(ChunkVal::Scalar(scalar.clone()));
                    }
                    let mut bits = match scalar {
                        FValue::Number(_) | FValue::Empty => {
                            let is_empty_rhs = matches!(scalar, FValue::Empty);
                            let rhs_num = match scalar {
                                FValue::Number(x) => *x,
                                _ => 0.0,
                            };
                            if !rhs_num.is_finite() {
                                return None;
                            }
                            let empty_match = cmp_ord_matches(
                                cmp_op,
                                if is_empty_rhs {
                                    std::cmp::Ordering::Equal
                                } else {
                                    0.0_f64.partial_cmp(&rhs_num).unwrap_or(std::cmp::Ordering::Equal)
                                },
                            );
                            let mut b = [0u64; 4];
                            if let Some(slice) = ex.nums.contiguous_slice(s_off, e_off) {
                                for (i, &v) in slice.iter().enumerate() {
                                    if !v.is_finite() {
                                        return None;
                                    }
                                    let ord = if is_empty_rhs {
                                        v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                    } else {
                                        cmp_f64_excel(v, rhs_num)
                                    };
                                    if cmp_ord_matches(cmp_op, ord) {
                                        b[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                            } else {
                                let present = shift_present_mask(&ex.nums.present, s_off, n);
                                for i in 0..n {
                                    let matched = if (present[i >> 6] & (1u64 << (i & 63))) != 0 {
                                        let v = ex.nums.get_present(s_off + i);
                                        if !v.is_finite() {
                                            return None;
                                        }
                                        let ord = if is_empty_rhs {
                                            v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
                                        } else {
                                            cmp_f64_excel(v, rhs_num)
                                        };
                                        cmp_ord_matches(cmp_op, ord)
                                    } else {
                                        empty_match
                                    };
                                    if matched {
                                        b[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                            }
                            b
                        }
                        FValue::Text(_) | FValue::Bool(_) => {
                            let num_match = matches!(
                                bin_scalar(cmp_op, &FValue::Number(0.0), scalar),
                                FValue::Bool(true)
                            );
                            let empty_match = matches!(
                                bin_scalar(cmp_op, &FValue::Empty, scalar),
                                FValue::Bool(true)
                            );
                            if num_match == empty_match {
                                if num_match { valid } else { [0u64; 4] }
                            } else {
                                let present = shift_present_mask(&ex.nums.present, s_off, n);
                                if num_match {
                                    present
                                } else {
                                    [
                                        (!present[0]) & valid[0],
                                        (!present[1]) & valid[1],
                                        (!present[2]) & valid[2],
                                        (!present[3]) & valid[3],
                                    ]
                                }
                            }
                        }
                        _ => return None,
                    };
                    for &(ro, ref cell) in &ex.exceptions {
                        let ro_u = ro as usize;
                        if ro_u < s_off || ro_u >= e_off {
                            continue;
                        }
                        let fv = to_fvalue(&cell.value);
                        match bin_scalar(cmp_op, &fv, scalar) {
                            FValue::Bool(m) => {
                                let i = ro_u - s_off;
                                if m {
                                    bits[i >> 6] |= 1u64 << (i & 63);
                                } else {
                                    bits[i >> 6] &= !(1u64 << (i & 63));
                                }
                            }
                            _ => return None,
                        }
                    }
                    return Some(ChunkVal::BoolMask(bits));
                }
                None
            }
        }
    }

    fn eval_col_range_chunk(
        &mut self,
        sheet_idx: usize,
        r1: u32,
        col: u32,
        base_off: usize,
        n: usize,
    ) -> ChunkVal {
        let abs_start = r1 + base_off as u32;
        let abs_end = abs_start + n as u32 - 1;
        let p0 = abs_start / crate::store::PAGE_ROWS;
        let p1 = abs_end / crate::store::PAGE_ROWS;
        if p0 == p1
            && let Some(sheet) = self.wb.sheets.get(sheet_idx)
        {
            let s_off = (abs_start & (crate::store::PAGE_ROWS - 1)) as usize;
            let e_off = s_off + n;
            match sheet.cells().page(p0).and_then(|p| p.cols.get(col)).map(std::sync::Arc::as_ref) {
                None => return ChunkVal::AllEmpty,
                Some(crate::store::ColSlab::Numbers(ns)) => {
                    let mut vals = [0.0f64; CHUNK_MAX];
                    if let Some(slice) = ns.contiguous_slice(s_off, e_off) {
                        if slice.iter().all(|v| v.is_finite()) {
                            vals[..n].copy_from_slice(slice);
                            return ChunkVal::AllNums(vals);
                        }
                    } else {
                        let present = shift_present_mask(&ns.present, s_off, n);
                        if mask_is_zero(present) {
                            return ChunkVal::AllEmpty;
                        }
                        let mut all_finite = true;
                        for w in 0..4 {
                            let mut bits = present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let i = w * 64 + tz;
                                let v = ns.get_present(s_off + i);
                                if !v.is_finite() {
                                    all_finite = false;
                                    break;
                                }
                                vals[i] = v;
                            }
                            if !all_finite {
                                break;
                            }
                        }
                        if all_finite {
                            return ChunkVal::SparseNums { vals, present };
                        }
                    }
                }
                Some(crate::store::ColSlab::Values(vs)) => {
                    if let Some(ex) = vs.numeric_with_exceptions()
                        && !ex.exceptions.iter().any(|&(ro, _)| {
                            let r = ro as usize;
                            r >= s_off && r < e_off
                        })
                    {
                        let mut vals = [0.0f64; CHUNK_MAX];
                        if let Some(slice) = ex.nums.contiguous_slice(s_off, e_off) {
                            if slice.iter().all(|v| v.is_finite()) {
                                vals[..n].copy_from_slice(slice);
                                return ChunkVal::AllNums(vals);
                            }
                        } else {
                            let present = shift_present_mask(&ex.nums.present, s_off, n);
                            if mask_is_zero(present) {
                                return ChunkVal::AllEmpty;
                            }
                            let mut all_finite = true;
                            for w in 0..4 {
                                let mut bits = present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let i = w * 64 + tz;
                                    let v = ex.nums.get_present(s_off + i);
                                    if !v.is_finite() {
                                        all_finite = false;
                                        break;
                                    }
                                    vals[i] = v;
                                }
                                if !all_finite {
                                    break;
                                }
                            }
                            if all_finite {
                                return ChunkVal::SparseNums { vals, present };
                            }
                        }
                    }
                    let mut out = vec![FValue::Empty; n];
                    if let Some((codes, dict)) = vs.dict_text() {
                        let clen = codes.len();
                        for (i, dst) in out.iter_mut().enumerate() {
                            let ro = s_off + i;
                            let code = if ro < clen { codes[ro] as usize } else { 0 };
                            if code != 0 {
                                *dst = to_fvalue(&dict[code]);
                            }
                        }
                    } else {
                        vs.for_each_view_in(s_off, e_off, |ro, view| {
                            out[ro - s_off] = match view {
                                crate::store::CellView::Number(v) => FValue::number(v),
                                crate::store::CellView::Value(v) => to_fvalue(v),
                                _ => FValue::Empty,
                            };
                        });
                    }
                    return ChunkVal::Mixed(out);
                }
                Some(crate::store::ColSlab::Mixed(cs)) if !cs.has_formula_in(s_off, e_off) => {
                    if let Some(ex) = cs.numeric_with_exceptions()
                        && !ex.exceptions.iter().any(|&(ro, _)| {
                            let r = ro as usize;
                            r >= s_off && r < e_off
                        })
                    {
                        let mut vals = [0.0f64; CHUNK_MAX];
                        if let Some(slice) = ex.nums.contiguous_slice(s_off, e_off) {
                            if slice.iter().all(|v| v.is_finite()) {
                                vals[..n].copy_from_slice(slice);
                                return ChunkVal::AllNums(vals);
                            }
                        } else {
                            let present = shift_present_mask(&ex.nums.present, s_off, n);
                            if mask_is_zero(present) {
                                return ChunkVal::AllEmpty;
                            }
                            let mut all_finite = true;
                            for w in 0..4 {
                                let mut bits = present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let i = w * 64 + tz;
                                    let v = ex.nums.get_present(s_off + i);
                                    if !v.is_finite() {
                                        all_finite = false;
                                        break;
                                    }
                                    vals[i] = v;
                                }
                                if !all_finite {
                                    break;
                                }
                            }
                            if all_finite {
                                return ChunkVal::SparseNums { vals, present };
                            }
                        }
                    }
                    let mut out = vec![FValue::Empty; n];
                    cs.for_each_view_in(s_off, e_off, |ro, view| {
                        out[ro - s_off] = match view {
                            crate::store::CellView::Number(v) => FValue::number(v),
                            crate::store::CellView::Value(v) => to_fvalue(v),
                            crate::store::CellView::Cell(cell) => to_fvalue(&cell.value),
                            crate::store::CellView::Shared { value, .. } => {
                                to_fvalue(value.to_cow().as_ref())
                            }
                        };
                    });
                    return ChunkVal::Mixed(out);
                }
                Some(crate::store::ColSlab::Mixed(_)) => {}
            }
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let v = self.cell_value(sheet_idx, abs_start + i as u32, col).scalar();
            if self.requested.is_some() {
                return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
            }
            out.push(v);
        }
        ChunkVal::Mixed(out)
    }

    fn eval_chunk_func(
        &mut self,
        kind: &SparseFuncKind,
        args: &[SparseVecExpr],
        col_off: usize,
        base_off: usize,
        n: usize,
    ) -> ChunkVal {
        let valid = chunk_valid_mask(n);
        match kind {
            SparseFuncKind::IfError | SparseFuncKind::IfNa => {
                let na_only = matches!(kind, SparseFuncKind::IfNa);
                let v0 = self.eval_sparse_chunk(&args[0], col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                let never_matches_err = match &v0 {
                    ChunkVal::AllEmpty
                    | ChunkVal::BoolMask(_)
                    | ChunkVal::ZeroOneMask(_)
                    | ChunkVal::NegZeroOneMask(_)
                    | ChunkVal::AllNums(_)
                    | ChunkVal::SparseNums { .. } => true,
                    ChunkVal::Scalar(sv) => {
                        if na_only {
                            !matches!(sv, FValue::Error(ErrKind::Na))
                        } else {
                            !sv.is_error()
                        }
                    }
                    ChunkVal::Mixed(_) => false,
                };
                if never_matches_err {
                    return v0;
                }
                let fb = self.eval_sparse_chunk(&args[1], col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                if let (ChunkVal::Scalar(_), ChunkVal::Scalar(fv)) = (&v0, &fb) {
                    return ChunkVal::Scalar(fv.clone());
                }
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let elem = v0.get_fvalue(i);
                    let is_err = if na_only {
                        matches!(elem, FValue::Error(ErrKind::Na))
                    } else {
                        elem.is_error()
                    };
                    out.push(if is_err { fb.get_fvalue(i) } else { elem });
                }
                ChunkVal::Mixed(out)
            }
            SparseFuncKind::If => {
                let cond = self.eval_sparse_chunk(&args[0], col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                match &cond {
                    ChunkVal::AllEmpty => {
                        return self.eval_sparse_chunk(&args[2], col_off, base_off, n);
                    }
                    ChunkVal::Scalar(sv) => match sv.to_bool() {
                        Ok(true) => return self.eval_sparse_chunk(&args[1], col_off, base_off, n),
                        Ok(false) => return self.eval_sparse_chunk(&args[2], col_off, base_off, n),
                        Err(e) => return ChunkVal::Scalar(FValue::Error(e)),
                    },
                    ChunkVal::BoolMask(m)
                    | ChunkVal::ZeroOneMask(m)
                    | ChunkVal::NegZeroOneMask(m) => {
                        if mask_is_zero(*m) {
                            return self.eval_sparse_chunk(&args[2], col_off, base_off, n);
                        }
                        if *m == valid {
                            return self.eval_sparse_chunk(&args[1], col_off, base_off, n);
                        }
                    }
                    _ => {}
                }
                let tv = self.eval_sparse_chunk(&args[1], col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                let fv = self.eval_sparse_chunk(&args[2], col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let cv = cond.get_fvalue(i);
                    let chosen = match cv.to_bool() {
                        Ok(true) => tv.get_fvalue(i),
                        Ok(false) => fv.get_fvalue(i),
                        Err(e) => FValue::Error(e),
                    };
                    out.push(chosen);
                }
                ChunkVal::Mixed(out)
            }
            SparseFuncKind::ScalarLift(fname) => {
                let id = fname.id();
                let mut arg_chunks: Vec<ChunkVal> = Vec::with_capacity(args.len());
                let mut all_const = true;
                for a in args {
                    let cv = self.eval_sparse_chunk(a, col_off, base_off, n);
                    if self.requested.is_some() {
                        return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                    }
                    if !matches!(cv, ChunkVal::Scalar(_) | ChunkVal::AllEmpty) {
                        all_const = false;
                    }
                    arg_chunks.push(cv);
                }
                if all_const {
                    let cell_args: Vec<Arg> = arg_chunks
                        .iter()
                        .map(|c| match c {
                            ChunkVal::AllEmpty => Arg::Val(FValue::Empty),
                            ChunkVal::Scalar(s) => Arg::Val(s.clone()),
                            _ => unreachable!(),
                        })
                        .collect();
                    let res = match functions::call_id_in(
                        self.ctx,
                        id,
                        fname.as_str(),
                        &cell_args,
                    ) {
                        FValue::Array(sub) if sub.rows > 1 || sub.cols > 1 => {
                            FValue::Error(ErrKind::Calc)
                        }
                        FValue::Array(sub) => sub.data.first().cloned().unwrap_or(FValue::Empty),
                        other => other,
                    };
                    return ChunkVal::Scalar(res);
                }

                // Zero-allocation vectorized fast kernels for hottest single-arg scalar functions.
                if arg_chunks.len() == 1 {
                    match id {
                        FuncId::Year | FuncId::Month | FuncId::Day => {
                            if let ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. } =
                                &arg_chunks[0]
                            {
                                let sys = self.ctx.date_system;
                                let mut out = [0.0f64; CHUNK_MAX];
                                let mut ok = true;
                                for i in 0..n {
                                    let Some((y, m, d)) =
                                        functions::serial_to_date_in(sys, vals[i])
                                    else {
                                        ok = false;
                                        break;
                                    };
                                    out[i] = match id {
                                        FuncId::Year => y as f64,
                                        FuncId::Month => m as f64,
                                        _ => d as f64,
                                    };
                                }
                                if ok {
                                    return ChunkVal::AllNums(out);
                                }
                            }
                        }
                        FuncId::Abs | FuncId::Int => {
                            if let ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. } =
                                &arg_chunks[0]
                            {
                                let mut out = [0.0f64; CHUNK_MAX];
                                for i in 0..n {
                                    let v = if id == FuncId::Abs {
                                        vals[i].abs()
                                    } else {
                                        vals[i].floor()
                                    };
                                    out[i] = if v == 0.0 { 0.0 } else { v };
                                }
                                return ChunkVal::AllNums(out);
                            }
                        }
                        FuncId::Not => match &arg_chunks[0] {
                            ChunkVal::BoolMask(m)
                            | ChunkVal::ZeroOneMask(m)
                            | ChunkVal::NegZeroOneMask(m) => {
                                return ChunkVal::BoolMask([
                                    (!m[0]) & valid[0],
                                    (!m[1]) & valid[1],
                                    (!m[2]) & valid[2],
                                    (!m[3]) & valid[3],
                                ]);
                            }
                            ChunkVal::AllNums(vals) | ChunkVal::SparseNums { vals, .. } => {
                                let mut bits = [0u64; 4];
                                for i in 0..n {
                                    if vals[i] == 0.0 {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            _ => {}
                        },
                        FuncId::IsNumber => match &arg_chunks[0] {
                            ChunkVal::AllNums(_)
                            | ChunkVal::ZeroOneMask(_)
                            | ChunkVal::NegZeroOneMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(true));
                            }
                            ChunkVal::AllEmpty | ChunkVal::BoolMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(false));
                            }
                            ChunkVal::SparseNums { present, .. } => {
                                return ChunkVal::BoolMask(*present);
                            }
                            ChunkVal::Mixed(vec) => {
                                let mut bits = [0u64; 4];
                                for (i, v) in vec.iter().enumerate() {
                                    if matches!(v, FValue::Number(_)) {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            ChunkVal::Scalar(_) => {}
                        },
                        FuncId::IsText => match &arg_chunks[0] {
                            ChunkVal::AllEmpty
                            | ChunkVal::AllNums(_)
                            | ChunkVal::SparseNums { .. }
                            | ChunkVal::BoolMask(_)
                            | ChunkVal::ZeroOneMask(_)
                            | ChunkVal::NegZeroOneMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(false));
                            }
                            ChunkVal::Mixed(vec) => {
                                let mut bits = [0u64; 4];
                                for (i, v) in vec.iter().enumerate() {
                                    if matches!(v, FValue::Text(_)) {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            ChunkVal::Scalar(_) => {}
                        },
                        FuncId::IsBlank => match &arg_chunks[0] {
                            ChunkVal::AllEmpty => {
                                return ChunkVal::Scalar(FValue::Bool(true));
                            }
                            ChunkVal::AllNums(_)
                            | ChunkVal::BoolMask(_)
                            | ChunkVal::ZeroOneMask(_)
                            | ChunkVal::NegZeroOneMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(false));
                            }
                            ChunkVal::SparseNums { present, .. } => {
                                return ChunkVal::BoolMask([
                                    (!present[0]) & valid[0],
                                    (!present[1]) & valid[1],
                                    (!present[2]) & valid[2],
                                    (!present[3]) & valid[3],
                                ]);
                            }
                            ChunkVal::Mixed(vec) => {
                                let mut bits = [0u64; 4];
                                for (i, v) in vec.iter().enumerate() {
                                    if matches!(v, FValue::Empty) {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            ChunkVal::Scalar(_) => {}
                        },
                        FuncId::IsError => match &arg_chunks[0] {
                            ChunkVal::AllEmpty
                            | ChunkVal::AllNums(_)
                            | ChunkVal::SparseNums { .. }
                            | ChunkVal::BoolMask(_)
                            | ChunkVal::ZeroOneMask(_)
                            | ChunkVal::NegZeroOneMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(false));
                            }
                            ChunkVal::Mixed(vec) => {
                                let mut bits = [0u64; 4];
                                for (i, v) in vec.iter().enumerate() {
                                    if v.is_error() {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            ChunkVal::Scalar(_) => {}
                        },
                        FuncId::IsNa => match &arg_chunks[0] {
                            ChunkVal::AllEmpty
                            | ChunkVal::AllNums(_)
                            | ChunkVal::SparseNums { .. }
                            | ChunkVal::BoolMask(_)
                            | ChunkVal::ZeroOneMask(_)
                            | ChunkVal::NegZeroOneMask(_) => {
                                return ChunkVal::Scalar(FValue::Bool(false));
                            }
                            ChunkVal::Mixed(vec) => {
                                let mut bits = [0u64; 4];
                                for (i, v) in vec.iter().enumerate() {
                                    if matches!(v, FValue::Error(ErrKind::Na)) {
                                        bits[i >> 6] |= 1u64 << (i & 63);
                                    }
                                }
                                return ChunkVal::BoolMask(bits);
                            }
                            ChunkVal::Scalar(_) => {}
                        },
                        _ => {}
                    }
                }

                // General per-element chunk evaluation (<= 256 elements, single reused `cell_args`).
                let mut cell_args: Vec<Arg> = Vec::with_capacity(arg_chunks.len());
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    cell_args.clear();
                    for c in &arg_chunks {
                        cell_args.push(Arg::Val(c.get_fvalue(i)));
                    }
                    let res = match functions::call_id_in(
                        self.ctx,
                        id,
                        fname.as_str(),
                        &cell_args,
                    ) {
                        FValue::Array(sub) if sub.rows > 1 || sub.cols > 1 => {
                            FValue::Error(ErrKind::Calc)
                        }
                        FValue::Array(sub) => sub.data.first().cloned().unwrap_or(FValue::Empty),
                        other => other,
                    };
                    out.push(res);
                }
                ChunkVal::Mixed(out)
            }
        }
    }

    fn eval_sparse_chunk(
        &mut self,
        expr: &SparseVecExpr,
        col_off: usize,
        base_off: usize,
        n: usize,
    ) -> ChunkVal {
        match expr {
            SparseVecExpr::RangeLeaf {
                sheet,
                r1,
                c1,
                row_stride,
                col_stride,
            } => {
                let col = if *col_stride {
                    *c1 + col_off as u32
                } else {
                    *c1
                };
                if *row_stride {
                    self.eval_col_range_chunk(*sheet, *r1, col, base_off, n)
                } else {
                    let v = self.cell_value(*sheet, *r1, col).scalar();
                    if self.requested.is_some() {
                        ChunkVal::Scalar(FValue::Error(ErrKind::Ref))
                    } else {
                        ChunkVal::Scalar(v)
                    }
                }
            }
            SparseVecExpr::RowSeq { r1 } => {
                let mut vals = [0.0f64; CHUNK_MAX];
                let start = *r1 as usize + base_off + 1;
                for (i, dst) in vals[..n].iter_mut().enumerate() {
                    *dst = (start + i) as f64;
                }
                ChunkVal::AllNums(vals)
            }
            SparseVecExpr::Scalar(v) => ChunkVal::Scalar(v.clone()),
            SparseVecExpr::Unary { kind, inner } => {
                let v = self.eval_sparse_chunk(inner, col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                eval_chunk_unary(*kind, v, n)
            }
            SparseVecExpr::Binary { op, left, right } => {
                if matches!(
                    op,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) {
                    match (left.as_ref(), right.as_ref()) {
                        (
                            SparseVecExpr::RangeLeaf {
                                sheet,
                                r1,
                                c1,
                                row_stride: true,
                                col_stride,
                            },
                            SparseVecExpr::Scalar(s),
                        ) => {
                            let col = if *col_stride {
                                *c1 + col_off as u32
                            } else {
                                *c1
                            };
                            if let Some(cv) = self.eval_col_cmp_scalar_chunk(
                                *sheet, *r1, col, *op, s, false, base_off, n,
                            ) {
                                return cv;
                            }
                        }
                        (
                            SparseVecExpr::Scalar(s),
                            SparseVecExpr::RangeLeaf {
                                sheet,
                                r1,
                                c1,
                                row_stride: true,
                                col_stride,
                            },
                        ) => {
                            let col = if *col_stride {
                                *c1 + col_off as u32
                            } else {
                                *c1
                            };
                            if let Some(cv) = self.eval_col_cmp_scalar_chunk(
                                *sheet, *r1, col, *op, s, true, base_off, n,
                            ) {
                                return cv;
                            }
                        }
                        _ => {}
                    }
                }
                let lv = self.eval_sparse_chunk(left, col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                let rv = self.eval_sparse_chunk(right, col_off, base_off, n);
                if self.requested.is_some() {
                    return ChunkVal::Scalar(FValue::Error(ErrKind::Ref));
                }
                eval_chunk_binary(*op, lv, rv, n)
            }
            SparseVecExpr::Func { kind, args } => {
                self.eval_chunk_func(kind, args, col_off, base_off, n)
            }
        }
    }
}

/// A factor that may be applied once to the finished sum. Factors of an ordinary size, such as
/// `*100` or `*0.0001`, cannot push a row out of range or down to zero.
fn is_plain_sp_scale(x: f64) -> bool {
    (1e-12..=1e12).contains(&x.abs())
}

/// Cross-cell grouped index key for conditional `SUMPRODUCT((col1=k1)*(col2=k2)*val)` /
/// `SUMPRODUCT(--(col1=k1), val1, val2)` patterns cached in `SharedCalcCaches`.
pub(super) type SumProductIndexKey = (Vec<SpColumnKey>, Option<SpColumnKey>, Vec<(RangeKey, bool)>);
/// A compared column, optionally seen through one function call such as `TEXT(…,"yyyymm")`.
pub(super) type SpColumnKey = (RangeKey, Option<String>);

/// A compared column together with the call that has to be applied to each of its cells.
#[derive(Clone)]
struct SpColumn<'n> {
    key: SpColumnKey,
    call: Option<&'n Node>,
}

/// Functions of one cell and constants that give a plain value for every input a blank can take,
/// so a column of their results can be indexed like a stored column.
fn sp_wrapper(id: FuncId) -> bool {
    matches!(
        id,
        FuncId::Left
            | FuncId::Right
            | FuncId::Mid
            | FuncId::Text
            | FuncId::Year
            | FuncId::Month
            | FuncId::Day
            | FuncId::Upper
            | FuncId::Lower
            | FuncId::Trim
            | FuncId::Int
    )
}

#[cfg(test)]
pub(crate) static SUMPRODUCT_INDEX_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static SUMPRODUCT_INDEX_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Debug)]
struct SpGroupOrdSlice {
    start: u32,
    len: u32,
    non_num_sum: (f64, f64),
    non_num_nz: u32,
    total_abs: f64,
    sum_valid: bool,
}

#[derive(Clone, Copy, Debug)]
struct SpExactEntry {
    sum: f64,
    abs_sum: f64,
    nz_cnt: u32,
    valid: bool,
}

#[derive(Clone, Debug)]
enum SpGroupStore {
    Exact(super::fxhash::FxHashMap<Box<[u8]>, SpExactEntry>),
    GroupedOrdered {
        groups: super::fxhash::FxHashMap<Box<[u8]>, SpGroupOrdSlice>,
        keys: Vec<f64>,
        prefix_hi: Vec<f64>,
        prefix_lo: Vec<f64>,
        prefix_nz: Vec<u32>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct SumProductGroupIndex {
    store: SpGroupStore,
    eq_has_empty: Vec<bool>,
    eq_has_fractional: Vec<bool>,
    /// The numbers that occur in each equality column, as bits.
    eq_numbers: Vec<super::fxhash::FxHashSet<u64>>,
    ord_has_fractional: bool,
    has_val_cols: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpCmpOp {
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl SpCmpOp {
    fn flip(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Neq => Self::Neq,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Neq => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

#[inline]
fn sp_push_key_part(buf: &mut Vec<u8>, v: &FValue, text_cache: &mut super::fxhash::FxHashMap<String, Box<[u8]>>) -> bool {
    match v {
        FValue::Number(n) if n.is_finite() => {
            let norm = if *n == 0.0 { 0.0 } else { *n };
            buf.push(0u8);
            buf.extend_from_slice(&norm.to_bits().to_le_bytes());
            true
        }
        FValue::Text(s) => {
            if !text_cache.contains_key(s.as_ref()) {
                let k = crate::collate::formula_text_key(s.as_ref(), false).into_boxed_slice();
                text_cache.insert(s.as_ref().to_owned(), k);
            }
            let key = text_cache[s.as_ref()].as_ref();
            buf.push(1u8);
            buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
            buf.extend_from_slice(key);
            true
        }
        FValue::Bool(b) => {
            buf.push(2u8);
            buf.push(u8::from(*b));
            true
        }
        FValue::Empty => {
            buf.push(3u8);
            true
        }
        _ => false,
    }
}

#[inline]
fn sp_push_empty_key_part(buf: &mut Vec<u8>) {
    buf.push(3u8);
}

impl SumProductGroupIndex {
    fn build(
        eq_cols: &[std::sync::Arc<super::lookup_cache::SharedCondColumn>],
        ord_col: Option<&super::lookup_cache::SharedCondColumn>,
        val_cols: &[(std::sync::Arc<super::lookup_cache::SharedCondColumn>, bool)],
        active_len: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        deadline: Option<std::time::Instant>,
    ) -> Option<Self> {
        const MAX_GROUPS: usize = 262_144;
        for c in eq_cols {
            if c.has_error || c.has_non_finite {
                return None;
            }
        }
        if let Some(oc) = ord_col
            && (oc.has_error || oc.has_non_finite)
        {
            return None;
        }
        for (vc, coerced_by_mul) in val_cols {
            if vc.has_error || vc.has_non_finite {
                return None;
            }
            if *coerced_by_mul && (vc.has_bool || vc.has_coerced_non_strict || vc.has_non_coerced_text) {
                return None;
            }
        }

        let eq_has_empty: Vec<bool> = eq_cols.iter().map(|c| c.has_empty).collect();
        let mut eq_has_fractional = vec![false; eq_cols.len()];
        let mut eq_numbers: Vec<super::fxhash::FxHashSet<u64>> = vec![Default::default(); eq_cols.len()];
        // Called for the first row of every group, which covers all numbers.
        let mut note_numbers = |row: usize| {
            for (numbers, col) in eq_numbers.iter_mut().zip(eq_cols) {
                if let FValue::Number(n) = col.cond_fvalue_at(row) {
                    numbers.insert(if n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() });
                }
            }
        };
        let mut ord_has_fractional = false;
        let mut text_cache: super::fxhash::FxHashMap<String, Box<[u8]>> = Default::default();
        let mut key_buf = Vec::with_capacity(eq_cols.len() * 16);

        let compute_row_val = |row: usize| -> Option<f64> {
            let mut prod = 1.0f64;
            for (vc, coerced_by_mul) in val_cols {
                if let Some(n) = vc.strict_number_opt_at(row) {
                    prod *= n;
                } else if *coerced_by_mul {
                    if vc.is_non_empty_at(row) {
                        // Non-empty text/bool inside `*` triggers coercion or #VALUE!: bail cleanly.
                        return None;
                    }
                    prod *= 0.0;
                } else {
                    prod *= 0.0;
                }
                if !prod.is_finite() {
                    // Row-level overflow or `Inf * 0.0 = NaN` depends on exact factor order and
                    // match predicate: bail cleanly to exact evaluation.
                    return None;
                }
            }
            Some(prod)
        };

        let store = match ord_col {
            None => {
                let mut map: super::fxhash::FxHashMap<Box<[u8]>, SpExactEntry> = Default::default();
                for row in 0..active_len {
                    if (row & 8191) == 0
                        && (cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                            || deadline.is_some_and(|d| std::time::Instant::now() >= d))
                    {
                        return None;
                    }
                    let val = compute_row_val(row)?;
                    key_buf.clear();
                    for (ci, col) in eq_cols.iter().enumerate() {
                        let fv = col.cond_fvalue_at(row);
                        if let FValue::Number(n) = fv
                            && n.fract() != 0.0
                        {
                            eq_has_fractional[ci] = true;
                        }
                        if !sp_push_key_part(&mut key_buf, &fv, &mut text_cache) {
                            return None;
                        }
                    }
                    if let Some(slot) = map.get_mut(key_buf.as_slice()) {
                        slot.sum += val;
                        slot.abs_sum += val.abs();
                        if val != 0.0 {
                            slot.nz_cnt += 1;
                        }
                        if !slot.sum.is_finite() || !slot.abs_sum.is_finite() {
                            slot.valid = false;
                        }
                    } else {
                        if map.len() >= MAX_GROUPS {
                            return None;
                        }
                        note_numbers(row);
                        map.insert(
                            key_buf.as_slice().into(),
                            SpExactEntry {
                                sum: val,
                                abs_sum: val.abs(),
                                nz_cnt: u32::from(val != 0.0),
                                valid: val.is_finite(),
                            },
                        );
                    }
                }
                SpGroupStore::Exact(map)
            }
            Some(oc) => {
                // Only build grouped-ordered when ordered column contains only strict numbers/empty/text
                // without mixed-type Excel comparison traps (numbers < text < bool).
                if oc.has_bool || oc.has_coerced_non_strict || oc.has_non_coerced_text {
                    return None;
                }
                let mut group_ids: super::fxhash::FxHashMap<Box<[u8]>, u32> = Default::default();
                let mut group_meta: Vec<(Box<[u8]>, u32, (f64, f64), f64, u32)> = Vec::new();
                let mut raw_entries: Vec<(u32, f64, f64)> = Vec::with_capacity(active_len.min(65_536));
                for row in 0..active_len {
                    if (row & 8191) == 0
                        && (cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                            || deadline.is_some_and(|d| std::time::Instant::now() >= d))
                    {
                        return None;
                    }
                    let val = compute_row_val(row)?;
                    key_buf.clear();
                    for (ci, col) in eq_cols.iter().enumerate() {
                        let fv = col.cond_fvalue_at(row);
                        if let FValue::Number(n) = fv
                            && n.fract() != 0.0
                        {
                            eq_has_fractional[ci] = true;
                        }
                        if !sp_push_key_part(&mut key_buf, &fv, &mut text_cache) {
                            return None;
                        }
                    }
                    let gid = if let Some(&id) = group_ids.get(key_buf.as_slice()) {
                        id
                    } else {
                        if group_meta.len() >= MAX_GROUPS {
                            return None;
                        }
                        note_numbers(row);
                        let id = group_meta.len() as u32;
                        let boxed: Box<[u8]> = key_buf.as_slice().into();
                        group_ids.insert(boxed.clone(), id);
                        group_meta.push((boxed, 0, (0.0, 0.0), 0.0, 0));
                        id
                    };
                    if let Some(k) = oc.strict_number_opt_at(row) {
                        let kn = if k == 0.0 { 0.0 } else { k };
                        if kn.fract() != 0.0 {
                            ord_has_fractional = true;
                        }
                        group_meta[gid as usize].1 += 1;
                        raw_entries.push((gid, kn, val));
                    } else if !oc.is_non_empty_at(row) {
                        // In Excel relational `=`, `<`, `<=`, `>`, `>=`, Empty compares as 0.0 against numbers!
                        group_meta[gid as usize].1 += 1;
                        raw_entries.push((gid, 0.0, val));
                    } else {
                        // Text > any number in Excel relational comparisons: bail cleanly if present!
                        return None;
                    }
                }
                let total = raw_entries.len();
                let mut starts = Vec::with_capacity(group_meta.len());
                let mut cur = 0u32;
                for m in &group_meta {
                    starts.push(cur);
                    cur = cur.checked_add(m.1)?;
                }
                let mut wpos = starts.clone();
                let mut scattered = vec![(0.0f64, 0.0f64); total];
                for (gid, k, v) in raw_entries {
                    let pos = wpos[gid as usize] as usize;
                    wpos[gid as usize] += 1;
                    scattered[pos] = (k, v);
                }
                let mut keys = Vec::with_capacity(total);
                let mut prefix_hi = Vec::with_capacity(total);
                let mut prefix_lo = Vec::with_capacity(total);
                let mut prefix_nz = Vec::with_capacity(total);
                let mut groups: super::fxhash::FxHashMap<Box<[u8]>, SpGroupOrdSlice> = Default::default();
                for (gid, (gkey, glen, nn_sum, nn_abs, nn_nz)) in group_meta.into_iter().enumerate() {
                    let s = starts[gid] as usize;
                    let len = glen as usize;
                    let slice = &mut scattered[s..s + len];
                    slice.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                    let mut acc = (0.0f64, 0.0f64);
                    let mut abs_run = 0.0f64;
                    let mut nz_run = 0u32;
                    let mut sum_valid = true;
                    for &(k, v) in slice.iter() {
                        keys.push(k);
                        if v != 0.0 {
                            nz_run += 1;
                        }
                        abs_run += v.abs();
                        if !v.is_finite()
                            || !abs_run.is_finite()
                            || abs_run > super::conditional_index::FLOAT_SORTED_ABS_LIMIT
                        {
                            sum_valid = false;
                        }
                        if sum_valid {
                            acc = super::conditional_index::dd_add_f64(acc.0, acc.1, v);
                            if !acc.0.is_finite() || !acc.1.is_finite() {
                                sum_valid = false;
                            }
                        }
                        prefix_hi.push(acc.0);
                        prefix_lo.push(acc.1);
                        prefix_nz.push(nz_run);
                    }
                    let total_abs = abs_run + nn_abs;
                    if !total_abs.is_finite()
                        || total_abs > super::conditional_index::FLOAT_SORTED_ABS_LIMIT
                        || !nn_sum.0.is_finite()
                        || !nn_sum.1.is_finite()
                    {
                        sum_valid = false;
                    }
                    groups.insert(
                        gkey,
                        SpGroupOrdSlice {
                            start: starts[gid],
                            len: glen,
                            non_num_sum: nn_sum,
                            non_num_nz: nn_nz,
                            total_abs,
                            sum_valid,
                        },
                    );
                }
                SpGroupStore::GroupedOrdered {
                    groups,
                    keys,
                    prefix_hi,
                    prefix_lo,
                    prefix_nz,
                }
            }
        };

        #[cfg(test)]
        SUMPRODUCT_INDEX_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Self {
            store,
            eq_has_empty,
            eq_has_fractional,
            eq_numbers,
            ord_has_fractional,
            has_val_cols: !val_cols.is_empty(),
        })
    }

    fn query(
        &self,
        eq_vals: &[FValue],
        ord_interval: Option<super::conditional_index::NumericInterval>,
        scale: f64,
        empty_tail: usize,
    ) -> Option<f64> {
        // Under Excel `=`, Empty matches Empty, 0.0, "", and FALSE.
        // If any lookup key is itself `Empty`, fall back to exact row evaluation so it matches
        // all four representations (`Empty`, `0.0`, `""`, `FALSE`) in the column.
        if eq_vals.len() > 8 {
            return None;
        }
        #[derive(Clone, Copy)]
        enum EqCand {
            Primary,
            NumBits(u64),
            Empty,
        }
        const ULP_SAFE_LIMIT: f64 = (1u64 << 50) as f64;
        let mut cands_per_col: Vec<Vec<EqCand>> = Vec::with_capacity(eq_vals.len());
        let mut total_combos = 1usize;
        for (i, v) in eq_vals.iter().enumerate() {
            if matches!(v, FValue::Empty) {
                return None;
            }
            let mut cands = Vec::with_capacity(1);
            match v {
                FValue::Number(y) if y.is_finite() => {
                    let norm = if *y == 0.0 { 0.0 } else { *y };
                    if norm != 0.0 && (self.eq_has_fractional[i] || norm.fract() != 0.0) {
                        if norm.abs() >= ULP_SAFE_LIMIT {
                            return None;
                        }
                        let base_bits = norm.to_bits();
                        let mut bits_list: [u64; 9] = [0; 9];
                        let mut n_bits = 0usize;
                        for d in -4i64..=4i64 {
                            if let Some(b) = base_bits.checked_add_signed(d) {
                                let cand = f64::from_bits(b);
                                if cand.is_finite() && cmp_f64_excel(cand, norm).is_eq() {
                                    let nb = if cand == 0.0 { 0.0f64.to_bits() } else { b };
                                    if self.eq_numbers[i].contains(&nb)
                                        && !bits_list[..n_bits].contains(&nb)
                                    {
                                        bits_list[n_bits] = nb;
                                        n_bits += 1;
                                    }
                                }
                            }
                        }
                        for &nb in &bits_list[..n_bits] {
                            cands.push(EqCand::NumBits(nb));
                        }
                    } else {
                        cands.push(EqCand::Primary);
                    }
                }
                FValue::Text(_) | FValue::Bool(_) => cands.push(EqCand::Primary),
                _ => return None,
            }
            if self.eq_has_empty[i] {
                let matches_empty = match v {
                    FValue::Number(n) => *n == 0.0,
                    FValue::Text(s) => s.is_empty(),
                    FValue::Bool(false) => true,
                    _ => false,
                };
                if matches_empty {
                    cands.push(EqCand::Empty);
                }
            }
            total_combos = total_combos.saturating_mul(cands.len());
            // Each one is a hash lookup, far cheaper than reading every row. None at all means
            // that no row matches.
            if total_combos > 128 {
                return None;
            }
            cands_per_col.push(cands);
        }

        let use_excel_ord_cmp = if let Some(iv) = ord_interval {
            let need = self.ord_has_fractional
                || iv.lo.is_some_and(|(v, _)| v.fract() != 0.0)
                || iv.hi.is_some_and(|(v, _)| v.fract() != 0.0)
                || iv.neq[..iv.neq_len as usize]
                    .iter()
                    .any(|v| v.fract() != 0.0);
            if need {
                let any_huge = iv.lo.is_some_and(|(v, _)| v.abs() >= ULP_SAFE_LIMIT)
                    || iv.hi.is_some_and(|(v, _)| v.abs() >= ULP_SAFE_LIMIT)
                    || iv.neq[..iv.neq_len as usize]
                        .iter()
                        .any(|v| v.abs() >= ULP_SAFE_LIMIT);
                if any_huge {
                    return None;
                }
            }
            need
        } else {
            false
        };

        let mut text_cache: super::fxhash::FxHashMap<String, Box<[u8]>> = Default::default();
        let mut key_buf = Vec::with_capacity(eq_vals.len() * 16);
        let mut total_dd = (0.0f64, 0.0f64);
        let mut combined_abs = 0.0f64;
        let mut total_nz = 0u64;
        let mut matched_buckets = 0usize;

        for combo in 0..total_combos {
            key_buf.clear();
            let mut rem = combo;
            for (i, v) in eq_vals.iter().enumerate() {
                let cs = &cands_per_col[i];
                let choice = cs[rem % cs.len()];
                rem /= cs.len();
                match choice {
                    EqCand::Empty => sp_push_empty_key_part(&mut key_buf),
                    EqCand::NumBits(bits) => {
                        key_buf.push(0u8);
                        key_buf.extend_from_slice(&bits.to_le_bytes());
                    }
                    EqCand::Primary => {
                        if !sp_push_key_part(&mut key_buf, v, &mut text_cache) {
                            return None;
                        }
                    }
                }
            }
            match &self.store {
                SpGroupStore::Exact(map) => {
                    if let Some(entry) = map.get(key_buf.as_slice()) {
                        if !entry.valid {
                            return None;
                        }
                        if entry.nz_cnt > 0 {
                            total_dd = super::conditional_index::dd_add_f64(
                                total_dd.0,
                                total_dd.1,
                                entry.sum,
                            );
                            combined_abs += entry.abs_sum;
                            total_nz += u64::from(entry.nz_cnt);
                            matched_buckets += 1;
                        }
                    }
                }
                SpGroupStore::GroupedOrdered {
                    groups,
                    keys,
                    prefix_hi,
                    prefix_lo,
                    prefix_nz,
                } => {
                    let interval = ord_interval?;
                    if !interval.empty
                        && let Some(sl) = groups.get(key_buf.as_slice())
                    {
                        if !sl.sum_valid {
                            return None;
                        }
                        let start = sl.start as usize;
                        let len = sl.len as usize;
                        let ks = &keys[start..start + len];
                        let pref = |pos: usize| -> ((f64, f64), u32) {
                            if pos == 0 {
                                ((0.0, 0.0), 0)
                            } else {
                                let idx = start + pos - 1;
                                ((prefix_hi[idx], prefix_lo[idx]), prefix_nz[idx])
                            }
                        };
                        let lt_cut = |v: f64| -> usize {
                            if use_excel_ord_cmp {
                                ks.partition_point(|x| cmp_f64_excel(*x, v).is_lt())
                            } else {
                                ks.partition_point(|x| *x < v)
                            }
                        };
                        let le_cut = |v: f64| -> usize {
                            if use_excel_ord_cmp {
                                ks.partition_point(|x| !cmp_f64_excel(*x, v).is_gt())
                            } else {
                                ks.partition_point(|x| *x <= v)
                            }
                        };
                        let (p_lo, p_hi, mut dd_sum, mut range_nz) =
                            if interval.is_unbounded_neq_only() {
                                let (s_all, nz_all) = pref(len);
                                (
                                    0usize,
                                    len,
                                    super::conditional_index::dd_add(s_all, sl.non_num_sum),
                                    nz_all + sl.non_num_nz,
                                )
                            } else {
                                let p_lo = match interval.lo {
                                    None => 0,
                                    Some((v, true)) => lt_cut(v),
                                    Some((v, false)) => le_cut(v),
                                };
                                let p_hi = match interval.hi {
                                    None => len,
                                    Some((v, true)) => le_cut(v),
                                    Some((v, false)) => lt_cut(v),
                                };
                                if p_hi > p_lo {
                                    let (s_lo, nz_lo) = pref(p_lo);
                                    let (s_hi, nz_hi) = pref(p_hi);
                                    (
                                        p_lo,
                                        p_hi,
                                        super::conditional_index::dd_sub(s_hi, s_lo),
                                        nz_hi - nz_lo,
                                    )
                                } else {
                                    (p_lo, p_lo, (0.0, 0.0), 0)
                                }
                            };
                        for &ex in &interval.neq[..interval.neq_len as usize] {
                            let lo = lt_cut(ex).max(p_lo);
                            let hi = le_cut(ex).min(p_hi);
                            if hi > lo {
                                let (s_lo, nz_lo) = pref(lo);
                                let (s_hi, nz_hi) = pref(hi);
                                dd_sum = super::conditional_index::dd_sub(
                                    dd_sum,
                                    super::conditional_index::dd_sub(s_hi, s_lo),
                                );
                                range_nz -= nz_hi - nz_lo;
                            }
                        }
                        if range_nz > 0 {
                            let gsum = dd_sum.0 + dd_sum.1;
                            if !gsum.is_finite() {
                                return None;
                            }
                            if sl.total_abs > gsum.abs() * 1e9 {
                                return None;
                            }
                            total_dd = super::conditional_index::dd_add(total_dd, dd_sum);
                            combined_abs += sl.total_abs;
                            total_nz += u64::from(range_nz);
                            matched_buckets += 1;
                        }
                    }
                }
            }
        }

        let mut total = if total_nz == 0 {
            0.0
        } else {
            let t = total_dd.0 + total_dd.1;
            if !t.is_finite() {
                return None;
            }
            if matched_buckets > 1
                && (combined_abs > super::conditional_index::FLOAT_SORTED_ABS_LIMIT
                    || combined_abs > t.abs() * 1e9)
            {
                return None;
            }
            // The scale is applied once at the end. If a single row could overflow with it, the
            // rows have to be read one by one.
            if !(combined_abs * scale).is_finite() {
                return None;
            }
            t
        };

        // Empty tail rows beyond `active_len`: only non-zero when counting (`!has_val_cols`) and
        // every condition matches Empty (`0.0` for numeric ordered comparisons).
        if empty_tail > 0 && !self.has_val_cols {
            let eq_match_empty = eq_vals.iter().all(|v| match v {
                FValue::Empty => true,
                FValue::Number(n) => *n == 0.0,
                FValue::Text(s) => s.is_empty(),
                FValue::Bool(false) => true,
                _ => false,
            });
            let ord_match_empty = ord_interval.is_none_or(|iv| iv.contains_num(0.0));
            if eq_match_empty && ord_match_empty {
                total += empty_tail as f64;
            }
        }

        #[cfg(test)]
        SUMPRODUCT_INDEX_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(total * scale)
    }
}

impl Calc<'_> {
    fn extract_sp_range_col(&mut self, node: &Node, si: usize, expected_rows: usize) -> Option<RangeKey> {
        let rk = self.ifs_range_key(node, si)?;
        if rk.2 != rk.4 || rk.1 < 0 || rk.3 < rk.1 {
            return None;
        }
        let rows = (rk.3 - rk.1 + 1) as usize;
        (rows == expected_rows).then_some(rk)
    }

    fn extract_sp_column<'n>(
        &mut self,
        node: &'n Node,
        si: usize,
        expected_rows: usize,
    ) -> Option<SpColumn<'n>> {
        if let Some(rk) = self.extract_sp_range_col(node, si, expected_rows) {
            return Some(SpColumn { key: (rk, None), call: None });
        }
        let Node::Func(name, args) = node else {
            return None;
        };
        let (first, rest) = args.split_first()?;
        if self.shared.is_none()
            || !sp_wrapper(name.id())
            || !rest.iter().all(|a| matches!(a, Node::Number(_) | Node::Text(_)))
        {
            return None;
        }
        let rk = self.extract_sp_range_col(first, si, expected_rows)?;
        Some(SpColumn { key: (rk, Some(format!("{}{rest:?}", name.as_str()))), call: Some(node) })
    }

    /// The compared column as an index source. Results of a call are computed once per distinct
    /// cell value; dates and codes repeat a lot.
    fn sp_column_values(
        &mut self,
        column: &SpColumn<'_>,
        range: RangeKey,
    ) -> Option<std::sync::Arc<super::lookup_cache::SharedCondColumn>> {
        const MAX_MEMO: usize = 65_536;
        let Some(Node::Func(name, args)) = column.call else {
            return self.shared_cond_col_internal(range);
        };
        let len = (range.3 - range.1 + 1) as usize;
        let cells = self.materialize_range(range, len).ok()?;
        if self.requested.is_some() || self.aborted || cells.len() != len {
            return None;
        }
        let mut call: Vec<Arg> = vec![Arg::Val(FValue::Empty)];
        for arg in &args[1..] {
            call.push(Arg::Val(match arg {
                Node::Number(n) => FValue::Number(*n),
                Node::Text(t) => FValue::text(t.to_string()),
                _ => return None,
            }));
        }
        let mut memo: FxHashMap<super::CritCacheKey, FValue> = FxHashMap::default();
        let mut results = Vec::with_capacity(len);
        for (i, cell) in cells.iter().enumerate() {
            if i & 4095 == 0 && self.check_abort() {
                return None;
            }
            let key = super::CritCacheKey::from_fvalue(cell);
            let value = match memo.get(&key) {
                Some(hit) => hit.clone(),
                None => {
                    call[0] = Arg::Val(cell.clone());
                    let value = functions::call_id_in(self.ctx, name.id(), name.as_str(), &call);
                    if memo.len() < MAX_MEMO {
                        memo.insert(key, value.clone());
                    }
                    value
                }
            };
            if matches!(value, FValue::Error(_) | FValue::Array(_) | FValue::Lambda(_)) {
                return None;
            }
            results.push((range.1 as u32 + i as u32, super::from_fvalue(&value)));
        }
        Some(std::sync::Arc::new(super::lookup_cache::SharedCondColumn::build_from_ext_col(
            range.1 as u32,
            range.3 as u32,
            range.2 as u32,
            &results,
        )))
    }

    fn extract_sp_cmp_factor<'n>(
        &mut self,
        node: &'n Node,
        si: usize,
        expected_rows: usize,
    ) -> Option<(SpColumn<'n>, SpCmpOp, FValue)> {
        let Node::Binary(op, lhs, rhs) = node else {
            return None;
        };
        let cmp = match op {
            BinOp::Eq => SpCmpOp::Eq,
            BinOp::Ne => SpCmpOp::Neq,
            BinOp::Lt => SpCmpOp::Lt,
            BinOp::Le => SpCmpOp::Le,
            BinOp::Gt => SpCmpOp::Gt,
            BinOp::Ge => SpCmpOp::Ge,
            _ => return None,
        };
        if let Some(rk) = self.extract_sp_column(lhs, si, expected_rows) {
            if self.node_uncropped_dims(rhs, si) != Some((1, 1)) {
                return None;
            }
            let sv = self.eval_node(rhs, si).scalar();
            if self.requested.is_some() || self.aborted || matches!(sv, FValue::Error(_)) {
                return None;
            }
            return Some((rk, cmp, sv));
        }
        if let Some(rk) = self.extract_sp_column(rhs, si, expected_rows) {
            if self.node_uncropped_dims(lhs, si) != Some((1, 1)) {
                return None;
            }
            let sv = self.eval_node(lhs, si).scalar();
            if self.requested.is_some() || self.aborted || matches!(sv, FValue::Error(_)) {
                return None;
            }
            return Some((rk, cmp.flip(), sv));
        }
        None
    }

    fn collect_sp_factors<'n>(
        &mut self,
        node: &'n Node,
        si: usize,
        expected_rows: usize,
        in_mul: bool,
        coerced: bool,
        conds: &mut Vec<(SpColumn<'n>, SpCmpOp, FValue)>,
        val_cols: &mut Vec<(RangeKey, bool)>,
        scale: &mut f64,
    ) -> bool {
        match node {
            Node::Binary(BinOp::Mul, a, b) => {
                self.collect_sp_factors(a, si, expected_rows, true, true, conds, val_cols, scale)
                    && self.collect_sp_factors(b, si, expected_rows, true, true, conds, val_cols, scale)
            }
            Node::Binary(BinOp::Add, a, b) => {
                // Support `(cond)+0` / `0+(cond)` coercion idiom.
                if matches!(b.as_ref(), Node::Number(x) if *x == 0.0) {
                    self.collect_sp_factors(a, si, expected_rows, in_mul, true, conds, val_cols, scale)
                } else if matches!(a.as_ref(), Node::Number(x) if *x == 0.0) {
                    self.collect_sp_factors(b, si, expected_rows, in_mul, true, conds, val_cols, scale)
                } else {
                    false
                }
            }
            Node::Unary(true, inner) => {
                *scale = -*scale;
                self.collect_sp_factors(inner, si, expected_rows, in_mul, true, conds, val_cols, scale)
            }
            Node::Unary(false, inner) => {
                self.collect_sp_factors(inner, si, expected_rows, in_mul, true, conds, val_cols, scale)
            }
            Node::Binary(BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, _, _) => {
                if !coerced {
                    // Bare uncoerced comparison arg in SUMPRODUCT((A=x)) yields Bool array -> 0!
                    return false;
                }
                if let Some(f) = self.extract_sp_cmp_factor(node, si, expected_rows) {
                    conds.push(f);
                    true
                } else {
                    false
                }
            }
            Node::Number(x) if in_mul && is_plain_sp_scale(*x) => {
                *scale *= *x;
                true
            }
            _ => {
                if let Some(rk) = self.extract_sp_range_col(node, si, expected_rows) {
                    val_cols.push((rk, coerced));
                    true
                } else if in_mul && self.node_uncropped_dims(node, si) == Some((1, 1)) {
                    let sv = self.eval_node(node, si).scalar();
                    if self.requested.is_some() || self.aborted {
                        return false;
                    }
                    if let FValue::Number(n) = sv
                        && is_plain_sp_scale(n)
                    {
                        *scale *= n;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        }
    }

    /// Cross-cell grouped indexing for conditional `SUMPRODUCT((col1=k1)*(col2=k2)*val)` /
    /// `SUMPRODUCT(--(col1=k1), val1, val2)` patterns: reduces M summary cells over N rows from
    /// O(M * N) to O(N + M) / O(N + M log G) using `SharedCalcCaches`.
    pub(super) fn try_indexed_sumproduct(&mut self, nodes: &[Node], si: usize) -> Option<FValue> {
        if nodes.is_empty() || self.requested.is_some() {
            return None;
        }
        let (rows, cols) = self.node_uncropped_dims(&nodes[0], si)?;
        if cols != 1 || rows <= 256 {
            return None;
        }
        for node in &nodes[1..] {
            if self.node_uncropped_dims(node, si) != Some((rows, 1)) {
                return None;
            }
        }
        let mut conds: Vec<(SpColumn<'_>, SpCmpOp, FValue)> = Vec::new();
        let mut val_cols: Vec<(RangeKey, bool)> = Vec::new();
        let mut scale = 1.0f64;
        for node in nodes {
            if !self.collect_sp_factors(
                node,
                si,
                rows,
                false,
                false,
                &mut conds,
                &mut val_cols,
                &mut scale,
            ) {
                return None;
            }
        }
        if self.requested.is_some() || self.aborted {
            return None;
        }
        if conds.is_empty() || !is_plain_sp_scale(scale) {
            return None;
        }

        // Partition conditions into exact-equality (`=`) columns and at most one ordered numeric column.
        let mut eq_rks: Vec<SpColumn<'_>> = Vec::new();
        let mut eq_vals: Vec<FValue> = Vec::new();
        let mut ord_rk: Option<SpColumn<'_>> = None;
        let mut ord_crits: Vec<super::conditional_index::CondCrit> = Vec::new();
        for (rk, op, val) in conds {
            if op == SpCmpOp::Eq {
                if let Some(pos) = eq_rks.iter().position(|k| k.key == rk.key) {
                    // Duplicate `=` on same col: bail if conflicting or let fallback handle.
                    if eq_vals[pos] != val {
                        return None;
                    }
                } else {
                    eq_rks.push(rk);
                    eq_vals.push(val);
                }
            } else {
                let FValue::Number(n) = val else {
                    return None;
                };
                if !n.is_finite() {
                    return None;
                }
                if let Some(existing) = &ord_rk {
                    if existing.key != rk.key {
                        return None;
                    }
                } else {
                    ord_rk = Some(rk);
                }
                ord_crits.push(super::conditional_index::CondCrit {
                    kind: super::conditional_index::CondCritKind::Number {
                        op: op.as_str(),
                        val: if n == 0.0 { 0.0 } else { n },
                    },
                });
            }
        }
        if eq_rks.is_empty() || eq_rks.len() > 8 {
            return None;
        }
        let ord_interval = if ord_rk.is_some() {
            // Multi-bound fractional intervals (e.g. `>= 0.1+0.2` AND `<= 0.3`) can interact with
            // 2-ULP float equality in ways exact `fold_numeric_bounds` marks empty: bail cleanly.
            // Bounds that are clearly apart cannot.
            let bounds: Vec<f64> = ord_crits
                .iter()
                .filter_map(|c| match c.kind {
                    super::conditional_index::CondCritKind::Number { val, .. } => Some(val),
                    _ => None,
                })
                .collect();
            let too_close = |a: f64, b: f64| {
                (a.fract() != 0.0 || b.fract() != 0.0)
                    && (a - b).abs() <= a.abs().max(b.abs()) * 1e-9
            };
            if bounds
                .iter()
                .enumerate()
                .any(|(i, &a)| bounds[i + 1..].iter().any(|&b| too_close(a, b)))
            {
                return None;
            }
            Some(super::conditional_index::fold_numeric_bounds(&ord_crits)?)
        } else {
            None
        };

        // Compute aligned active prefix length across all referenced columns (skip whole-col blank tails).
        let mut active_len = 0usize;
        for &rk in eq_rks
            .iter()
            .chain(ord_rk.iter())
            .map(|c| &c.key.0)
            .chain(val_cols.iter().map(|(k, _)| k))
        {
            let cm = self.col_max_row(rk.0, rk.2 as u32);
            if i64::from(cm) >= rk.1 {
                let leaf_active = ((i64::from(cm) - rk.1) as usize + 1).min(rows);
                active_len = active_len.max(leaf_active);
            }
        }
        if active_len < 64 {
            return None;
        }
        let trim_rk = |rk: RangeKey| -> RangeKey {
            (rk.0, rk.1, rk.2, rk.1 + active_len as i64 - 1, rk.4)
        };
        let trim_key = |c: &SpColumn<'_>| -> SpColumnKey { (trim_rk(c.key.0), c.key.1.clone()) };
        let wrapped = eq_rks.iter().chain(&ord_rk).any(|c| c.call.is_some());
        if wrapped && val_cols.is_empty() && rows > active_len {
            // A call can turn the blank rows below the data into a match, such as MONTH(blank)=1.
            return None;
        }
        let val_cols_trim: Vec<(RangeKey, bool)> = val_cols
            .iter()
            .map(|&(rk, m)| (trim_rk(rk), m))
            .collect();
        let cache_key: SumProductIndexKey =
            (eq_rks.iter().map(trim_key).collect(), ord_rk.as_ref().map(trim_key), val_cols_trim.clone());
        // Reading a column through a call pays off from the second formula on.
        if wrapped && !self.shared.is_some_and(|s| s.sumproduct_seen_before(&cache_key)) {
            return None;
        }

        let index = if let Some(hit) = self.shared.and_then(|s| s.get_sumproduct_group(&cache_key)) {
            hit?
        } else {
            let _sf = self.shared.map(|s| {
                s.grouped_build_mu[super::SharedCalcCaches::shard_idx(&cache_key)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            });
            if let Some(hit) = self.shared.and_then(|s| s.get_sumproduct_group(&cache_key)) {
                hit?
            } else {
                let mut eq_scs = Vec::with_capacity(eq_rks.len());
                for column in &eq_rks {
                    eq_scs.push(self.sp_column_values(column, trim_rk(column.key.0))?);
                }
                let ord_sc = match &ord_rk {
                    Some(column) => Some(self.sp_column_values(column, trim_rk(column.key.0))?),
                    None => None,
                };
                let mut val_scs = Vec::with_capacity(val_cols_trim.len());
                for &(rk, mul) in &val_cols_trim {
                    val_scs.push((self.shared_cond_col_internal(rk)?, mul));
                }
                if self.requested.is_some() || self.aborted {
                    return None;
                }
                let built = SumProductGroupIndex::build(
                    &eq_scs,
                    ord_sc.as_deref(),
                    &val_scs,
                    active_len,
                    self.cancel,
                    self.deadline,
                )
                .map(std::sync::Arc::new);
                if let Some(s) = self.shared {
                    s.put_sumproduct_group(cache_key, built.clone());
                }
                built?
            }
        };

        index
            .query(&eq_vals, ord_interval, scale, rows - active_len)
            .map(FValue::number)
    }

    /// 256-row page-chunked streaming evaluator for conditional / expression / scalar-lifted / 2D
    /// `SUMPRODUCT` (e.g. `=SUMPRODUCT((MONTH(A2:A200000)=1)*B2:B200000)` and
    /// `=SUMPRODUCT(A2:D200000, E2:H200000)`) avoiding full-column/2D `Vec<FValue>` materialization.
    pub(super) fn try_chunked_sumproduct(&mut self, nodes: &[Node], si: usize) -> Option<FValue> {
        if nodes.is_empty() || self.requested.is_some() {
            return None;
        }
        let (rows, cols) = self.node_uncropped_dims(&nodes[0], si)?;
        let eligible =
            (cols == 1 && rows > 256) || (cols > 1 && rows >= 16 && rows.saturating_mul(cols) > 256);
        if !eligible {
            return None;
        }
        for node in nodes {
            if self.node_uncropped_dims(node, si) != Some((rows, cols)) {
                return None;
            }
            let (has_vec, has_row_seq) = self.sparse_vec_shape(node, si, rows, cols, false)?;
            if !has_vec || has_row_seq {
                return None;
            }
        }
        let mut exprs = Vec::with_capacity(nodes.len());
        let mut row_leaves: Vec<(usize, u32, u32, u32)> = Vec::new();
        for node in nodes {
            let expr = self.build_sparse_vec_expr(node, si, rows, cols, false)?;
            if sparse_expr_depth(&expr) > 32 {
                return None;
            }
            collect_row_leaves(&expr, cols, &mut row_leaves);
            exprs.push(expr);
        }
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if row_leaves.is_empty() {
            return None;
        }
        // Compute active prefix length so whole-column refs (`A:A`, `A:D`) skip trailing empty rows in O(1).
        let mut active_len = 0usize;
        let mut total_leaf_cols = 0usize;
        for &(sheet_idx, r1, c1, col_cnt) in &row_leaves {
            total_leaf_cols = total_leaf_cols.saturating_add(col_cnt as usize);
            for dc in 0..col_cnt {
                let max_r = self.col_max_row(sheet_idx, c1 + dc);
                if max_r >= r1 {
                    let leaf_active = ((max_r - r1) as usize + 1).min(rows);
                    active_len = active_len.max(leaf_active);
                }
            }
        }

        // Align chunks to page boundaries of `row_leaves[0]` so every leaf with the same `r1 % 256`
        // hits a single `Page` per chunk. Outer loop over 256-row chunks + inner loop over `0..cols`
        // preserves exact row-major error ordering while keeping memory strictly O(256).
        let lead_r1 = row_leaves[0].1;
        let mut off = 0usize;
        let mut chunk_idx = 0usize;
        let mut total = 0.0f64;
        let mut chunks: Vec<ChunkVal> = Vec::with_capacity(exprs.len());

        while off < active_len {
            if (chunk_idx & 31) == 31 && self.check_abort() {
                return None;
            }
            chunk_idx += 1;
            let page_rem = CHUNK_MAX - ((lead_r1 as usize + off) & (CHUNK_MAX - 1));
            let n = page_rem.min(active_len - off);
            let mut chunk_err: Option<(usize, usize, ErrKind)> = None;

            for col_off in 0..cols {
                chunks.clear();
                for expr in &exprs {
                    let cv = self.eval_sparse_chunk(expr, col_off, off, n);
                    if self.requested.is_some() {
                        return Some(FValue::Error(ErrKind::Ref));
                    }
                    chunks.push(cv);
                }

                let has_mixed_or_err = chunks.iter().any(|c| {
                    matches!(c, ChunkVal::Mixed(_) | ChunkVal::Scalar(FValue::Error(_)))
                });

                if has_mixed_or_err {
                    let row_limit = chunk_err.map_or(n, |(er, _, _)| er + 1);
                    for i in 0..row_limit {
                        let mut prod = 1.0f64;
                        let mut row_err = None;
                        for c in &chunks {
                            match c.sumproduct_cell_num(i) {
                                Ok(v) => prod *= v,
                                Err(e) => {
                                    row_err = Some(e);
                                    break;
                                }
                            }
                        }
                        if let Some(e) = row_err {
                            if chunk_err.is_none_or(|(er, ec, _)| (i, col_off) < (er, ec)) {
                                chunk_err = Some((i, col_off, e));
                            }
                            break;
                        }
                        if chunk_err.is_none() {
                            total += prod;
                        }
                    }
                } else if chunk_err.is_none() {
                    let valid_mask = chunk_valid_mask(n);
                    let mut any_zero_chunk = false;
                    let mut mask = valid_mask;
                    let mut scale = 1.0f64;
                    let mut scale_all_unit = true;
                    let mut num_arrays: Vec<&[f64; CHUNK_MAX]> = Vec::new();
                    for c in &chunks {
                        match c {
                            ChunkVal::AllEmpty | ChunkVal::BoolMask(_) => {
                                any_zero_chunk = true;
                            }
                            ChunkVal::Scalar(v) => match v {
                                FValue::Number(x) => {
                                    if *x != 1.0 && *x != -1.0 {
                                        scale_all_unit = false;
                                    }
                                    scale *= *x;
                                    if scale == 0.0 {
                                        any_zero_chunk = true;
                                    }
                                }
                                _ => {
                                    any_zero_chunk = true;
                                }
                            },
                            ChunkVal::ZeroOneMask(m) => {
                                mask = mask_and(mask, *m);
                                if mask_is_zero(mask) {
                                    any_zero_chunk = true;
                                }
                            }
                            ChunkVal::NegZeroOneMask(m) => {
                                mask = mask_and(mask, *m);
                                scale = -scale;
                                if mask_is_zero(mask) {
                                    any_zero_chunk = true;
                                }
                            }
                            ChunkVal::AllNums(vals) => {
                                num_arrays.push(vals);
                            }
                            ChunkVal::SparseNums { vals, present } => {
                                mask = mask_and(mask, *present);
                                if mask_is_zero(mask) {
                                    any_zero_chunk = true;
                                }
                                num_arrays.push(vals);
                            }
                            ChunkVal::Mixed(_) => unreachable!(),
                        }
                    }
                    // Guard against bitmask / zero-short-circuit / scale reordering hiding
                    // `1e200 * 1e200 * 0 = Inf * 0 = NaN (#NUM!)` or intermediate scale overflow.
                    let can_use_bitmask = if !scale_all_unit || !scale.is_finite() {
                        false
                    } else if num_arrays.len() <= 1 {
                        true
                    } else if !any_zero_chunk && mask == valid_mask {
                        true
                    } else {
                        let safe_bound = match num_arrays.len() {
                            2 => 1e150,
                            3 => 1e100,
                            4 => 1e75,
                            5..=10 => 1e30,
                            _ => 0.0,
                        };
                        safe_bound > 0.0
                            && num_arrays
                                .iter()
                                .all(|arr| arr[..n].iter().all(|v| v.abs() <= safe_bound))
                    };
                    if !can_use_bitmask {
                        for i in 0..n {
                            let mut prod = 1.0f64;
                            for c in &chunks {
                                if let Ok(v) = c.sumproduct_cell_num(i) {
                                    prod *= v;
                                }
                            }
                            total += prod;
                        }
                    } else if !any_zero_chunk {
                        match num_arrays.as_slice() {
                            [] => {
                                total += f64::from(mask_count(mask)) * scale;
                            }
                            [a] => {
                                if scale == 1.0 {
                                    for w in 0..4 {
                                        let mut bits = mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            total += a[w * 64 + tz];
                                        }
                                    }
                                } else {
                                    for w in 0..4 {
                                        let mut bits = mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            total += a[w * 64 + tz] * scale;
                                        }
                                    }
                                }
                            }
                            [a, b] => {
                                if scale == 1.0 {
                                    for w in 0..4 {
                                        let mut bits = mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let idx = w * 64 + tz;
                                            total += a[idx] * b[idx];
                                        }
                                    }
                                } else {
                                    for w in 0..4 {
                                        let mut bits = mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let idx = w * 64 + tz;
                                            total += a[idx] * b[idx] * scale;
                                        }
                                    }
                                }
                            }
                            many => {
                                for w in 0..4 {
                                    let mut bits = mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let idx = w * 64 + tz;
                                        let mut prod = scale;
                                        for arr in many {
                                            prod *= arr[idx];
                                        }
                                        total += prod;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some((_, _, e)) = chunk_err {
                return Some(FValue::Error(e));
            }
            off += n;
        }

        let empty_tail = rows - active_len;
        if empty_tail > 0 {
            for col_off in 0..cols {
                let mut default_prod = 1.0f64;
                for expr in &exprs {
                    let v = self.eval_sparse_empty_at_col(expr, col_off);
                    if self.requested.is_some() {
                        return Some(FValue::Error(ErrKind::Ref));
                    }
                    match v {
                        FValue::Error(e) => return Some(FValue::Error(e)),
                        FValue::Number(x) => default_prod *= x,
                        _ => default_prod *= 0.0,
                    }
                }
                if default_prod != 0.0 {
                    total += default_prod * (empty_tail as f64);
                }
            }
        }
        self.range_reads += active_len.saturating_mul(total_leaf_cols);
        Some(FValue::number(total))
    }

    pub(super) fn try_sparse_sumproduct(&mut self, nodes: &[Node], si: usize) -> Option<FValue> {
        if nodes.is_empty() || self.requested.is_some() {
            return None;
        }
        let (len, cols) = self.node_uncropped_dims(&nodes[0], si)?;
        if cols != 1 || len <= 256 {
            return None;
        }
        for node in nodes {
            if self.node_uncropped_dims(node, si) != Some((len, 1)) {
                return None;
            }
            let (has_vec, has_row_seq) = self.sparse_vec_shape(node, si, len, 1, false)?;
            if !has_vec || has_row_seq {
                return None;
            }
        }
        let mut exprs = Vec::with_capacity(nodes.len());
        let mut leaves = Vec::new();
        for node in nodes {
            let expr = self.build_sparse_vec_expr(node, si, len, 1, false)?;
            collect_col_leaves(&expr, &mut leaves);
            exprs.push(expr);
        }
        if leaves.is_empty() {
            return None;
        }
        let max_sparse = if nodes.len() == 1 { len / 4 } else { len / 8 };
        let occ = self.collect_sparse_col_offsets(&leaves, len, max_sparse)?;
        let first_empty = first_unoccupied_offset(&occ, len);
        let mut default_err: Option<ErrKind> = None;
        let mut default_prod = 1.0f64;
        for expr in &exprs {
            let v = self.eval_sparse_empty_at_col(expr, 0);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            match v {
                FValue::Error(e) => {
                    default_err = Some(e);
                    break;
                }
                FValue::Number(n) => default_prod *= n,
                _ => default_prod *= 0.0,
            }
        }
        let mut sum = 0.0f64;
        for &off in &occ {
            if let (Some(fe), Some(de)) = (first_empty, default_err)
                && off > fe
            {
                return Some(FValue::Error(de));
            }
            let mut prod = 1.0f64;
            for expr in &exprs {
                let v = self.eval_sparse_at(expr, off);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                match v {
                    FValue::Error(e) => return Some(FValue::Error(e)),
                    FValue::Number(n) => prod *= n,
                    _ => prod *= 0.0,
                }
            }
            sum += prod;
        }
        if let (Some(_), Some(de)) = (first_empty, default_err) {
            return Some(FValue::Error(de));
        }
        let empty_count = len - occ.len();
        if empty_count > 0 && default_prod != 0.0 {
            sum += default_prod * (empty_count as f64);
        }
        Some(FValue::number(sum))
    }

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

    /// 256-row chunked streaming `FILTER` predicate evaluator for dense (>25% occupancy),
    /// default-TRUE (`<>`), or scalar-lifted predicates (`MONTH(...)`, `LEFT(...)`, `SEARCH(...)`),
    /// collecting only matching row offsets (`Vec<u32>`) without materializing a full-column `Vec<FValue>`.
    pub(super) fn try_chunked_filter_indices(
        &mut self,
        include_node: &Node,
        rows: usize,
        cols: usize,
        si: usize,
    ) -> Option<Result<Vec<u32>, ErrKind>> {
        if rows <= 256 || self.requested.is_some() {
            return None;
        }
        if self.node_uncropped_dims(include_node, si) != Some((rows, 1)) {
            return None;
        }
        let (has_vec, has_row_seq) = self.sparse_vec_shape(include_node, si, rows, 1, true)?;
        if !has_vec {
            return None;
        }
        let expr = self.build_sparse_vec_expr(include_node, si, rows, 1, true)?;
        if self.requested.is_some() {
            return Some(Err(ErrKind::Ref));
        }
        if sparse_expr_depth(&expr) > 32 {
            return None;
        }
        let mut leaves = Vec::new();
        collect_col_leaves(&expr, &mut leaves);
        let active_len = if has_row_seq || leaves.is_empty() {
            rows
        } else {
            let mut active = 0usize;
            for &(sheet_idx, r1, col) in &leaves {
                let max_r = self.col_max_row(sheet_idx, col);
                if max_r >= r1 {
                    active = active.max(((max_r - r1) as usize + 1).min(rows));
                }
            }
            active
        };
        let lead_r1 = leaves.first().map_or(0, |l| l.1);
        let max_keep_rows = MAX_ARRAY_CELLS / cols.max(1);

        let mut keep: Vec<u32> = Vec::new();
        let mut overflowed = false;
        let mut off = 0usize;
        let mut chunk_idx = 0usize;

        while off < active_len {
            if (chunk_idx & 31) == 31 && self.check_abort() {
                return None;
            }
            chunk_idx += 1;
            let page_rem = CHUNK_MAX - ((lead_r1 as usize + off) & (CHUNK_MAX - 1));
            let n = page_rem.min(active_len - off);
            let cv = self.eval_sparse_chunk(&expr, 0, off, n);
            if self.requested.is_some() {
                return Some(Err(ErrKind::Ref));
            }
            match cv {
                ChunkVal::AllEmpty => {}
                ChunkVal::BoolMask(m)
                | ChunkVal::ZeroOneMask(m)
                | ChunkVal::NegZeroOneMask(m) => {
                    if !overflowed {
                        let cnt = mask_count(m) as usize;
                        if keep.len().saturating_add(cnt) > max_keep_rows {
                            overflowed = true;
                            keep.clear();
                        } else {
                            for w in 0..4 {
                                let mut bits = m[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    keep.push((off + w * 64 + tz) as u32);
                                }
                            }
                        }
                    }
                }
                ChunkVal::AllNums(vals) => {
                    if !overflowed {
                        for (i, &v) in vals[..n].iter().enumerate() {
                            if v != 0.0 {
                                if keep.len() >= max_keep_rows {
                                    overflowed = true;
                                    keep.clear();
                                    break;
                                }
                                keep.push((off + i) as u32);
                            }
                        }
                    }
                }
                ChunkVal::SparseNums { vals, present } => {
                    if !overflowed {
                        'sparse: for w in 0..4 {
                            let mut bits = present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let idx = w * 64 + tz;
                                if vals[idx] != 0.0 {
                                    if keep.len() >= max_keep_rows {
                                        overflowed = true;
                                        keep.clear();
                                        break 'sparse;
                                    }
                                    keep.push((off + idx) as u32);
                                }
                            }
                        }
                    }
                }
                ChunkVal::Scalar(v) => match v.to_bool() {
                    Err(e) => return Some(Err(e)),
                    Ok(false) => {}
                    Ok(true) => {
                        if !overflowed {
                            if keep.len().saturating_add(n) > max_keep_rows {
                                overflowed = true;
                                keep.clear();
                            } else {
                                keep.extend((off as u32)..((off + n) as u32));
                            }
                        }
                    }
                },
                ChunkVal::Mixed(vec) => {
                    for (i, v) in vec.iter().enumerate() {
                        match v.to_bool() {
                            Err(e) => return Some(Err(e)),
                            Ok(true) => {
                                if !overflowed {
                                    if keep.len() >= max_keep_rows {
                                        overflowed = true;
                                        keep.clear();
                                    } else {
                                        keep.push((off + i) as u32);
                                    }
                                }
                            }
                            Ok(false) => {}
                        }
                    }
                }
            }
            off += n;
        }

        let empty_tail = rows - active_len;
        if empty_tail > 0 {
            let def_v = self.eval_sparse_empty_at_col(&expr, 0);
            if self.requested.is_some() {
                return Some(Err(ErrKind::Ref));
            }
            match def_v.to_bool() {
                Err(e) => return Some(Err(e)),
                Ok(false) => {}
                Ok(true) => {
                    if overflowed || keep.len().saturating_add(empty_tail) > max_keep_rows {
                        return Some(Err(ErrKind::Num));
                    }
                    keep.extend((active_len as u32)..(rows as u32));
                }
            }
        }
        if overflowed {
            return Some(Err(ErrKind::Num));
        }
        self.range_reads += active_len.saturating_mul(leaves.len().max(1));
        Some(Ok(keep))
    }

    fn materialize_filtered_rows(
        &mut self,
        source: usize,
        first_row: u32,
        first_col: u32,
        cols: usize,
        keep: &[u32],
        if_empty: Option<&Node>,
        si: usize,
    ) -> FValue {
        if keep.is_empty() {
            return if_empty.map_or(FValue::Error(ErrKind::Calc), |fallback| {
                self.eval_node(fallback, si)
            });
        }
        let out_rows = keep.len();
        let total = match checked_array_len(out_rows, cols, MAX_ARRAY_CELLS) {
            Ok(n) => n,
            Err(e) => return FValue::Error(e),
        };
        let mut out = Vec::with_capacity(total);
        for &row in keep {
            for col in 0..cols {
                self.range_reads += 1;
                out.push(
                    self.cell_value(source, first_row + row, first_col + col as u32)
                        .scalar(),
                );
                if self.requested.is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
            }
        }
        FValue::Array(std::sync::Arc::new(value::Array::new(out_rows, cols, out)))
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
        if rows.saturating_mul(cols) <= 4_096 && rows <= 1_024 && cols <= 1_024 {
            return None;
        }
        let source = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
        let (first_row, first_col) = (rr.r1() as u32, rr.c1() as u32);

        if let Some(sparse_res) = self.try_sparse_filter_indices(&nodes[1], rows, si) {
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            return Some(match sparse_res {
                Err(e) => FValue::Error(e),
                Ok(keep) => {
                    let keep_u32: Vec<u32> = keep.into_iter().map(|r| r as u32).collect();
                    self.materialize_filtered_rows(
                        source,
                        first_row,
                        first_col,
                        cols,
                        &keep_u32,
                        nodes.get(2),
                        si,
                    )
                }
            });
        }

        if let Some(chunk_res) = self.try_chunked_filter_indices(&nodes[1], rows, cols, si) {
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            return Some(match chunk_res {
                Err(e) => FValue::Error(e),
                Ok(keep) => self.materialize_filtered_rows(
                    source,
                    first_row,
                    first_col,
                    cols,
                    &keep,
                    nodes.get(2),
                    si,
                ),
            });
        }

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
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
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

#[cfg(test)]
mod wave3_sumproduct_tests {
    use super::super::*;
    use crate::{Cell, Value, Workbook};

    fn fcell(s: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(s.into()),
        }
    }

    fn num_eq(got: &Value, expected: f64) {
        match got {
            Value::Number(n) => assert!(
                (n - expected).abs() <= 1e-7 * expected.abs().max(1.0),
                "expected {expected}, got {n}"
            ),
            other => panic!("expected Number({expected}), got {other:?}"),
        }
    }

    /// The index counters are shared by the whole process.
    static COUNTERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn sumproduct_chunked_and_streaming_parity_multi_range_errors_blanks_booleans() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        // Header row 0
        sh.set(0, 0, Cell { value: Value::Text("Dept".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Qty".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Price".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("Factor".into()), formula: None });
        // Criteria cells in E2:E3
        sh.set(1, 4, Cell { value: Value::Text("Sales".into()), formula: None });
        sh.set(2, 4, Cell { value: Value::Text("Ops".into()), formula: None });

        let depts = ["Sales", "Ops", "HR", "Fin"];
        let mut ref_cond = 0.0;
        let mut ref_or = 0.0;
        let mut ref_three_cond = 0.0;
        let mut ref_three_num = 0.0;

        for r in 1..=620u32 {
            let dept = depts[(r as usize) % depts.len()];
            let qty = ((r % 30) as f64) * 10.0; // 0..290
            let price = ((r % 17) as f64) * 1.25 + 0.5;
            let factor = if r % 11 == 0 { 0.0 } else { ((r % 5) as f64) + 1.0 };

            // Keep some intentional blanks / booleans / texts on rows 510..=520 to exercise Mixed slabs
            if r == 515 {
                sh.set(r, 0, Cell { value: Value::Text("Sales".into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Bool(true), formula: None }); // top-level 0 in SUMPRODUCT, >100 is true in Excel!
                sh.set(r, 2, Cell { value: Value::Number(10.0), formula: None });
                sh.set(r, 3, Cell { value: Value::Number(2.0), formula: None });
                // In Excel, Bool > Number is TRUE, and in `*` Bool/true -> 1, while in top-level SUMPRODUCT Bool -> 0
                ref_cond += 10.0; // ("Sales"="Sales") * (TRUE>100) * 10 = 1 * 1 * 10
                ref_or += 10.0;
                ref_three_cond += 10.0 * 2.0; // --(TRUE>=50) = 1 -> 1 * 10 * 2
                // ref_three_num: top-level Bool in B515 is ignored (0.0)
                continue;
            }
            if r == 516 {
                // Blank row: dept="", qty=blank, price=blank
                continue;
            }
            sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(qty), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(price), formula: None });
            if r % 11 != 0 {
                sh.set(r, 3, Cell { value: Value::Number(factor), formula: None });
            }

            if dept == "Sales" && qty > 100.0 {
                ref_cond += price;
            }
            if dept == "Sales" || dept == "Ops" {
                ref_or += price;
            }
            if qty >= 50.0 {
                ref_three_cond += price * factor;
            }
            ref_three_num += qty * price * factor;
        }

        // Formulas covering chunked conditional SUMPRODUCT, OR `+`, unary `--`, 3-range streaming, and whole-column
        sh.set(0, 6, fcell("=SUMPRODUCT((A2:A621=E2)*(B2:B621>100)*C2:C621)"));
        sh.set(1, 6, fcell("=SUMPRODUCT((A2:A621=E2)+(A2:A621=E3),C2:C621)"));
        sh.set(2, 6, fcell("=SUMPRODUCT(--(B2:B621>=50),C2:C621,D2:D621)"));
        sh.set(3, 6, fcell("=SUMPRODUCT(B2:B621,C2:C621,D2:D621)"));
        // Whole column with `, C:C` ignores header text "Price" at top level; `* C:C` propagates #VALUE!
        sh.set(4, 6, fcell("=SUMPRODUCT((A:A=E2)*(B:B>100),C:C)"));
        sh.set(8, 6, fcell("=SUMPRODUCT((A:A=E2)*(B:B>100)*C:C)"));
        // Error propagation parity:
        // 1) Text inside `*` produces #VALUE! even when mask is FALSE
        sh.set(1, 8, Cell { value: Value::Number(1.0), formula: None });
        sh.set(2, 8, Cell { value: Value::Number(2.0), formula: None });
        sh.set(1, 9, Cell { value: Value::Text("oops".into()), formula: None });
        sh.set(2, 9, Cell { value: Value::Number(5.0), formula: None });
        sh.set(5, 6, fcell("=SUMPRODUCT((I2:I3=999)*J2:J3)"));
        // 2) Top-level text is treated as 0 (not error!), while top-level Error propagates even when paired with blank/0
        sh.set(6, 6, fcell("=SUMPRODUCT(I2:I3,J2:J3)"));
        sh.set(300, 10, Cell { value: Value::Error(ErrKind::Div0), formula: None });
        // Column 11 has no page at page 1 (all empty), yet error in col 10 must still propagate!
        sh.set(7, 6, fcell("=SUMPRODUCT(K1:K400,L1:L400,M1:M400)"));

        recalc_all_force(&mut wb);
        let sh = wb.sheet(0);
        num_eq(&sh.value(0, 6), ref_cond);
        num_eq(&sh.value(1, 6), ref_or);
        num_eq(&sh.value(2, 6), ref_three_cond);
        num_eq(&sh.value(3, 6), ref_three_num);
        num_eq(&sh.value(4, 6), ref_cond);
        assert_eq!(sh.value(8, 6), Value::Error(ErrKind::Value));
        assert_eq!(sh.value(5, 6), Value::Error(ErrKind::Value));
        num_eq(&sh.value(6, 6), 10.0); // row 1: 1*0=0 (text ignored), row 2: 2*5=10
        assert_eq!(sh.value(7, 6), Value::Error(ErrKind::Div0));
    }

    #[test]
    fn scaled_fractional_and_many_number_conditions_still_use_the_sumproduct_index() {
        let _counters = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering;

        let rows = 1_200u32;
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        let num = |v: f64| Cell { value: Value::Number(v), formula: None };
        for r in 0..rows {
            let group = if r % 3 == 0 { "x" } else { "y" };
            sh.set(r, 0, Cell { value: Value::Text(group.into()), formula: None });
            sh.set(r, 1, num(f64::from(r % 400) + 0.25));
            sh.set(r, 2, num(f64::from(r % 97)));
            // Half of the matching rows hold 0.1 with its last bit changed, which is equal too.
            let tenth = if r % 4 == 0 { 0.1f64.next_up() } else { 0.1 };
            for c in 0..4 {
                sh.set(r, 10 + c, num(f64::from(r % 2) + tenth));
            }
        }
        for k in 0..20 {
            sh.set(k, 6, fcell("=SUMPRODUCT(($A$1:$A$1200=\"x\")*$C$1:$C$1200*100)"));
            sh.set(k, 7, fcell("=SUMPRODUCT(($A$1:$A$1200=\"x\")*($B$1:$B$1200>=10.5)*($B$1:$B$1200<=200.5)*$C$1:$C$1200)"));
            sh.set(k, 8, fcell("=SUMPRODUCT(($K$1:$K$1200=0.1)*($L$1:$L$1200=0.1)*($M$1:$M$1200=0.1)*($N$1:$N$1200=0.1)*$C$1:$C$1200)"));
            sh.set(k, 9, fcell("=SUMPRODUCT(($K$1:$K$1200=0.1)*($L$1:$L$1200=0.7)*$C$1:$C$1200)"));
        }
        let hits_before = super::SUMPRODUCT_INDEX_HITS.load(Ordering::Relaxed);
        recalc_all_force(&mut wb);
        let hits = super::SUMPRODUCT_INDEX_HITS.load(Ordering::Relaxed) - hits_before;
        assert!(hits >= 80, "expected every formula to use the index, got {hits}");

        let sum = |keep: &dyn Fn(u32) -> bool| -> f64 {
            (0..rows).filter(|&r| keep(r)).map(|r| f64::from(r % 97)).sum()
        };
        let sh = wb.sheet(0);
        num_eq(&sh.value(3, 6), sum(&|r| r % 3 == 0) * 100.0);
        num_eq(&sh.value(3, 7), sum(&|r| r % 3 == 0 && (11..=200).contains(&(r % 400))));
        num_eq(&sh.value(3, 8), sum(&|r| r % 2 == 0));
        num_eq(&sh.value(3, 9), 0.0);
    }

    #[test]
    fn wrapped_sumproduct_conditions_share_an_index_and_match_reading_each_row() {
        let _counters = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for r in 1..=1_500u32 {
            let code = match r % 11 {
                0 => Value::Empty,
                1 => Value::Number(f64::from(1_000 + r)),
                _ => Value::Text(format!("{}{r}", ["AB", "ab", "CD"][r as usize % 3]).into()),
            };
            sh.set(r, 0, Cell { value: code, formula: None });
            // Blanks count as January 1900.
            let date = if r % 13 == 0 { Value::Empty } else { Value::Number(45_000.0 + f64::from(r % 700)) };
            sh.set(r, 1, Cell { value: date, formula: None });
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r % 50)), formula: None });
        }
        let templates = [
            "SUMPRODUCT((LEFT($A$2:$A$1501,2)=\"{t}\")*$C$2:$C$1501)",
            "SUMPRODUCT((MONTH($B$2:$B$1501)={n})*$C$2:$C$1501)",
            "SUMPRODUCT((TEXT($B$2:$B$1501,\"yyyymm\")=\"2023{m}\")*(LEFT($A$2:$A$1501,1)=\"a\")*$C$2:$C$1501)",
            "SUMPRODUCT((MONTH($B$2:$B$1501)={n})*(YEAR($B$2:$B$1501)>=2024)*$C$2:$C$1501)",
            "SUMPRODUCT(--(MONTH($B$2:$B$1501)={n}))",
            // A number never equals the text a function gives.
            "SUMPRODUCT((LEFT($A$2:$A$1501,1)={n})*$C$2:$C$1501)",
            // Blank rows below the data are January as well.
            "SUMPRODUCT(--(MONTH($B$2:$B$1900)={n}))",
        ];
        for template in templates {
            let shared = SharedCalcCaches::default();
            let mut calc = Calc::new(&wb);
            calc.shared = Some(&shared);
            for n in 1..=12u32 {
                let text = template
                    .replace("{t}", ["AB", "cd", "10", ""][n as usize % 4])
                    .replace("{n}", &n.to_string())
                    .replace("{m}", &format!("{n:02}"));
                let node = parse(&text).unwrap();
                // Without shared caches every row is read.
                let want = Calc::new(&wb).eval_node(&node, 0);
                assert_eq!(calc.eval_node(&node, 0), want, "{text}");
            }
            let built = shared.shards.iter().map(|s| s.read().unwrap().sumproduct_groups.len()).sum::<usize>();
            assert_eq!(built, usize::from(!template.contains("$1900")), "{template}");
        }
        // One error among the wrapped values keeps the answer an error.
        wb.sheet_mut(0).set(700, 1, Cell { value: Value::Text("no date".into()), formula: None });
        let shared = SharedCalcCaches::default();
        let mut calc = Calc::new(&wb);
        calc.shared = Some(&shared);
        for n in 1..=3 {
            let node = parse(&templates[1].replace("{n}", &n.to_string())).unwrap();
            assert!(matches!(calc.eval_node(&node, 0), FValue::Error(_)));
        }
    }

    #[test]
    fn pf_track2_indexed_sumproduct_grouped_and_ordered_parity_and_caching() {
        let _counters = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::Ordering;

        let mut wb = Workbook::new_blank();
        let rows = 1_200u32;
        let regions = ["North", "South", "East", "West"];
        let depts = ["Sales", "Ops", "Fin", "HR"];
        let mut data: Vec<(&'static str, &'static str, f64, f64, f64)> = Vec::with_capacity(rows as usize);
        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                let reg = regions[(r as usize) % regions.len()];
                let dep = depts[((r as usize) / 2) % depts.len()];
                let dt = 100.0 + ((r * 13) % 300) as f64;
                let qty = ((r % 31) as f64) + 1.0;
                let price = ((r % 19) as f64) * 2.5 + 0.5;
                data.push((reg, dep, dt, qty, price));
                sh.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(dep.into()), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(dt), formula: None });
                sh.set(r, 3, Cell { value: Value::Number(qty), formula: None });
                sh.set(r, 4, Cell { value: Value::Number(price), formula: None });
            }
            // 64 summary cells across (Region, Dept) exact-equality AND grouped-ordered date windows
            let mut row_out = 0u32;
            for &reg in &regions {
                for &dep in &depts {
                    sh.set(row_out, 6, fcell(&format!("=SUMPRODUCT(($A$1:$A$1200=\"{reg}\")*($B$1:$B$1200=\"{dep}\")*$D$1:$D$1200)")));
                    sh.set(row_out, 7, fcell(&format!("=SUMPRODUCT(--($A$1:$A$1200=\"{reg}\"),$D$1:$D$1200,$E$1:$E$1200)")));
                    sh.set(row_out, 8, fcell(&format!("=SUMPRODUCT(($A$1:$A$1200=\"{reg}\")*($C$1:$C$1200>=150)*($C$1:$C$1200<=300)*$D$1:$D$1200)")));
                    sh.set(row_out, 9, fcell(&format!("=SUMPRODUCT(--($A$1:$A$1200=\"{reg}\"))")));
                    row_out += 1;
                }
            }
            // Edge cases: bare uncoerced `(A=x)` -> 0; `*`-coerced text in value col -> `#VALUE!`
            sh.set(20, 6, fcell("=SUMPRODUCT(($A$1:$A$1200=\"North\"))"));
            sh.set(21, 6, fcell("=SUMPRODUCT(($A$1:$A$1200=\"North\")*$B$1:$B$1200)"));
            // Whole-column `--(A:A="")` counts empty tail rows matching Excel `=` Empty/"" semantics
            sh.set(22, 6, fcell("=SUMPRODUCT(--($A$1:$A$1500=\"\"))"));
        }

        let hits_before = super::SUMPRODUCT_INDEX_HITS.load(Ordering::Relaxed);
        let builds_before = super::SUMPRODUCT_INDEX_BUILDS.load(Ordering::Relaxed);
        recalc_all_force(&mut wb);
        let hits_delta = super::SUMPRODUCT_INDEX_HITS.load(Ordering::Relaxed).saturating_sub(hits_before);
        let builds_delta = super::SUMPRODUCT_INDEX_BUILDS.load(Ordering::Relaxed).saturating_sub(builds_before);

        assert!(
            hits_delta >= 64,
            "expected >= 64 indexed SUMPRODUCT hits across 64 summary cells, got {hits_delta}"
        );
        assert!(
            builds_delta <= 8,
            "expected <= 8 grouped index builds across 4 query shapes, got {builds_delta}"
        );

        let sh = wb.sheet(0);
        let mut row_out = 0u32;
        for &reg in &regions {
            for &dep in &depts {
                let exp_eq: f64 = data.iter().filter(|d| d.0 == reg && d.1 == dep).map(|d| d.3).sum();
                let exp_mul: f64 = data.iter().filter(|d| d.0 == reg).map(|d| d.3 * d.4).sum();
                let exp_ord: f64 = data.iter().filter(|d| d.0 == reg && (150.0..=300.0).contains(&d.2)).map(|d| d.3).sum();
                let exp_cnt: f64 = data.iter().filter(|d| d.0 == reg).count() as f64;
                num_eq(&sh.value(row_out, 6), exp_eq);
                num_eq(&sh.value(row_out, 7), exp_mul);
                num_eq(&sh.value(row_out, 8), exp_ord);
                num_eq(&sh.value(row_out, 9), exp_cnt);
                row_out += 1;
            }
        }
        num_eq(&sh.value(20, 6), 0.0);
        assert_eq!(sh.value(21, 6), Value::Error(ErrKind::Value));
        num_eq(&sh.value(22, 6), 300.0);

        // Regression parity for Excel `=` Empty/0/""/FALSE + unary `-` coercion on value cols
        let mut wb_edge = Workbook::new_blank();
        {
            let sh = wb_edge.sheet_mut(0);
            for r in 0..320u32 {
                let a = match r % 5 {
                    0 => Value::Empty,
                    1 => Value::Number(0.0),
                    2 => Value::Text("".into()),
                    3 => Value::Bool(false),
                    _ => Value::Text("North".into()),
                };
                sh.set(r, 0, Cell { value: a, formula: None });
                sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
                sh.set(r, 2, Cell { value: Value::Text(if r == 4 { "bad" } else { "ok" }.into()), formula: None });
                sh.set(r, 3, Cell { value: Value::Bool(r % 2 == 0), formula: None });
            }
            // Blank criteria cell `F1` (`FValue::Empty`): must match Empty, 0.0, "", AND FALSE!
            sh.set(0, 6, fcell("=SUMPRODUCT(($A$1:$A$320=F1)*$B$1:$B$320)"));
            // `=FALSE` must match both `FALSE` and `Empty` (plus 80 empty tail rows in A1:A400!)
            sh.set(1, 6, fcell("=SUMPRODUCT(--($A$1:$A$320=FALSE),$B$1:$B$320)"));
            sh.set(2, 6, fcell("=SUMPRODUCT(--($A$1:$A$400=FALSE))"));
            // Unary `-` on text value column must propagate `#VALUE!` (NOT treat text as 0.0!)
            sh.set(3, 6, fcell("=SUMPRODUCT(--($A$1:$A$320=\"North\"),-$C$1:$C$320)"));
            // Unary `-` on bool value column must coerce TRUE -> -1.0 (NOT treat TRUE as 0.0!)
            sh.set(4, 6, fcell("=SUMPRODUCT(--($A$1:$A$320=\"North\"),-$D$1:$D$320)"));
        }
        recalc_all_force(&mut wb_edge);
        let sh_e = wb_edge.sheet(0);
        let exp_empty_eq: f64 = (0..320u32).filter(|r| r % 5 != 4).map(|r| (r + 1) as f64).sum();
        let exp_false_sum: f64 = (0..320u32).filter(|r| matches!(r % 5, 0 | 3)).map(|r| (r + 1) as f64).sum();
        let exp_false_cnt: f64 = ((0..320u32).filter(|r| matches!(r % 5, 0 | 3)).count() + 80) as f64;
        let exp_neg_bool: f64 = -((0..320u32).filter(|r| r % 5 == 4 && r % 2 == 0).count() as f64);
        num_eq(&sh_e.value(0, 6), exp_empty_eq);
        num_eq(&sh_e.value(1, 6), exp_false_sum);
        num_eq(&sh_e.value(2, 6), exp_false_cnt);
        assert_eq!(sh_e.value(3, 6), Value::Error(ErrKind::Value));
        num_eq(&sh_e.value(4, 6), exp_neg_bool);
    }
}
