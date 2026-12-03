//! Retain the input guard and cells that the inverse axis operation cannot reconstruct.
use crate::{
    Cell, CellRef, Sheet, Value,
    refs::{Axis, Shift},
    store::{CellVersion, Store},
};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub(super) struct CellHistory {
    version: CellVersion,
    input_version: CellVersion,
    hash: [u64; 2],
    legacy: HashMap<CellRef, Cell>,
    exceptions: Vec<(CellRef, Cell)>,
    formula_values: FormulaValues,
}

/// Formulas can be recalculated between recording and undo (and the user can
/// switch to manual calculation before undo). Their cached result is part of the
/// snapshot even when the formula's text is perfectly invertible. Coordinates
/// are implicit in the restored sheet's row-major formula order.
#[derive(Clone, Debug, Default)]
struct FormulaValues {
    numbers: Vec<f64>,
    other: Vec<ValueRun>,
}

#[derive(Clone, Debug)]
struct ValueRun {
    first: usize,
    end: usize,
    value: Value,
}

impl FormulaValues {
    fn push(&mut self, position: usize, value: &Value) {
        if let Value::Number(n) = value {
            self.numbers.push(*n);
        } else if let Some(last) = self.other.last_mut()
            && last.end == position
            && last.value == *value
        {
            last.end += 1;
        } else {
            self.other.push(ValueRun {
                first: position,
                end: position + 1,
                value: value.clone(),
            });
        }
    }

    fn restore(&self, store: &mut Store) -> Option<()> {
        if self.numbers.is_empty() && self.other.is_empty() {
            return (!store.has_formulas()).then_some(());
        }
        let mut others = self.other.iter().peekable();
        let mut numbers = self.numbers.iter();
        let mut changes = Vec::new();
        let mut formula_idx = 0usize;
        for (pi, page) in store.iter_pages() {
            if !page.may_have_formula {
                continue;
            }
            let base = pi * crate::store::PAGE_ROWS;
            let mut mixed_cols: Vec<(u32, &crate::store::MixedSlab)> = Vec::new();
            let mut fmask = [0u64; 4];
            for (col, slab) in page.cols.iter_entries() {
                if let crate::store::ColSlab::Mixed(cs) = slab.as_ref()
                    && cs.has_formulas()
                {
                    let cm = cs.row_mask();
                    for w in 0..4 {
                        fmask[w] |= cm[w];
                    }
                    mixed_cols.push((col, cs));
                }
            }
            if mixed_cols.is_empty() {
                continue;
            }
            for w in 0..4usize {
                let mut bits = fmask[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let ro = w * 64 + tz;
                    let row = base + ro as u32;
                    for &(col, cs) in &mixed_cols {
                        let Some(cell) = cs.get_cell(ro) else {
                            continue;
                        };
                        if cell.formula.is_none() {
                            continue;
                        }
                        let i = formula_idx;
                        formula_idx += 1;
                        let key = CellRef::new(row, col);
                        if let Some(run) = others.peek().filter(|r| r.first <= i) {
                            if cell.value != run.value {
                                changes.push((key, run.value.clone()));
                            }
                            if i + 1 == run.end {
                                others.next();
                            }
                        } else {
                            let n = *numbers.next()?;
                            if !matches!(cell.value, Value::Number(v) if v.to_bits() == n.to_bits()) {
                                changes.push((key, Value::Number(n)));
                            }
                        }
                    }
                }
            }
        }
        if numbers.next().is_some() || others.next().is_some() {
            return None;
        }
        for (k, value) in changes {
            store.set_formula_cache(k.row, k.col, value);
        }
        Some(())
    }

    fn extend_shifted(&mut self, mut other: FormulaValues, offset: usize) {
        self.numbers.extend(other.numbers);
        for mut run in other.other.drain(..) {
            run.first += offset;
            run.end += offset;
            if let Some(last) = self.other.last_mut()
                && last.end == run.first
                && last.value == run.value
            {
                last.end = run.end;
            } else {
                self.other.push(run);
            }
        }
    }

    fn bytes(&self) -> usize {
        self.numbers.capacity() * size_of::<f64>()
            + self.other.capacity() * size_of::<ValueRun>()
            + self
                .other
                .iter()
                .map(|run| match &run.value {
                    Value::Text(text) => text.len(),
                    _ => 0,
                })
                .sum::<usize>()
    }
}

