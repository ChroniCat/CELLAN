//! 动态数组函数：返回二维数组，由 recalc 溢出到相邻单元格。

use super::functions::{int_arg, opt_num, r};
use super::value::Array;
use super::{Arg, ErrKind, FValue};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;

fn arr(a: Array) -> FValue {
    FValue::Array(Arc::new(a))
}

#[inline]
fn unbox_scalar(mut v: &FValue) -> &FValue {
    while let FValue::Array(a) = v {
        v = a.data.first().unwrap_or(&FValue::Empty);
    }
    v
}

fn opt_int_arg(args: &[Arg], i: usize, default: i64) -> Result<i64, ErrKind> {
    match args.get(i) {
        None | Some(Arg::Val(FValue::Empty)) => Ok(default),
        Some(_) => int_arg(args, i),
    }
}

fn opt_bool_arg(args: &[Arg], i: usize, default: bool) -> Result<bool, ErrKind> {
    match args.get(i) {
        None | Some(Arg::Val(FValue::Empty)) => Ok(default),
        Some(a) => a.first().to_bool(),
    }
}

/// Precomputed per-element sort key for `SORT` / `SORTBY` so `collate::formula_text_key`
/// is evaluated at most once per unique text cell (O(N)) rather than twice per O(N log N) comparison,
/// with all text collation bytes packed into a single contiguous arena.
#[derive(Clone, Copy)]
enum FastSortElem {
    Empty,
    Number(f64),
    Text(usize),
    Bool(bool),
    Error,
    Lambda,
}

impl FastSortElem {
    #[inline]
    fn rank(self) -> u8 {
        match self {
            Self::Number(_) => 0,
            Self::Text(_) => 1,
            Self::Bool(_) => 2,
            Self::Error => 3,
            Self::Lambda => 4,
            Self::Empty => 5,
        }
    }
}

struct PrecomputedSortCol {
    elems: Vec<FastSortElem>,
    arena: Vec<u8>,
    // One native-width boundary per distinct encoded text, no added cost for numeric keys.
    text_ends: Vec<usize>,
    desc: bool,
}

impl PrecomputedSortCol {
    fn fits(len: usize, keys: usize) -> bool {
        if len < 16 {
            return false;
        }
        // Bound the optional fixed-size acceleration tables. Variable text
        // bytes have native-width offsets and are independent of this count.
        let limit = crate::capacity::REPORT_LAYOUT_BYTES;
        #[cfg(test)]
        let limit = crate::capacity::expansion_cost::limit("sort.tables", limit);
        crate::capacity::checked_total(size_of::<Self>(), len, size_of::<FastSortElem>(), limit)
            .and_then(|bytes| crate::capacity::checked_total(0, keys, bytes, limit))
            .is_some()
    }

    fn build<'a>(len: usize, desc: bool, mut at: impl FnMut(usize) -> &'a FValue) -> Self {
        #[cfg(test)]
        crate::capacity::expansion_cost::add("sort.elements", len);
        let mut elems = Vec::with_capacity(len);
        let mut arena = Vec::new();
        let mut text_ends = Vec::new();
        // Pointer-dedup cache for repeated `Arc<str>` values (e.g. DictText / category columns).
        let mut seen: super::fxhash::FxHashMap<(usize, usize), usize> =
            super::fxhash::FxHashMap::default();
        for i in 0..len {
            let elem = match unbox_scalar(at(i)) {
                FValue::Empty | FValue::Array(_) => FastSortElem::Empty,
                FValue::Number(n) => FastSortElem::Number(if *n == 0.0 { 0.0 } else { *n }),
                FValue::Text(s) => {
                    let pkey = (s.as_ptr() as usize, s.len());
                    let id = if let Some(&span) = seen.get(&pkey) {
                        span
                    } else {
                        let key = crate::collate::formula_text_key(s, false);
                        let id = text_ends.len();
                        arena.extend_from_slice(&key);
                        text_ends.push(arena.len());
                        if seen.len() < 4096 {
                            seen.insert(pkey, id);
                        }
                        id
                    };
                    FastSortElem::Text(id)
                }
                FValue::Bool(b) => FastSortElem::Bool(*b),
                FValue::Error(_) => FastSortElem::Error,
                FValue::Lambda(_) => FastSortElem::Lambda,
            };
            elems.push(elem);
        }
        Self { elems, arena, text_ends, desc }
    }

    #[inline]
    fn text_key(&self, id: usize) -> &[u8] {
        let start = if id == 0 { 0 } else { self.text_ends[id - 1] };
        &self.arena[start..self.text_ends[id]]
    }

    #[inline]
    fn cmp_idx(&self, a: usize, b: usize) -> Ordering {
        let ea = self.elems[a];
        let eb = self.elems[b];
        match (matches!(ea, FastSortElem::Empty), matches!(eb, FastSortElem::Empty)) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        let ra = ea.rank();
        let rb = eb.rank();
        let ord = if ra != rb {
            ra.cmp(&rb)
        } else {
            match (ea, eb) {
                (FastSortElem::Number(x), FastSortElem::Number(y)) => x.total_cmp(&y),
                (FastSortElem::Text(x), FastSortElem::Text(y)) => self.text_key(x).cmp(self.text_key(y)),
                (FastSortElem::Bool(x), FastSortElem::Bool(y)) => x.cmp(&y),
                _ => Ordering::Equal,
            }
        };
        if self.desc { ord.reverse() } else { ord }
    }
}

