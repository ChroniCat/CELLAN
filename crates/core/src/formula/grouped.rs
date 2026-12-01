use super::*;
use crate::pivot_engine::PivotRowKind;

impl Calc<'_> {
    pub(super) fn get_pivot_data(&mut self, nodes: &[Node], si: usize) -> FValue {
        if nodes.len() < 2 || nodes.len() % 2 != 0 {
            return FValue::Error(ErrKind::Value);
        }
        let name = match self.eval_node(&nodes[0], si).to_text() {
            Ok(s) => s,
            Err(e) => return FValue::Error(e),
        };
        let Ok((sheet, r, c, _, _)) = self.resolve_node_rect(&nodes[1], si) else {
            if let FValue::Error(e) = self.eval_node(&nodes[1], si) {
                return FValue::Error(e);
            }
            return FValue::Error(ErrKind::Ref);
        };
        let mut fields = Vec::with_capacity((nodes.len() - 2) / 2);
        for p in nodes[2..].chunks_exact(2) {
            let k = match self.eval_node(&p[0], si).to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
            let v = match self.eval_node(&p[1], si).to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
            fields.push((k, v));
        }
        // Refresh can relocate a result or make a formerly hidden item visible.
        // Watch the report footprint even when this particular field/item is absent.
        let watch_rect = |sheet, (r1, c1, r2, c2): (u32, u32, u32, u32)| {
            if let Some(deps) = self.deps_watch {
                deps.record_dynamic_watch(
                    (self.cur_sheet, self.cur.0, self.cur.1), sheet,
                    r1.into(), c1.into(), r2.into(), c2.into(),
                );
            }
        };
        let Some(p) = self
            .wb
            .pivots
            .iter()
            .find(|p| p.contains_cell(sheet, r as u32, c as u32))
        else {
            let host = self.wb.sheet(sheet);
            let Some(pivot) = self.wb.external_pivots.iter()
                .find(|p| p.contains(host.identity(), (r as u32, c as u32))) else {
                return FValue::Error(ErrKind::Ref);
            };
            watch_rect(sheet, pivot.rect);
            let Some((row, col, heading)) = pivot.cached_data_cell(&name, &fields) else {
                return FValue::Error(ErrKind::Ref);
            };
            let value = host.value(row,col);
            if heading && matches!(value,crate::Value::Empty) {
                return FValue::Error(ErrKind::Ref);
            }
            return to_fvalue(&value);
        };
        watch_rect(sheet, p.rect);
        let Some((src_idx, src)) = self
            .wb
            .sheets
            .iter().enumerate()
            .find(|(_, s)| s.name.eq_ignore_ascii_case(&p.source_sheet))
        else {
            return FValue::Error(ErrKind::Ref);
        };
        let (r1, c1, _, c2) = p.spec.source;
        watch_rect(src_idx, (r1, c1, r1, c2));
        let header = |col| src.value(p.spec.source.0, col).display();
        let value = p
            .spec
            .values
            .iter()
            .position(|v| {
                v.label
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(&name))
                    || header(v.col).eq_ignore_ascii_case(&name)
            })
            .or_else(|| {
                p.options
                    .calc_fields
                    .iter()
                    .position(|(n, _)| n.eq_ignore_ascii_case(&name))
                    .map(|n| n + p.spec.values.len())
            });
        let Some(value) = value else {
            return FValue::Error(ErrKind::Ref);
        };
        let mut row_keys = vec![None; p.spec.rows.len()];
        let mut col_keys = vec![None; p.spec.cols.len()];
        for (name, item) in &fields {
            if let Some(i) = p
                .spec
                .rows
                .iter()
                .position(|f| header(f.col).eq_ignore_ascii_case(name))
            {
                if row_keys[i].replace(item.as_str()).is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
            } else if let Some(i) = p
                .spec
                .cols
                .iter()
                .position(|f| header(f.col).eq_ignore_ascii_case(name))
            {
                if col_keys[i].replace(item.as_str()).is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
            } else if !p.spec.filters.iter().any(|f| {
                header(f.col).eq_ignore_ascii_case(name)
                    && f.keep.len() == 1
                    && f.keep[0].eq_ignore_ascii_case(item)
            }) {
                return FValue::Error(ErrKind::Ref);
            }
        }
        let matches = |keys: &[Option<&str>], path: Option<&Vec<String>>| {
            let path = path.map_or(&[][..], |p| p.as_slice());
            keys.iter().filter(|k| k.is_some()).count() == path.len()
                && path
                    .iter()
                    .zip(keys)
                    .all(|(x, y)| y.is_some_and(|y| x.eq_ignore_ascii_case(y)))
        };
        let m = &p.last_meta;
        let row = m.row_kinds.iter().enumerate().find_map(|(i, k)| {
            (matches!(
                k,
                PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
            ) && matches(
                &row_keys,
                m.row_paths_by_grid_row.get(i).and_then(Option::as_ref),
            ))
            .then_some(i)
        });
        let col = m.col_value_idx.iter().enumerate().find_map(|(i, v)| {
            (*v == Some(value)
                && matches(
                    &col_keys,
                    m.col_paths_by_grid_col.get(i).and_then(Option::as_ref),
                ))
            .then_some(i)
        });
        match (row, col) {
            (Some(r), Some(c)) => to_fvalue(
                &self
                    .wb
                    .sheet(sheet)
                    .value(m.anchor.0 + r as u32, m.anchor.1 + c as u32),
            ),
            _ => FValue::Error(ErrKind::Ref),
        }
    }
}

