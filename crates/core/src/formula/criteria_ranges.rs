//! Declared geometry, aligned reads, and sparse scans for multi-criteria aggregates.

use super::{
    Arg, Calc, CriteriaKey, ErrKind, FValue, FuncId, MAX_ARRAY_CELLS, Node, RangeKey,
    checked_array_len,
    conditional_index::{self, CondCrit, CondCritKind},
    functions,
    fxhash::FxHashMap,
    value::Array,
};

/// Indexes over one snapshot of a linked workbook. Every recalculation used to build them again
/// although linked values only change on a refresh. They live inside that snapshot's column index,
/// so other contents can never be answered from them.
#[derive(Debug, Default)]
pub(crate) struct ExtDerived {
    columns: ExtMemo<super::ExtCondRangeKey, super::lookup_cache::SharedCondColumn>,
    ordered: ExtMemo<ExtOrderedKey, conditional_index::BuiltOrdered>,
    grouped: ExtMemo<ExtGroupedKey, functions::BuiltGroups>,
    grouped_ordered: ExtMemo<super::ExtGroupedOrderedKey, conditional_index::BuiltGroupedOrdered>,
}

type ExtOrderedKey = (Option<super::ExtCondRangeKey>, super::ExtCondRangeKey, bool);
type ExtGroupedKey = (Option<super::ExtCondRangeKey>, Vec<super::ExtCondRangeKey>, Vec<bool>);

/// A few recently built indexes, limited by the number of rows they describe.
#[derive(Debug)]
struct ExtMemo<K, V>(std::sync::Mutex<Vec<(K, usize, std::sync::Arc<V>)>>);

impl<K, V> Default for ExtMemo<K, V> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<K: PartialEq, V> ExtMemo<K, V> {
    const MAX_ENTRIES: usize = 24;
    const MAX_ROWS: usize = 4_000_000;

    fn get(&self, key: &K) -> Option<std::sync::Arc<V>> {
        let entries = self.0.lock().ok()?;
        entries.iter().find(|(k, _, _)| k == key).map(|(_, _, v)| v.clone())
    }

    fn put(&self, key: K, rows: usize, value: &std::sync::Arc<V>) {
        let Ok(mut entries) = self.0.lock() else { return };
        if rows > Self::MAX_ROWS || entries.iter().any(|(k, _, _)| *k == key) {
            return;
        }
        while entries.len() >= Self::MAX_ENTRIES
            || entries.iter().map(|(_, n, _)| n).sum::<usize>() + rows > Self::MAX_ROWS
        {
            entries.remove(0);
        }
        entries.push((key, rows, value.clone()));
    }

    fn get_or_build(
        index: Option<&Self>,
        key: K,
        rows: usize,
        build: impl FnOnce() -> Option<V>,
    ) -> Option<std::sync::Arc<V>> {
        if let Some(hit) = index.and_then(|memo| memo.get(&key)) {
            return Some(hit);
        }
        let built = std::sync::Arc::new(build()?);
        if let Some(memo) = index {
            memo.put(key, rows, &built);
        }
        Some(built)
    }
}

