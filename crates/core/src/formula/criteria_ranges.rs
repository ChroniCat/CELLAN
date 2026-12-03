//! Declared geometry, aligned reads, and sparse scans for multi-criteria aggregates.

use super::{
    Arg, Calc, CriteriaKey, ErrKind, FValue, FuncId, MAX_ARRAY_CELLS, Node, RangeKey,
    checked_array_len,
    conditional_index::{self, CondCrit, CondCritKind},
    functions,
    fxhash::FxHashMap,
    value::Array,
};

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
        fn exact_text_key(s: &str, all_ascii_alnum: bool) -> Vec<u8> {
            if all_ascii_alnum && s.bytes().all(|b| b.is_ascii_alphanumeric()) {
                s.bytes().map(|b| b.to_ascii_lowercase()).collect()
            } else {
                crate::collate::formula_text_key(s, false)
            }
        }

        // Partition criteria tuples into exact-equality hash buckets + residual non-exact slice
        // to eliminate O(OccupiedRows * CriteriaCount) quadratic scans on large array-lifted criteria.
        let n_conds = conditions.len();
        let use_hash_buckets = crit_tuples.len() >= 16;
        let mut all_text_crits_ascii_alnum = true;
        if use_hash_buckets {
            'scan_ascii: for cs in crit_tuples.iter().flatten() {
                for c in cs {
                    if let CondCritKind::Text {
                        op: "=",
                        lower,
                        wild: false,
                    } = &c.kind
                        && !lower.bytes().all(|b| b.is_ascii_alphanumeric())
                    {
                        all_text_crits_ascii_alnum = false;
                        break 'scan_ascii;
                    }
                }
            }
        }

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
                                .entry(ExactCritKey::Error(*err))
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
                                .entry(ExactCritKey::Text(exact_text_key(
                                    lower,
                                    all_text_crits_ascii_alnum,
                                )))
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
                                tuple_key.push(ExactCritKey::Error(*err));
                            }
                            CondCritKind::Text {
                                op: "=",
                                lower,
                                wild: false,
                            } => {
                                tuple_key.push(ExactCritKey::Text(exact_text_key(
                                    lower,
                                    all_text_crits_ascii_alnum,
                                )));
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
                            if let Some(ks) = single_buckets.get(&ExactCritKey::Error(*e)) {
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
                                    let computed =
                                        exact_text_key(s, all_text_crits_ascii_alnum);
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
                            FValue::Error(e) => (Some(ExactCritKey::Error(*e)), None),
                            FValue::Text(s) => {
                                let k1 = if col_has_text_crit[j] {
                                    let tk = if let Some(cached) = text_key_memo.get(s) {
                                        cached.clone()
                                    } else {
                                        let computed =
                                            exact_text_key(s, all_text_crits_ascii_alnum);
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
        &self,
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
        let mut vals = vec![FValue::Empty; len];
        let link = &self.wb.links[li];
        let (ur1, uc1, ur2, uc2) = (r1 as u32, c1 as u32, r2 as u32, c2 as u32);
        for (&(_, r, c), v) in link.cache.range((slot, ur1, uc1)..=(slot, ur2, uc2)) {
            if c >= uc1 && c <= uc2 {
                let idx = (r - ur1) as usize * cols + (c - uc1) as usize;
                if idx < vals.len() {
                    vals[idx] = super::to_fvalue(v);
                }
            }
        }
        Ok(Arg::Range {
            values: std::sync::Arc::new(vals),
            rows,
            cols,
        })
    }

    /// Computed arrays already know their dimensions. Compare them to declared
    /// reference rectangles before reading any potentially large reference.
    pub(super) fn mixed_ifs_args(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Result<Vec<Arg>, ErrKind> {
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
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use crate::formula;
    use crate::model::{Cell, Workbook, Value};

    #[test]
    fn sparse_ifs_many_hash_bucketing_matches_single_and_multi_column_semantics() {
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
        // Full-column sparse SUMIFS array formulas (triggers scan_sparse_ifs_many_typed with >= 16 criteria!)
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
        formula::recalc_all(&mut wb);
        for i in 0u32..32 {
            let got1 = wb.sheets[0].get(i, 6).map(|c| c.value.clone());
            let exp1 = wb.sheets[0].get(i, 8).map(|c| c.value.clone());
            assert_eq!(got1, exp1, "1-col sparse SUMIFS mismatch at row {i}");
            let got2 = wb.sheets[0].get(i, 7).map(|c| c.value.clone());
            let exp2 = wb.sheets[0].get(i, 9).map(|c| c.value.clone());
            assert_eq!(got2, exp2, "2-col sparse SUMIFS mismatch at row {i}");
        }
    }
}