fn map(k: CellRef, shift: &Shift) -> Option<CellRef> {
    Some(match shift.axis {
        Axis::Row => CellRef::new(shift.map(k.row)?, k.col),
        Axis::Col => CellRef::new(k.row, shift.map(k.col)?),
    })
}

fn on_sheet(shift: &Shift, sheet: &Sheet) -> Shift {
    Shift {
        target_sheet: sheet.name.clone(),
        own_sheet: sheet.name.clone(),
        ..shift.clone()
    }
}

fn same_mapped_view(
    source: crate::store::CellView<'_>,
    desired: crate::store::CellView<'_>,
    shift: &Shift,
) -> bool {
    source.same_stored_value(&desired)
        && match (source.formula(), desired.formula()) {
            (Some(a), Some(b)) => crate::refs::rewrite(a, shift) == b,
            (None, None) => true,
            _ => false,
        }
}

type SlabDigestCache = HashMap<usize, Option<[u64; 2]>>;

/// Fast 128-bit two-lane non-cryptographic content fingerprint with SplitMix64 avalanche.
/// Used exclusively as an in-memory input-equality guard (`CellHistory::matches`).
#[derive(Clone, Copy)]
struct FastHash128 {
    a: u64,
    b: u64,
}

impl FastHash128 {
    #[inline]
    fn new() -> Self {
        Self {
            a: 0x243f_6a88_85a3_08d3,
            b: 0x1319_8a2e_0370_7344,
        }
    }

    #[inline]
    fn mix_u64(&mut self, v: u64) {
        self.a = (self.a ^ v).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        self.a ^= self.a >> 31;
        self.b = self
            .b
            .rotate_left(27)
            .wrapping_add(v ^ 0x94d0_49bb_1331_11eb);
        self.b = self.b.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.b ^= self.b >> 29;
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        self.mix_u64(bytes.len() as u64);
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.mix_u64(u64::from_le_bytes(c.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.mix_u64(u64::from_le_bytes(tail));
        }
    }

    #[inline]
    fn finish(self) -> [u64; 2] {
        let mut x = self.a ^ self.b.rotate_left(17);
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;

        let mut y = self.b ^ self.a.rotate_left(37) ^ 0x517c_c1b7_2722_0a95;
        y ^= y >> 30;
        y = y.wrapping_mul(0x94d0_49bb_1331_11eb);
        y ^= y >> 27;
        y = y.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        y ^= y >> 31;

        [x, y]
    }
}

#[inline]
fn hash_slab_value(hash: &mut FastHash128, r_off: u16, value: &Value) {
    let base = u64::from(r_off) << 8;
    match value {
        Value::Number(n) => {
            hash.mix_u64(base | 1);
            hash.mix_u64(n.to_bits());
        }
        Value::Text(t) => {
            hash.mix_u64(base | 2);
            hash.write_bytes(t.as_bytes());
        }
        Value::Bool(b) => {
            hash.mix_u64(base | 3 | (u64::from(*b) << 24));
        }
        Value::Error(e) => {
            hash.mix_u64(base | 4 | (u64::from(*e as u8) << 24));
        }
        Value::Empty => {
            hash.mix_u64(base | 5);
        }
    }
}

#[inline]
fn hash_slab_view(hash: &mut FastHash128, r_off: u16, view: crate::store::CellView<'_>) {
    match view {
        crate::store::CellView::Number(n) => {
            hash.mix_u64((u64::from(r_off) << 8) | 1);
            hash.mix_u64(n.to_bits());
        }
        crate::store::CellView::Value(v) => hash_slab_value(hash, r_off, v),
        crate::store::CellView::Cell(cell) => {
            if let Some(f) = cell.formula.as_deref() {
                hash.mix_u64(u64::from(r_off) << 8);
                hash.write_bytes(f.as_bytes());
            } else {
                hash_slab_value(hash, r_off, &cell.value);
            }
        }
    }
}

fn compute_slab_digest_unfiltered(slab: &crate::store::ColSlab) -> Option<[u64; 2]> {
    let mut hash = FastHash128::new();
    let mut any = false;
    match slab {
        crate::store::ColSlab::Numbers(ns) => {
            for w in 0..4usize {
                let mut bits = ns.present[w];
                if bits == 0 {
                    continue;
                }
                any = true;
                let base_ro = (w * 64) as u64;
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let r_off = w * 64 + tz;
                    hash.mix_u64(((base_ro + tz as u64) << 8) | 1);
                    hash.mix_u64(ns.values[r_off].to_bits());
                }
            }
        }
        crate::store::ColSlab::Values(vs) => {
            vs.for_each_occupied(|r_off, v| {
                any = true;
                hash_slab_value(&mut hash, r_off as u16, v);
            });
        }
        crate::store::ColSlab::Mixed(cs) => {
            cs.for_each_occupied(|r_off, cell| {
                any = true;
                hash_slab_view(
                    &mut hash,
                    r_off as u16,
                    crate::store::CellView::Cell(cell),
                );
            });
        }
    }
    any.then(|| hash.finish())
}