/// Excel `SORT` / `SORTBY` strict total weak order:
/// - Non-blank types order as `Number < Text (case-insensitive) < Bool < Error`, reversed when `desc == true`.
/// - Blank cells (`FValue::Empty`) are ALWAYS sorted last in both ascending and descending order.
/// Avoids transitivity cycles and error-equality breaks in `FValue::compare`.
fn sort_key_cmp_dir(a: &FValue, b: &FValue, desc: bool) -> Ordering {
    let a = unbox_scalar(a);
    let b = unbox_scalar(b);
    match (matches!(a, FValue::Empty), matches!(b, FValue::Empty)) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    fn rank(v: &FValue) -> u8 {
        match v {
            FValue::Number(_) => 0,
            FValue::Text(_) => 1,
            FValue::Bool(_) => 2,
            FValue::Error(_) => 3,
            FValue::Lambda(_) => 4,
            FValue::Empty | FValue::Array(_) => 5,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    let ord = if ra != rb {
        ra.cmp(&rb)
    } else {
        match (a, b) {
            (FValue::Number(x), FValue::Number(y)) => {
                let x = if *x == 0.0 { 0.0 } else { *x };
                let y = if *y == 0.0 { 0.0 } else { *y };
                x.total_cmp(&y)
            }
            (FValue::Text(x), FValue::Text(y)) => super::value::compare_text(x, y),
            (FValue::Bool(x), FValue::Bool(y)) => x.cmp(y),
            _ => Ordering::Equal,
        }
    };
    if desc { ord.reverse() } else { ord }
}

fn filter_if_empty(args: &[Arg]) -> Result<FValue, ErrKind> {
    match args.get(2) {
        Some(Arg::Range { values, rows, cols }) => {
            if *rows == 1 && *cols == 1 {
                Ok(values.first().cloned().unwrap_or(FValue::Empty))
            } else {
                Ok(arr(Array::from_shared(*rows, *cols, values.clone())))
            }
        }
        Some(Arg::Val(v)) => Ok(v.clone()),
        None => Err(ErrKind::Calc),
    }
}

/// The last materialized position represents the unused tail only when the caller
/// has supplied a proven pointwise prefix. Ordinary arrays use their actual size.
pub(super) fn filter(
    args: &[Arg], (rows, cols): (usize, usize), (ir, ic): (usize, usize),
) -> Result<FValue, ErrKind> {
    let source = args.first().ok_or(ErrKind::Value)?;
    if let Arg::Val(FValue::Error(e)) = source { return Err(*e); }
    let (mr, mc, data) = source.grid_slice();
    if mr == 0 || mc == 0 || mr > rows || mc > cols { return Err(ErrKind::Value); }
    let result = select_filter_cells((rows, cols), (ir, ic), args.get(1).ok_or(ErrKind::Value)?,
        |r, c| data[r.min(mr - 1) * mc + c.min(mc - 1)].clone())?;
    match result {
        Some(value) => Ok(value),
        None => filter_if_empty(args),
    }
}

/// Validate the declared shape before expanding a compact mask. Read only the
/// selected source cells, so even a full-sheet input can produce a small spill.
pub(super) fn select_filter_cells(
    (rows, cols): (usize, usize),
    (ir, ic): (usize, usize),
    mask: &Arg,
    mut read: impl FnMut(usize, usize) -> FValue,
) -> Result<Option<FValue>, ErrKind> {
    if let Arg::Val(FValue::Error(e)) = mask { return Err(*e); }
    let include = mask.slice();
    let by_row = ic == 1 && ir == rows;
    if !by_row && !(ir == 1 && ic == cols) { return Err(ErrKind::Value); }
    let length = if by_row { rows } else { cols };
    if include.is_empty() || include.len() > length { return Err(ErrKind::Value); }
    let mut keep = Vec::new();
    for (index, value) in include.iter().enumerate() {
        if value.to_bool()? { keep.push(index); }
    }
    let tail = if keep.last() == Some(&(include.len() - 1)) {
        include.len()..length
    } else {
        length..length
    };
    let count = keep.len() + tail.len();
    if count == 0 { return Ok(None); }
    let (out_rows, out_cols) = if by_row { (count, cols) } else { (rows, count) };
    let total = super::checked_array_len(out_rows, out_cols, super::MAX_ARRAY_CELLS)?;
    let mut out = Vec::with_capacity(total);
    let indices = keep.iter().copied().chain(tail);
    if by_row {
        for row in indices {
            out.extend((0..cols).map(|col| read(row, col)));
        }
    } else {
        for row in 0..rows {
            out.extend(indices.clone().map(|col| read(row, col)));
        }
    }
    Ok(Some(arr(Array::new(out_rows, out_cols, out))))
}

pub(super) fn sequence_shape(args: &[Arg]) -> Result<(usize, usize, usize), ErrKind> {
    let rows = int_arg(args, 0)?;
    let cols = opt_int_arg(args, 1, 1)?;
    if rows < 0 || cols < 0 {
        return Err(ErrKind::Value);
    }
    if rows == 0 || cols == 0 {
        return Err(ErrKind::Calc);
    }
    let rows = usize::try_from(rows).map_err(|_| ErrKind::Num)?;
    let cols = usize::try_from(cols).map_err(|_| ErrKind::Num)?;
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    Ok((rows, cols, total))
}

pub fn call_array(name: &str, args: &[Arg]) -> Option<FValue> {
    let v = match name {
        "SEQUENCE" => r(|| {
            let (rows, cols, total) = sequence_shape(args)?;
            let start = opt_num(args, 2, 1.0)?;
            let step = opt_num(args, 3, 1.0)?;
            let mut data = Vec::with_capacity(total);
            for i in 0..total {
                data.push(FValue::number(start + step * i as f64));
            }
            Ok(arr(Array::new(rows, cols, data)))
        }),
        "RANDARRAY" => r(|| {
            let rows_i = opt_int_arg(args, 0, 1)?;
            let cols_i = opt_int_arg(args, 1, 1)?;
            if rows_i <= 0 || cols_i <= 0 {
                return Err(ErrKind::Calc);
            }
            let rows = usize::try_from(rows_i).map_err(|_| ErrKind::Num)?;
            let cols = usize::try_from(cols_i).map_err(|_| ErrKind::Num)?;
            let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
            let min = opt_num(args, 2, 0.0)?;
            let max = opt_num(args, 3, 1.0)?;
            let whole = opt_bool_arg(args, 4, false)?;
            if min > max {
                return Err(ErrKind::Value);
            }
            let mut data = Vec::with_capacity(total);
            for _ in 0..total {
                let t = pseudo_random();
                let val = if whole {
                    let lo = min.ceil();
                    let hi = max.floor();
                    if lo > hi {
                        return Err(ErrKind::Value);
                    }
                    (lo + ((hi - lo + 1.0) * t).floor()).min(hi)
                } else {
                    min + (max - min) * t
                };
                data.push(FValue::number(val));
            }
            Ok(arr(Array::new(rows, cols, data)))
        }),
        "TRANSPOSE" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
            if data.len() < total {
                return Err(ErrKind::Value);
            }
            let mut out = vec![FValue::Empty; total];
            for r0 in 0..rows {
                for c0 in 0..cols {
                    out[c0 * rows + r0] = data[r0 * cols + c0].clone();
                }
            }
            Ok(arr(Array::new(cols, rows, out)))
        }),
        "UNIQUE" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let by_col = opt_bool_arg(args, 1, false)?;
            let once = opt_bool_arg(args, 2, false)?;
            let (lines, width) = if by_col { (cols, rows) } else { (rows, cols) };
            let index = |line: usize, offset: usize| {
                if by_col { offset * cols + line } else { line * cols + offset }
            };

            #[derive(Clone, PartialEq, Eq, Hash)]
            enum UniqueAtom<'a> {
                Empty,
                Num(u64),
                Text(Cow<'a, str>),
                Unpaired(Vec<u16>),
                Bool(bool),
                Err(ErrKind),
                Func,
            }

            #[inline]
            fn atom_of(v: &FValue) -> UniqueAtom<'_> {
                match unbox_scalar(v) {
                    FValue::Empty => UniqueAtom::Empty,
                    FValue::Number(n) => {
                        let c = if *n == 0.0 { 0.0 } else { *n };
                        UniqueAtom::Num(c.to_bits())
                    }
                    FValue::Text(s) => {
                        if s.unpaired_units().is_some() {
                            let folded = super::casing::lower(s);
                            return UniqueAtom::Unpaired(folded.utf16().into_owned());
                        }
                        let raw = s.as_ref();
                        if raw.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
                            UniqueAtom::Text(Cow::Borrowed(raw))
                        } else if raw.is_ascii() {
                            UniqueAtom::Text(Cow::Owned(raw.to_ascii_lowercase()))
                        } else {
                            UniqueAtom::Text(Cow::Owned(raw.to_lowercase()))
                        }
                    }
                    FValue::Bool(b) => UniqueAtom::Bool(*b),
                    FValue::Error(e) => UniqueAtom::Err(*e),
                    FValue::Lambda(_) => UniqueAtom::Func,
                    FValue::Array(_) => unreachable!(),
                }
            }

            let mut keep = Vec::with_capacity(lines);
            let mut repeated = vec![false; if once { lines } else { 0 }];
            if width == 1 {
                let mut first: super::fxhash::FxHashMap<UniqueAtom<'_>, usize> =
                    super::fxhash::FxHashMap::default();
                for line in 0..lines {
                    let k = atom_of(&data[index(line, 0)]);
                    let first_line = *first.entry(k).or_insert(line);
                    if first_line == line {
                        keep.push(line);
                    } else if once {
                        repeated[first_line] = true;
                    }
                }
            } else if width <= 4 {
                let mut first: super::fxhash::FxHashMap<[UniqueAtom<'_>; 4], usize> =
                    super::fxhash::FxHashMap::default();
                for line in 0..lines {
                    let mut k: [UniqueAtom<'_>; 4] = std::array::from_fn(|_| UniqueAtom::Empty);
                    for offset in 0..width {
                        k[offset] = atom_of(&data[index(line, offset)]);
                    }
                    let first_line = *first.entry(k).or_insert(line);
                    if first_line == line {
                        keep.push(line);
                    } else if once {
                        repeated[first_line] = true;
                    }
                }
            } else {
                let mut first: super::fxhash::FxHashMap<Vec<UniqueAtom<'_>>, usize> =
                    super::fxhash::FxHashMap::default();
                let mut scratch = Vec::with_capacity(width);
                for line in 0..lines {
                    scratch.clear();
                    for offset in 0..width {
                        scratch.push(atom_of(&data[index(line, offset)]));
                    }
                    if let Some(&first_line) = first.get(&scratch) {
                        if once {
                            repeated[first_line] = true;
                        }
                    } else {
                        first.insert(scratch.clone(), line);
                        keep.push(line);
                    }
                }
            }
            if once {
                keep.retain(|&line| !repeated[line]);
            }
            if keep.is_empty() || width == 0 {
                return Err(ErrKind::Calc);
            }
            let mut out = Vec::with_capacity(keep.len() * width);
            if by_col {
                for row in 0..rows {
                    out.extend(keep.iter().map(|&col| data[row * cols + col].clone()));
                }
                Ok(arr(Array::new(rows, keep.len(), out)))
            } else {
                for &row in &keep {
                    out.extend_from_slice(&data[row * cols..(row + 1) * cols]);
                }
                Ok(arr(Array::new(keep.len(), cols, out)))
            }
        }),
        "SORT" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            if rows == 0 || cols == 0 {
                return Err(ErrKind::Value);
            }
            let by_col = opt_bool_arg(args, 3, false)?;
            let limit = if by_col { rows } else { cols };
            let indices: Vec<usize> = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let (ir, ic, slice) = a.grid_slice();
                    if ir > 1 && ic > 1 {
                        return Err(ErrKind::Value);
                    }
                    let mut out = Vec::with_capacity(slice.len());
                    for v in slice.iter() {
                        let n = v.to_number()?;
                        if !n.is_finite() {
                            return Err(ErrKind::Value);
                        }
                        let k = n.trunc() as i64;
                        if k < 1 || k as usize > limit {
                            return Err(ErrKind::Value);
                        }
                        out.push((k - 1) as usize);
                    }
                    if out.is_empty() {
                        return Err(ErrKind::Value);
                    }
                    out
                }
                _ => vec![0],
            };
            let orders: Vec<bool> = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let (or, oc, slice) = a.grid_slice();
                    if or > 1 && oc > 1 {
                        return Err(ErrKind::Value);
                    }
                    let mut out = Vec::with_capacity(slice.len());
                    for v in slice.iter() {
                        let n = v.to_number()?;
                        if !n.is_finite() {
                            return Err(ErrKind::Value);
                        }
                        let o = n.trunc() as i64;
                        if o != 1 && o != -1 {
                            return Err(ErrKind::Value);
                        }
                        out.push(o < 0);
                    }
                    if out.is_empty() {
                        return Err(ErrKind::Value);
                    }
                    out
                }
                _ => vec![false],
            };
            if orders.len() != 1 && orders.len() != indices.len() {
                return Err(ErrKind::Value);
            }
            // A repeated index can only compare rows tied on its first occurrence.
            // Validate all directions before removing redundant comparison keys.
            let mut keys = Vec::new();
            let mut seen = super::fxhash::FxHashSet::default();
            for (ki, &idx) in indices.iter().enumerate() {
                if seen.insert(idx) {
                    keys.push((idx, orders.get(ki).copied().unwrap_or(orders[0])));
                }
            }
            if by_col {
                let mut order: Vec<usize> = (0..cols).collect();
                if PrecomputedSortCol::fits(cols, keys.len()) {
                    let pre: Vec<PrecomputedSortCol> = keys
                        .iter()
                        .map(|&(idx, desc)| {
                            PrecomputedSortCol::build(cols, desc, |c| &data[idx * cols + c])
                        })
                        .collect();
                    order.sort_by(|&a, &b| {
                        for col in &pre {
                            let ord = col.cmp_idx(a, b);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        Ordering::Equal
                    });
                } else {
                    order.sort_by(|&a, &b| {
                        for &(idx, desc) in &keys {
                            let ord = sort_key_cmp_dir(&data[idx * cols + a], &data[idx * cols + b], desc);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        Ordering::Equal
                    });
                }
                let mut out = Vec::with_capacity(rows * cols);
                for i in 0..rows {
                    for &c in &order {
                        out.push(data[i * cols + c].clone());
                    }
                }
                Ok(arr(Array::new(rows, cols, out)))
            } else {
                let mut order: Vec<usize> = (0..rows).collect();
                if PrecomputedSortCol::fits(rows, keys.len()) {
                    let pre: Vec<PrecomputedSortCol> = keys
                        .iter()
                        .map(|&(idx, desc)| {
                            PrecomputedSortCol::build(rows, desc, |r| &data[r * cols + idx])
                        })
                        .collect();
                    order.sort_by(|&a, &b| {
                        for col in &pre {
                            let ord = col.cmp_idx(a, b);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        Ordering::Equal
                    });
                } else {
                    order.sort_by(|&a, &b| {
                        for &(idx, desc) in &keys {
                            let ord = sort_key_cmp_dir(&data[a * cols + idx], &data[b * cols + idx], desc);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        Ordering::Equal
                    });
                }
                let mut out = Vec::with_capacity(rows * cols);
                for &row in &order {
                    out.extend_from_slice(&data[row * cols..(row + 1) * cols]);
                }
                Ok(arr(Array::new(rows, cols, out)))
            }
        }),
        "SORTBY" => r(|| {
            let array = args.first().ok_or(ErrKind::Value)?;
            if args.len() < 2 {
                return Err(ErrKind::Value);
            }
            if let Arg::Val(FValue::Error(e)) = array {
                return Err(*e);
            }
            let (rows, cols, data) = array.grid_slice();
            if rows == 0 || cols == 0 {
                return Err(ErrKind::Value);
            }
            let (br0, bc0, _) = args[1].grid_slice();
            let is_row_key = bc0 == 1 && br0 == rows;
            let is_col_key = br0 == 1 && bc0 == cols;
            if !is_row_key && !is_col_key {
                if rows == 1
                    && cols == 1
                    && let FValue::Error(e) = unbox_scalar(&data[0])
                {
                    return Err(*e);
                }
                return Err(ErrKind::Value);
            }
            let by_col = is_col_key && !is_row_key;
            let expected_len = if by_col { cols } else { rows };
            let mut keys: Vec<(&[FValue], bool)> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let (kr, kc, _) = args[i].grid_slice();
                let valid = if by_col {
                    kr == 1 && kc == expected_len
                } else {
                    kc == 1 && kr == expected_len
                };
                if !valid {
                    return Err(ErrKind::Value);
                }
                let desc = match args.get(i + 1) {
                    Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                        let (sr, sc, _) = a.grid_slice();
                        if sr != 1 || sc != 1 {
                            return Err(ErrKind::Value);
                        }
                        let n = a.first().to_number()?;
                        if !n.is_finite() {
                            return Err(ErrKind::Value);
                        }
                        let o = n.trunc() as i64;
                        if o != 1 && o != -1 {
                            return Err(ErrKind::Value);
                        }
                        o < 0
                    }
                    _ => false,
                };
                keys.push((args[i].slice(), desc));
                i += 2;
            }
            let mut order: Vec<usize> = (0..expected_len).collect();
            if PrecomputedSortCol::fits(expected_len, keys.len()) {
                let pre: Vec<PrecomputedSortCol> = keys
                    .iter()
                    .map(|&(by, desc)| {
                        PrecomputedSortCol::build(expected_len, desc, |idx| {
                            by.get(idx).unwrap_or(&FValue::Empty)
                        })
                    })
                    .collect();
                order.sort_by(|&a, &b| {
                    for col in &pre {
                        let ord = col.cmp_idx(a, b);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    Ordering::Equal
                });
            } else {
                order.sort_by(|&a, &b| {
                    for &(by, desc) in &keys {
                        let va = by.get(a).unwrap_or(&FValue::Empty);
                        let vb = by.get(b).unwrap_or(&FValue::Empty);
                        let ord = sort_key_cmp_dir(va, vb, desc);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    Ordering::Equal
                });
            }
            if by_col {
                let mut out = Vec::with_capacity(rows * cols);
                for r0 in 0..rows {
                    for &c in &order {
                        out.push(data[r0 * cols + c].clone());
                    }
                }
                Ok(arr(Array::new(rows, cols, out)))
            } else {
                let mut out = Vec::with_capacity(rows * cols);
                for &row in &order {
                    out.extend_from_slice(&data[row * cols..(row + 1) * cols]);
                }
                Ok(arr(Array::new(rows, cols, out)))
            }
        }),
        "FILTER" => r(|| {
            let source = args.first().ok_or(ErrKind::Value)?;
            let include = args.get(1).ok_or(ErrKind::Value)?;
            filter(args, super::functions::range_dims(source), super::functions::range_dims(include))
        }),
        "TAKE" | "DROP" => r(|| {
            let array = args.first().ok_or(ErrKind::Value)?;
            if let Arg::Val(FValue::Error(e)) = array { return Err(*e); }
            let (rows, cols, data) = array.grid_slice();
            if args.len() < 2 {
                return Err(ErrKind::Value);
            }
            let opt_rows = match args.get(1) {
                None | Some(Arg::Val(FValue::Empty)) => None,
                Some(_) => Some(int_arg(args, 1)?),
            };
            let opt_cols = match args.get(2) {
                None | Some(Arg::Val(FValue::Empty)) => None,
                Some(_) => Some(int_arg(args, 2)?),
            };
            let pick = |opt: Option<i64>, total: usize| -> Result<(usize, usize), ErrKind> {
                match opt {
                    None => Ok((0, total)),
                    Some(0) => {
                        if name == "TAKE" {
                            Err(ErrKind::Calc)
                        } else {
                            Ok((0, total))
                        }
                    }
                    Some(n) if n > 0 => {
                        let k = (n as usize).min(total);
                        if name == "TAKE" { Ok((0, k)) } else { Ok((k, total)) }
                    }
                    Some(n) => {
                        let k = (n.unsigned_abs() as usize).min(total);
                        if name == "TAKE" {
                            Ok((total - k, total))
                        } else {
                            Ok((0, total - k))
                        }
                    }
                }
            };
            let (r0, r1) = pick(opt_rows, rows)?;
            let (c0, c1) = pick(opt_cols, cols)?;
            let rs = r1.saturating_sub(r0);
            let cs = c1.saturating_sub(c0);
            if rs == 0 || cs == 0 {
                return Err(ErrKind::Calc);
            }
            let mut out = Vec::with_capacity(rs * cs);
            if c0 == 0 && c1 == cols {
                out.extend_from_slice(&data[r0 * cols..r1 * cols]);
            } else {
                for i in r0..r1 {
                    out.extend_from_slice(&data[i * cols + c0..i * cols + c1]);
                }
            }
            Ok(arr(Array::new(rs, cs, out)))
        }),
        "HSTACK" => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            let grids: Vec<_> = args.iter().map(|a| a.grid_slice()).collect();
            let rows = grids.iter().map(|g| g.0).max().unwrap_or(0);
            let cols = grids.iter().try_fold(0usize, |acc, g| acc.checked_add(g.1)).ok_or(ErrKind::Num)?;
            let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
            let mut out = vec![FValue::Error(ErrKind::Na); total];
            let mut c_off = 0;
            for (gr, gc, gd) in &grids {
                for i in 0..*gr {
                    out[i * cols + c_off..i * cols + c_off + *gc]
                        .clone_from_slice(&gd[i * gc..(i + 1) * gc]);
                }
                c_off += gc;
            }
            Ok(arr(Array::new(rows, cols, out)))
        }),
        "VSTACK" => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            let grids: Vec<_> = args.iter().map(|a| a.grid_slice()).collect();
            let cols = grids.iter().map(|g| g.1).max().unwrap_or(0);
            let rows = grids.iter().try_fold(0usize, |acc, g| acc.checked_add(g.0)).ok_or(ErrKind::Num)?;
            let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
            let mut out = vec![FValue::Error(ErrKind::Na); total];
            let mut r_off = 0;
            for (gr, gc, gd) in &grids {
                for i in 0..*gr {
                    out[(r_off + i) * cols..(r_off + i) * cols + *gc]
                        .clone_from_slice(&gd[i * gc..(i + 1) * gc]);
                }
                r_off += gr;
            }
            Ok(arr(Array::new(rows, cols, out)))
        }),
        "CHOOSECOLS" | "CHOOSEROWS" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            if args.len() < 2 || rows == 0 || cols == 0 {
                return Err(ErrKind::Value);
            }
            let mut idx: Vec<i64> = Vec::new();
            for a in args.iter().skip(1) {
                for v in a.slice() {
                    let n = v.to_number()?;
                    if !n.is_finite() {
                        return Err(ErrKind::Value);
                    }
                    let k = n.trunc() as i64;
                    if k == 0 {
                        return Err(ErrKind::Value);
                    }
                    idx.push(k);
                }
            }
            if idx.is_empty() {
                return Err(ErrKind::Value);
            }
            if name == "CHOOSECOLS" {
                let cols_i = cols as i64;
                let mut cols_checked = Vec::with_capacity(idx.len());
                for &k in &idx {
                    if k < -cols_i || k > cols_i {
                        return Err(ErrKind::Value);
                    }
                    let c = if k < 0 { cols_i + k } else { k - 1 };
                    cols_checked.push(c as usize);
                }
                let total = super::checked_array_len(rows, cols_checked.len(), super::MAX_ARRAY_CELLS)?;
                let mut out = Vec::with_capacity(total);
                for i in 0..rows {
                    let base = i * cols;
                    for &c in &cols_checked {
                        out.push(data[base + c].clone());
                    }
                }
                Ok(arr(Array::new(rows, cols_checked.len(), out)))
            } else {
                let rows_i = rows as i64;
                let mut rows_checked = Vec::with_capacity(idx.len());
                for &k in &idx {
                    if k < -rows_i || k > rows_i {
                        return Err(ErrKind::Value);
                    }
                    let rr = if k < 0 { rows_i + k } else { k - 1 };
                    rows_checked.push(rr as usize);
                }
                let total = super::checked_array_len(rows_checked.len(), cols, super::MAX_ARRAY_CELLS)?;
                let mut out = Vec::with_capacity(total);
                for rr in rows_checked {
                    let start = rr * cols;
                    out.extend_from_slice(&data[start..start + cols]);
                }
                Ok(arr(Array::new(idx.len(), cols, out)))
            }
        }),
        "TOROW" | "TOCOL" => r(|| {
            let first_arg = args.first().ok_or(ErrKind::Value)?;
            let (rows, cols, data) = first_arg.grid_slice();
            let ignore = opt_int_arg(args, 1, 0)?;
            if !(0..=3).contains(&ignore) {
                return Err(ErrKind::Value);
            }
            let scan_by_col = opt_bool_arg(args, 2, false)?;
            let keep = |v: &FValue| -> bool {
                match ignore {
                    1 => !matches!(v, FValue::Empty),
                    2 => !v.is_error(),
                    3 => !matches!(v, FValue::Empty) && !v.is_error(),
                    _ => true,
                }
            };
            let mut v = Vec::with_capacity(rows * cols);
            if scan_by_col {
                for c in 0..cols {
                    for r0 in 0..rows {
                        let item = &data[r0 * cols + c];
                        if keep(item) {
                            v.push(item.clone());
                        }
                    }
                }
            } else {
                for item in data.iter() {
                    if keep(item) {
                        v.push(item.clone());
                    }
                }
            }
            if v.is_empty() {
                return Err(ErrKind::Calc);
            }
            let len = v.len();
            if name == "TOCOL" {
                Ok(arr(Array::new(len, 1, v)))
            } else {
                Ok(arr(Array::new(1, len, v)))
            }
        }),
        "EXPAND" => r(|| {
            let array = args.first().ok_or(ErrKind::Value)?;
            match array {
                Arg::Val(FValue::Error(e)) => return Err(*e),
                Arg::Range {
                    values,
                    rows: 1,
                    cols: 1,
                } => {
                    if let Some(FValue::Error(e)) = values.first() {
                        return Err(*e);
                    }
                }
                _ => {}
            }
            let (rows, cols, data) = array.grid_slice();
            let req_rows = opt_int_arg(args, 1, rows as i64)?;
            let req_cols = opt_int_arg(args, 2, cols as i64)?;
            if req_rows < rows as i64 || req_cols < cols as i64 || req_rows <= 0 || req_cols <= 0 {
                return Err(ErrKind::Value);
            }
            let new_rows = usize::try_from(req_rows).map_err(|_| ErrKind::Num)?;
            let new_cols = usize::try_from(req_cols).map_err(|_| ErrKind::Num)?;
            let total = super::checked_array_len(new_rows, new_cols, super::MAX_ARRAY_CELLS)?;
            let pad = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first(),
                _ => FValue::Error(ErrKind::Na),
            };
            let mut out = vec![pad; total];
            for i in 0..rows {
                out[i * new_cols..i * new_cols + cols]
                    .clone_from_slice(&data[i * cols..(i + 1) * cols]);
            }
            Ok(arr(Array::new(new_rows, new_cols, out)))
        }),
        "MMULT" => r(|| {
            let (r1, c1, d1) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let (r2, c2, d2) = args.get(1).ok_or(ErrKind::Value)?.grid_slice();
            if r1 == 0 || c1 == 0 || r2 == 0 || c2 == 0 || c1 != r2 {
                for v in d1.iter().chain(d2.iter()) {
                    if let FValue::Error(e) = unbox_scalar(v) {
                        return Err(*e);
                    }
                }
                return Err(ErrKind::Value);
            }
            let out_total = super::checked_array_len(r1, c2, super::MAX_ARRAY_CELLS)?;
            let strict_num = |v: &FValue| -> Result<f64, ErrKind> {
                match unbox_scalar(v) {
                    FValue::Number(n) => Ok(*n),
                    FValue::Error(e) => Err(*e),
                    _ => Err(ErrKind::Value),
                }
            };
            let mut n1 = Vec::with_capacity(r1 * c1);
            for v in d1.iter() {
                n1.push(strict_num(v)?);
            }
            let mut n2_t = vec![0.0; c2 * r2];
            for r in 0..r2 {
                for c in 0..c2 {
                    n2_t[c * r2 + r] = strict_num(&d2[r * c2 + c])?;
                }
            }
            let mut out = Vec::with_capacity(out_total);
            for i in 0..r1 {
                let row = &n1[i * c1..(i + 1) * c1];
                for j in 0..c2 {
                    let col = &n2_t[j * c1..(j + 1) * c1];
                    let mut dot = super::OrderedDot::default();
                    dot.extend(row, col);
                    out.push(FValue::number(dot.total()));
                }
            }
            Ok(arr(Array::new(r1, c2, out)))
        }),
        _ => return None,
    };
    Some(v)
}

fn pseudo_random() -> f64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static SEED: Cell<u64> = Cell::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(7)
        );
    }
    SEED.with(|s| {
        let mut x = s.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        ((x.wrapping_mul(0x2545F4914F6CDD1D)) >> 11) as f64 / (1u64 << 53) as f64
    })
}
