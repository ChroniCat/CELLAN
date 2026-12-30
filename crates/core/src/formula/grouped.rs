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
            match field.group.part() {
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

/// Compact integer-ID tuple for GROUPBY/PIVOTBY axis paths (inline up to 4 levels,
/// zero heap allocation in the common 1..=4 field case).
#[derive(Clone, PartialEq, Eq, Hash)]
enum GroupPath {
    Inline([u32; 4], u8),
    Heap(Box<[u32]>),
}

impl GroupPath {
    #[inline]
    fn empty() -> Self {
        Self::Inline([0; 4], 0)
    }

    #[inline]
    fn from_slice(ids: &[u32]) -> Self {
        if ids.len() <= 4 {
            let mut arr = [0u32; 4];
            arr[..ids.len()].copy_from_slice(ids);
            Self::Inline(arr, ids.len() as u8)
        } else {
            Self::Heap(ids.into())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Inline(arr, len) => &arr[..*len as usize],
            Self::Heap(b) => b.as_ref(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    fn prefix(&self, n: usize) -> Self {
        Self::from_slice(&self.as_slice()[..n])
    }
}

struct LevelInterner<'a> {
    empty_id: Option<u32>,
    bool_ids: [Option<u32>; 2],
    err_ids: Vec<(ErrKind, u32)>,
    num_map: FxHashMap<u64, u32>,
    text_map: FxHashMap<std::sync::Arc<str>, u32>,
    ptr_map: FxHashMap<(usize, usize), u32>,
    next_id: u32,
    scratch: String,
    _borrow: std::marker::PhantomData<&'a str>,
}

impl Default for LevelInterner<'_> {
    fn default() -> Self {
        Self {
            empty_id: None,
            bool_ids: [None; 2],
            err_ids: Vec::new(),
            num_map: FxHashMap::default(),
            text_map: FxHashMap::default(),
            ptr_map: FxHashMap::default(),
            next_id: 0,
            scratch: String::new(),
            _borrow: std::marker::PhantomData,
        }
    }
}

impl<'a> LevelInterner<'a> {
    #[inline]
    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    #[inline]
    fn intern(&mut self, v: &'a FValue) -> Result<u32, ErrKind> {
        match v {
            FValue::Empty => Ok(match self.empty_id {
                Some(id) => id,
                None => {
                    let id = self.alloc_id();
                    self.empty_id = Some(id);
                    id
                }
            }),
            FValue::Number(n) => {
                let bits = if *n == 0.0 { 0u64 } else { n.to_bits() };
                if let Some(&id) = self.num_map.get(&bits) {
                    return Ok(id);
                }
                let id = self.alloc_id();
                self.num_map.insert(bits, id);
                Ok(id)
            }
            FValue::Bool(b) => {
                let idx = usize::from(*b);
                Ok(match self.bool_ids[idx] {
                    Some(id) => id,
                    None => {
                        let id = self.alloc_id();
                        self.bool_ids[idx] = Some(id);
                        id
                    }
                })
            }
            FValue::Error(e) => {
                if let Some(&(_, id)) = self.err_ids.iter().find(|(ek, _)| ek == e) {
                    return Ok(id);
                }
                let id = self.alloc_id();
                self.err_ids.push((*e, id));
                Ok(id)
            }
            FValue::Text(t) => {
                let s: &'a str = t.as_ref();
                let ptr_key = (s.as_ptr() as usize, s.len());
                if let Some(&id) = self.ptr_map.get(&ptr_key) {
                    return Ok(id);
                }
                self.scratch.clear();
                if s.is_ascii() {
                    self.scratch
                        .extend(s.as_bytes().iter().map(|b| b.to_ascii_uppercase() as char));
                } else {
                    for ch in s.chars() {
                        for uc in ch.to_uppercase() {
                            self.scratch.push(uc);
                        }
                    }
                }
                let id = if let Some(&id) = self.text_map.get(self.scratch.as_str()) {
                    id
                } else {
                    let id = self.alloc_id();
                    let key: std::sync::Arc<str> = std::sync::Arc::from(self.scratch.as_str());
                    self.text_map.insert(key, id);
                    id
                };
                if self.ptr_map.len() < 32_768 {
                    self.ptr_map.insert(ptr_key, id);
                }
                Ok(id)
            }
            _ => Err(ErrKind::Value),
        }
    }
}

#[inline]
fn bucket_pair_key(r_pid: u32, c_pid: u32) -> u64 {
    ((r_pid as u64) << 32) | (c_pid as u64)
}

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

struct Axis<'a> {
    levels: usize,
    interners: Vec<LevelInterner<'a>>,
    path_to_id: FxHashMap<GroupPath, u32>,
    paths: Vec<GroupPath>,
    labels: Vec<Vec<FValue>>,
    /// Immediate parent path ID (`parent[0] = 0`, `parent[pid]` is path of `len - 1`).
    parent: Vec<u32>,
    leaf_ids: Vec<u32>,
}

impl<'a> Axis<'a> {
    fn new(levels: usize) -> Self {
        let mut path_to_id = FxHashMap::default();
        path_to_id.insert(GroupPath::empty(), 0);
        let mut leaf_ids = Vec::new();
        if levels == 0 {
            leaf_ids.push(0);
        }
        Self {
            levels,
            interners: (0..levels).map(|_| LevelInterner::default()).collect(),
            path_to_id,
            paths: vec![GroupPath::empty()],
            labels: vec![Vec::new()],
            parent: vec![0],
            leaf_ids,
        }
    }

    /// Intern `vals` into compact integer `PathId`s for every prefix length in `need_levels`
    /// (`out_pids[n]` holds the `PathId` for prefix `0..n`; `out_pids[0]` is always `0`).
    /// Skips prefix allocation/lookup entirely for disabled subtotal/total levels.
    fn insert_into(
        &mut self,
        vals: &'a [FValue],
        need_levels: &[bool],
        ids_buf: &mut Vec<u32>,
        out_pids: &mut Vec<u32>,
    ) -> Result<(), ErrKind> {
        ids_buf.clear();
        for (lvl, v) in vals.iter().enumerate() {
            ids_buf.push(self.interners[lvl].intern(v)?);
        }
        out_pids.clear();
        out_pids.resize(self.levels + 1, 0);
        // Track parent chain only when needed (every needed level > 0 may have parent).
        for n in 1..=self.levels {
            if !need_levels[n] {
                continue;
            }
            let gp = GroupPath::from_slice(&ids_buf[..n]);
            let pid = if let Some(&id) = self.path_to_id.get(&gp) {
                id
            } else {
                let parent_pid = if n == 1 {
                    0
                } else if need_levels[n - 1] {
                    out_pids[n - 1]
                } else {
                    self.path_to_id.get(&GroupPath::from_slice(&ids_buf[..n - 1])).copied().unwrap_or(0)
                };
                let id = self.paths.len() as u32;
                self.path_to_id.insert(gp.clone(), id);
                self.paths.push(gp);
                // Reuse the representative parent label when subtotals are
                // enabled, even if a later row spells the same group differently.
                let mut label = vals[..n].to_vec();
                if parent_pid != 0 {
                    label[..n-1].clone_from_slice(&self.labels[parent_pid as usize]);
                }
                self.labels.push(label);
                self.parent.push(parent_pid);
                if n == self.levels {
                    self.leaf_ids.push(id);
                }
                id
            };
            out_pids[n] = pid;
        }
        Ok(())
    }

    #[inline]
    fn parent_pid(&self, pid: u32) -> u32 {
        self.parent[pid as usize]
    }

    fn ordered(
        &self,
        depth: i32,
        sort: &[i32],
        table: bool,
        metric: &FxHashMap<(u32, usize), FValue>,
    ) -> Vec<u32> {
        let mut leaves: Vec<u32> = self.leaf_ids.clone();
        // A label can compare equal under collation yet belong to a distinct
        // interned group. Break that tie before comparing children, otherwise
        // the same parent may appear in multiple disjoint subtotal runs.
        let cmp = |a: u32, b: u32, index: usize, desc: bool| {
            let left = self.paths[a as usize].as_slice()[index];
            let right = self.paths[b as usize].as_slice()[index];
            if left == right {
                return std::cmp::Ordering::Equal;
            }
            sort_cmp_fvalue_dir(
                &self.labels[a as usize][index],
                &self.labels[b as usize][index],
                desc,
            ).then_with(|| if desc { right.cmp(&left) } else { left.cmp(&right) })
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
        let value_field_slots: Vec<usize> = fields
            .iter()
            .filter_map(|&f| {
                let abs = f.unsigned_abs() as usize;
                let idx = abs.checked_sub(1)?;
                idx.checked_sub(self.levels)
            })
            .collect();
        if !table
            && self.levels > 1
            && sort.len() == 1
            && let [metric_index] = value_field_slots.as_slice()
        {
            let mut indexed: Vec<(u32, Vec<&FValue>)> = leaves
                .into_iter()
                .map(|pid| {
                    let gp = &self.paths[pid as usize];
                    let path: Vec<&FValue> = (1..=self.levels)
                        .map(|len| {
                            let pref_pid = if len == self.levels {
                                pid
                            } else {
                                self.path_to_id[&gp.prefix(len)]
                            };
                            &metric[&(pref_pid, *metric_index)]
                        })
                        .collect();
                    (pid, path)
                })
                .collect();
            indexed.sort_by(|&(a, ref av), &(b, ref bv)| {
                let pa = self.paths[a as usize].as_slice();
                let pb = self.paths[b as usize].as_slice();
                let Some(level) = pa.iter().zip(pb).position(|(x, y)| x != y) else {
                    return std::cmp::Ordering::Equal;
                };
                sort_cmp_fvalue_dir(av[level], bv[level], sort[0] < 0)
                    .then_with(|| cmp(a, b, level, false))
            });
            leaves = indexed.into_iter().map(|(pid, _)| pid).collect();
        } else if value_field_slots.is_empty() {
            leaves.sort_by(|&a, &b| {
                for &field in &fields {
                    let Some(idx) = (field.unsigned_abs() as usize).checked_sub(1) else {
                        continue;
                    };
                    let desc = field < 0;
                    let order = cmp(a, b, idx, desc);
                    if !order.is_eq() {
                        return order;
                    }
                }
                (0..self.levels)
                    .map(|i| cmp(a, b, i, false))
                    .find(|o| !o.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        } else {
            let mut indexed: Vec<(u32, Vec<Option<&FValue>>)> = leaves
                .into_iter()
                .map(|pid| {
                    let vals = value_field_slots
                        .iter()
                        .map(|&m_idx| metric.get(&(pid, m_idx)))
                        .collect();
                    (pid, vals)
                })
                .collect();
            indexed.sort_by(|&(a, ref va_list), &(b, ref vb_list)| {
                let mut vpos = 0usize;
                for &field in &fields {
                    let Some(idx) = (field.unsigned_abs() as usize).checked_sub(1) else {
                        continue;
                    };
                    let desc = field < 0;
                    let order = if idx < self.levels {
                        cmp(a, b, idx, desc)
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
                    .map(|i| cmp(a, b, i, false))
                    .find(|o| !o.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            leaves = indexed.into_iter().map(|(pid, _)| pid).collect();
        }
        if depth == 0 || self.levels == 0 {
            return leaves;
        }
        let mut out = Vec::new();
        let count = depth.unsigned_abs() as usize;
        if depth < 0 {
            out.push(0);
        }
        for (i, &pid) in leaves.iter().enumerate() {
            let key = self.paths[pid as usize].as_slice();
            let subtotal = 1..count.min(self.levels);
            if depth < 0 {
                for n in subtotal.clone() {
                    if i == 0 || self.paths[leaves[i - 1] as usize].as_slice()[..n] != key[..n] {
                        out.push(self.path_to_id[&GroupPath::from_slice(&key[..n])]);
                    }
                }
            }
            out.push(pid);
            if depth > 0 {
                for n in subtotal.rev() {
                    if leaves
                        .get(i + 1)
                        .is_none_or(|&next| self.paths[next as usize].as_slice()[..n] != key[..n])
                    {
                        out.push(self.path_to_id[&GroupPath::from_slice(&key[..n])]);
                    }
                }
            }
        }
        if depth > 0 {
            out.push(0);
        }
        out
    }

    fn label(&self, pid: u32) -> Vec<FValue> {
        let mut result = self.labels[pid as usize].clone();
        if pid == 0 && self.levels > 0 {
            result.push(FValue::text("总计"));
        }
        result.resize(self.levels, FValue::text(""));
        result
    }
}

#[derive(Default)]
struct GroupedTotalCache {
    /// Cached `PERCENTOF` denominator sum per `(total_bucket_key, val_col)`.
    percentof_totals: FxHashMap<(u64, usize), Result<f64, ErrKind>>,
    /// Cached materialized `FValue::Array(Arc<Array>)` per `(total_bucket_key, val_col)` for 2-arg LAMBDA.
    lambda_totals: FxHashMap<(u64, usize), FValue>,
}

impl GroupedTotalCache {
    fn percentof_total(
        &mut self,
        total_key: u64,
        total_rows: &[usize],
        values: &[FValue],
        width: usize,
        col: usize,
    ) -> Result<f64, ErrKind> {
        *self
            .percentof_totals
            .entry((total_key, col))
            .or_insert_with(|| {
                let mut total = ExcelSum::default();
                for &r in total_rows {
                    match &values[r * width + col] {
                        FValue::Error(_) => return Err(ErrKind::Num),
                        FValue::Number(n) => total.push(*n),
                        _ => {}
                    }
                }
                Ok(total.finish())
            })
    }

    fn lambda_total(
        &mut self,
        total_key: u64,
        total_rows: &[usize],
        values: &[FValue],
        width: usize,
        col: usize,
    ) -> FValue {
        self.lambda_totals
            .entry((total_key, col))
            .or_insert_with(|| {
                FValue::Array(std::sync::Arc::new(value::Array::new(
                    total_rows.len(),
                    1,
                    total_rows
                        .iter()
                        .map(|&r| values[r * width + col].clone())
                        .collect(),
                )))
            })
            .clone()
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

    #[allow(clippy::too_many_arguments)]
    fn grouped_reduce(
        &mut self,
        reducer: &Callback,
        rows: &[usize],
        total_key: u64,
        total: &[usize],
        total_cache: &mut GroupedTotalCache,
        values: &[FValue],
        width: usize,
        col: usize,
        si: usize,
    ) -> Result<FValue, ErrKind> {
        let materialize_arg = |idx: &[usize]| {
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
                if f.as_str() == "PERCENTOF" {
                    let mut sub = ExcelSum::default();
                    for &r in rows {
                        match &values[r * width + col] {
                            FValue::Error(_) => return Ok(FValue::Error(ErrKind::Num)),
                            FValue::Number(n) => sub.push(*n),
                            _ => {}
                        }
                    }
                    let all = match total_cache.percentof_total(total_key, total, values, width, col) {
                        Ok(v) => v,
                        Err(e) => return Ok(FValue::Error(e)),
                    };
                    if all == 0.0 {
                        return Ok(FValue::Error(ErrKind::Div0));
                    }
                    return Ok(FValue::number(sub.finish() / all));
                }
                match f.id() {
                    FuncId::Sum => {
                        let mut sum = ExcelSum::default();
                        for &r in rows {
                            match &values[r * width + col] {
                                FValue::Number(n) => sum.push(*n),
                                FValue::Error(e) => return Ok(FValue::Error(*e)),
                                _ => {}
                            }
                        }
                        return Ok(FValue::number(sum.finish()));
                    }
                    FuncId::Average => {
                        let mut sum = ExcelSum::default();
                        let mut cnt = 0usize;
                        for &r in rows {
                            match &values[r * width + col] {
                                FValue::Number(n) => {
                                    sum.push(*n);
                                    cnt += 1;
                                }
                                FValue::Error(e) => return Ok(FValue::Error(*e)),
                                _ => {}
                            }
                        }
                        return Ok(if cnt == 0 {
                            FValue::Error(ErrKind::Div0)
                        } else {
                            FValue::number(sum.finish() / cnt as f64)
                        });
                    }
                    FuncId::Count => {
                        let mut cnt = 0usize;
                        for &r in rows {
                            if matches!(&values[r * width + col], FValue::Number(_)) {
                                cnt += 1;
                            }
                        }
                        return Ok(FValue::number(cnt as f64));
                    }
                    FuncId::CountA => {
                        let mut cnt = 0usize;
                        for &r in rows {
                            if !matches!(&values[r * width + col], FValue::Empty) {
                                cnt += 1;
                            }
                        }
                        return Ok(FValue::number(cnt as f64));
                    }
                    FuncId::Max => {
                        let mut best = f64::NEG_INFINITY;
                        let mut any = false;
                        for &r in rows {
                            match &values[r * width + col] {
                                FValue::Number(n) => {
                                    any = true;
                                    if *n > best {
                                        best = *n;
                                    }
                                }
                                FValue::Error(e) => return Ok(FValue::Error(*e)),
                                _ => {}
                            }
                        }
                        return Ok(FValue::number(if any { best } else { 0.0 }));
                    }
                    FuncId::Min => {
                        let mut best = f64::INFINITY;
                        let mut any = false;
                        for &r in rows {
                            match &values[r * width + col] {
                                FValue::Number(n) => {
                                    any = true;
                                    if *n < best {
                                        best = *n;
                                    }
                                }
                                FValue::Error(e) => return Ok(FValue::Error(*e)),
                                _ => {}
                            }
                        }
                        return Ok(FValue::number(if any { best } else { 0.0 }));
                    }
                    FuncId::Product => {
                        let mut prod = 1.0f64;
                        let mut any = false;
                        for &r in rows {
                            match &values[r * width + col] {
                                FValue::Number(n) => {
                                    any = true;
                                    prod *= *n;
                                }
                                FValue::Error(e) => return Ok(FValue::Error(*e)),
                                _ => {}
                            }
                        }
                        return Ok(FValue::number(if any { prod } else { 0.0 }));
                    }
                    _ => {
                        let args = [Arg::Val(materialize_arg(rows))];
                        functions::call_id_in(self.ctx, f.id(), f.as_str(), &args)
                    }
                }
            }
            Callback::Lambda(l) => {
                let mut args = Vec::with_capacity(2);
                args.push(materialize_arg(rows));
                if l.params.len() == 2 {
                    args.push(total_cache.lambda_total(total_key, total, values, width, col));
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
        let mut raw_h: Option<usize> = None;
        if exact_rows.is_some() {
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
        if let (Some(rh), Some(mn)) = (raw_h, mask_node)
            && let Some((mh, _)) = self.node_uncropped_dims(mn, si)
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
        let reducer_needs_total = |r: &Callback| match r {
            Callback::Builtin(f) => f.as_str() == "PERCENTOF",
            Callback::Lambda(l) => l.params.len() == 2,
            Callback::Label(_) => false,
        };
        let any_needs_total = reducers.iter().any(reducer_needs_total);

        // Compute the minimal set of `(row_prefix_len, col_prefix_len)` buckets needed so
        // disabling subtotals/totals skips all redundant prefix hashing and row-list pushes.
        let mut out_row_lvl = vec![false; nr + 1];
        out_row_lvl[nr] = true;
        if rd != 0 && nr > 0 {
            out_row_lvl[0] = true;
            for n in 1..(rd.unsigned_abs() as usize).min(nr) {
                out_row_lvl[n] = true;
            }
        }
        let mut out_col_lvl = vec![false; nc + 1];
        out_col_lvl[nc] = true;
        if cd != 0 && nc > 0 {
            out_col_lvl[0] = true;
            for n in 1..(cd.unsigned_abs() as usize).min(nc) {
                out_col_lvl[n] = true;
            }
        }

        let bucket_cols = nc + 1;
        let mut need_bucket = vec![false; (nr + 1) * bucket_cols];
        for ri in 0..=nr {
            if !out_row_lvl[ri] {
                continue;
            }
            for ci in 0..=nc {
                if !out_col_lvl[ci] {
                    continue;
                }
                need_bucket[ri * bucket_cols + ci] = true;
                if any_needs_total {
                    let (tri, tci) = match relative {
                        0 => (0, ci),
                        1 => (ri, 0),
                        2 => (0, 0),
                        3 => (ri, ci.saturating_sub(1)),
                        _ => (ri.saturating_sub(1), ci),
                    };
                    need_bucket[tri * bucket_cols + tci] = true;
                }
            }
        }
        let row_val_sort = rs.iter().any(|n| n.unsigned_abs() as usize > nr);
        if row_val_sort {
            need_bucket[nr * bucket_cols] = true;
            if !table && nr > 1 && rs.len() == 1 {
                for ri in 1..nr {
                    need_bucket[ri * bucket_cols] = true;
                }
            }
            if any_needs_total {
                need_bucket[0] = true;
            }
        }
        let col_val_sort = cs.iter().any(|n| n.unsigned_abs() as usize > nc);
        if col_val_sort {
            need_bucket[nc] = true;
            if nc > 1 && cs.len() == 1 {
                for ci in 1..nc {
                    need_bucket[ci] = true;
                }
            }
            if any_needs_total {
                need_bucket[0] = true;
            }
        }

        let mut need_row_level = vec![false; nr + 1];
        let mut need_col_level = vec![false; nc + 1];
        for ri in 0..=nr {
            for ci in 0..=nc {
                if need_bucket[ri * bucket_cols + ci] {
                    need_row_level[ri] = true;
                    need_col_level[ci] = true;
                }
            }
        }
        need_row_level[nr] = true;
        need_col_level[nc] = true;
        // Ensure parent levels exist if relative == 4 (row parent) or relative == 3 (col parent).
        if any_needs_total && relative == 4 {
            for ri in 1..=nr {
                if out_row_lvl[ri] {
                    need_row_level[ri - 1] = true;
                }
            }
        }
        if any_needs_total && relative == 3 {
            for ci in 1..=nc {
                if out_col_lvl[ci] {
                    need_col_level[ci - 1] = true;
                }
            }
        }
        let mut active_pairs: Vec<(usize, usize)> = Vec::new();
        for ri in 0..=nr {
            for ci in 0..=nc {
                if need_bucket[ri * bucket_cols + ci] {
                    active_pairs.push((ri, ci));
                }
            }
        }

        let rows_slice = rows.slice();
        let cols_slice = cols.as_ref().map(Arg::slice);
        let mut row_axis = Axis::new(nr);
        let mut col_axis = Axis::new(nc);
        let mut buckets: FxHashMap<u64, Vec<usize>> = FxHashMap::default();
        let mut used_rows = 0usize;
        let mut memberships = 0usize;
        let mut r_ids_buf = Vec::with_capacity(nr);
        let mut c_ids_buf = Vec::with_capacity(nc);
        let mut r_pids_buf = Vec::with_capacity(nr + 1);
        let mut c_pids_buf = Vec::with_capacity(nc + 1);

        for r in usize::from(input_header)..height {
            if let Some(mask) = &mask
                && !mask.slice()[r].to_bool()?
            {
                continue;
            }
            row_axis.insert_into(
                &rows_slice[r * nr..(r + 1) * nr],
                &need_row_level,
                &mut r_ids_buf,
                &mut r_pids_buf,
            )?;
            col_axis.insert_into(
                cols_slice.map_or(&[], |s| &s[r * nc..(r + 1) * nc]),
                &need_col_level,
                &mut c_ids_buf,
                &mut c_pids_buf,
            )?;
            memberships = memberships.saturating_add((nr + 1).saturating_mul(nc + 1));
            if memberships > 16_000_000 {
                return Err(ErrKind::Num);
            }
            for &(ri, ci) in &active_pairs {
                let bkey = bucket_pair_key(r_pids_buf[ri], c_pids_buf[ci]);
                buckets.entry(bkey).or_default().push(r);
            }
            used_rows += 1;
        }
        if used_rows == 0 {
            return Err(ErrKind::Calc);
        }

        let mut total_cache = GroupedTotalCache::default();
        let grand_total_rows: &[usize] = buckets.get(&0u64).map_or(&[][..], Vec::as_slice);
        let values_slice = values.slice();

        // Precompute `PERCENTOF` grand total once up front when `relative == 2` (all GROUPBY calls).
        if any_needs_total && relative == 2 {
            for i in 0..measures {
                let (val_col, reducer) = measure(i);
                if let Callback::Builtin(f) = reducer
                    && f.as_str() == "PERCENTOF"
                {
                    let _ = total_cache.percentof_total(0, grand_total_rows, values_slice, nv, val_col);
                }
            }
        }

        let mut rm: FxHashMap<(u32, usize), FValue> = FxHashMap::default();
        let mut cm: FxHashMap<(u32, usize), FValue> = FxHashMap::default();
        for (sort, axis, metric, is_row) in [
            (&rs, &row_axis, &mut rm, true),
            (&cs, &col_axis, &mut cm, false),
        ] {
            for idx in sort
                .iter()
                .filter_map(|n| (n.unsigned_abs() as usize).checked_sub(axis.levels + 1))
            {
                let (val_col, reducer) = measure(idx);
                for pid in 1..axis.paths.len() as u32 {
                    let plen = axis.paths[pid as usize].len();
                    if plen != axis.levels && sort.len() != 1 {
                        continue;
                    }
                    let pair = if is_row {
                        bucket_pair_key(pid, 0)
                    } else {
                        bucket_pair_key(0, pid)
                    };
                    let Some(row_list) = buckets.get(&pair) else {
                        continue;
                    };
                    metric.insert(
                        (pid, idx),
                        self.grouped_reduce(
                            reducer,
                            row_list,
                            0,
                            grand_total_rows,
                            &mut total_cache,
                            values_slice,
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
                for &ck in &ckeys {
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
            let r_parent = row_axis.parent_pid(rk);
            for down in 0..measures_down {
                let mut line = row_axis.label(rk);
                if vertical { line.push(captions[down % captions.len()].clone()); }
                for &ck in &ckeys {
                    let pair = bucket_pair_key(rk, ck);
                    let index = buckets.get(&pair).map_or(&[][..], Vec::as_slice);
                    if index.is_empty() {
                        line.extend(std::iter::repeat_n(FValue::text(""), measures_across));
                        continue;
                    }
                    let total_key = if any_needs_total {
                        match relative {
                            0 => bucket_pair_key(0, ck),
                            1 => bucket_pair_key(rk, 0),
                            2 => 0,
                            3 => bucket_pair_key(rk, col_axis.parent_pid(ck)),
                            _ => bucket_pair_key(r_parent, ck),
                        }
                    } else {
                        0
                    };
                    let total = if any_needs_total {
                        buckets.get(&total_key).map_or(&[][..], Vec::as_slice)
                    } else {
                        &[][..]
                    };
                    for across in 0..measures_across {
                        let (c, reducer) = measure(down + across);
                        line.push(self.grouped_reduce(
                            reducer,
                            index,
                            total_key,
                            total,
                            &mut total_cache,
                            values_slice,
                            nv,
                            c,
                            si,
                        )?);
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

#[cfg(test)]
mod wave3_grouped_tests {
    use super::super::*;
    use crate::{Cell, Value, Workbook};

    fn fcell(s: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(s.into()),
        }
    }

    fn as_num(v: &Value) -> f64 {
        match v {
            Value::Number(n) => *n,
            other => panic!("expected Number, got {other:?}"),
        }
    }

    #[test]
    fn groupby_pivotby_percentof_lambda_and_disabled_totals_parity() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Cat".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Amount".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("Qtr".into()), formula: None });

        let regions = ["North", "north", "South", "East"];
        let cats = ["A", "B"];
        let qtrs = ["Q1", "Q2"];
        let mut grand_total = 0.0;
        let mut north_total = 0.0;
        let mut south_total = 0.0;
        let mut east_total = 0.0;
        let mut north_q1 = 0.0;
        let mut q1_total = 0.0;

        for r in 1..=200u32 {
            let reg = regions[(r as usize) % regions.len()];
            let cat = cats[(r as usize) % cats.len()];
            let qtr = qtrs[(r as usize / 2) % qtrs.len()];
            let amt = ((r % 19) as f64 + 1.0) * 1.5;
            sh.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(cat.into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(amt), formula: None });
            sh.set(r, 3, Cell { value: Value::Text(qtr.into()), formula: None });
            grand_total += amt;
            if reg.eq_ignore_ascii_case("North") {
                north_total += amt;
                if qtr == "Q1" {
                    north_q1 += amt;
                }
            } else if reg == "South" {
                south_total += amt;
            } else {
                east_total += amt;
            }
            if qtr == "Q1" {
                q1_total += amt;
            }
        }

        // 1. GROUPBY with PERCENTOF (with grand total)
        sh.set(0, 6, fcell("=GROUPBY(A2:A201,C2:C201,PERCENTOF,0,1)"));
        // 2. GROUPBY with 2-arg LAMBDA (cached total Arc<Array> must match PERCENTOF bit-for-bit!)
        sh.set(0, 9, fcell("=GROUPBY(A2:A201,C2:C201,LAMBDA(x,t,SUM(x)/SUM(t)),0,1)"));
        // 3. GROUPBY with disabled totals (rd=0) and SUM streaming
        sh.set(0, 12, fcell("=GROUPBY(A2:A201,C2:C201,SUM,0,0)"));
        // 4. PIVOTBY with PERCENTOF relative=0 (column total) and relative=2 (grand total)
        sh.set(10, 6, fcell("=PIVOTBY(A2:A201,D2:D201,C2:C201,PERCENTOF,0,1,,1,,,0)"));
        sh.set(20, 6, fcell("=PIVOTBY(A2:A201,D2:D201,C2:C201,PERCENTOF,0,1,,1,,,2)"));

        recalc_all_force(&mut wb);
        let sh = wb.sheet(0);

        // Groups sorted ascending: East, north/North (first seen on r=1 is "north" since 1%4==1!), South, 总计
        assert_eq!(sh.value(0, 6), Value::Text("East".into()));
        assert_eq!(sh.value(1, 6), Value::Text("north".into())); // first-seen casing preserved
        assert_eq!(sh.value(2, 6), Value::Text("South".into()));
        assert_eq!(sh.value(3, 6), Value::Text("总计".into()));

        // Verify PERCENTOF matches manual ratio AND matches 2-arg LAMBDA exactly
        let expected_ratios = [
            east_total / grand_total,
            north_total / grand_total,
            south_total / grand_total,
            1.0,
        ];
        for (i, &exp) in expected_ratios.iter().enumerate() {
            let p = as_num(&sh.value(i as u32, 7));
            let l = as_num(&sh.value(i as u32, 10));
            assert!((p - exp).abs() < 1e-12, "row {i} percentof {p} != {exp}");
            assert!((p - l).abs() < 1e-12, "row {i} lambda {l} != percentof {p}");
        }

        // Disabled totals (rd=0): 3 rows only, row 3 must remain Empty
        assert!((as_num(&sh.value(0, 13)) - east_total).abs() < 1e-9);
        assert!((as_num(&sh.value(1, 13)) - north_total).abs() < 1e-9);
        assert!((as_num(&sh.value(2, 13)) - south_total).abs() < 1e-9);
        assert_eq!(sh.value(3, 12), Value::Empty);

        // PIVOTBY relative=0 (col total): row 12 is "north", col 7 is "Q1"
        assert_eq!(sh.value(10, 7), Value::Text("Q1".into()));
        assert_eq!(sh.value(12, 6), Value::Text("north".into()));
        assert!((as_num(&sh.value(12, 7)) - north_q1 / q1_total).abs() < 1e-12);
        // PIVOTBY relative=2 (grand total)
        assert!((as_num(&sh.value(22, 7)) - north_q1 / grand_total).abs() < 1e-12);
    }
}