fn compute_slab_digest_filtered(
    sheet: &Sheet,
    legacy: &HashMap<CellRef, Cell>,
    base: u32,
    col: u32,
    slab: &crate::store::ColSlab,
) -> Option<[u64; 2]> {
    let mut h = FastHash128::new();
    let mut any = false;
    for r_off in 0..slab.len() {
        if let Some(view) = slab.get_view(r_off as u32) {
            let k = CellRef::new(base + r_off as u32, col);
            if !sheet.spilled.contains(&k) && !legacy.contains_key(&k) {
                any = true;
                hash_slab_view(&mut h, r_off as u16, view);
            }
        }
    }
    any.then(|| h.finish())
}

fn input_digest_with_cache(
    sheet: &Sheet,
    legacy: &HashMap<CellRef, Cell>,
    mut cache: Option<&mut SlabDigestCache>,
) -> [u64; 2] {
    let mut excluded_slabs = std::collections::HashSet::new();
    if !sheet.spilled.is_empty() || !legacy.is_empty() {
        for k in sheet.spilled.iter().chain(legacy.keys()) {
            excluded_slabs.insert((k.row / crate::store::PAGE_ROWS, k.col));
        }
    }

    let workers = if sheet.cells().len() >= 16_384 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8)
    } else {
        1
    };

    if workers >= 2 {
        let mut entries: Vec<(u32, u32, &std::sync::Arc<crate::store::ColSlab>, bool)> = Vec::new();
        for (pi, page) in sheet.cells().iter_pages() {
            for (col, slab_arc) in page.cols.iter_entries() {
                let excluded = !excluded_slabs.is_empty() && excluded_slabs.contains(&(pi, col));
                entries.push((pi, col, slab_arc, excluded));
            }
        }
        let mut results: Vec<Option<[u64; 2]>> = vec![None; entries.len()];
        let mut todo: Vec<usize> = Vec::new();
        for (idx, &(_, _, slab_arc, excluded)) in entries.iter().enumerate() {
            if !excluded
                && let Some(c) = cache.as_deref()
                && let Some(&cached) = c.get(&(std::sync::Arc::as_ptr(slab_arc) as usize))
            {
                results[idx] = cached;
            } else {
                todo.push(idx);
            }
        }
        if todo.len() >= 16 {
            let chunk_size = todo.len().div_ceil(workers);
            let entries_ref = &entries;
            let computed: Vec<Vec<(usize, Option<[u64; 2]>)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = todo
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for &idx in chunk {
                                let (pi, col, slab_arc, excluded) = entries_ref[idx];
                                let d = if excluded {
                                    compute_slab_digest_filtered(
                                        sheet,
                                        legacy,
                                        pi * crate::store::PAGE_ROWS,
                                        col,
                                        slab_arc,
                                    )
                                } else {
                                    compute_slab_digest_unfiltered(slab_arc)
                                };
                                out.push((idx, d));
                            }
                            out
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(v) => v,
                        Err(p) => std::panic::resume_unwind(p),
                    })
                    .collect()
            });
            for batch in computed {
                for (idx, d) in batch {
                    results[idx] = d;
                    let (_, _, slab_arc, excluded) = entries[idx];
                    if !excluded && let Some(c) = cache.as_deref_mut() {
                        c.insert(std::sync::Arc::as_ptr(slab_arc) as usize, d);
                    }
                }
            }
        } else {
            for idx in todo {
                let (pi, col, slab_arc, excluded) = entries[idx];
                let d = if excluded {
                    compute_slab_digest_filtered(
                        sheet,
                        legacy,
                        pi * crate::store::PAGE_ROWS,
                        col,
                        slab_arc,
                    )
                } else {
                    let d = compute_slab_digest_unfiltered(slab_arc);
                    if let Some(c) = cache.as_deref_mut() {
                        c.insert(std::sync::Arc::as_ptr(slab_arc) as usize, d);
                    }
                    d
                };
                results[idx] = d;
            }
        }
        let mut top = FastHash128::new();
        for ((pi, col, _, _), digest_opt) in entries.iter().zip(results) {
            if let Some(d) = digest_opt {
                top.mix_u64((u64::from(*pi) << 32) | u64::from(*col));
                top.mix_u64(d[0]);
                top.mix_u64(d[1]);
            }
        }
        return top.finish();
    }

    let mut top = FastHash128::new();
    for (pi, page) in sheet.cells().iter_pages() {
        let base = pi * crate::store::PAGE_ROWS;
        for (col, slab_arc) in page.cols.iter_entries() {
            let slab_digest = if excluded_slabs.contains(&(pi, col)) {
                compute_slab_digest_filtered(sheet, legacy, base, col, slab_arc)
            } else if let Some(c) = cache.as_deref_mut() {
                let ptr = std::sync::Arc::as_ptr(slab_arc) as usize;
                *c.entry(ptr)
                    .or_insert_with(|| compute_slab_digest_unfiltered(slab_arc))
            } else {
                compute_slab_digest_unfiltered(slab_arc)
            };
            if let Some(d) = slab_digest {
                top.mix_u64((u64::from(pi) << 32) | u64::from(col));
                top.mix_u64(d[0]);
                top.mix_u64(d[1]);
            }
        }
    }
    top.finish()
}