type Key = Vec<String>;

/// Strict total weak order for GROUPBY/PIVOTBY sorting (Excel sort order:
/// Number < Text (case-insensitive) < Bool < Error < Empty), avoiding both
/// Error->Equal transitivity loss and Empty/Number/Text cycles in `FValue::compare`.
fn sort_cmp_fvalue(a: &FValue, b: &FValue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn rank(v: &FValue) -> u8 {
        match v {
            FValue::Number(_) => 0,
            FValue::Text(_) => 1,
            FValue::Bool(_) => 2,
            FValue::Error(_) => 3,
            FValue::Empty => 4,
            FValue::Array(_) | FValue::Lambda(_) => 5,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (FValue::Number(x), FValue::Number(y)) => {
            let x = if *x == 0.0 { 0.0 } else { *x };
            let y = if *y == 0.0 { 0.0 } else { *y };
            x.total_cmp(&y)
        }
        (FValue::Text(x), FValue::Text(y)) => {
            let mut xi = x.chars().flat_map(char::to_lowercase);
            let mut yi = y.chars().flat_map(char::to_lowercase);
            loop {
                match (xi.next(), yi.next()) {
                    (Some(cx), Some(cy)) if cx != cy => return cx.cmp(&cy),
                    (Some(_), Some(_)) => continue,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (None, None) => return Ordering::Equal,
                }
            }
        }
        (FValue::Bool(x), FValue::Bool(y)) => x.cmp(y),
        (FValue::Error(x), FValue::Error(y)) => x.text().cmp(y.text()),
        _ => Ordering::Equal,
    }
}

/// Direction-aware comparison for GROUPBY/PIVOTBY sorting (`P1-8`):
/// blank (`FValue::Empty`) always sorts LAST in both ascending and descending orders.
fn sort_cmp_fvalue_dir(a: &FValue, b: &FValue, desc: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (FValue::Empty, FValue::Empty) => Ordering::Equal,
        (FValue::Empty, _) => Ordering::Greater,
        (_, FValue::Empty) => Ordering::Less,
        _ => {
            let ord = sort_cmp_fvalue(a, b);
            if desc { ord.reverse() } else { ord }
        }
    }
}

