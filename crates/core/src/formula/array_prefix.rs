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

enum SparseVecExpr {
    ColRange {
        sheet: usize,
        r1: u32,
        col: u32,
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
        SparseVecExpr::ColRange { sheet, r1, col } => {
            let key = (*sheet, *r1, *col);
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SparseVecExpr::RowSeq { .. } | SparseVecExpr::Scalar(_) => {}
        SparseVecExpr::Unary { inner, .. } => collect_col_leaves(inner, out),
        SparseVecExpr::Binary { left, right, .. } => {
            collect_col_leaves(left, out);
            collect_col_leaves(right, out);
        }
    }
}

fn eval_sparse_empty(expr: &SparseVecExpr) -> FValue {
    match expr {
        SparseVecExpr::ColRange { .. } => FValue::Empty,
        SparseVecExpr::RowSeq { .. } => FValue::Error(ErrKind::Value),
        SparseVecExpr::Scalar(v) => v.clone(),
        SparseVecExpr::Unary { kind, inner } => eval_sparse_unary(*kind, &eval_sparse_empty(inner)),
        SparseVecExpr::Binary { op, left, right } => {
            let lv = eval_sparse_empty(left);
            let rv = eval_sparse_empty(right);
            bin_scalar(*op, &lv, &rv)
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
                    match cmp_op {
                        BinOp::Eq => {
                            if x.fract() == 0.0 && x >= lo_f && x <= hi_f {
                                Some(Ok(vec![(x as i64 - lo_row) as usize]))
                            } else {
                                Some(Ok(Vec::new()))
                            }
                        }
                        BinOp::Ne => {
                            if len > 4_096 {
                                return None;
                            }
                            let skip = if x.fract() == 0.0 && x >= lo_f && x <= hi_f {
                                Some((x as i64 - lo_row) as usize)
                            } else {
                                None
                            };
                            Some(Ok((0..len).filter(|&i| Some(i) != skip).collect()))
                        }
                        BinOp::Lt | BinOp::Le => {
                            if x < lo_f || (cmp_op == BinOp::Lt && x == lo_f) {
                                return Some(Ok(Vec::new()));
                            }
                            let max_row = if x > hi_f {
                                hi_row
                            } else if cmp_op == BinOp::Lt {
                                x.ceil() as i64 - 1
                            } else {
                                x.floor() as i64
                            };
                            if max_row < lo_row {
                                return Some(Ok(Vec::new()));
                            }
                            let count = (max_row - lo_row + 1) as usize;
                            (count <= 4_096).then(|| Ok((0..count).collect()))
                        }
                        BinOp::Gt | BinOp::Ge => {
                            if x > hi_f || (cmp_op == BinOp::Gt && x == hi_f) {
                                return Some(Ok(Vec::new()));
                            }
                            let min_row = if x < lo_f {
                                lo_row
                            } else if cmp_op == BinOp::Gt {
                                x.floor() as i64 + 1
                            } else {
                                x.ceil() as i64
                            };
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
    fn sparse_vec_shape(
        &self,
        node: &Node,
        si: usize,
        expected_len: usize,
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
                    if cols == 1 && rows == expected_len {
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
                self.sparse_vec_shape(inner, si, expected_len, allow_row_seq)
            }
            Node::Binary(_, l, r) => {
                let (lhv, lhr) = self.sparse_vec_shape(l, si, expected_len, allow_row_seq)?;
                let (rhv, rhr) = self.sparse_vec_shape(r, si, expected_len, allow_row_seq)?;
                Some((lhv || rhv, lhr || rhr))
            }
            Node::Func(fname, args) => {
                if allow_row_seq
                    && fname.as_str() == "ROW"
                    && args.len() == 1
                    && !self.env_stack.iter().any(|e| e.contains_key("ROW"))
                    && !is_3d_ref_node(&args[0])
                {
                    if let Some(rr) = self.resolve_range_node(&args[0], si)
                        && !rr.is_ext()
                        && !rr.is_3d()
                        && rr.r1() >= 0
                        && rr.c1() >= 0
                        && (rr.r2() - rr.r1() + 1) as usize == expected_len
                    {
                        return Some((true, true));
                    }
                    return None;
                }
                if !self.env_stack.iter().any(|e| e.contains_key(fname.as_str()))
                    && self.node_uncropped_dims(node, si) == Some((1, 1))
                {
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
        expected_len: usize,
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
                    return Some(SparseVecExpr::ColRange {
                        sheet,
                        r1: rr.r1() as u32,
                        col: rr.c1() as u32,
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
                let e = self.build_sparse_vec_expr(inner, si, expected_len, allow_row_seq)?;
                Some(SparseVecExpr::Unary {
                    kind: if *neg {
                        SparseUnary::Neg
                    } else {
                        SparseUnary::Pos
                    },
                    inner: Box::new(e),
                })
            }
            Node::Percent(inner) => {
                let e = self.build_sparse_vec_expr(inner, si, expected_len, allow_row_seq)?;
                Some(SparseVecExpr::Unary {
                    kind: SparseUnary::Percent,
                    inner: Box::new(e),
                })
            }
            Node::Binary(op, l, r) => {
                let le = self.build_sparse_vec_expr(l, si, expected_len, allow_row_seq)?;
                let re = self.build_sparse_vec_expr(r, si, expected_len, allow_row_seq)?;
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
                    && let Some(rr) = self.resolve_range_node(&args[0], si)
                {
                    return Some(SparseVecExpr::RowSeq {
                        r1: rr.r1() as u32,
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
                            if !matches!(vs[ro], crate::Value::Empty) {
                                offs.push((base + ro as u32 - r1) as usize);
                            }
                        }
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        for ro in p.start..p.end {
                            let c = &cs[ro];
                            if c.formula.is_some() || !matches!(c.value, crate::Value::Empty) {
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
            SparseVecExpr::ColRange { sheet, r1, col } => {
                self.range_reads += 1;
                self.cell_value(*sheet, *r1 + off as u32, *col).scalar()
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
        let (has_vec, has_row_seq) = self.sparse_vec_shape(include_node, si, rows, true)?;
        if !has_vec {
            return None;
        }
        let expr = self.build_sparse_vec_expr(include_node, si, rows, true)?;
        if has_row_seq {
            return eval_row_seq_indices(&expr, rows);
        }
        let mut leaves = Vec::new();
        collect_col_leaves(&expr, &mut leaves);
        if leaves.is_empty() {
            return None;
        }
        let occ = self.collect_sparse_col_offsets(&leaves, rows, rows / 4)?;
        let default_val = eval_sparse_empty(&expr);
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
            let (has_vec, has_row_seq) = self.sparse_vec_shape(node, si, len, false)?;
            if !has_vec || has_row_seq {
                return None;
            }
        }
        let mut exprs = Vec::with_capacity(nodes.len());
        let mut leaves = Vec::new();
        for node in nodes {
            let expr = self.build_sparse_vec_expr(node, si, len, false)?;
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
            match eval_sparse_empty(expr) {
                FValue::Error(e) => {
                    default_err = Some(e);
                    break;
                }
                FValue::Number(n) => default_prod *= n,
                _ => default_prod = 0.0,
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
                    _ => prod = 0.0,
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
                Ok(keep) if keep.is_empty() => nodes
                    .get(2)
                    .map_or(FValue::Error(ErrKind::Calc), |fallback| {
                        self.eval_node(fallback, si)
                    }),
                Ok(keep) => {
                    let out_rows = keep.len();
                    let total = match checked_array_len(out_rows, cols, MAX_ARRAY_CELLS) {
                        Ok(n) => n,
                        Err(e) => return Some(FValue::Error(e)),
                    };
                    let mut out = Vec::with_capacity(total);
                    for row in keep {
                        for col in 0..cols {
                            self.range_reads += 1;
                            out.push(
                                self.cell_value(
                                    source,
                                    first_row + row as u32,
                                    first_col + col as u32,
                                )
                                .scalar(),
                            );
                            if self.requested.is_some() {
                                return Some(FValue::Error(ErrKind::Ref));
                            }
                        }
                    }
                    FValue::Array(std::sync::Arc::new(value::Array::new(out_rows, cols, out)))
                }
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
