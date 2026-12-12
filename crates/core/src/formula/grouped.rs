use super::*;
use crate::pivot_engine::PivotRowKind;

/// Per-recalc cached summary of a pivot source column's numeric (general vs calendar-date)
/// and exact text values, avoiding O(source_rows) rescans on every `GETPIVOTDATA` call.
pub(super) struct PivotSrcColScan {
    /// `canonical_f64_bits -> bitflags`: bit 0 = has_general, bit 1 = has_date.
    num_flags: FxHashMap<u64, u8>,
    raw_texts: FxHashSet<String>,
    texts_complete: bool,
}

impl PivotSrcColScan {
    const MAX_TRACKED_TEXTS: usize = 65_536;

    fn build(wb: &Workbook, src_idx: usize, r1: u32, r2: u32, col: u32) -> Self {
        let src = wb.sheet(src_idx);
        let mut num_flags: FxHashMap<u64, u8> = FxHashMap::default();
        let mut raw_texts: FxHashSet<String> = FxHashSet::default();
        let mut texts_complete = true;
        let mut cal_cache: FxHashMap<u16, bool> = FxHashMap::default();
        for (pos, cell) in src.iter_rect_views((r1, col, r2, col)) {
            match cell.value().as_ref() {
                crate::Value::Number(n) => {
                    let bits = if *n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() };
                    let sid = src.style_of(pos.row, col);
                    let is_cal = *cal_cache.entry(sid).or_insert_with(|| {
                        crate::style::is_calendar_format(&wb.styles.get(sid).format)
                    });
                    let bit = if is_cal { 2u8 } else { 1u8 };
                    *num_flags.entry(bits).or_insert(0) |= bit;
                }
                crate::Value::Text(t) => {
                    if texts_complete {
                        if raw_texts.len() < Self::MAX_TRACKED_TEXTS {
                            if !raw_texts.contains(t.as_ref()) {
                                raw_texts.insert(t.as_ref().to_owned());
                            }
                        } else {
                            texts_complete = false;
                            raw_texts.clear();
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            num_flags,
            raw_texts,
            texts_complete,
        }
    }
}

fn lookup_pivot_src_col_flags(
    wb: &Workbook,
    cache: &mut FxHashMap<(usize, u32, u32, u32), PivotSrcColScan>,
    src_idx: usize,
    r1: u32,
    r2: u32,
    col: u32,
    item: &crate::Value,
    n: f64,
    numeric_query: bool,
) -> (bool, bool, bool) {
    let key = (src_idx, r1, r2, col);
    if !cache.contains_key(&key) {
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(key, PivotSrcColScan::build(wb, src_idx, r1, r2, col));
    }
    let scan = &cache[&key];
    let has_exact_text = if !numeric_query {
        if let crate::Value::Text(t) = item {
            if scan.texts_complete {
                scan.raw_texts.contains(t.as_ref())
            } else {
                // Rare ultra-high-cardinality unique text column: exact fallback scan.
                let src = wb.sheet(src_idx);
                src.iter_rect_views((r1, col, r2, col))
                    .any(|(_, cell)| cell.value().as_ref() == item)
            }
        } else {
            false
        }
    } else {
        false
    };
    let bits = if n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() };
    let flags = scan.num_flags.get(&bits).copied().unwrap_or(0);
    (has_exact_text, (flags & 1) != 0, (flags & 2) != 0)
}

impl Calc<'_> {
    pub(super) fn get_pivot_data(&mut self, nodes: &[Node], si: usize) -> FValue {
        if nodes.len() < 2 || nodes.len() % 2 != 0 {
            return FValue::Error(ErrKind::Value);
        }
        // Excel/WPS do not dereference a cell-reference `data_field` (e.g. Data!$B$35)
        // before confirming that `pivot_table` lies inside a pivot table, whereas
        // non-reference value expressions (e.g. 1/0) evaluate eagerly and propagate errors.
        let deferred_name_ref = self.resolve_node_rect(&nodes[0], si).is_ok();
        let mut name = if deferred_name_ref {
            String::new()
        } else {
            match self.eval_node(&nodes[0], si).to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            }
        };
        let Ok((sheet, r, c, _, _)) = self.resolve_node_rect(&nodes[1], si) else {
            if let FValue::Error(e) = self.eval_node(&nodes[1], si) {
                return FValue::Error(e);
            }
            return FValue::Error(ErrKind::Ref);
        };
        let mut fields = Vec::with_capacity((nodes.len() - 2) / 2);
        let mut typed_items = Vec::with_capacity(fields.capacity());
        for p in nodes[2..].chunks_exact(2) {
            let k = match self.eval_node(&p[0], si).to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
            let item = self.eval_node(&p[1], si);
            let v = match item.to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
            fields.push((k, v));
            typed_items.push(from_fvalue(&item));
        }
        // Refresh can relocate a result or make a formerly hidden item visible.
        // Watch the report footprint even when this particular field/item is absent.
        let watch_rect = |this: &Self, sheet, (r1, c1, r2, c2): (u32, u32, u32, u32)| {
            if let Some(deps) = this.deps_watch {
                deps.record_dynamic_watch(
                    (this.cur_sheet, this.cur.0, this.cur.1), sheet,
                    r1.into(), c1.into(), r2.into(), c2.into(),
                );
            }
        };
        let internal_idx = self
            .wb
            .pivots
            .iter()
            .position(|p| p.contains_cell(sheet, r as u32, c as u32));
        let external_idx = if internal_idx.is_none() {
            let host_id = self.wb.sheet(sheet).identity();
            self.wb
                .external_pivots
                .iter()
                .position(|p| p.contains(host_id, (r as u32, c as u32)))
        } else {
            None
        };
        let Some(pivot_rect) = internal_idx
            .map(|i| self.wb.pivots[i].rect)
            .or_else(|| external_idx.map(|i| self.wb.external_pivots[i].rect))
        else {
            return FValue::Error(ErrKind::Ref);
        };
        watch_rect(self, sheet, pivot_rect);
        if deferred_name_ref {
            name = match self.eval_node(&nodes[0], si).to_text() {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
        }
        if let Some(ext_idx) = external_idx {
            let host = self.wb.sheet(sheet);
            let pivot = &self.wb.external_pivots[ext_idx];
            let cell_pos = pivot.cached_data_cell(&name, &fields).or_else(|| {
                let mut iso_fields = fields.clone();
                let mut changed = false;
                for (pair, item) in iso_fields.iter_mut().zip(&typed_items) {
                    if let crate::Value::Number(serial) = item
                        && let Some(iso) =
                            crate::clipboard_xmlss::serial_to_iso(self.wb.date_system, *serial)
                    {
                        pair.1 = iso;
                        changed = true;
                    }
                }
                changed
                    .then(|| pivot.cached_data_cell(&name, &iso_fields))
                    .flatten()
            });
            let Some((row, col, heading)) = cell_pos else {
                return FValue::Error(ErrKind::Ref);
            };
            let value = host.value(row,col);
            if heading && matches!(value,crate::Value::Empty) {
                return FValue::Error(ErrKind::Ref);
            }
            return to_fvalue(&value);
        }
        let p = &self.wb.pivots[internal_idx.unwrap()];
        let Some((src_idx, src)) = self
            .wb
            .sheets
            .iter().enumerate()
            .find(|(_, s)| s.name.eq_ignore_ascii_case(&p.source_sheet))
        else {
            return FValue::Error(ErrKind::Ref);
        };
        let (r1, c1, _, c2) = p.spec.source;
        watch_rect(self, src_idx, (r1, c1, r1, c2));
        let src_names = crate::pivot_engine::source_field_names(src, p.spec.source);
        let header = |col: u32| {
            col.checked_sub(c1)
                .and_then(|i| src_names.get(i as usize))
                .cloned()
                .unwrap_or_else(|| src.value(p.spec.source.0, col).display())
        };
        let value_captions = p.value_captions(src);
        let value = value_captions
            .iter()
            .position(|cap| cap.eq_ignore_ascii_case(&name))
            .or_else(|| {
                p.spec.values.iter().position(|v| {
                    v.label
                        .as_deref()
                        .is_some_and(|x| x.eq_ignore_ascii_case(&name))
                        || header(v.col).eq_ignore_ascii_case(&name)
                })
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
        let axis_matches_name = |field: &crate::pivot_multi::AxisField,
                                 ext: Option<&crate::pivot_engine::AxisFieldExt>,
                                 query: &str|
         -> bool {
            if ext
                .and_then(|e| e.custom_caption.as_deref())
                .is_some_and(|c| !c.is_empty() && c.eq_ignore_ascii_case(query))
            {
                return true;
            }
            let base = header(field.col);
            if base.eq_ignore_ascii_case(query) {
                return true;
            }
            if field.group == crate::pivot::GroupBy::None {
                return false;
            }
            let group_label = field.group.label();
            let composed = format!("{base}（{group_label}）");
            if composed.eq_ignore_ascii_case(query) || group_label.eq_ignore_ascii_case(query) {
                return true;
            }
            match field.group {
                crate::pivot::GroupBy::Year => matches!(query, "年" | "Years") || query.eq_ignore_ascii_case("years"),
                crate::pivot::GroupBy::Quarter | crate::pivot::GroupBy::QuarterOfYear => {
                    matches!(query, "季度" | "季" | "Quarters") || query.eq_ignore_ascii_case("quarters")
                }
                crate::pivot::GroupBy::Month | crate::pivot::GroupBy::MonthOfYear => {
                    matches!(query, "月" | "月份" | "Months") || query.eq_ignore_ascii_case("months")
                }
                crate::pivot::GroupBy::Day => matches!(query, "日" | "天" | "Days") || query.eq_ignore_ascii_case("days"),
                crate::pivot::GroupBy::Hours => matches!(query, "小时" | "时" | "Hours") || query.eq_ignore_ascii_case("hours"),
                crate::pivot::GroupBy::Minutes => matches!(query, "分" | "分钟" | "Minutes") || query.eq_ignore_ascii_case("minutes"),
                crate::pivot::GroupBy::Seconds => matches!(query, "秒" | "Seconds") || query.eq_ignore_ascii_case("seconds"),
                _ => false,
            }
        };
        let lookup_idx = p.last_meta.lookup_index();
        let src_data_r1 = r1.saturating_add(1);
        let src_data_r2 = p.spec.source.2;
        let wb_ref = self.wb;
        let src_scans = &mut self.pivot_src_col_scans;
        for ((name, caption), item) in fields.iter().zip(&typed_items) {
            let mut key = |group: &crate::pivot::GroupBy, col: u32, axis_hint: Option<(bool, usize)>| {
                if *group != crate::pivot::GroupBy::None {
                    return caption.clone();
                }
                if caption.is_empty() || caption == "(空白)" {
                    return crate::pivot::member_key(&crate::Value::Empty, group);
                }
                let original = crate::pivot::member_key(item, group);
                let serial = match item {
                    crate::Value::Number(n) => Some(*n),
                    crate::Value::Text(text) => {
                        text.parse().ok().or_else(|| {
                            let parts: Vec<_> = text.split('/').collect();
                            let iso = match parts.as_slice() {
                                [month, day, year] if year.len() == 4 => format!("{year}-{month}-{day}"),
                                _ => text.to_string(),
                            };
                            crate::pivot_field_filter::date::parse_input(wb_ref.date_system, &iso)
                        })
                    }
                    _ => None,
                };
                let Some(n) = serial else { return original };
                let numeric = crate::Value::Number(n);
                let general = crate::pivot::member_key(&numeric, group);
                let date = crate::pivot::typed_member_key(&numeric, group, true);
                let numeric_query = matches!(item, crate::Value::Number(_));
                if let Some((is_row, lvl)) = axis_hint {
                    if numeric_query && !lookup_idx.axis_has_date(is_row, lvl) {
                        return general;
                    }
                    if !lookup_idx.axis_has_member(is_row, lvl, &original)
                        && !lookup_idx.axis_has_member(is_row, lvl, &general)
                        && !lookup_idx.axis_has_member(is_row, lvl, &date)
                    {
                        return original;
                    }
                }
                let serial_text = !numeric_query && caption.parse::<f64>().is_ok();
                let (has_exact_text, has_general, has_date) = lookup_pivot_src_col_flags(
                    wb_ref,
                    src_scans,
                    src_idx,
                    src_data_r1,
                    src_data_r2,
                    col,
                    item,
                    n,
                    numeric_query,
                );
                if has_exact_text {
                    return original;
                }
                if numeric_query && has_general {
                    return general;
                }
                if has_general && serial_text { general }
                else if has_date && !serial_text { date }
                else { original }
            };
            let pick_axis = |axes: &[crate::pivot_multi::AxisField],
                             exts: &[crate::pivot_engine::AxisFieldExt],
                             slots: &[Option<String>]|
             -> Option<usize> {
                axes.iter()
                    .enumerate()
                    .find(|(i, f)| slots[*i].is_none() && axis_matches_name(f, exts.get(*i), name))
                    .map(|(i, _)| i)
            };
            if let Some(i) = pick_axis(&p.spec.rows, &p.options.row_ext, &row_keys) {
                let raw_k = key(&p.spec.rows[i].group, p.spec.rows[i].col, Some((true, i)));
                let resolved = p
                    .options
                    .row_ext
                    .get(i)
                    .and_then(|e| {
                        e.item_captions
                            .iter()
                            .find(|(_, cap)| cap.eq_ignore_ascii_case(caption))
                            .map(|(orig, _)| orig.clone())
                    })
                    .unwrap_or(raw_k);
                row_keys[i] = Some(resolved);
            } else if let Some(i) = pick_axis(&p.spec.cols, &p.options.col_ext, &col_keys) {
                let raw_k = key(&p.spec.cols[i].group, p.spec.cols[i].col, Some((false, i)));
                let resolved = p
                    .options
                    .col_ext
                    .get(i)
                    .and_then(|e| {
                        e.item_captions
                            .iter()
                            .find(|(_, cap)| cap.eq_ignore_ascii_case(caption))
                            .map(|(orig, _)| orig.clone())
                    })
                    .unwrap_or(raw_k);
                col_keys[i] = Some(resolved);
            } else if !p.spec.filters.iter().any(|f| {
                header(f.col).eq_ignore_ascii_case(name)
                    && f.keep.len() == 1
                    && {
                        let wanted = key(&crate::pivot::GroupBy::None, f.col, None);
                        crate::pivot::member_matches(&wanted, &f.keep[0]) || f.keep[0].eq_ignore_ascii_case(&wanted)
                    }
            }) {
                return FValue::Error(ErrKind::Ref);
            }
        }
        let matches = |keys: &[Option<String>], path: Option<&Vec<String>>| {
            let path = path.map_or(&[][..], |p| p.as_slice());
            keys.iter().filter(|k| k.is_some()).count() == path.len()
                && path.iter().zip(keys).all(|(x, y)| {
                    y.as_ref().is_some_and(|y| {
                        crate::pivot::member_matches(x, y) || x.eq_ignore_ascii_case(y)
                    })
                })
        };
        let m = &p.last_meta;
        let values_on_rows = m.row_value_idx.iter().any(Option::is_some);
        let row = match lookup_idx.find_row(value, &row_keys) {
            Some(hit) => hit,
            None => m.row_kinds.iter().enumerate().find_map(|(i, k)| {
                (matches!(
                    k,
                    PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
                ) && (!values_on_rows || m.row_value_idx.get(i).copied().flatten() == Some(value))
                    && matches(
                        &row_keys,
                        m.row_paths_by_grid_row.get(i).and_then(Option::as_ref),
                    ))
                .then_some(i)
            }),
        };
        let col = match lookup_idx.find_col(value, &col_keys) {
            Some(hit) => hit,
            None => m.col_paths_by_grid_col.iter().enumerate().find_map(|(i, cp)| {
                (i >= m.row_label_cols as usize
                    && (values_on_rows || m.col_value_idx.get(i).copied().flatten() == Some(value))
                    && matches(&col_keys, cp.as_ref()))
                .then_some(i)
            }),
        };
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
        if !table && self.levels > 1 && sort.len() == 1 && let [metric_index] = value_field_slots.as_slice() {
            // Compare at the first different group on the path. The aggregate
            // for each parent is already available, including hidden subtotals.
            let mut indexed: Vec<_> = leaves.into_iter().map(|key| {
                let path: Vec<_> = (1..=self.levels)
                    .map(|len| &metric[&(key[..len].to_vec(), *metric_index)])
                    .collect();
                (key, path)
            }).collect();
            indexed.sort_by(|(a, av), (b, bv)| {
                let Some(level) = a.iter().zip(b).position(|(a, b)| a != b) else {
                    return std::cmp::Ordering::Equal;
                };
                sort_cmp_fvalue_dir(av[level], bv[level], sort[0] < 0)
                    .then_with(|| cmp(a, b, level))
            });
            leaves = indexed.into_iter().map(|(key, _)| key).collect();
        } else if value_field_slots.is_empty() {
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
        let mut out = Vec::new();
        let count = depth.unsigned_abs() as usize;
        if depth < 0 {
            out.push(vec![]);
        }
        for (i, key) in leaves.iter().enumerate() {
            let subtotal = 1..count.min(self.levels);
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
    fn group_callbacks(&mut self, node: &Node, si: usize) -> Result<(Vec<Callback>, Vec<FValue>, bool), ErrKind> {
        fn stack(node: &Node) -> Option<(bool, &[Node])> {
            match node {
                Node::Func(name, args) if matches!(name.as_str(), "HSTACK" | "VSTACK") =>
                    Some((name.as_str() == "VSTACK", args)),
                _ => None,
            }
        }
        let outer = stack(node);
        let (mut vertical, lines) = outer.unwrap_or((false, std::slice::from_ref(node)));
        let mut reducers = Vec::new();
        let mut labels = Vec::new();
        let mut function_vector = None;
        for line in lines {
            let inner = stack(line);
            let items = inner.map_or(std::slice::from_ref(line), |(_, args)| args);
            let before = reducers.len();
            for item in items {
                match self.resolve_callback(item, si, true)? {
                    Callback::Label(FValue::Array(a)) => {
                        if a.rows > 1 && a.cols > 1 { return Err(ErrKind::Value); }
                        for cell in a.data.iter() {
                            match cell {
                                FValue::Error(e) => return Err(*e),
                                FValue::Lambda(l) => reducers.push(Callback::Lambda(l.clone())),
                                value => labels.push(value.clone()),
                            }
                        }
                    }
                    Callback::Label(value) => labels.push(value),
                    function => reducers.push(function),
                }
            }
            if reducers.len() > before && let Some((orientation, _)) = inner {
                function_vector = Some(orientation);
            }
        }
        if reducers.is_empty() { return Err(ErrKind::Value); }
        if labels.is_empty() {
            vertical &= reducers.len() > 1;
            if reducers.len() > 1 {
                labels.extend(reducers.iter().map(|function| match function {
                    Callback::Builtin(n) => FValue::text(n.as_str()),
                    _ => FValue::text("自定义"),
                }));
            }
        } else {
            // Functions and their captions may form adjacent rows or columns.
            // A single labelled function needs the opposite orientation from
            // the stack that pairs it with its caption.
            if reducers.len() == 1 { vertical = !vertical; }
            else if let Some(orientation) = function_vector { vertical = orientation; }
            let padding = if function_vector.is_none() { labels[0].clone() } else { FValue::Error(ErrKind::Na) };
            labels.resize(reducers.len(), padding);
        }
        Ok((reducers, labels, vertical))
    }

    fn grouped_reduce(
        &mut self,
        reducer: &Callback,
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
            Callback::Label(_) => return Err(ErrKind::Value),
            Callback::Builtin(f) => {
                let mut args = vec![Arg::Val(arg(rows))];
                if f.as_str() == "PERCENTOF" {
                    args.push(Arg::Val(arg(total)));
                }
                functions::call_id_in(self.ctx, f.id(), f.as_str(), &args)
            }
            Callback::Lambda(l) => {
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
        let row_axis_omitted = pivot && matches!(nodes[0], Node::Empty);
        let rows = self.operand_block(&nodes[0], si);
        let cols = (pivot && !matches!(nodes[1], Node::Empty)).then(|| self.operand_block(&nodes[1], si));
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
                if !matches!(n, Node::Empty) && let Some((h, _)) = self.node_uncropped_dims(n, si) {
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
        let (hv, nv) = functions::range_dims(&values);
        let (height, nr) = if row_axis_omitted { (hv, 0) } else { functions::range_dims(&rows) };
        let nc = cols
            .as_ref()
            .map(|v| functions::range_dims(v).1)
            .unwrap_or_default();
        if height != hv
            || height == 0
            || (nr == 0 && !row_axis_omitted)
            || nv == 0
            || cols
                .as_ref()
                .is_some_and(|c| functions::range_dims(c).0 != height)
        {
            return Err(ErrKind::Value);
        }
        let (reducers, captions, vertical) = self.group_callbacks(&nodes[2 + offset], si)?;
        if nv > 1 && reducers.len() > 1 && nv != reducers.len() {
            return Err(ErrKind::Value);
        }
        // A singleton broadcasts. With multiple value columns and multiple
        // functions, the nth column is aggregated by the nth function.
        let measures = nv.max(reducers.len());
        let measure = |i: usize| (i % nv, &reducers[i % reducers.len()]);
        let function_header = !vertical && !captions.is_empty();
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
        let show_header = matches!(headers, 2 | 3) || headers == -1 && input_header && function_header;
        let table = if pivot {
            false
        } else {
            match self.grouped_integer(nodes, 7, si, 0)? {
                0 => false,
                1 => true,
                _ => return Err(ErrKind::Value),
            }
        };
        let rs = self.grouped_sort(nodes, 5 + offset, si, nr, measures)?;
        let cs = if pivot { self.grouped_sort(nodes, 8, si, nc, measures)? } else { vec![] };
        // Automatic totals show a grand total. A value sort also needs
        // the hierarchical subtotals for the metric at each grouping level.
        let auto_depth = |fields: usize, sort: &[i32]| {
            if !table && sort.iter().any(|i| i.unsigned_abs() as usize > fields) { fields as i32 }
            else { i32::from(fields != 0) }
        };
        let rd = self.grouped_integer(nodes, 4 + offset, si, auto_depth(nr, &rs))?;
        let cd = if pivot {
            self.grouped_integer(nodes, 7, si, auto_depth(nc, &cs))?
        } else {
            0
        };
        if (nr != 0 && rd.unsigned_abs() as usize > nr)
            || (nc != 0 && cd.unsigned_abs() as usize > nc)
            || table && rd.abs() > 1
        {
            return Err(ErrKind::Value);
        }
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
                let (val_col, reducer) = measure(idx);
                for k in axis.labels.keys().filter(|k| !k.is_empty() && (k.len() == axis.levels || sort.len() == 1)) {
                    let pair = if is_row {
                        (k.clone(), vec![])
                    } else {
                        (vec![], k.clone())
                    };
                    metric.insert(
                        (k.clone(), idx),
                        self.grouped_reduce(
                            reducer,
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
        let rkeys = row_axis.ordered(rd, &rs, table, &rm);
        let ckeys = col_axis.ordered(cd, &cs, false, &cm);
        let row_fields = nr + usize::from(vertical);
        let measures_down = if vertical { measures } else { 1 };
        let measures_across = if vertical { 1 } else { measures };
        let column_caption = cols.is_some() && show_header;
        let header_rows = nc + usize::from(column_caption)
            + usize::from(function_header) + usize::from(show_header);
        let nout = ckeys.len().checked_mul(measures_across)
            .and_then(|n| n.checked_add(row_fields)).ok_or(ErrKind::Num)?;
        let out_rows = rkeys.len().checked_mul(measures_down)
            .and_then(|n| n.checked_add(header_rows)).ok_or(ErrKind::Num)?;
        if nout > 16_384 || nout.saturating_mul(out_rows) > 4_000_000 {
            return Err(ErrKind::Num);
        }
        let mut output = Vec::with_capacity(out_rows);
        let field = |arg: &Arg, c: usize, role: &str| {
            if input_header { arg.slice()[c].clone() }
            else { FValue::text(format!("{role} {}", c + 1)) }
        };
        if let Some(cols) = &cols {
            if column_caption {
                let mut line = vec![FValue::text(""); nout];
                let names = (0..nc).map(|c| field(cols, c, "列字段")).collect::<Vec<_>>();
                line[row_fields] = if nc == 1 { names[0].clone() } else {
                    FValue::text(names.iter().map(FValue::display).collect::<Vec<_>>().join(","))
                };
                output.push(line);
            }
            for level in 0..nc {
                let mut line = vec![FValue::text(""); row_fields];
                for ck in &ckeys {
                    line.extend(std::iter::repeat_n(col_axis.label(ck)[level].clone(), measures_across));
                }
                output.push(line);
            }
        }
        if function_header {
            let mut line = vec![FValue::text(""); row_fields];
            for _ in &ckeys {
                line.extend((0..measures_across).map(|i| captions[i % captions.len()].clone()));
            }
            output.push(line);
        }
        if show_header {
            let mut line: Vec<_> = (0..nr).map(|c| field(&rows, c, "行字段")).collect();
            if vertical { line.push(FValue::text("")); }
            line.extend((0..nout - row_fields).map(|i| field(&values, i % nv, "值")));
            output.push(line);
        }
        for rk in rkeys {
            for down in 0..measures_down {
                let mut line = row_axis.label(&rk);
                if vertical { line.push(captions[down % captions.len()].clone()); }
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
                    for across in 0..measures_across {
                        let (c, reducer) = measure(down + across);
                        line.push(if index.is_empty() { FValue::text("") } else {
                            self.grouped_reduce(reducer, index, total, values.slice(), nv, c, si)?
                        });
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