struct Axis {
    levels: usize,
    labels: std::collections::HashMap<Key, Vec<FValue>>,
}
impl Axis {
    fn new(levels: usize) -> Self {
        Self {
            levels,
            labels: Default::default(),
        }
    }
    fn insert(&mut self, vals: &[FValue]) -> Result<Key, ErrKind> {
        let mut key = Vec::with_capacity(vals.len());
        for v in vals {
            key.push(match v {
                FValue::Empty => "e".into(),
                FValue::Text(t) => format!("t{}", t.to_uppercase()),
                FValue::Number(n) => format!("n{}", if *n == 0. { 0 } else { n.to_bits() }),
                FValue::Bool(b) => format!("b{b}"),
                FValue::Error(e) => format!("x{}", e.text()),
                _ => return Err(ErrKind::Value),
            });
        }
        for n in 0..=key.len() {
            self.labels
                .entry(key[..n].to_vec())
                .or_insert_with(|| vals[..n].to_vec());
        }
        Ok(key)
    }
    fn ordered(
        &self,
        depth: i32,
        auto_depth: bool,
        sort: &[i32],
        table: bool,
        metric: &std::collections::HashMap<(Key, usize), FValue>,
    ) -> Vec<Key> {
        let mut leaves: Vec<_> = self
            .labels
            .keys()
            .filter(|k| k.len() == self.levels)
            .cloned()
            .collect();
        let cmp = |a: &Key, b: &Key, index: usize| {
            sort_cmp_fvalue(&self.labels[a][index], &self.labels[b][index])
        };
        let fields: Vec<_> = if table || self.levels <= 1 {
            sort.to_vec()
        } else {
            let mut v = Vec::new();
            for f in 0..self.levels {
                v.push(
                    sort.iter()
                        .copied()
                        .find(|x| x.unsigned_abs() as usize == f + 1)
                        .unwrap_or((f + 1) as i32),
                );
            }
            let value_sorts: Vec<i32> = sort
                .iter()
                .copied()
                .filter(|x| x.unsigned_abs() as usize > self.levels)
                .collect();
            let insert_pos = self.levels - 1;
            v.splice(insert_pos..insert_pos, value_sorts);
            v
        };
        // P2-3: pre-extract sort metric references once per leaf so the O(G log G) comparator
        // never clones `Key` or probes `metric` HashMap on every comparison.
        let value_field_slots: Vec<usize> = fields
            .iter()
            .filter_map(|&f| {
                let abs = f.unsigned_abs() as usize;
                let idx = abs.checked_sub(1)?;
                idx.checked_sub(self.levels)
            })
            .collect();
        if value_field_slots.is_empty() {
            leaves.sort_by(|a, b| {
                for &field in &fields {
                    let Some(idx) = (field.unsigned_abs() as usize).checked_sub(1) else {
                        continue;
                    };
                    let desc = field < 0;
                    let order = sort_cmp_fvalue_dir(&self.labels[a][idx], &self.labels[b][idx], desc);
                    if !order.is_eq() {
                        return order;
                    }
                }
                (0..self.levels)
                    .map(|i| cmp(a, b, i))
                    .find(|o| !o.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        } else {
            let mut indexed: Vec<(Key, Vec<Option<&FValue>>)> = leaves
                .into_iter()
                .map(|k| {
                    let vals = value_field_slots
                        .iter()
                        .map(|&m_idx| metric.get(&(k.clone(), m_idx)))
                        .collect();
                    (k, vals)
                })
                .collect();
            indexed.sort_by(|(a, va_list), (b, vb_list)| {
                let mut vpos = 0usize;
                for &field in &fields {
                    let Some(idx) = (field.unsigned_abs() as usize).checked_sub(1) else {
                        continue;
                    };
                    let desc = field < 0;
                    let order = if idx < self.levels {
                        sort_cmp_fvalue_dir(&self.labels[a][idx], &self.labels[b][idx], desc)
                    } else {
                        let p = vpos;
                        vpos += 1;
                        match (va_list[p], vb_list[p]) {
                            (Some(va), Some(vb)) => sort_cmp_fvalue_dir(va, vb, desc),
                            (Some(_), None) => std::cmp::Ordering::Less,
                            (None, Some(_)) => std::cmp::Ordering::Greater,
                            (None, None) => std::cmp::Ordering::Equal,
                        }
                    };
                    if !order.is_eq() {
                        return order;
                    }
                }
                (0..self.levels)
                    .map(|i| cmp(a, b, i))
                    .find(|o| !o.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            leaves = indexed.into_iter().map(|(k, _)| k).collect();
        }
        if depth == 0 || self.levels == 0 {
            return leaves;
        }
        let mut child_counts = std::collections::HashMap::new();
        if auto_depth && self.levels > 1 {
            for key in self.labels.keys().filter(|key| key.len() > 1) {
                *child_counts.entry(&key[..key.len() - 1]).or_insert(0_usize) += 1;
            }
        }
        let mut out = Vec::new();
        let count = depth.unsigned_abs() as usize;
        if depth < 0 {
            out.push(vec![]);
        }
        for (i, key) in leaves.iter().enumerate() {
            let subtotal = (1..self.levels).filter(|&n| {
                n < count
                    && (!auto_depth || child_counts.get(&key[..n]).copied().unwrap_or(0) > 1)
            });
            if depth < 0 {
                for n in subtotal.clone() {
                    if i == 0 || leaves[i - 1][..n] != key[..n] {
                        out.push(key[..n].to_vec());
                    }
                }
            }
            out.push(key.clone());
            if depth > 0 {
                for n in subtotal.rev() {
                    if leaves.get(i + 1).is_none_or(|next| next[..n] != key[..n]) {
                        out.push(key[..n].to_vec());
                    }
                }
            }
        }
        if depth > 0 {
            out.push(vec![]);
        }
        out
    }
    fn label(&self, k: &Key) -> Vec<FValue> {
        let mut result = self.labels[k].clone();
        if k.is_empty() && self.levels > 0 {
            result.push(FValue::text("总计"));
        }
        result.resize(self.levels, FValue::text(""));
        result
    }
}

#[derive(Clone)]
enum Reducer {
    Builtin(String),
    Lambda(std::sync::Arc<value::LambdaVal>),
}

impl Calc<'_> {
    fn grouped_integer(
        &mut self,
        nodes: &[Node],
        i: usize,
        si: usize,
        default: i32,
    ) -> Result<i32, ErrKind> {
        let Some(n) = nodes.get(i).filter(|n| !matches!(n, Node::Empty)) else {
            return Ok(default);
        };
        let v = self.eval_node(n, si).to_number()?;
        if !v.is_finite() || v.fract() != 0. || v.abs() > i32::MAX as f64 {
            return Err(ErrKind::Value);
        }
        Ok(v as i32)
    }
    fn grouped_sort(
        &mut self,
        nodes: &[Node],
        i: usize,
        si: usize,
        fields: usize,
        values: usize,
    ) -> Result<Vec<i32>, ErrKind> {
        let Some(n) = nodes.get(i).filter(|n| !matches!(n, Node::Empty)) else {
            return Ok(vec![]);
        };
        let raw = self.operand_block(n, si);
        let (dr, dc) = functions::range_dims(&raw);
        if dr > 1 && dc > 1 {
            return Err(ErrKind::Value);
        }
        raw.slice()
            .iter()
            .map(|v| {
                let n = v.to_number()?;
                if !n.is_finite()
                    || n == 0.
                    || n.fract() != 0.
                    || n.abs() > (fields + values) as f64
                {
                    return Err(ErrKind::Value);
                }
                Ok(n as i32)
            })
            .collect()
    }
    fn grouped_reducer(&mut self, node: &Node, si: usize) -> Result<Reducer, ErrKind> {
        if let Node::Name(name) = node {
            let upper = name.to_ascii_uppercase();
            let builtin = upper.strip_prefix("_XLETA.").unwrap_or(&upper);
            let builtin = builtin.strip_prefix("_XLFN.").unwrap_or(builtin);
            if crate::is_group_reducer(builtin) || builtin == "MODE.SNGL" {
                if !upper.starts_with("_XLETA.")
                    && let FValue::Lambda(lambda) = self.eval_node(node, si)
                {
                    return Ok(Reducer::Lambda(lambda));
                }
                return Ok(Reducer::Builtin(builtin.to_owned()));
            }
        }
        if let FValue::Lambda(l) = self.eval_node(node, si) {
            return Ok(Reducer::Lambda(l));
        }
        Err(ErrKind::Value)
    }
    fn grouped_reduce(
        &mut self,
        reducer: &Reducer,
        rows: &[usize],
        total: &[usize],
        values: &[FValue],
        width: usize,
        col: usize,
        si: usize,
    ) -> Result<FValue, ErrKind> {
        let arg = |idx: &[usize]| {
            FValue::Array(std::sync::Arc::new(value::Array::new(
                idx.len(),
                1,
                idx.iter()
                    .map(|&r| values[r * width + col].clone())
                    .collect(),
            )))
        };
        let raw = match reducer {
            Reducer::Builtin(f) => {
                let mut args = vec![Arg::Val(arg(rows))];
                if f == "PERCENTOF" {
                    args.push(Arg::Val(arg(total)));
                }
                functions::call_id_in(self.ctx, FuncId::from_upper(f), f, &args)
            }
            Reducer::Lambda(l) => {
                let mut args = vec![arg(rows)];
                if l.params.len() == 2 {
                    args.push(arg(total));
                }
                if l.params.len() != args.len() {
                    return Ok(FValue::Error(ErrKind::Value));
                }
                self.apply_lambda_val(l, args, si)
            }
        };
        // P1-9: nested multi-cell array returned by a GROUPBY/PIVOTBY reducer -> #CALC! (unbox 1×1 only).
        match raw {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Err(ErrKind::Calc),
            FValue::Array(a) => Ok(a.data.first().cloned().unwrap_or(FValue::Empty)),
            other => Ok(other),
        }
    }

    /// 统计 GROUPBY/PIVOTBY 输入参数中的整列引用（`A:A` / `Sh2!A:A`），
    /// 仅基于输入列自身的 `col_max_row` 返回稳定末行（排除公式自身溢出区，`P0-6`）。
    fn grouped_whole_col_cap(
        &mut self,
        data_nodes: &[&Node],
        si: usize,
    ) -> Result<Option<u32>, ErrKind> {
        fn visit(
            this: &mut Calc<'_>,
            node: &Node,
            si: usize,
            has_full_row: &mut bool,
            max_r: &mut u32,
        ) {
            match node {
                Node::Range(a, b)
                    if a.book.is_none()
                        && b.book.is_none()
                        && a.sheet2.is_none()
                        && b.sheet2.is_none() =>
                {
                    let (ar, ac) = (this.r_row(a), this.r_col(a));
                    let (br, bc) = (this.r_row(b), this.r_col(b));
                    let (r1, c1) = (ar.min(br).max(0), ac.min(bc).max(0));
                    let (r2, c2) = (ar.max(br).max(0), ac.max(bc).max(0));
                    if r1 == 0
                        && r2 == 1_048_575
                        && let Ok(sidx) =
                            this.sheet_index(a.sheet.as_deref().or(b.sheet.as_deref()), si)
                    {
                        *has_full_row = true;
                        for c in c1..=c2 {
                            *max_r = (*max_r).max(this.col_max_row(sidx, c as u32));
                        }
                    }
                }
                Node::Name(_) | Node::ScopedName { .. } => {
                    if let Some(rr) = this.resolve_range_node(node, si)
                        && !rr.is_ext()
                        && !rr.is_3d()
                        && rr.r1() == 0
                        && rr.r2() == 1_048_575
                        && let Ok(sidx) = this.sheet_index(rr.sheet.as_deref(), si)
                    {
                        *has_full_row = true;
                        for c in rr.c1().max(0)..=rr.c2().max(0) {
                            *max_r = (*max_r).max(this.col_max_row(sidx, c as u32));
                        }
                    }
                }
                Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
                    visit(this, inner, si, has_full_row, max_r);
                }
                Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
                    visit(this, l, si, has_full_row, max_r);
                    visit(this, r, si, has_full_row, max_r);
                }
                Node::Func(_, args) | Node::Union(args) => {
                    for a in args {
                        visit(this, a, si, has_full_row, max_r);
                    }
                }
                _ => {}
            }
        }
        let mut has_full_row = false;
        let mut max_r = 0u32;
        for &n in data_nodes {
            visit(self, n, si, &mut has_full_row, &mut max_r);
        }
        if !has_full_row {
            return Ok(None);
        }
        Ok(Some(max_r))
    }

    pub(super) fn grouped_formula(
        &mut self,
        nodes: &[Node],
        si: usize,
        pivot: bool,
    ) -> Result<FValue, ErrKind> {
        let offset = usize::from(pivot);
        if nodes.len() < 3 + offset || nodes.len() > if pivot { 11 } else { 8 } {
            return Err(ErrKind::Value);
        }
        let mask_node = nodes
            .get(if pivot { 9 } else { 6 })
            .filter(|n| !matches!(n, Node::Empty));
        let mut data_nodes: Vec<&Node> = Vec::with_capacity(4);
        data_nodes.push(&nodes[0]);
        if pivot {
            data_nodes.push(&nodes[1]);
        }
        data_nodes.push(&nodes[1 + offset]);
        if let Some(m) = mask_node {
            data_nodes.push(m);
        }
        let exact_rows = self.grouped_whole_col_cap(&data_nodes, si)?;
        let prev_exact = self.crop_exact_rows;
        if let Some(er) = exact_rows {
            self.crop_exact_rows = Some(er);
        }
        let rows = self.operand_block(&nodes[0], si);
        let cols = pivot.then(|| self.operand_block(&nodes[1], si));
        let values = self.operand_block(&nodes[1 + offset], si);
        self.crop_exact_rows = prev_exact;

        // P1-7: propagate scalar error operands before dimension checks.
        if let Arg::Val(FValue::Error(e)) = rows {
            return Err(e);
        }
        if let Some(Arg::Val(FValue::Error(e))) = cols {
            return Err(e);
        }
        if let Arg::Val(FValue::Error(e)) = values {
            return Err(e);
        }
        if exact_rows.is_some() {
            let mut raw_h: Option<usize> = None;
            for &n in &data_nodes[..if pivot { 3 } else { 2 }] {
                if let Some((h, _)) = self.node_uncropped_dims(n, si) {
                    if let Some(prev) = raw_h {
                        if prev != h {
                            return Err(ErrKind::Value);
                        }
                    } else {
                        raw_h = Some(h);
                    }
                }
            }
        }
        let (height, nr) = functions::range_dims(&rows);
        let nc = cols
            .as_ref()
            .map(|v| functions::range_dims(v).1)
            .unwrap_or_default();
        let (hv, nv) = functions::range_dims(&values);
        if height != hv
            || height == 0
            || nr == 0
            || nv == 0
            || cols
                .as_ref()
                .is_some_and(|c| functions::range_dims(c).0 != height)
        {
            return Err(ErrKind::Value);
        }
        let reducer_node = &nodes[2 + offset];
        let vertical = matches!(reducer_node,Node::Func(f,_) if f.as_str()=="VSTACK");
        let mut reducers = Vec::new();
        if let Node::Func(f, args) = reducer_node
            && matches!(f.as_str(), "HSTACK" | "VSTACK")
        {
            for n in args {
                reducers.push(self.grouped_reducer(n, si)?);
            }
        } else {
            reducers.push(self.grouped_reducer(reducer_node, si)?);
        }
        if reducers.is_empty() {
            return Err(ErrKind::Value);
        }
        // P1-9: explicit `field_headers = -1` must return #VALUE!; only omitted defaults to auto-detect (-1).
        let headers_omitted = nodes
            .get(3 + offset)
            .is_none_or(|n| matches!(n, Node::Empty));
        let headers = if headers_omitted {
            -1
        } else {
            let h = self.grouped_integer(nodes, 3 + offset, si, -1)?;
            if !(0..=3).contains(&h) {
                return Err(ErrKind::Value);
            }
            h
        };
        let input_header = matches!(headers, 1 | 3)
            || headers == -1
                && height > 1
                && matches!(values.slice()[0], FValue::Text(_))
                && matches!(values.slice()[nv], FValue::Number(_));
        let show_header = matches!(headers, 2 | 3) || headers == -1 && input_header && (nr > 1 || nc > 1);
        let table = if pivot {
            false
        } else {
            match self.grouped_integer(nodes, 7, si, 0)? {
                0 => false,
                1 => true,
                _ => return Err(ErrKind::Value),
            }
        };
        let rd = self.grouped_integer(
            nodes,
            4 + offset,
            si,
            if table { 1 } else { nr as i32 },
        )?;
        let cd = if pivot {
            self.grouped_integer(nodes, 7, si, nc as i32)?
        } else {
            0
        };
        if rd.unsigned_abs() as usize > nr
            || cd.unsigned_abs() as usize > nc
            || table && rd.abs() > 1
        {
            return Err(ErrKind::Value);
        }
        let sort_val_cols = if vertical { nv } else { nv * reducers.len() };
        let rs = self.grouped_sort(nodes, 5 + offset, si, nr, sort_val_cols)?;
        let cs = if pivot {
            self.grouped_sort(nodes, 8, si, nc, sort_val_cols)?
        } else {
            vec![]
        };
        let mask = mask_node.map(|n| {
            let prev = self.crop_exact_rows;
            if let Some(er) = exact_rows {
                self.crop_exact_rows = Some(er);
            }
            let out = self.operand_block(n, si);
            self.crop_exact_rows = prev;
            out
        });
        if let Some(Arg::Val(FValue::Error(e))) = mask {
            return Err(e);
        }
        if let (Some(_), Some(mn)) = (exact_rows, mask_node)
            && let Some((mh, _)) = self.node_uncropped_dims(mn, si)
            && let Some((rh, _)) = self.node_uncropped_dims(&nodes[0], si)
            && mh != rh
        {
            return Err(ErrKind::Value);
        }
        if mask
            .as_ref()
            .is_some_and(|v| functions::range_dims(v) != (height, 1))
        {
            return Err(ErrKind::Value);
        }
        let relative = if pivot {
            self.grouped_integer(nodes, 10, si, 0)?
        } else {
            2
        };
        if !(0..=4).contains(&relative) {
            return Err(ErrKind::Value);
        }
        let mut row_axis = Axis::new(nr);
        let mut col_axis = Axis::new(nc);
        let mut buckets: std::collections::HashMap<(Key, Key), Vec<usize>> = Default::default();
        let mut used_rows = 0usize;
        let mut memberships = 0usize;
        for r in usize::from(input_header)..height {
            if let Some(mask) = &mask
                && !mask.slice()[r].to_bool()?
            {
                continue;
            }
            let rk = row_axis.insert(&rows.slice()[r * nr..(r + 1) * nr])?;
            let ck = col_axis.insert(
                cols.as_ref()
                    .map_or(&[], |v| &v.slice()[r * nc..(r + 1) * nc]),
            )?;
            memberships = memberships.saturating_add((nr + 1).saturating_mul(nc + 1));
            if memberships > 16_000_000 {
                return Err(ErrKind::Num);
            }
            for ri in 0..=nr {
                for ci in 0..=nc {
                    buckets
                        .entry((rk[..ri].to_vec(), ck[..ci].to_vec()))
                        .or_default()
                        .push(r);
                }
            }
            used_rows += 1;
        }
        if used_rows == 0 {
            return Err(ErrKind::Calc);
        }
        let mut rm = std::collections::HashMap::new();
        let mut cm = std::collections::HashMap::new();
        for (sort, axis, metric, is_row) in [
            (&rs, &row_axis, &mut rm, true),
            (&cs, &col_axis, &mut cm, false),
        ] {
            for idx in sort
                .iter()
                .filter_map(|n| (n.unsigned_abs() as usize).checked_sub(axis.levels + 1))
            {
                let (val_col, red_idx) = if vertical {
                    (idx, 0)
                } else {
                    (idx / reducers.len(), idx % reducers.len())
                };
                for k in axis.labels.keys().filter(|k| k.len() == axis.levels) {
                    let pair = if is_row {
                        (k.clone(), vec![])
                    } else {
                        (vec![], k.clone())
                    };
                    metric.insert(
                        (k.clone(), idx),
                        self.grouped_reduce(
                            &reducers[red_idx],
                            &buckets[&pair],
                            &buckets[&(vec![], vec![])],
                            values.slice(),
                            nv,
                            val_col,
                            si,
                        )?,
                    );
                }
            }
        }
        let automatic = |idx: usize| nodes.get(idx).is_none_or(|n| matches!(n, Node::Empty));
        let rkeys = row_axis.ordered(rd, automatic(4 + offset), &rs, table, &rm);
        let ckeys = col_axis.ordered(cd, automatic(7), &cs, false, &cm);
        let vlabel = usize::from(vertical && reducers.len() > 1);
        let hmult = if vertical { 1 } else { reducers.len() };
        let vmult = if vertical { reducers.len() } else { 1 };
        let nout = nv
            .checked_mul(hmult)
            .and_then(|n| n.checked_mul(ckeys.len()))
            .and_then(|n| n.checked_add(nr + vlabel))
            .ok_or(ErrKind::Num)?;
        let out_rows = rkeys
            .len()
            .checked_mul(vmult)
            .and_then(|n| n.checked_add(nc + 1))
            .ok_or(ErrKind::Num)?;
        if nout > 16_384 || nout.saturating_mul(out_rows) > 4_000_000 {
            return Err(ErrKind::Num);
        }
        let mut output = Vec::new();
        let field_names = |arg: &Arg, n: usize| -> Vec<FValue> {
            (0..n)
                .map(|c| {
                    if input_header {
                        arg.slice()[c].clone()
                    } else {
                        FValue::text(format!("Field{}", c + 1))
                    }
                })
                .collect()
        };
        fn reducer_name(r: &Reducer) -> &str {
            match r {
                Reducer::Builtin(n) => n.as_str(),
                Reducer::Lambda(_) => "LAMBDA",
            }
        }
        if pivot {
            for level in 0..nc {
                let mut line = vec![FValue::text(""); nr + vlabel];
                for ck in &ckeys {
                    line.extend(std::iter::repeat_n(
                        col_axis.label(ck)[level].clone(),
                        nv * hmult,
                    ));
                }
                output.push(line);
            }
        }
        // A horizontal function vector generates a function-name header even when the
        // input has no headers. Explicit field_headers continues to control field captions.
        let function_header = headers == -1 && !vertical && reducers.len() > 1;
        if show_header || function_header || (pivot && nv * hmult > 1) {
            let mut line = if function_header && !show_header {
                vec![FValue::text(""); nr]
            } else {
                field_names(&rows, nr)
            };
            if vlabel == 1 {
                line.push(FValue::text(""));
            }
            for _ in &ckeys {
                for v in field_names(&values, nv) {
                    if vertical {
                        line.push(v);
                    } else {
                        for r in &reducers {
                            line.push(if reducers.len() == 1 {
                                v.clone()
                            } else {
                                let f = reducer_name(r);
                                if function_header && !show_header {
                                    FValue::text(f)
                                } else {
                                    FValue::text(format!("{} {f}", v.display()))
                                }
                            });
                        }
                    }
                }
            }
            output.push(line);
        }
        for rk in rkeys {
            if vertical && reducers.len() > 1 {
                for reducer in &reducers {
                    let mut line = row_axis.label(&rk);
                    line.push(FValue::text(reducer_name(reducer)));
                    for ck in &ckeys {
                        let pair = (rk.clone(), ck.clone());
                        let index = buckets.get(&pair).map_or(&[][..], Vec::as_slice);
                        let total = match relative {
                            0 => (vec![], ck.clone()),
                            1 => (rk.clone(), vec![]),
                            2 => (vec![], vec![]),
                            3 => (rk.clone(), ck[..ck.len().saturating_sub(1)].to_vec()),
                            _ => (rk[..rk.len().saturating_sub(1)].to_vec(), ck.clone()),
                        };
                        let total = buckets.get(&total).map_or(&[][..], Vec::as_slice);
                        for c in 0..nv {
                            if index.is_empty() {
                                line.push(FValue::text(""));
                                continue;
                            }
                            line.push(self.grouped_reduce(
                                reducer,
                                index,
                                total,
                                values.slice(),
                                nv,
                                c,
                                si,
                            )?);
                        }
                    }
                    output.push(line);
                }
            } else {
                let mut line = row_axis.label(&rk);
                for ck in &ckeys {
                    let pair = (rk.clone(), ck.clone());
                    let index = buckets.get(&pair).map_or(&[][..], Vec::as_slice);
                    let total = match relative {
                        0 => (vec![], ck.clone()),
                        1 => (rk.clone(), vec![]),
                        2 => (vec![], vec![]),
                        3 => (rk.clone(), ck[..ck.len().saturating_sub(1)].to_vec()),
                        _ => (rk[..rk.len().saturating_sub(1)].to_vec(), ck.clone()),
                    };
                    let total = buckets.get(&total).map_or(&[][..], Vec::as_slice);
                    for c in 0..nv {
                        for reducer in &reducers {
                            if index.is_empty() {
                                line.push(FValue::text(""));
                                continue;
                            }
                            line.push(self.grouped_reduce(
                                reducer,
                                index,
                                total,
                                values.slice(),
                                nv,
                                c,
                                si,
                            )?);
                        }
                    }
                }
                output.push(line);
            }
        }
        Ok(FValue::Array(std::sync::Arc::new(value::Array::from_rows(
            output,
        ))))
    }
}