impl Calc<'_> {
    pub(super) fn ifs_range_key(&mut self, node: &Node, si: usize) -> Option<RangeKey> {
        if let Some(rr) = self.resolve_range_node(node, si) {
            if rr.is_ext() || rr.is_3d() {
                return None;
            }
            let sheet = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            if rr.r1() < 0 || rr.c1() < 0 || rr.r2() > 1_048_575 || rr.c2() > 16_383 {
                return None;
            }
            return Some((sheet, rr.r1(), rr.c1(), rr.r2(), rr.c2()));
        }
        // These expressions produce references; preserve their full dimensions
        // before evaluating them as arrays trimmed to used cells.
        let range = match node {
            Node::DynRange(..) | Node::Intersect(..) | Node::Name(..) | Node::ScopedName { .. } => {
                self.resolve_node_rect(node, si).ok()?
            }
            Node::Func(name, _)
                if matches!(
                    name.id(),
                    FuncId::Offset | FuncId::Indirect | FuncId::Index | FuncId::Choose
                ) =>
            {
                self.resolve_node_rect(node, si).ok()?
            }
            _ => return None,
        };
        let (sheet, r1, c1, r2, c2) = range;
        if r1 < 0 || c1 < 0 || r2 > 1_048_575 || c2 > 16_383 {
            return None;
        }
        if let Some(watch) = self.deps_watch {
            watch.record_dynamic_watch(
                (self.cur_sheet, self.cur.0, self.cur.1),
                sheet,
                r1,
                c1,
                r2,
                c2,
            );
        }
        Some(range)
    }

    fn criteria_range_arg(&mut self, key: RangeKey) -> Result<Arg, ErrKind> {
        let rows = (key.3 - key.1 + 1) as usize;
        let cols = (key.4 - key.2 + 1) as usize;
        let len = checked_array_len(rows, cols, MAX_ARRAY_CELLS)?;
        let values = self.materialize_range(key, len)?;
        Ok(Arg::Range { values, rows, cols })
    }

    pub(super) fn materialize_ifs_args(&mut self, key: &CriteriaKey) -> Result<Vec<Arg>, ErrKind> {
        let (amounts, conditions) = key.split_ranges().ok_or(ErrKind::Value)?;
        let mut args = Vec::with_capacity(key.ranges.len() + conditions.len());
        if let Some(range) = amounts {
            args.push(self.criteria_range_arg(range)?);
        }
        for (&range, criterion) in conditions.iter().zip(&key.criteria) {
            args.push(self.criteria_range_arg(range)?);
            args.push(Arg::Val(FValue::Text(criterion.as_str().into())));
        }
        if key.function == 2 {
            // AVERAGEIF(criteria, test, amounts) orders its arguments differently.
            args.rotate_left(1);
        }
        Ok(args)
    }

    /// Materialize range arguments paired with raw typed criterion `FValue`s (preserving `Empty`,
    /// `Bool`, `Error`, `Number`, `Text`, and `Array` values for `CA-1` / `CA-2`).
    #[allow(dead_code)]
    pub(super) fn materialize_ifs_args_typed(
        &mut self,
        function: u8,
        amounts: Option<RangeKey>,
        conditions: &[RangeKey],
        criteria: &[FValue],
    ) -> Result<Vec<Arg>, ErrKind> {
        if conditions.len() != criteria.len() {
            return Err(ErrKind::Value);
        }
        let mut args = Vec::with_capacity(conditions.len() * 2 + usize::from(amounts.is_some()));
        if let Some(range) = amounts {
            args.push(self.criteria_range_arg(range)?);
        }
        for (&range, criterion) in conditions.iter().zip(criteria) {
            args.push(self.criteria_range_arg(range)?);
            args.push(Arg::Val(criterion.clone()));
        }
        if function == 2 && amounts.is_some() {
            // AVERAGEIF(criteria, test, amounts) orders its arguments differently.
            args.rotate_left(1);
        }
        Ok(args)
    }

    /// Compare declared shapes before clipping. Retain the same row and column
    /// offsets in every range, even when the sheets have different used bounds.
    pub(super) fn align_ifs_ranges(&mut self, ranges: &mut [RangeKey]) -> Result<u64, ErrKind> {
        let &(_, r1, c1, r2, c2) = ranges.first().ok_or(ErrKind::Value)?;
        let rows = r2 - r1 + 1;
        let cols = c2 - c1 + 1;
        if ranges
            .iter()
            .any(|&(_, r, c, end_r, end_c)| (end_r - r + 1, end_c - c + 1) != (rows, cols))
        {
            return Err(ErrKind::Value);
        }
        let area = rows as u64 * cols as u64;
        if area <= 200_000 && cols != 16_384 {
            return Ok(0);
        }
        let (mut used_rows, mut used_cols) = (1, 1);
        for &(sheet, r, c, _, _) in ranges.iter() {
            let (bottom, right) = self.sheet_bounds(sheet);
            used_rows = used_rows.max((i64::from(bottom) - r + 1).min(rows));
            used_cols = used_cols.max((i64::from(right) - c + 1).min(cols));
        }
        for range in ranges {
            range.3 = range.1 + used_rows - 1;
            range.4 = range.2 + used_cols - 1;
        }
        Ok(area - used_rows as u64 * used_cols as u64)
    }

    /// SUMIF/AVERAGEIF interpret the amount reference as the top-left anchor.
    /// At the sheet edge only the overlap inside the grid can contribute.
    pub(super) fn align_amount_anchor(&self, criteria: &mut RangeKey, amounts: &mut RangeKey) {
        let height = (criteria.3 - criteria.1).min(1_048_575 - amounts.1);
        let width = (criteria.4 - criteria.2).min(16_383 - amounts.2);
        criteria.3 = criteria.1 + height;
        criteria.4 = criteria.2 + width;
        amounts.3 = amounts.1 + height;
        amounts.4 = amounts.2 + width;
        if let Some(watch) = self.deps_watch {
            watch.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1),
                amounts.0, amounts.1, amounts.2, amounts.3, amounts.4);
        }
    }

    pub(super) fn sparse_computed_if(&mut self, id: FuncId, nodes: &[Node], si: usize) -> Option<FValue> {
        let mut condition = self.ifs_range_key(nodes.first()?, si)?;
        let mut amounts = None;
        if matches!(id, FuncId::SumIf | FuncId::AverageIf)
            && let Some(node) = nodes.get(2)
        {
            let mut amount = self.ifs_range_key(node, si)?;
            self.align_amount_anchor(&mut condition, &mut amount);
            amounts = Some(amount);
        }
        if id == FuncId::CountBlank {
            let crit = CondCrit::parse_str("");
            return self.scan_single_if_typed(id, condition, amounts, &crit);
        }
        let cv = self.eval_node(nodes.get(1)?, si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }
        if let FValue::Array(ref arr) = cv
            && (arr.rows > 1 || arr.cols > 1)
        {
            let area = usize::try_from(
                (condition.3 - condition.1 + 1) * (condition.4 - condition.2 + 1),
            )
            .ok()?;
            let (function, amt) = match id {
                FuncId::CountIf => (1u8, None),
                FuncId::SumIf => (0, Some(amounts.unwrap_or(condition))),
                FuncId::AverageIf => (2, Some(amounts.unwrap_or(condition))),
                _ => return None,
            };
            let tuples: Vec<Option<Vec<CondCrit>>> = arr
                .data
                .iter()
                .map(|v| Some(vec![CondCrit::from_fvalue(v)]))
                .collect();
            let results =
                self.scan_sparse_ifs_many_typed(function, amt, &[condition], &tuples, area)?;
            return Some(FValue::Array(std::sync::Arc::new(Array::new(
                arr.rows, arr.cols, results,
            ))));
        }
        if let Err(e) = super::functions::check_legacy_key(&cv) { return Some(FValue::Error(e)); }
        let crit = CondCrit::from_fvalue(&cv);
        self.scan_single_if_typed(id, condition, amounts, &crit)
    }

    /// A full row/column or large rectangle can extend well beyond the last stored
    /// cell. For a blank-matching condition its declared coverage affects the result.
    pub(super) fn sparse_single_if(
        &mut self, id: FuncId, condition: RangeKey, amounts: Option<RangeKey>, criterion: &str,
    ) -> Option<FValue> {
        let crit = CondCrit::parse_str(criterion);
        self.sparse_single_if_typed(id, condition, amounts, &crit)
    }

    /// Typed variant of `sparse_single_if` accepting `CondCrit` (`CA-2`, `CA-10`, `CA-25`).
    pub(super) fn sparse_single_if_typed(
        &mut self,
        id: FuncId,
        condition: RangeKey,
        amounts: Option<RangeKey>,
        crit: &CondCrit,
    ) -> Option<FValue> {
        let (_, r, c, last_r, last_c) = condition;
        let area = (last_r - r + 1).checked_mul(last_c - c + 1)?;
        if area <= 200_000 && !(c == 0 && last_c == 16_383) {
            return None;
        }
        if last_c == c && !crit.matches_empty() {
            return None;
        }
        self.scan_single_if_typed(id, condition, amounts, crit)
    }

    fn scan_single_if_typed(
        &mut self,
        id: FuncId,
        condition: RangeKey,
        amounts: Option<RangeKey>,
        crit: &CondCrit,
    ) -> Option<FValue> {
        let area = (condition.3 - condition.1 + 1) * (condition.4 - condition.2 + 1);
        let (function, amt) = match id {
            FuncId::CountBlank | FuncId::CountIf => (1u8, None),
            FuncId::SumIf => (0, Some(amounts.unwrap_or(condition))),
            FuncId::AverageIf => (2, Some(amounts.unwrap_or(condition))),
            _ => return None,
        };
        self.scan_sparse_ifs_typed(
            function,
            amt,
            &[condition],
            std::slice::from_ref(crit),
            usize::try_from(area).ok()?,
        )
    }

    /// Sparse two-dimensional ranges can have occupied cells in opposite corners on
    /// different sheets. Match relative positions without materializing their bounding box.
    pub(super) fn scan_sparse_ifs(&mut self, key: &CriteriaKey, area: usize) -> Option<FValue> {
        let (amounts, conditions) = key.split_ranges()?;
        let criteria: Vec<CondCrit> = key
            .criteria
            .iter()
            .map(|c| CondCrit::parse_str(c))
            .collect();
        self.scan_sparse_ifs_typed(key.function, amounts, conditions, &criteria, area)
    }

    /// Typed sparse multi-criteria scan using `CondCrit` (`CA-2`, `CA-10`, `CA-25`).
    pub(super) fn scan_sparse_ifs_typed(
        &mut self,
        function: u8,
        amounts: Option<RangeKey>,
        conditions: &[RangeKey],
        criteria: &[CondCrit],
        area: usize,
    ) -> Option<FValue> {
        if conditions.len() != criteria.len() {
            return None;
        }
        let nonblank = criteria.iter().position(|c| !c.matches_empty());
        // Numeric aggregates only need occupied amount cells. COUNTIFS can start
        // at one nonblank condition, or count the untouched blanks as a group.
        let driver = amounts.or_else(|| nonblank.map(|i| conditions[i]));
        let drivers = driver.as_ref().map_or(conditions, std::slice::from_ref);
        let wb = self.wb;
        let mut offsets: Vec<_> = drivers
            .iter()
            .map(|&(sheet, r, c, end_r, end_c)| {
                let (r, c) = (r as u32, c as u32);
                wb.sheets[sheet]
                    .iter_rect_views((r, c, end_r as u32, end_c as u32))
                    .map(move |(pos, _)| (pos.row - r, pos.col - c))
                    .peekable()
            })
            .collect();
        let mut visited = 0usize;
        let mut hits = 0usize;
        let mut total = 0.0;
        let mut best: Option<f64> = None;
        // iter_rect_views yields row-major order, preserving summation and error order.
        while let Some(pos) = offsets.iter_mut().filter_map(|it| it.peek().copied()).min() {
            for it in &mut offsets {
                if it.peek() == Some(&pos) {
                    it.next();
                }
            }
            visited += 1;
            if self.check_abort() {
                return Some(FValue::Error(ErrKind::Value));
            }
            let mut read = |(s, r, c, _, _): RangeKey| {
                self.range_reads += 1;
                self.cell_value(s, r as u32 + pos.0, c as u32 + pos.1)
                    .scalar()
            };
            let matches = conditions
                .iter()
                .zip(criteria)
                .all(|(&range, crit)| crit.matches(&read(range)));
            if matches {
                match amounts.map(read) {
                    None => hits += 1,
                    Some(FValue::Number(n)) => {
                        hits += 1;
                        match function {
                            4 => best = Some(best.map_or(n, |v| v.min(n))),
                            5 => best = Some(best.map_or(n, |v| v.max(n))),
                            _ => total += n,
                        }
                    }
                    Some(FValue::Error(e)) => return Some(FValue::Error(e)),
                    _ => {}
                }
            }
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
        }
        if driver.is_none() {
            hits += area - visited;
        }
        Some(conditional_index::MatchIndexes::finish_aggregate(
            function, hits, total, best,
        ))
    }

    /// Single-pass sparse scan for array-lifted criteria batches (`CA-1`):
    /// visits occupied cells once and accumulates all broadcasted criterion tuples simultaneously.
    pub(super) fn scan_sparse_ifs_many_typed(
        &mut self,
        function: u8,
        amounts: Option<RangeKey>,
        conditions: &[RangeKey],
        crit_tuples: &[Option<Vec<CondCrit>>],
        area: usize,
    ) -> Option<Vec<FValue>> {
        if conditions.is_empty() {
            return None;
        }
        for tuple in crit_tuples.iter().flatten() {
            if tuple.len() != conditions.len() {
                return None;
            }
        }
        let all_blank_match: Vec<bool> = crit_tuples
            .iter()
            .map(|t| {
                t.as_ref()
                    .is_some_and(|cs| cs.iter().all(CondCrit::matches_empty))
            })
            .collect();
        let drivers: &[RangeKey] = amounts.as_ref().map_or(conditions, std::slice::from_ref);
        let wb = self.wb;
        let mut offsets: Vec<_> = drivers
            .iter()
            .map(|&(sheet, r, c, end_r, end_c)| {
                let (r, c) = (r as u32, c as u32);
                wb.sheets[sheet]
                    .iter_rect_views((r, c, end_r as u32, end_c as u32))
                    .map(move |(pos, _)| (pos.row - r, pos.col - c))
                    .peekable()
            })
            .collect();

        #[derive(Clone, Copy)]
        enum Acc {
            Ok { hits: usize, total: f64, best: Option<f64> },
            Err(ErrKind),
        }

        let mut accs: Vec<Acc> = crit_tuples
            .iter()
            .map(|t| match t {
                Some(cs) if cs.iter().any(CondCrit::too_long) => Acc::Err(ErrKind::Value),
                Some(_) => Acc::Ok {
                    hits: 0,
                    total: 0.0,
                    best: None,
                },
                None => Acc::Err(ErrKind::Na),
            })
            .collect();

        #[derive(Clone, PartialEq, Eq, Hash)]
        enum ExactCritKey {
            Empty,
            Num(u64),
            Text(Vec<u8>),
            Bool(bool),
            Error(ErrKind),
        }

        #[inline]
        fn canon_num_bits(n: f64) -> u64 {
            let c = functions::criteria_number(n);
            let norm = if c == 0.0 { 0.0 } else { c };
            norm.to_bits()
        }

        #[inline]
        fn exact_text_key(s: &str) -> Vec<u8> {
            crate::collate::formula_text_key(s, false)
        }

        // Partition criteria tuples into exact-equality hash buckets + residual non-exact slice
        // to eliminate O(OccupiedRows * CriteriaCount) quadratic scans on large array-lifted criteria.
        let n_conds = conditions.len();
        let use_hash_buckets = crit_tuples.len() >= 16;

        let mut single_buckets: FxHashMap<ExactCritKey, Vec<usize>> = FxHashMap::default();
        let mut single_blank_or_empty_str: Vec<usize> = Vec::new();
        let mut multi_buckets: FxHashMap<Vec<ExactCritKey>, Vec<usize>> = FxHashMap::default();
        let mut col_has_num_crit = vec![false; n_conds];
        let mut col_has_text_crit = vec![false; n_conds];
        let mut residual: Vec<usize> = Vec::new();

        if use_hash_buckets {
            for (k, tuple_opt) in crit_tuples.iter().enumerate() {
                let Some(crits) = tuple_opt else {
                    continue;
                };
                if matches!(accs[k], Acc::Err(_)) {
                    continue;
                }
                if n_conds == 1 {
                    match &crits[0].kind {
                        CondCritKind::Never => {}
                        CondCritKind::EmptyOnly => {
                            single_buckets.entry(ExactCritKey::Empty).or_default().push(k);
                        }
                        CondCritKind::BlankOrEmptyStr => {
                            single_blank_or_empty_str.push(k);
                        }
                        CondCritKind::Number { op: "=", val } if val.is_finite() => {
                            col_has_num_crit[0] = true;
                            single_buckets
                                .entry(ExactCritKey::Num(canon_num_bits(*val)))
                                .or_default()
                                .push(k);
                        }
                        CondCritKind::ExactBool { op: "=", val } => {
                            single_buckets
                                .entry(ExactCritKey::Bool(*val))
                                .or_default()
                                .push(k);
                        }
                        CondCritKind::ExactError { op: "=", err } => {
                            single_buckets
                                .entry(ExactCritKey::Error(
                                    conditional_index::canonical_criteria_err(*err),
                                ))
                                .or_default()
                                .push(k);
                        }
                        CondCritKind::Text {
                            op: "=",
                            lower,
                            wild: false,
                        } => {
                            col_has_text_crit[0] = true;
                            single_buckets
                                .entry(ExactCritKey::Text(exact_text_key(lower)))
                                .or_default()
                                .push(k);
                        }
                        _ => residual.push(k),
                    }
                } else {
                    if crits
                        .iter()
                        .any(|c| matches!(c.kind, CondCritKind::Never))
                    {
                        continue;
                    }
                    let mut tuple_key = Vec::with_capacity(n_conds);
                    let mut all_exact = true;
                    for c in crits {
                        match &c.kind {
                            CondCritKind::EmptyOnly => tuple_key.push(ExactCritKey::Empty),
                            CondCritKind::Number { op: "=", val } if val.is_finite() => {
                                tuple_key.push(ExactCritKey::Num(canon_num_bits(*val)));
                            }
                            CondCritKind::ExactBool { op: "=", val } => {
                                tuple_key.push(ExactCritKey::Bool(*val));
                            }
                            CondCritKind::ExactError { op: "=", err } => {
                                tuple_key.push(ExactCritKey::Error(
                                    conditional_index::canonical_criteria_err(*err),
                                ));
                            }
                            CondCritKind::Text {
                                op: "=",
                                lower,
                                wild: false,
                            } => {
                                tuple_key.push(ExactCritKey::Text(exact_text_key(lower)));
                            }
                            _ => {
                                all_exact = false;
                                break;
                            }
                        }
                    }
                    if all_exact {
                        for (j, key_part) in tuple_key.iter().enumerate() {
                            match key_part {
                                ExactCritKey::Num(_) => col_has_num_crit[j] = true,
                                ExactCritKey::Text(_) => col_has_text_crit[j] = true,
                                _ => {}
                            }
                        }
                        multi_buckets.entry(tuple_key).or_default().push(k);
                    } else {
                        residual.push(k);
                    }
                }
            }
        }

        #[cfg(test)]
        IFS_BUCKET_PROBE.with(|probe| {
            let (scans, buckets, residuals) = probe.get();
            probe.set((scans + 1, buckets + multi_buckets.len(), residuals + residual.len()));
        });
        let mut text_key_memo: FxHashMap<crate::model::CellText, Vec<u8>> = FxHashMap::default();
        let mut visited = 0usize;
        let mut row_vals = Vec::with_capacity(n_conds);
        let mut multi_candidates: Vec<(Option<ExactCritKey>, Option<ExactCritKey>)> =
            Vec::with_capacity(n_conds);
        let mut multi_probe_key: Vec<ExactCritKey> = Vec::with_capacity(n_conds);

        while let Some(pos) = offsets.iter_mut().filter_map(|it| it.peek().copied()).min() {
            for it in &mut offsets {
                if it.peek() == Some(&pos) {
                    it.next();
                }
            }
            visited += 1;
            if self.check_abort() {
                return Some(vec![FValue::Error(ErrKind::Value); crit_tuples.len()]);
            }
            row_vals.clear();
            for &(s, r, c, _, _) in conditions {
                self.range_reads += 1;
                row_vals.push(self.cell_value(s, r as u32 + pos.0, c as u32 + pos.1).scalar());
            }
            if self.requested.is_some() {
                return Some(vec![FValue::Error(ErrKind::Ref); crit_tuples.len()]);
            }
            let mut amt_val: Option<FValue> = None;

            macro_rules! accumulate_k {
                ($k:expr) => {{
                    let k = $k;
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("criteria.updates", 1);
                    if !matches!(accs[k], Acc::Err(_)) {
                        if let Some((s, r, c, _, _)) = amounts {
                            let av = amt_val.get_or_insert_with(|| {
                                self.range_reads += 1;
                                self.cell_value(s, r as u32 + pos.0, c as u32 + pos.1)
                                    .scalar()
                            });
                            if self.requested.is_some() {
                                return Some(vec![FValue::Error(ErrKind::Ref); crit_tuples.len()]);
                            }
                            match *av {
                                FValue::Error(e) => accs[k] = Acc::Err(e),
                                FValue::Number(n) => {
                                    if let Acc::Ok { hits, total, best } = &mut accs[k] {
                                        *hits += 1;
                                        match function {
                                            4 => *best = Some(best.map_or(n, |v| v.min(n))),
                                            5 => *best = Some(best.map_or(n, |v| v.max(n))),
                                            _ => *total += n,
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else if let Acc::Ok { hits, .. } = &mut accs[k] {
                            *hits += 1;
                        }
                    }
                }};
            }

            if !use_hash_buckets {
                for (k, tuple_opt) in crit_tuples.iter().enumerate() {
                    let Some(crits) = tuple_opt else {
                        continue;
                    };
                    if matches!(accs[k], Acc::Err(_)) {
                        continue;
                    }
                    if !row_vals.iter().zip(crits).all(|(v, c)| c.matches(v)) {
                        continue;
                    }
                    accumulate_k!(k);
                }
            } else if n_conds == 1 {
                let v = &row_vals[0];
                if !single_buckets.is_empty() {
                    match v {
                        FValue::Empty => {
                            if let Some(ks) = single_buckets.get(&ExactCritKey::Empty) {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                        FValue::Number(n) if n.is_finite() => {
                            if let Some(ks) =
                                single_buckets.get(&ExactCritKey::Num(canon_num_bits(*n)))
                            {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                        FValue::Bool(b) => {
                            if let Some(ks) = single_buckets.get(&ExactCritKey::Bool(*b)) {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                        FValue::Error(e) => {
                            if let Some(ks) = single_buckets.get(&ExactCritKey::Error(
                                conditional_index::canonical_criteria_err(*e),
                            )) {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                        FValue::Text(s) => {
                            if col_has_text_crit[0] {
                                let tk = if let Some(cached) = text_key_memo.get(s) {
                                    cached.clone()
                                } else {
                                    let computed = exact_text_key(s);
                                    if text_key_memo.len() < 16_384 {
                                        text_key_memo.insert(s.clone(), computed.clone());
                                    }
                                    computed
                                };
                                if let Some(ks) = single_buckets.get(&ExactCritKey::Text(tk)) {
                                    for &k in ks {
                                        accumulate_k!(k);
                                    }
                                }
                            }
                            if col_has_num_crit[0]
                                && let Some(x) = super::value::parse_excel_criteria_number(s)
                                && x.is_finite()
                                && let Some(ks) =
                                    single_buckets.get(&ExactCritKey::Num(canon_num_bits(x)))
                            {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !single_blank_or_empty_str.is_empty()
                    && (matches!(v, FValue::Empty)
                        || matches!(v, FValue::Text(s) if s.is_empty()))
                {
                    for &k in &single_blank_or_empty_str {
                        accumulate_k!(k);
                    }
                }
                for &k in &residual {
                    if matches!(accs[k], Acc::Err(_)) {
                        continue;
                    }
                    let crits = crit_tuples[k].as_ref().unwrap();
                    if crits[0].matches(v) {
                        accumulate_k!(k);
                    }
                }
            } else {
                if !multi_buckets.is_empty() {
                    multi_candidates.clear();
                    let mut possible = true;
                    let mut total_combos = 1usize;
                    for (j, v) in row_vals.iter().enumerate() {
                        let pair = match v {
                            FValue::Empty => (Some(ExactCritKey::Empty), None),
                            FValue::Number(n) if n.is_finite() => {
                                (Some(ExactCritKey::Num(canon_num_bits(*n))), None)
                            }
                            FValue::Bool(b) => (Some(ExactCritKey::Bool(*b)), None),
                            FValue::Error(e) => (
                                Some(ExactCritKey::Error(
                                    conditional_index::canonical_criteria_err(*e),
                                )),
                                None,
                            ),
                            FValue::Text(s) => {
                                let k1 = if col_has_text_crit[j] {
                                    let tk = if let Some(cached) = text_key_memo.get(s) {
                                        cached.clone()
                                    } else {
                                        let computed = exact_text_key(s);
                                        if text_key_memo.len() < 16_384 {
                                            text_key_memo.insert(s.clone(), computed.clone());
                                        }
                                        computed
                                    };
                                    Some(ExactCritKey::Text(tk))
                                } else {
                                    None
                                };
                                let k2 = if col_has_num_crit[j] {
                                    super::value::parse_excel_criteria_number(s)
                                        .filter(|x| x.is_finite())
                                        .map(|x| ExactCritKey::Num(canon_num_bits(x)))
                                } else {
                                    None
                                };
                                match (k1, k2) {
                                    (Some(a), Some(b)) => (Some(a), Some(b)),
                                    (Some(a), None) | (None, Some(a)) => (Some(a), None),
                                    (None, None) => (None, None),
                                }
                            }
                            _ => (None, None),
                        };
                        if pair.0.is_none() {
                            possible = false;
                            break;
                        }
                        if pair.1.is_some() {
                            total_combos = total_combos.saturating_mul(2);
                        }
                        multi_candidates.push(pair);
                    }
                    if possible && total_combos <= 64 {
                        for combo in 0..total_combos {
                            multi_probe_key.clear();
                            let mut rem = combo;
                            for (a, b) in &multi_candidates {
                                if let Some(b_key) = b {
                                    if (rem & 1) == 0 {
                                        multi_probe_key.push(a.as_ref().unwrap().clone());
                                    } else {
                                        multi_probe_key.push(b_key.clone());
                                    }
                                    rem >>= 1;
                                } else {
                                    multi_probe_key.push(a.as_ref().unwrap().clone());
                                }
                            }
                            if let Some(ks) = multi_buckets.get(&multi_probe_key) {
                                for &k in ks {
                                    accumulate_k!(k);
                                }
                            }
                        }
                    } else if possible {
                        // Extremely rare >6 numeric-string columns simultaneously: direct fallback over multi_buckets.
                        for ks in multi_buckets.values() {
                            for &k in ks {
                                if matches!(accs[k], Acc::Err(_)) {
                                    continue;
                                }
                                let crits = crit_tuples[k].as_ref().unwrap();
                                if row_vals.iter().zip(crits).all(|(v, c)| c.matches(v)) {
                                    accumulate_k!(k);
                                }
                            }
                        }
                    }
                }
                for &k in &residual {
                    if matches!(accs[k], Acc::Err(_)) {
                        continue;
                    }
                    let crits = crit_tuples[k].as_ref().unwrap();
                    if row_vals.iter().zip(crits).all(|(v, c)| c.matches(v)) {
                        accumulate_k!(k);
                    }
                }
            }
        }

        let untouched = area.saturating_sub(visited);
        let mut out = Vec::with_capacity(accs.len());
        for (k, acc) in accs.into_iter().enumerate() {
            match acc {
                Acc::Err(e) => out.push(FValue::Error(e)),
                Acc::Ok {
                    mut hits,
                    total,
                    best,
                } => {
                    if amounts.is_none() && all_blank_match[k] {
                        hits += untouched;
                    }
                    out.push(conditional_index::MatchIndexes::finish_aggregate(
                        function, hits, total, best,
                    ));
                }
            }
        }
        Some(out)
    }

    fn ext_criteria_range_arg(
        &mut self,
        li: usize,
        slot: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        c2: i64,
    ) -> Result<Arg, ErrKind> {
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let len = checked_array_len(rows, cols, MAX_ARRAY_CELLS)?;
        let (ur1, uc1, ur2, uc2) = (r1 as u32, c1 as u32, r2 as u32, c2 as u32);
        let key = (li, slot, ur1, uc1, ur2, uc2);
        if let Some(cached) = self.ext_range_cache.get(&key) {
            return Ok(Arg::Range {
                values: cached.clone(),
                rows,
                cols,
            });
        }
        if let Some(shared) = self.shared
            && let Some(cached) = shared.get_ext_range(&key)
        {
            if self.ext_range_cache.len() >= 256 {
                self.ext_range_cache.clear();
            }
            self.ext_range_cache.insert(key, cached.clone());
            return Ok(Arg::Range {
                values: cached,
                rows,
                cols,
            });
        }
        let mut vals = vec![FValue::Empty; len];
        let col_idx = self.wb.links[li].cache.col_index();
        for col in uc1..=uc2 {
            let dc = (col - uc1) as usize;
            for (r, v) in col_idx.col_slice(slot, col, ur1, ur2) {
                let idx = (*r - ur1) as usize * cols + dc;
                if idx < vals.len() {
                    vals[idx] = super::to_fvalue(v);
                }
            }
        }
        let arc = std::sync::Arc::new(vals);
        if let Some(shared) = self.shared {
            shared.put_ext_range(key, &arc);
        }
        if self.ext_range_cache.len() >= 256 {
            self.ext_range_cache.clear();
        }
        self.ext_range_cache.insert(key, arc.clone());
        Ok(Arg::Range {
            values: arc,
            rows,
            cols,
        })
    }

    /// Resolve or build a cached `SharedCondColumn` for an external-link single-column range
    /// keyed by `(Arc::as_ptr(&link.cache.0), slot, r1, col, r2, col)`.
    fn shared_ext_cond_col(
        &mut self,
        li: usize,
        slot: usize,
        r1: u32,
        col: u32,
        r2: u32,
    ) -> (super::ExtCondRangeKey, std::sync::Arc<super::lookup_cache::SharedCondColumn>) {
        let cache_ptr = std::sync::Arc::as_ptr(&self.wb.links[li].cache.0) as usize;
        let key: super::ExtCondRangeKey = (cache_ptr, slot, r1, col, r2, col);
        if let Some(sc) = self.ext_cond_col_cache.get(&key) {
            return (key, sc.clone());
        }
        if let Some(shared) = self.shared
            && let Some(sc) = shared.get_ext_cond_col(&key)
        {
            if self.ext_cond_col_cache.len() >= 128 {
                self.ext_cond_col_cache.clear();
            }
            self.ext_cond_col_cache.insert(key, sc.clone());
            return (key, sc);
        }
        let _sf = self.shared.map(|s| {
            s.cond_build_mu[super::SharedCalcCaches::shard_idx(&key)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(shared) = self.shared
            && let Some(sc) = shared.get_ext_cond_col(&key)
        {
            if self.ext_cond_col_cache.len() >= 128 {
                self.ext_cond_col_cache.clear();
            }
            self.ext_cond_col_cache.insert(key, sc.clone());
            return (key, sc);
        }
        let col_idx = self.wb.links[li].cache.col_index();
        let slice = col_idx.col_slice(slot, col, r1, r2);
        let built = match col_idx.derived.columns.get(&key) {
            Some(hit) => hit,
            None => {
                let built = std::sync::Arc::new(
                    super::lookup_cache::SharedCondColumn::build_from_ext_col(r1, r2, col, slice),
                );
                col_idx.derived.columns.put(key, built.len, &built);
                built
            }
        };
        if let Some(shared) = self.shared {
            shared.put_ext_cond_col(key, built.clone());
        }
        if self.ext_cond_col_cache.len() >= 128 {
            self.ext_cond_col_cache.clear();
        }
        self.ext_cond_col_cache.insert(key, built.clone());
        (key, built)
    }

    /// Indexed fast path for external-link `SUMIF` / `COUNTIF` on single-column ranges.
    pub(super) fn try_eval_ext_if(
        &mut self,
        id: FuncId,
        name: &str,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        let function = match id {
            FuncId::SumIf => 0u8,
            FuncId::CountIf => 1u8,
            _ => return None,
        };
        if (id == FuncId::CountIf && nodes.len() != 2)
            || (id == FuncId::SumIf && !(2..=3).contains(&nodes.len()))
        {
            return None;
        }
        let crit_val = self.eval_node(&nodes[1], si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }
        if matches!(crit_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let rr = self.resolve_range_node(&nodes[0], si)?;
        if !rr.is_ext() || rr.is_3d() {
            return None;
        }
        let cond_ref = self.resolve_ext_single_col_ref(&rr)?;
        let mut cond_ref = match cond_ref {
            Ok(v) => v,
            Err(e) => return Some(FValue::Error(e)),
        };
        let amt_ref = if id == FuncId::SumIf {
            if nodes.len() >= 3 {
                let sr = self.resolve_sumif_amount(nodes, si)?;
                if !sr.is_ext() || sr.is_3d() {
                    return None;
                }
                match self.resolve_ext_single_col_anchor(&sr, &mut cond_ref) {
                    Some(Ok(v)) => Some(v),
                    Some(Err(e)) => return Some(FValue::Error(e)),
                    None => return None,
                }
            } else {
                Some(cond_ref)
            }
        } else {
            None
        };
        let mut ext_refs = Vec::with_capacity(2);
        if let Some(a) = amt_ref {
            ext_refs.push(a);
        }
        ext_refs.push(cond_ref);
        let _ = name;
        self.eval_ext_single_col_ifs(function, id, ext_refs, vec![crit_val])
    }

    /// Indexed fast path for external-link `SUMIFS`/`COUNTIFS`/`AVERAGEIF`/`AVERAGEIFS`/`MINIFS`/`MAXIFS`.
    pub(super) fn try_eval_ext_criteria_lazy(
        &mut self,
        id: FuncId,
        _name: &str,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        let function = match id {
            FuncId::SumIfs => 0u8,
            FuncId::CountIfs => 1u8,
            FuncId::AverageIf => 2u8,
            FuncId::AverageIfs => 3u8,
            FuncId::MinIfs => 4u8,
            FuncId::MaxIfs => 5u8,
            _ => return None,
        };
        let valid_arity = match function {
            1 => nodes.len() >= 2 && nodes.len().is_multiple_of(2),
            2 => (2..=3).contains(&nodes.len()),
            _ => nodes.len() >= 3 && nodes.len() % 2 == 1,
        };
        if !valid_arity {
            return None;
        }
        let mut ext_refs: Vec<(usize, usize, i64, i64, i64, i64)> =
            Vec::with_capacity(nodes.len() / 2 + 1);
        let mut raw_criteria: Vec<FValue> = Vec::with_capacity(nodes.len() / 2);
        for (i, node) in nodes.iter().enumerate() {
            let is_crit = match function {
                1 => i % 2 == 1,
                2 => i == 1,
                _ => i > 0 && i.is_multiple_of(2),
            };
            if is_crit {
                let cv = self.eval_node(node, si);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if self.aborted {
                    return Some(FValue::Error(ErrKind::Value));
                }
                if matches!(cv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
                    return None;
                }
                raw_criteria.push(cv);
            } else {
                if super::is_3d_ref_node(node) {
                    return Some(FValue::Error(ErrKind::Value));
                }
                let rr = self.resolve_range_node(node, si)?;
                if !rr.is_ext() || rr.is_3d() {
                    return None;
                }
                let resolved = if id == FuncId::AverageIf && i == 2 {
                    match self.resolve_ext_single_col_anchor(&rr, &mut ext_refs[0])? {
                        Ok(v) => v,
                        Err(e) => return Some(FValue::Error(e)),
                    }
                } else {
                    match self.resolve_ext_single_col_ref(&rr)? {
                        Ok(v) => v,
                        Err(e) => return Some(FValue::Error(e)),
                    }
                };
                ext_refs.push(resolved);
            }
        }
        self.eval_ext_single_col_ifs(function, id, ext_refs, raw_criteria)
    }

    fn resolve_ext_single_col_ref(
        &self,
        rr: &super::ResolvedRange<'_>,
    ) -> Option<Result<(usize, usize, i64, i64, i64, i64), ErrKind>> {
        let book = rr.book.as_deref().unwrap_or("");
        let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
            return Some(Err(ErrKind::Ref));
        };
        if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
            return Some(Err(ErrKind::Ref));
        }
        let Some(slot) = crate::xlinks::sheet_slot(&self.wb.links[li], rr.sheet.as_deref()) else {
            return Some(Err(ErrKind::Ref));
        };
        let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
        if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 || r2 > 1_048_575 || c2 > 16_383 {
            return Some(Err(ErrKind::Ref));
        }
        if c1 != c2 {
            return None;
        }
        Some(Ok((li, slot, r1, c1, r2, c2)))
    }

    fn resolve_ext_single_col_anchor(
        &self,
        sr: &super::ResolvedRange<'_>,
        cond_ref: &mut (usize, usize, i64, i64, i64, i64),
    ) -> Option<Result<(usize, usize, i64, i64, i64, i64), ErrKind>> {
        let book = sr.book.as_deref().unwrap_or("");
        let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
            return Some(Err(ErrKind::Ref));
        };
        if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
            return Some(Err(ErrKind::Ref));
        }
        let Some(slot) = crate::xlinks::sheet_slot(&self.wb.links[li], sr.sheet.as_deref()) else {
            return Some(Err(ErrKind::Ref));
        };
        let (r1, c1) = (sr.r1(), sr.c1());
        if r1 < 0 || c1 < 0 || r1 > 1_048_575 || c1 > 16_383 {
            return Some(Err(ErrKind::Ref));
        }
        // Clip both criteria and amount ranges to the sheet edge, matching local `align_amount_anchor`.
        let height = (cond_ref.4 - cond_ref.2).min(1_048_575 - r1);
        cond_ref.4 = cond_ref.2 + height;
        let r2 = r1 + height;
        Some(Ok((li, slot, r1, c1, r2, c1)))
    }

    fn eval_ext_single_col_ifs(
        &mut self,
        function: u8,
        id: FuncId,
        mut ext_refs: Vec<(usize, usize, i64, i64, i64, i64)>,
        raw_criteria: Vec<FValue>,
    ) -> Option<FValue> {
        let first_rows = ext_refs.first().map(|r| r.4 - r.2 + 1)?;
        if ext_refs.iter().any(|r| r.4 - r.2 + 1 != first_rows) {
            return Some(FValue::Error(ErrKind::Value));
        }
        let scalar_criteria: Vec<FValue> = raw_criteria.into_iter().map(|v| v.scalar()).collect();
        if scalar_criteria
            .iter()
            .any(|v| functions::check_legacy_key(v).is_err())
        {
            return Some(FValue::Error(ErrKind::Value));
        }
        let crits: Vec<CondCrit> = scalar_criteria.iter().map(CondCrit::from_fvalue).collect();

        // Trim whole-column / oversized external ranges using O(1) ExtColIndex bounds.
        let mut skipped: u64 = 0;
        if first_rows > 200_000 {
            let mut used_rows = 1i64;
            for &(li, slot, r1, _, _, _) in &ext_refs {
                let (bottom, _) = self.ext_sheet_bounds(li, slot);
                used_rows = used_rows.max((i64::from(bottom) - r1 + 1).min(first_rows));
            }
            if used_rows < first_rows {
                skipped = (first_rows - used_rows) as u64;
                for r in &mut ext_refs {
                    r.4 = r.2 + used_rows - 1;
                }
            }
        }
        // Further tighten to the shortest non-empty-matching condition column's max occupied row.
        let cur_span = ext_refs[0].4 - ext_refs[0].2;
        if cur_span >= 511 {
            let cond_slice: &[(usize, usize, i64, i64, i64, i64)] = match function {
                1 => &ext_refs,
                2 => ext_refs.get(..1).unwrap_or(&[]),
                _ => ext_refs.get(1..).unwrap_or(&[]),
            };
            if cond_slice.len() == crits.len() {
                let mut min_cap_off: Option<i64> = None;
                for (&(li, slot, r1, c1, r2, _), crit) in cond_slice.iter().zip(crits.iter()) {
                    if !crit.matches_empty() {
                        let cm = self.wb.links[li]
                            .cache
                            .col_index()
                            .col_max_row(slot, c1 as u32)
                            .unwrap_or(0);
                        let cap_end = super::aligned_col_end_row(r1, cm, r2);
                        let cap_off = cap_end - r1;
                        min_cap_off = Some(match min_cap_off {
                            Some(prev) => prev.min(cap_off),
                            None => cap_off,
                        });
                    }
                }
                if let Some(cap_off) = min_cap_off
                    && cap_off >= 255
                    && cap_off < cur_span
                {
                    for r in &mut ext_refs {
                        r.4 = r.2 + cap_off;
                    }
                }
            }
        }

        let count_blanks = skipped > 0
            && matches!(id, FuncId::CountIf | FuncId::CountIfs)
            && crits.iter().all(CondCrit::matches_empty);
        let with_blank_tail = |value: FValue| match value {
            FValue::Number(n) if count_blanks => FValue::number(n + skipped as f64),
            value => value,
        };

        // Build cache keys and resolve `SharedCondColumn`s ONCE per unique external column.
        let mut ext_keys: Vec<super::ExtCondRangeKey> = Vec::with_capacity(ext_refs.len());
        let mut cond_cols_all: Vec<std::sync::Arc<super::lookup_cache::SharedCondColumn>> =
            Vec::with_capacity(ext_refs.len());
        for &(li, slot, r1, c1, r2, _) in &ext_refs {
            let (ek, sc) = self.shared_ext_cond_col(li, slot, r1 as u32, c1 as u32, r2 as u32);
            ext_keys.push(ek);
            cond_cols_all.push(sc);
        }

        let crit_strs: Vec<String> = scalar_criteria.iter().map(super::crit_cache_key).collect();
        let cache_key = (function, ext_keys.clone(), crit_strs);
        if let Some(v) = self.ext_criteria_cache.get(&cache_key) {
            self.agg_hits += 1;
            return Some(with_blank_tail(v.clone()));
        }
        if let Some(shared) = self.shared
            && let Some(v) = shared.get_ext_criteria(&cache_key)
        {
            if self.ext_criteria_cache.len() >= 16_384 {
                self.ext_criteria_cache.clear();
            }
            self.ext_criteria_cache.insert(cache_key, v.clone());
            self.agg_hits += 1;
            return Some(with_blank_tail(v));
        }

        let (amt_idx, cond_indices): (Option<usize>, &[usize]) = match function {
            1 => (None, &[]),
            2 => (Some(if ext_refs.len() > 1 { 1 } else { 0 }), &[]),
            _ => (Some(0), &[]),
        };
        let _ = cond_indices;
        let cond_start = match function {
            1 => 0usize,
            2 => 0usize,
            _ => 1usize,
        };
        let cond_end = match function {
            2 => 1usize,
            _ => ext_refs.len(),
        };
        let cond_keys = &ext_keys[cond_start..cond_end];
        let cond_scs = &cond_cols_all[cond_start..cond_end];
        let amt_key = amt_idx.map(|i| ext_keys[i]);
        let amt_sc = amt_idx.map(|i| &cond_cols_all[i]);
        let n_rows = cond_scs.first().map_or(0, |c| c.len);
        // Keys name their snapshot by address, which is only meaningful inside that snapshot.
        let one_book = ext_keys.iter().all(|k| k.0 == ext_keys[0].0);
        let columns = one_book.then(|| self.wb.links[ext_refs[0].0].cache.col_index());
        let derived = columns.as_ref().map(|c| &c.derived);

        let mut ans: Option<FValue> = None;

        // 1. OrderedCriteria: single numeric inequality OR multiple numeric inequalities on the SAME column!
        if !cond_keys.is_empty()
            && cond_keys.iter().all(|k| *k == cond_keys[0])
            && crits.iter().all(|c| c.numeric_bounds().is_some())
            && amt_sc.is_none_or(|v| !v.has_error && !v.has_non_finite)
        {
            let need_mm = matches!(function, 4 | 5);
            let build_ordered = || {
                let key = (amt_key, cond_keys[0], need_mm);
                ExtMemo::get_or_build(derived.map(|d| &d.ordered), key, n_rows, || {
                    conditional_index::BuiltOrdered::build_from_cond(
                        &cond_scs[0],
                        amt_sc.map(std::sync::Arc::as_ref),
                        need_mm,
                    )
                })
            };
            let ordered = if let Some(s) = self.shared {
                if let Some(hit) = s.get_ext_ordered(amt_key, cond_keys[0], need_mm) {
                    Some(hit)
                } else {
                    let _sf = s.ordered_cond_mu
                        [super::SharedCalcCaches::shard_idx(&(amt_key, cond_keys[0], need_mm))]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                    if let Some(hit) = s.get_ext_ordered(amt_key, cond_keys[0], need_mm) {
                        Some(hit)
                    } else {
                        let built = build_ordered();
                        if let Some(ref b) = built {
                            s.put_ext_ordered(amt_key, cond_keys[0], need_mm, b.clone());
                        }
                        built
                    }
                }
            } else {
                build_ordered()
            };
            if let Some(ord) = ordered
                && ord.supports(function)
            {
                if crits.len() == 1
                    && let Some((op, num)) = crits[0].numeric_bounds()
                {
                    ans = ord.query(function, op, num);
                } else if let Some(bounds) = conditional_index::fold_numeric_bounds(&crits) {
                    ans = ord.query_interval(function, bounds);
                }
            }
        }

        // 1b. Grouped-Ordered index for external `(1+ exact equality cols, 1 ordered numeric/date col)`!
        if ans.is_none()
            && cond_keys.len() >= 2
            && amt_sc.is_none_or(|v| !v.has_error && !v.has_non_finite)
        {
            let mut exact_eks: Vec<super::ExtCondRangeKey> = Vec::new();
            let mut exact_scs: Vec<std::sync::Arc<super::lookup_cache::SharedCondColumn>> =
                Vec::new();
            let mut exact_num: Vec<bool> = Vec::new();
            let mut exact_crits: Vec<CondCrit> = Vec::new();
            let mut ord_pair: Option<(super::ExtCondRangeKey, usize)> = None;
            let mut ord_crits: Vec<CondCrit> = Vec::new();
            let mut go_ok = true;
            for (ci, (&ek, cc)) in cond_keys.iter().zip(crits.iter()).enumerate() {
                if cc.numeric_bounds().is_some() {
                    if let Some((prev_ek, _)) = ord_pair {
                        if prev_ek != ek {
                            go_ok = false;
                            break;
                        }
                    } else {
                        ord_pair = Some((ek, ci));
                    }
                    ord_crits.push(cc.clone());
                } else {
                    match &cc.kind {
                        CondCritKind::Number { op: "=", val } if val.is_finite() => {
                            exact_eks.push(ek);
                            exact_scs.push(cond_scs[ci].clone());
                            exact_num.push(true);
                            exact_crits.push(cc.clone());
                        }
                        CondCritKind::Text {
                            op: "=",
                            lower,
                            wild: false,
                        } if !lower.is_empty() => {
                            exact_eks.push(ek);
                            exact_scs.push(cond_scs[ci].clone());
                            exact_num.push(false);
                            exact_crits.push(cc.clone());
                        }
                        _ => {
                            go_ok = false;
                            break;
                        }
                    }
                }
            }
            if go_ok
                && !exact_eks.is_empty()
                && let Some((oek, oci)) = ord_pair
                && !exact_eks.contains(&oek)
                && let Some(interval) = conditional_index::fold_numeric_bounds(&ord_crits)
            {
                let go_key = (amt_key, exact_eks.clone(), exact_num.clone(), oek);
                let build_grouped_ordered = || {
                    let memo = derived.map(|d| &d.grouped_ordered);
                    ExtMemo::get_or_build(memo, go_key.clone(), n_rows, || {
                        conditional_index::BuiltGroupedOrdered::build_from_cond_cols(
                            &exact_scs,
                            &exact_num,
                            &cond_scs[oci],
                            amt_sc.map(std::sync::Arc::as_ref),
                            262_144,
                            self.cancel,
                            self.deadline,
                        )
                    })
                };
                let built = if let Some(s) = self.shared {
                    if let Some(hit) = s.get_ext_grouped_ordered(&go_key) {
                        Some(hit)
                    } else {
                        let _sf = s.grouped_build_mu[super::SharedCalcCaches::shard_idx(&go_key)]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(hit) = s.get_ext_grouped_ordered(&go_key) {
                            Some(hit)
                        } else {
                            let b = build_grouped_ordered();
                            if let Some(ref arc) = b {
                                s.put_ext_grouped_ordered(go_key.clone(), arc.clone());
                            }
                            b
                        }
                    }
                } else {
                    build_grouped_ordered()
                };
                if let Some(go) = built {
                    ans = go.query(function, &exact_crits, interval);
                }
            }
        }

        // 2. BuiltGroups: exact equality across 1+ external columns in O(N + M)!
        if ans.is_none()
            && n_rows >= 32
            && amt_sc.is_none_or(|v| !v.has_error && !v.has_non_finite)
        {
            let mut numeric = Vec::with_capacity(crits.len());
            let mut ok = true;
            for (ci, cc) in crits.iter().enumerate() {
                match &cc.kind {
                    CondCritKind::Number { op: "=", val } if val.is_finite() => {
                        if cond_scs[ci].has_non_num && cond_scs[ci].has_non_coerced_text {
                            ok = false;
                            break;
                        }
                        numeric.push(true);
                    }
                    CondCritKind::Text {
                        op: "=",
                        lower,
                        wild: false,
                    } if !lower.is_empty() => {
                        numeric.push(false);
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                let build_grouped = || {
                    let key = (amt_key, cond_keys.to_vec(), numeric.clone());
                    ExtMemo::get_or_build(derived.map(|d| &d.grouped), key, n_rows, || {
                        functions::BuiltGroups::build_from_cond_cols(
                            cond_scs,
                            amt_sc.map(std::sync::Arc::as_ref),
                            &numeric,
                            262_144,
                            self.cancel,
                            self.deadline,
                        )
                    })
                };
                let built = if let Some(s) = self.shared {
                    if let Some(hit) = s.get_ext_grouped(amt_key, cond_keys, &numeric) {
                        Some(hit)
                    } else {
                        let _sf = s.grouped_build_mu
                            [super::SharedCalcCaches::shard_idx(&(amt_key, cond_keys))]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                        if let Some(hit) = s.get_ext_grouped(amt_key, cond_keys, &numeric) {
                            Some(hit)
                        } else {
                            let g = build_grouped();
                            if let Some(ref b) = g {
                                s.put_ext_grouped(
                                    amt_key,
                                    cond_keys.to_vec(),
                                    numeric.clone(),
                                    b.clone(),
                                );
                            }
                            g
                        }
                    }
                } else {
                    build_grouped()
                };
                if let Some(g) = built {
                    ans = g.answer_typed(function, &crits);
                }
            }
        }

        // 3. Direct SharedCondColumn bitmask evaluation (handles wildcards, mixed predicates, errors, etc.
        //    without ever rescanning the row-major BTreeMap or materializing full Vec<FValue>!).
        let out = match ans {
            Some(v) => v,
            None => {
                if amt_sc.is_some_and(|v| v.has_error) {
                    // Preserve exact first-matching-row error propagation order.
                    let words = n_rows.div_ceil(64);
                    let mut masks: Vec<std::sync::Arc<[u64]>> = Vec::with_capacity(cond_scs.len());
                    for (sc, crit) in cond_scs.iter().zip(&crits) {
                        let mut bits = vec![0u64; words];
                        let mut ci = conditional_index::ColumnIndex::from_shared(
                            (usize::MAX, sc.r1 as i64, sc.col as i64, sc.r2 as i64, sc.col as i64),
                            sc.clone(),
                        );
                        if !ci.try_mark_typed_public(crit, &mut bits) {
                            for row in 0..sc.len {
                                let fv = sc.cond_fvalue_at(row);
                                if crit.matches(&fv) {
                                    bits[row >> 6] |= 1u64 << (row & 63);
                                }
                            }
                        }
                        masks.push(bits.into());
                    }
                    let vsc = amt_sc.unwrap();
                    let mut hits = 0usize;
                    let mut total = 0.0f64;
                    let mut best: Option<f64> = None;
                    let mut err_hit: Option<ErrKind> = None;
                    'w: for wi in 0..words {
                        let mut m = masks[0][wi];
                        for other in &masks[1..] {
                            m &= other[wi];
                        }
                        let base = wi * 64;
                        if base + 64 > n_rows {
                            let rem = n_rows - base;
                            m &= (1u64 << rem) - 1;
                        }
                        while m != 0 {
                            let tz = m.trailing_zeros() as usize;
                            m &= m - 1;
                            let row = base + tz;
                            match vsc.cond_fvalue_at(row) {
                                FValue::Error(e) => {
                                    err_hit = Some(e);
                                    break 'w;
                                }
                                FValue::Number(n) => {
                                    hits += 1;
                                    match function {
                                        4 => best = Some(best.map_or(n, |b| b.min(n))),
                                        5 => best = Some(best.map_or(n, |b| b.max(n))),
                                        _ => total += n,
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(e) = err_hit {
                        FValue::Error(e)
                    } else {
                        conditional_index::MatchIndexes::finish_aggregate(
                            function, hits, total, best,
                        )
                    }
                } else {
                    let words = n_rows.div_ceil(64);
                    let mut masks: Vec<std::sync::Arc<[u64]>> = Vec::with_capacity(cond_scs.len());
                    for (sc, crit) in cond_scs.iter().zip(&crits) {
                        let mut bits = vec![0u64; words];
                        let mut ci = conditional_index::ColumnIndex::from_shared(
                            (usize::MAX, sc.r1 as i64, sc.col as i64, sc.r2 as i64, sc.col as i64),
                            sc.clone(),
                        );
                        if !ci.try_mark_typed_public(crit, &mut bits) {
                            for row in 0..sc.len {
                                let fv = sc.cond_fvalue_at(row);
                                if crit.matches(&fv) {
                                    bits[row >> 6] |= 1u64 << (row & 63);
                                }
                            }
                        }
                        masks.push(bits.into());
                    }
                    if function == 1 {
                        conditional_index::MatchIndexes::eval_masks_count(n_rows, &masks)
                    } else {
                        conditional_index::MatchIndexes::eval_masks_from_cond_pub(
                            function,
                            n_rows,
                            &masks,
                            amt_sc.unwrap(),
                        )
                    }
                }
            }
        };

        if self.requested.is_none() && !self.aborted {
            if let Some(s) = self.shared {
                s.put_ext_criteria(cache_key.clone(), out.clone());
            }
            if self.ext_criteria_cache.len() >= 16_384 {
                self.ext_criteria_cache.clear();
            }
            self.ext_criteria_cache.insert(cache_key, out.clone());
            self.agg_miss += 1;
        }
        Some(with_blank_tail(out))
    }

    /// Computed arrays already know their dimensions. Compare them to declared
    /// reference rectangles before reading any potentially large reference.
    /// Also returns the count of trimmed blank tail cells so `COUNTIFS` preserves blank totals.
    pub(super) fn mixed_ifs_args(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Result<(Vec<Arg>, u64), ErrKind> {
        enum MixedIfsRef {
            Local(RangeKey),
            Ext {
                li: usize,
                slot: usize,
                r1: i64,
                c1: i64,
                r2: i64,
                c2: i64,
            },
        }
        let mut args = Vec::with_capacity(nodes.len());
        let mut references: Vec<(usize, MixedIfsRef)> = Vec::new();
        let mut range_arg_count = 0usize;
        let mut shape = None;
        let mut mismatch = false;
        for (i, node) in nodes.iter().enumerate() {
            let is_range = if id == FuncId::CountIfs {
                i.is_multiple_of(2)
            } else {
                i == 0 || i % 2 == 1
            };
            if is_range {
                range_arg_count += 1;
            }
            let dims = if is_range && let Some(key) = self.ifs_range_key(node, si) {
                references.push((i, MixedIfsRef::Local(key)));
                args.push(Arg::Val(FValue::Empty));
                ((key.3 - key.1 + 1) as usize, (key.4 - key.2 + 1) as usize)
            } else if is_range
                && let Some(rr) = self.resolve_range_node(node, si)
                && rr.is_ext()
                && !rr.is_3d()
            {
                let book = rr.book.as_deref().unwrap_or("");
                let li = crate::xlinks::resolve_book(self.wb, book).ok_or(ErrKind::Ref)?;
                if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
                    return Err(ErrKind::Ref);
                }
                let slot = crate::xlinks::sheet_slot(&self.wb.links[li], rr.sheet.as_deref())
                    .ok_or(ErrKind::Ref)?;
                let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 || r2 > 1_048_575 || c2 > 16_383 {
                    return Err(ErrKind::Ref);
                }
                references.push((i, MixedIfsRef::Ext { li, slot, r1, c1, r2, c2 }));
                args.push(Arg::Val(FValue::Empty));
                ((r2 - r1 + 1) as usize, (c2 - c1 + 1) as usize)
            } else {
                let value = self.eval_node(node, si);
                if is_range && let FValue::Error(error) = value {
                    return Err(error);
                }
                let arg = Arg::Val(value);
                let dims = functions::range_dims(&arg);
                args.push(arg);
                dims
            };
            if self.requested.is_some() {
                return Err(ErrKind::Ref);
            }
            if self.aborted {
                return Err(ErrKind::Value);
            }
            if is_range && shape.replace(dims).is_some_and(|prior| prior != dims) {
                mismatch = true;
            }
        }
        if mismatch {
            return Err(ErrKind::Value);
        }
        // Align large / whole-column / whole-row local + external reference ranges to one
        // shared used-bounds footprint so mixed whole-column IFS formulas never OOM or mismatch.
        let mut skipped = 0u64;
        if !references.is_empty()
            && references.len() == range_arg_count
            && let Some((rows, cols)) = shape
            && (rows as u64 * cols as u64 > 200_000 || cols == 16_384)
        {
            let (mut used_rows, mut used_cols) = (1i64, 1i64);
            for (_, rref) in &references {
                let (r1, c1, bottom, right) = match *rref {
                    MixedIfsRef::Local((sheet, r1, c1, _, _)) => {
                        let (b, r) = self.sheet_bounds(sheet);
                        (r1, c1, b, r)
                    }
                    MixedIfsRef::Ext { li, slot, r1, c1, .. } => {
                        let (b, r) = self.ext_sheet_bounds(li, slot);
                        (r1, c1, b, r)
                    }
                };
                used_rows = used_rows.max((i64::from(bottom) - r1 + 1).min(rows as i64));
                used_cols = used_cols.max((i64::from(right) - c1 + 1).min(cols as i64));
            }
            skipped = (rows as u64 * cols as u64)
                .saturating_sub(used_rows as u64 * used_cols as u64);
            for (_, rref) in &mut references {
                match rref {
                    MixedIfsRef::Local((_, r1, c1, r2, c2)) => {
                        *r2 = *r1 + used_rows - 1;
                        *c2 = *c1 + used_cols - 1;
                    }
                    MixedIfsRef::Ext { r1, c1, r2, c2, .. } => {
                        *r2 = *r1 + used_rows - 1;
                        *c2 = *c1 + used_cols - 1;
                    }
                }
            }
        }
        for (i, rref) in references {
            args[i] = match rref {
                MixedIfsRef::Local(key) => self.criteria_range_arg(key)?,
                MixedIfsRef::Ext { li, slot, r1, c1, r2, c2 } => {
                    self.ext_criteria_range_arg(li, slot, r1, c1, r2, c2)?
                }
            };
        }
        Ok((args, skipped))
    }
}

#[cfg(test)]
mod tests {
    use crate::formula;
    use crate::model::{Cell, Workbook, Value};

    #[test]
    fn column_mask_sumifs_one_and_two_criteria_match_scalar_rows() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Populate 400 rows across cols A (dept), B (code, including numeric strings & blanks), C (amount)
        for r in 0u32..400 {
            let dept = format!("DEPT-{:02}", r % 40);
            sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
            let code_val = match r % 5 {
                0 => Value::Number((r % 20) as f64),
                1 => Value::Text(format!("{}", r % 20).into()),
                2 => Value::Text(String::new().into()),
                3 => Value::Empty,
                _ => Value::Text(format!("K{}", r % 10).into()),
            };
            sh.set(r, 1, Cell { value: code_val, formula: None });
            sh.set(r, 2, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        // Build 32 criteria in D1:D32 (exact dept + wildcard + blank) and E1:E32 (mixed numeric/text/blank)
        for i in 0u32..32 {
            let d_val = if i == 30 {
                Value::Text("DEPT-0*".into())
            } else if i == 31 {
                Value::Text("".into())
            } else {
                Value::Text(format!("DEPT-{:02}", i).into())
            };
            sh.set(i, 3, Cell { value: d_val, formula: None });
            let e_val = match i % 4 {
                0 => Value::Number((i % 20) as f64),
                1 => Value::Text(format!("{}", i % 20).into()),
                2 => Value::Text("".into()),
                _ => Value::Text(format!("K{}", i % 10).into()),
            };
            sh.set(i, 4, Cell { value: e_val, formula: None });
        }
        // One column per range uses the ordinary mask path even with 32 criteria.
        sh.set(0, 6, Cell { value: Value::Empty, formula: Some("=SUMIFS(C:C,A:A,D1:D32)".into()) });
        sh.set(0, 7, Cell { value: Value::Empty, formula: Some("=SUMIFS(C:C,A:A,D1:D32,B:B,E1:E32)".into()) });
        // Reference scalar formulas row-by-row in cols I & J
        for i in 0u32..32 {
            let row1 = i + 1;
            sh.set(
                i,
                8,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=SUMIFS(C1:C400,A1:A400,D{row1})").into()),
                },
            );
            sh.set(
                i,
                9,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=SUMIFS(C1:C400,A1:A400,D{row1},B1:B400,E{row1})").into()),
                },
            );
        }
        super::IFS_BUCKET_PROBE.set((0, 0, 0));
        formula::recalc_all(&mut wb);
        assert_eq!(super::IFS_BUCKET_PROBE.get(), (0, 0, 0));
        for i in 0u32..32 {
            let got1 = wb.sheets[0].get(i, 6).map(|c| c.value.clone());
            let exp1 = wb.sheets[0].get(i, 8).map(|c| c.value.clone());
            assert_eq!(got1, exp1, "one-criterion mask SUMIFS mismatch at row {i}");
            let got2 = wb.sheets[0].get(i, 7).map(|c| c.value.clone());
            let exp2 = wb.sheets[0].get(i, 9).map(|c| c.value.clone());
            assert_eq!(got2, exp2, "two-criterion mask SUMIFS mismatch at row {i}");
        }
    }

    #[test]
    fn linked_criteria_indexes_survive_recalculation_until_the_linked_values_change() {
        use crate::model::{Cell, Value, Workbook};
        use crate::xlinks::{ExternalBook, ExternalCache};
        let rows = 600u32;
        let source = |bump: f64| {
            let mut cache = std::collections::BTreeMap::new();
            for r in 1..=rows {
                cache.insert((0, r, 0), Value::Text(format!("ID{}", r % 40).into()));
                cache.insert((0, r, 1), Value::Number(f64::from(r % 9)));
                cache.insert((0, r, 2), Value::Number(f64::from(r % 100) + bump));
            }
            ExternalCache::from_map(cache)
        };
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "src.xlsx".into(),
            sheets: vec!["Data".into()],
            cache: source(0.0),
            ..Default::default()
        });
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(3.0), formula: None });
        for i in 1..=20u32 {
            let id = Value::Text(format!("ID{i}").into());
            wb.sheet_mut(0).set(i, 0, Cell { value: id, formula: None });
            let args = format!("[1]Data!$A$2:$A$601,A{},[1]Data!$B$2:$B$601,", i + 1);
            let sum = format!("=SUMIFS([1]Data!$C$2:$C$601,{args}$B$1)");
            let count = format!("=COUNTIFS({args}\">=\"&$B$1)");
            wb.sheet_mut(0).set(i, 3, Cell { value: Value::Empty, formula: Some(sum.into()) });
            wb.sheet_mut(0).set(i, 4, Cell { value: Value::Empty, formula: Some(count.into()) });
        }
        let verify = |wb: &Workbook, level: f64, bump: f64| {
            for i in 1..=20u32 {
                let mine = (1..=rows).filter(|r| r % 40 == i).map(|r| (f64::from(r % 9), f64::from(r % 100) + bump));
                let sum: f64 = mine.clone().filter(|(b, _)| *b == level).map(|(_, c)| c).sum();
                let count = mine.filter(|(b, _)| *b >= level).count() as f64;
                assert_eq!(wb.sheet(0).value(i, 3), Value::Number(sum), "sum {i}");
                assert_eq!(wb.sheet(0).value(i, 4), Value::Number(count), "count {i}");
            }
        };
        let kept = |wb: &Workbook| {
            let index = wb.links[0].cache.col_index();
            let grouped = index.derived.grouped.0.lock().unwrap();
            let ordered = index.derived.grouped_ordered.0.lock().unwrap();
            assert!(!grouped.is_empty() && !ordered.is_empty());
            (std::sync::Arc::as_ptr(&grouped[0].2), std::sync::Arc::as_ptr(&ordered[0].2))
        };
        crate::formula::recalc_all(&mut wb);
        verify(&wb, 3.0, 0.0);
        let first = kept(&wb);
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(5.0), formula: None });
        crate::formula::recalc_all(&mut wb);
        verify(&wb, 5.0, 0.0);
        assert_eq!(kept(&wb), first, "the same linked values must not be indexed again");
        wb.links[0].cache = source(1.0);
        crate::formula::recalc_all(&mut wb);
        verify(&wb, 5.0, 1.0);
    }

    #[test]
    fn linked_index_memory_is_bounded() {
        let memo: super::ExtMemo<usize, usize> = super::ExtMemo::default();
        for k in 0..100 {
            memo.put(k, 1_000_000, &std::sync::Arc::new(k));
        }
        assert_eq!(memo.0.lock().unwrap().len(), 4);
        assert!(memo.get(&99).is_some() && memo.get(&0).is_none());
        memo.put(200, super::ExtMemo::<usize, usize>::MAX_ROWS + 1, &std::sync::Arc::new(1));
        assert!(memo.get(&200).is_none());
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static SUMIF_WILDCARD_ROUTE: std::cell::Cell<(usize,usize)> = const {
        std::cell::Cell::new((0,0))
    };
    static IFS_BUCKET_PROBE: std::cell::Cell<(usize, usize, usize)> = const {
        std::cell::Cell::new((0, 0, 0))
    };
}

#[cfg(test)]
#[test]
fn sparse_ifs_two_column_boundary_and_residuals() {
    use crate::{Cell, Value, Workbook};
    let make = |n: u32, count: u32, scalar: bool| {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        let text = |s: &str| Value::Text(s.to_owned().into());
        for (r, c, key, amount, status) in [
            (0, 0, text("Dept-A"), 1., "ok"), (0, 1, text("Dept-B"), 2., "ok"),
            (1, 0, Value::Number(7.), 4., "ok"), (1, 1, text("7"), 8., "ok"),
            (2, 0, text(""), 16., "ok"), (2, 1, Value::Empty, 32., "ok"),
            (3, 0, text("Dept-A"), 64., "skip"),
            (n-1, 0, text("Dept-A"), 128., "ok"), (n-1, 1, text("tail"), 256., "ok"),
        ] {
            sh.set(r, c, Cell { value: key, formula: None });
            sh.set(r, c+2, Cell { value: Value::Number(amount), formula: None });
            sh.set(r, c+4, Cell { value: text(status), formula: None });
        }
        for r in 0..count {
            let key = match r {
                0 => text("Dept-A"), 1 => text("Dept-*"),
                2 => text("7"), 3 => Value::Number(7.), 4 => text(""),
                5 => text("tail"), _ => text(&format!("absent-{r}")),
            };
            sh.set(r, 6, Cell { value: key, formula: None });
            if scalar || r == 0 {
                let criteria = if scalar { format!("G{}", r+1) } else { format!("G1:G{count}") };
                let expr = format!("=SUMIFS(C1:D{n},A1:B{n},{criteria},E1:F{n},\"ok\")");
                sh.set(r, 7, Cell { value: Value::Empty, formula: Some(expr.into()) });
            }
        }
        IFS_BUCKET_PROBE.with(|probe| probe.set((0, 0, 0)));
        crate::formula::recalc_all_force(&mut wb);
        let route = IFS_BUCKET_PROBE.with(|probe| probe.get());
        let results: Vec<_> = (0..count).map(|r| wb.sheet(0).value(r, 7)).collect();
        (route, results)
    };
    for count in [15,16] {
        let (_, scalar) = make(5, count, true);
        assert_eq!(scalar[0], Value::Number(129.));
        assert_eq!(scalar[1], Value::Number(131.));
        assert_eq!(scalar[5], Value::Number(256.));
        for n in [100_000, 100_001] {
            let ((scans, buckets, residuals), values) = make(n, count, false);
            assert_eq!(values, scalar, "rows={n} tuples={count}");
            assert_eq!(scans > 0, n == 100_001);
            assert_eq!(buckets > 0, n == 100_001 && count == 16);
            if buckets > 0 {
                assert!(residuals > 0, "wildcard tuple must take residual evaluation");
            }
        }
    }
}

#[cfg(test)]
#[test]
fn wildcard_sumif_uses_dictionary_only_when_order_is_safe() {
    use crate::{Cell, Value, Workbook};

    for (len, large, expected, route) in [
        (3_u32, true, 0.0, (0, 0)),
        (300, false, 1.0, (1, 0)),
        (300, true, 0.0, (1, 1)),
    ] {
        let mut wb = Workbook::new_blank();
        let sheet = wb.sheet_mut(0);
        let magnitude = if large { 1e16 } else { 10.0 };
        for (row, (key, number)) in [("a1", magnitude), ("c1", 1.), ("b1", -magnitude)].into_iter().enumerate() {
            sheet.set(row as u32, 0, Cell { value: Value::Text(key.into()), formula: None });
            sheet.set(row as u32, 1, Cell { value: Value::Number(number), formula: None });
        }
        for row in 3..len {
            sheet.set(row, 0, Cell { value: Value::Text("zzz".into()), formula: None });
            sheet.set(row, 1, Cell { value: Value::Number(0.), formula: None });
        }
        sheet.set(0, 3, Cell {
            value: Value::Empty,
            formula: Some(format!(r#"=SUMIF(A1:A{len},"??",B1:B{len})"#).into()),
        });
        SUMIF_WILDCARD_ROUTE.set((0, 0));
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(expected));
        assert_eq!(SUMIF_WILDCARD_ROUTE.get(), route, "rows={len} large={large}");
    }
}