fn input_digest(sheet: &Sheet, legacy: &HashMap<CellRef, Cell>) -> [u64; 2] {
    input_digest_with_cache(sheet, legacy, None)
}

#[inline]
fn uniform_row_shift_delta(shift: &Shift, first_row: u32, last_row: u32) -> Option<i64> {
    if !shift.delete {
        if last_row < shift.at {
            Some(0)
        } else if first_row >= shift.at
            && u64::from(last_row) + u64::from(shift.n) < u64::from(crate::sync::MAX_ROWS)
        {
            Some(i64::from(shift.n))
        } else {
            None
        }
    } else if last_row < shift.at {
        Some(0)
    } else if u64::from(first_row) >= u64::from(shift.at) + u64::from(shift.n) {
        Some(-i64::from(shift.n))
    } else {
        None
    }
}

fn record_page_slice(
    pages: &[(u32, &std::sync::Arc<crate::store::Page>)],
    desired: &Sheet,
    other: &Sheet,
    incoming: &Shift,
    inverse: &Shift,
    toward_other: &Shift,
    spilled_pages: &std::collections::HashSet<u32>,
    rows_axis: bool,
    unchanged_row_bound: u32,
) -> (Vec<(CellRef, Cell)>, Vec<CellRef>, FormulaValues, usize) {
    let mut exceptions = Vec::new();
    let mut clear_other = Vec::new();
    let mut formula_values = FormulaValues::default();
    let mut formula_index = 0usize;
    let other_cells = other.cells();

    for &(pi, page) in pages {
        let base = pi * crate::store::PAGE_ROWS;
        // Fast O(1) skip for untouched prefix pages that share the exact `Arc<Page>` with `other`!
        if base + crate::store::PAGE_ROWS <= unchanged_row_bound
            && desired.cells().same_page(other_cells, pi)
            && !spilled_pages.contains(&pi)
        {
            if !page.may_have_formula {
                continue;
            }
            for w in 0..4usize {
                let mut bits = page.row_mask[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let ro = w as u32 * 64 + tz;
                    for (col, slab) in page.cols.iter_entries() {
                        let crate::store::ColSlab::Mixed(cs) = slab.as_ref() else {
                            continue;
                        };
                        let Some(cell) = cs.get_cell(ro as usize) else {
                            continue;
                        };
                        if let Some(f_desired) = cell.formula.as_deref() {
                            formula_values.push(formula_index, &cell.value);
                            formula_index += 1;
                            if crate::refs::rewrite(f_desired, incoming) != f_desired {
                                exceptions.push((CellRef::new(base + ro, col), cell.clone()));
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Fast slab-to-slab path for formula-free, spill-free pages under a uniform row shift.
        if rows_axis
            && !page.may_have_formula
            && page.n_rows > 0
            && !spilled_pages.contains(&pi)
            && let Some(d_inv) = uniform_row_shift_delta(inverse, base, base + page.n_rows - 1)
            && let Some(d_fwd) = uniform_row_shift_delta(toward_other, base, base + page.n_rows - 1)
            && d_inv == d_fwd
        {
            let dst_first = (i64::from(base) + d_inv) as u32;
            let dst_last = (i64::from(base + page.n_rows - 1) + d_inv) as u32;
            let p_lo = dst_first / crate::store::PAGE_ROWS;
            let p_hi = dst_last / crate::store::PAGE_ROWS;
            if !spilled_pages.contains(&p_lo) && !spilled_pages.contains(&p_hi) {
                let opage_lo = other_cells.page(p_lo);
                let opage_hi = if p_hi != p_lo {
                    other_cells.page(p_hi)
                } else {
                    opage_lo
                };
                for (col, slab) in page.cols.iter_entries() {
                    let oslab_lo = opage_lo.and_then(|p| p.cols.get(col));
                    let oslab_hi = if p_hi != p_lo {
                        opage_hi.and_then(|p| p.cols.get(col))
                    } else {
                        oslab_lo
                    };
                    match slab.as_ref() {
                        crate::store::ColSlab::Numbers(ns) => {
                            for w in 0..4usize {
                                let mut bits = ns.present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let ro = (w as u32) * 64 + tz;
                                    let n = ns.values[ro as usize];
                                    let dst_r = (i64::from(base + ro) + d_inv) as u32;
                                    let op = dst_r / crate::store::PAGE_ROWS;
                                    let oro = dst_r % crate::store::PAGE_ROWS;
                                    let oslab = if op == p_lo { oslab_lo } else { oslab_hi };
                                    let matched = match oslab.map(std::sync::Arc::as_ref) {
                                        Some(crate::store::ColSlab::Numbers(ons)) => {
                                            if ons.contains(oro) {
                                                if ons.values[oro as usize].to_bits() == n.to_bits() {
                                                    Some(true)
                                                } else {
                                                    Some(false)
                                                }
                                            } else {
                                                None
                                            }
                                        }
                                        Some(os) => os.get_view(oro).map(|pv| {
                                            !pv.has_formula()
                                                && matches!(
                                                    pv.as_f64(),
                                                    Some(on) if on.to_bits() == n.to_bits()
                                                )
                                        }),
                                        None => None,
                                    };
                                    match matched {
                                        Some(true) => {}
                                        Some(false) => {
                                            exceptions.push((
                                                CellRef::new(base + ro, col),
                                                Cell {
                                                    value: Value::Number(n),
                                                    formula: None,
                                                },
                                            ));
                                        }
                                        None => {
                                            exceptions.push((
                                                CellRef::new(base + ro, col),
                                                Cell {
                                                    value: Value::Number(n),
                                                    formula: None,
                                                },
                                            ));
                                            clear_other.push(CellRef::new(dst_r, col));
                                        }
                                    }
                                }
                            }
                        }
                        _ => {
                            let rmask = slab.row_mask();
                            for w in 0..4usize {
                                let mut bits = rmask[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let ro = (w as u32) * 64 + tz;
                                    let Some(cell) = slab.get_view(ro) else {
                                        continue;
                                    };
                                    let dst_r = (i64::from(base + ro) + d_inv) as u32;
                                    let op = dst_r / crate::store::PAGE_ROWS;
                                    let oro = dst_r % crate::store::PAGE_ROWS;
                                    let oslab = if op == p_lo { oslab_lo } else { oslab_hi };
                                    let prior = oslab.and_then(|s| s.get_view(oro));
                                    match prior {
                                        Some(pv) if !pv.has_formula() && pv.same_stored_value(&cell) => {}
                                        Some(_) => {
                                            exceptions.push((
                                                CellRef::new(base + ro, col),
                                                cell.to_cell(),
                                            ));
                                        }
                                        None => {
                                            exceptions.push((
                                                CellRef::new(base + ro, col),
                                                cell.to_cell(),
                                            ));
                                            clear_other.push(CellRef::new(dst_r, col));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
        }

        let mut cached_other_page: Option<(u32, Option<&std::sync::Arc<crate::store::Page>>)> =
            None;
        let mut get_other = |r: u32, c: u32| -> Option<crate::store::CellView<'_>> {
            let opi = r / crate::store::PAGE_ROWS;
            let oro = r % crate::store::PAGE_ROWS;
            let opage = match cached_other_page {
                Some((p, page_ref)) if p == opi => page_ref,
                _ => {
                    let p_ref = other_cells.page(opi);
                    cached_other_page = Some((opi, p_ref));
                    p_ref
                }
            }?;
            opage.get_view(oro, c)
        };

        for w in 0..4usize {
            let mut bits = page.row_mask[w];
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let ro = w as u32 * 64 + tz;
                let row = base + ro;
                for (col, slab) in page.cols.iter_entries() {
                    let Some(cell) = slab.get_view(ro) else {
                        continue;
                    };
                    let key = CellRef::new(row, col);
                    let spill = !desired.spilled.is_empty() && desired.spilled.contains(&key);
                    if cell.has_formula() {
                        formula_values.push(formula_index, cell.value().as_ref());
                        formula_index += 1;
                    }
                    let origin = map(key, inverse);
                    let prior = origin.and_then(|pos| get_other(pos.row, pos.col));
                    let invertible = origin.is_some_and(|pos| {
                        other.spilled.is_empty() || !other.spilled.contains(&pos)
                    }) && prior.is_some_and(|c| same_mapped_view(c, cell, incoming));
                    if spill || !invertible {
                        exceptions.push((key, cell.to_cell()));
                    }
                    if !spill && let Some(dest) = map(key, toward_other) {
                        let absent = if Some(dest) == origin {
                            prior.is_none()
                        } else {
                            get_other(dest.row, dest.col).is_none()
                        };
                        if absent {
                            clear_other.push(dest);
                        }
                    }
                }
            }
        }
    }
    (exceptions, clear_other, formula_values, formula_index)
}

impl CellHistory {
    /// Record both directions together, sharing column-slab content digests across
    /// unchanged `Arc<ColSlab>` slabs and skipping untouched `Arc::ptr_eq` pages in `O(1)`.
    pub(super) fn pair(
        before: &Sheet,
        after: &Sheet,
        forward: &Shift,
        backward: &Shift,
    ) -> (Self, Self) {
        let mut slab_cache = SlabDigestCache::new();
        let (mut undo, redo_blanks) =
            Self::record_side(before, after, backward, forward, &mut slab_cache);
        let (mut redo, undo_blanks) =
            Self::record_side(after, before, forward, backward, &mut slab_cache);
        undo.exceptions
            .extend(undo_blanks.into_iter().map(|key| (key, Cell::default())));
        redo.exceptions
            .extend(redo_blanks.into_iter().map(|key| (key, Cell::default())));
        (undo, redo)
    }

    fn record_side(
        desired: &Sheet,
        other: &Sheet,
        toward_desired: &Shift,
        toward_other: &Shift,
        slab_cache: &mut SlabDigestCache,
    ) -> (Self, Vec<CellRef>) {
        let incoming = on_sheet(toward_desired, other);
        let inverse = Shift {
            delete: !incoming.delete,
            ..incoming.clone()
        };
        let mut legacy = HashMap::new();
        for &(anchor, rect) in &desired.arrays {
            if !desired.spill_shapes.contains_key(&anchor) {
                legacy.extend(
                    desired
                        .iter_rect_views(rect)
                        .filter(|(k, c)| {
                            *k != anchor && !c.has_formula() && !desired.spilled.contains(k)
                        })
                        .map(|(k, c)| (k, c.to_cell())),
                );
            }
        }
        let hash = input_digest_with_cache(desired, &legacy, Some(slab_cache));

        let mut spilled_pages = std::collections::HashSet::new();
        if !desired.spilled.is_empty() || !other.spilled.is_empty() {
            for k in desired.spilled.iter().chain(other.spilled.iter()) {
                spilled_pages.insert(k.row / crate::store::PAGE_ROWS);
            }
        }

        let rows_axis = incoming.axis == Axis::Row
            && toward_other.axis == Axis::Row
            && incoming.translate.is_none()
            && toward_other.translate.is_none()
            && incoming.col_filter.is_none()
            && toward_other.col_filter.is_none();
        let unchanged_row_bound = if rows_axis {
            incoming.at.min(toward_other.at)
        } else {
            0
        };

        let pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> =
            desired.cells().iter_pages().collect();
        let workers = if desired.cells().len() >= 16_384 && pages.len() >= 4 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
        } else {
            1
        };

        let (exceptions, clear_other, formula_values) = if workers >= 2 {
            let chunk_size = pages.len().div_ceil(workers);
            let incoming_ref = &incoming;
            let inverse_ref = &inverse;
            let spilled_ref = &spilled_pages;
            let parts = std::thread::scope(|scope| {
                let handles: Vec<_> = pages
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            record_page_slice(
                                chunk,
                                desired,
                                other,
                                incoming_ref,
                                inverse_ref,
                                toward_other,
                                spilled_ref,
                                rows_axis,
                                unchanged_row_bound,
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(v) => v,
                        Err(p) => std::panic::resume_unwind(p),
                    })
                    .collect::<Vec<_>>()
            });
            let mut exceptions = Vec::new();
            let mut clear_other = Vec::new();
            let mut formula_values = FormulaValues::default();
            let mut formula_offset = 0usize;
            for (ex, cl, fv, fcount) in parts {
                exceptions.extend(ex);
                clear_other.extend(cl);
                if fcount > 0 {
                    formula_values.extend_shifted(fv, formula_offset);
                    formula_offset += fcount;
                }
            }
            (exceptions, clear_other, formula_values)
        } else {
            let (ex, cl, fv, _) = record_page_slice(
                &pages,
                desired,
                other,
                &incoming,
                &inverse,
                toward_other,
                &spilled_pages,
                rows_axis,
                unchanged_row_bound,
            );
            (ex, cl, fv)
        };
        (
            Self {
                version: desired.cell_version().clone(),
                input_version: desired.cells().input_version.clone(),
                hash,
                legacy,
                exceptions,
                formula_values,
            },
            clear_other,
        )
    }

    pub(super) fn matches(&self, live: &Sheet, expected: &Sheet) -> bool {
        if (*live.cell_version() == self.version
            || live.cells().input_version == self.input_version)
            && live.spilled == expected.spilled
        {
            return true;
        }
        input_digest(live, &self.legacy) == self.hash
            && self.legacy.iter().all(|(k, old)| {
                live.spilled.contains(k)
                    || super::same_input(live.get(k.row, k.col).as_deref(), Some(old))
            })
    }

    pub(super) fn restore(&self, current: &Sheet, shift: &Shift) -> Option<Store> {
        let shift = on_sheet(shift, current);
        let mut store = current.cells().clone();
        for k in &current.spilled {
            store.remove(k.row, k.col);
        }
        store.remap_axis(
            shift.axis == Axis::Row,
            shift.at,
            |v| shift.map(v),
            &mut Default::default(),
        );
        store.rewrite_formulas_parallel(None, |text| {
            let restored = crate::refs::rewrite(text, &shift);
            (restored != text).then(|| restored.into())
        });
        for (k, cell) in &self.exceptions {
            if cell.is_blank() {
                store.remove(k.row, k.col);
            } else {
                store.set(k.row, k.col, cell.clone());
            }
        }
        self.formula_values.restore(&mut store)?;
        Some(store)
    }

    pub(super) fn bytes(&self) -> usize {
        (self.exceptions.capacity() + self.legacy.capacity()) * size_of::<(CellRef, Cell)>()
            + self
                .exceptions
                .iter()
                .map(|(_, c)| super::cell_heap_bytes(c))
                .sum::<usize>()
            + self
                .legacy
                .values()
                .map(super::cell_heap_bytes)
                .sum::<usize>()
            + self.formula_values.bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Workbook,
        formula::{self, FValue},
        structural::{Structural, apply_structural_wb},
    };

    #[test]
    fn paired_history_restores_exceptions_and_holes_with_different_shift_boundaries() {
        let mut before = Sheet::new("Budget");
        for (r, c, n) in [(0, 0, 1.), (1, 1, 2.), (3, 0, 8.), (8, 2, 16.)] {
            before.set(
                r,
                c,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        let mut after = before.clone();
        after.insert_rows(2, 1);
        after.remove(0, 0);
        after.set(
            3,
            4,
            Cell {
                value: Value::Text("new".into()),
                formula: None,
            },
        );
        let forward = Structural::InsertRows { at: 2, n: 1 }.reference_shift();
        let reverse = Structural::DeleteRows { at: 1, n: 1 }.reference_shift();
        let (undo, redo) = CellHistory::pair(&before, &after, &forward, &reverse);
        let restored = undo.restore(&after, &reverse).unwrap();
        assert!(restored.iter().eq(before.iter()));
        let reapplied = redo.restore(&before, &forward).unwrap();
        assert!(reapplied.iter().eq(after.iter()));
        let mut changed = after.clone();
        changed.set(
            20,
            1,
            Cell {
                value: Value::Bool(true),
                formula: None,
            },
        );
        assert!(!redo.matches(&changed, &after));
        changed.remove(20, 1);
        assert!(redo.matches(&changed, &after));
    }

    #[test]
    fn inverse_axis_restores_cached_formula_state_after_later_calculation() {
        let mut wb = Workbook::new_blank();
        for (r, n) in [(0, 3.), (1, 20.), (2, 5.)] {
            wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        formula::set_formula(wb.sheet_mut(0), 0, 1, "=INDIRECT(\"A2\")", FValue::Empty);
        formula::set_formula(wb.sheet_mut(0), 0, 2, "=B1*2", FValue::Empty);
        formula::recalc_all_force(&mut wb);
        let before = wb.sheet(0).clone();
        let op = Structural::DeleteRows { at: 1, n: 1 };
        let snapshot = crate::undo::snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let staged = snapshot.capture_after(&wb);
        let mut stack = crate::undo::UndoStack::new();
        stack.push_structure("delete", snapshot, staged, (0, 0, 0));
        let reverse = Structural::InsertRows { at: 1, n: 1 }.reference_shift();
        let (history, guard) =
            CellHistory::pair(&before, wb.sheet(0), &op.reference_shift(), &reverse);
        let after = wb.sheet(0).clone();
        formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(10.));
        assert!(guard.matches(wb.sheet(0), &after));
        let restored = history.restore(wb.sheet(0), &reverse).unwrap();
        assert_eq!(restored.get(0, 2), before.get(0, 2));
        assert_eq!(restored.get(0, 1), before.get(0, 1));
        let mut manual = wb.clone();
        manual.calc_manual = true;
        stack.undo_workbook(&mut manual, |_, _, _, _| true).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manual-undo.xlsx");
        crate::xlsx::save_atomic(&path, &manual).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).value(0, 2), Value::Number(40.));

        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(777.),
                formula: None,
            },
        );
        assert!(!guard.matches(wb.sheet(0), &after));
    }

    #[test]
    fn compact_formula_cache_stream_handles_mixed_types_and_rejects_mismatched_counts() {
        let mut snapshot = Store::default();
        let values = [
            Value::Bool(true),
            Value::Bool(true),
            Value::Number(-0.),
            Value::Text("note".into()),
            Value::Error(crate::formula::ErrKind::Ref),
            Value::Number(0.),
            Value::Empty,
            Value::Empty,
        ];
        let mut history = FormulaValues::default();
        for (i, v) in values.iter().enumerate() {
            history.push(i, v);
            snapshot.set(
                i as u32,
                2,
                Cell {
                    formula: Some("=1".into()),
                    value: Value::Number(45.),
                },
            );
        }
        history.restore(&mut snapshot).unwrap();
        for (i, v) in values.iter().enumerate() {
            let actual = &snapshot.get(i as u32, 2).unwrap().value;
            match (actual, v) {
                (Value::Number(a), Value::Number(b)) => assert_eq!(a.to_bits(), b.to_bits()),
                _ => assert_eq!(actual, v),
            }
        }
        snapshot.remove(0, 2);
        assert!(history.restore(&mut snapshot).is_none());
    }

    #[test]
    fn input_version_ignores_formula_cache_updates() {
        let mut store = Store::default();
        store.set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=1+1".into()),
            },
        );
        let v0 = store.version.clone();
        let iv0 = store.input_version.clone();
        // Updating cached formula value advances `version`, NOT `input_version`.
        store.set_formula_cache(0, 0, Value::Number(2.0));
        assert_ne!(store.version, v0);
        assert_eq!(store.input_version, iv0);
        // Editing cell formula or input value advances both.
        assert!(store.set_formula_in_place(0, 0, "=1+2".into()));
        assert_ne!(store.input_version, iv0);
        let iv1 = store.input_version.clone();
        store.set(
            0,
            1,
            Cell {
                value: Value::Number(9.0),
                formula: None,
            },
        );
        assert_ne!(store.input_version, iv1);
    }
}
