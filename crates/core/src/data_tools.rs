//! 数据工具：多级排序、删除重复、分列。
//!
//! 排序和去重先生成实际变更，再一次提交；删除重复保留第一次出现；
//! 分列把一格按分隔符拆到右边相邻的列，右边的原有内容会被推开。

use crate::model::{Cell, Sheet, Value};
use crate::sort_filter::{FxHashMap, data_pool, parallel_stable_sort, prefix_u64};
use crate::store::{ColSlab, GatheredColumn, GatheredSlab, NumberSlab, PAGE_ROWS, StyleColumn};
use crate::undo::CellDelta;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

mod row_pictures;
pub use row_pictures::RowPictures;

/// 文本排序方式（Excel 的“排序依据”）
#[derive(Clone, Debug, PartialEq, Default)]
pub enum SortMode {
    /// 码位/字典序（旧行为）
    #[default]
    Default,
    /// 中文拼音序：走系统 zh-CN 排序表，和 Excel 在中文 Windows 上一致
    Pinyin,
    /// 中文笔画序：`assets/stroke_order.bin`（Excel xlStroke 实测顺序）
    Stroke,
    /// 自定义序列（高/中/低）：列表里靠前的排前面，不在列表里的按拼音排在后面
    Custom(Vec<String>),
    /// 按单元格填充色置顶/置底排序
    FillColor(Option<[u8; 3]>),
    /// 按字体颜色置顶/置底排序
    FontColor([u8; 3]),
    Icon { set: String, level: u8 },
}

/// 一个排序键
#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub col: u32,
    pub asc: bool,
    /// true 时大小写不敏感
    pub ignore_case: bool,
    pub mode: SortMode,
}

impl SortKey {
    /// 文本列默认：大小写不敏感、字典序
    pub fn text(col: u32, asc: bool) -> Self {
        Self {
            col,
            asc,
            ignore_case: true,
            mode: SortMode::Default,
        }
    }
}

/// Compact 16-byte `Copy` sort key backed by deduplicated `u32` text ranks.
/// Preserves exact `PreparedKey::compare` semantics (including `Bool` vs `Text` fallback to custom/text).
#[derive(Clone, Copy)]
struct CompactKey {
    /// 0 = Number, 1 = Bool, 2 = Text/Error, 3 = Empty
    kind: u8,
    /// `u32::MAX` when not in `SortMode::Custom`.
    custom: u32,
    /// For Number: `f64::to_bits()`.
    /// For Bool: `(bool_bit << 32) | (text_rank as u64)`.
    /// For Text/Error: `text_rank as u64`.
    payload: u64,
}

impl CompactKey {
    const KIND_NUM: u8 = 0;
    const KIND_BOOL: u8 = 1;
    const KIND_TEXT: u8 = 2;
    const KIND_EMPTY: u8 = 3;

    #[inline]
    fn compare(self, other: Self, ascending: bool) -> Ordering {
        if self.kind == Self::KIND_EMPTY || other.kind == Self::KIND_EMPTY {
            return (self.kind == Self::KIND_EMPTY).cmp(&(other.kind == Self::KIND_EMPTY));
        }
        let order = match (self.kind, other.kind) {
            (Self::KIND_NUM, Self::KIND_NUM) => f64::from_bits(self.payload)
                .partial_cmp(&f64::from_bits(other.payload))
                .unwrap_or(Ordering::Equal),
            (Self::KIND_NUM, _) => Ordering::Less,
            (_, Self::KIND_NUM) => Ordering::Greater,
            (Self::KIND_BOOL, Self::KIND_BOOL) => (self.payload >> 32).cmp(&(other.payload >> 32)),
            _ => self
                .custom
                .cmp(&other.custom)
                .then_with(|| (self.payload as u32).cmp(&(other.payload as u32))),
        };
        if ascending { order } else { order.reverse() }
    }
}

#[inline]
fn hash_bytes_fx(bytes: &[u8]) -> u64 {
    use std::hash::Hasher as _;
    let mut h = crate::sort_filter::FxHasher::default();
    h.write(bytes);
    h.finish()
}

fn build_compact_keys_for_rows(
    sheet: &Sheet,
    rows: &[u32],
    spec: &SortKey,
    custom_ranks: &HashMap<String, usize>,
    _key_cache: &mut crate::collate::SortKeyCache,
) -> Vec<CompactKey> {
    let mut keys = Vec::with_capacity(rows.len());
    let mut ptr_cache: FxHashMap<usize, (u32, u32)> = FxHashMap::default();
    // Flat arena for normalized strings (zero per-unique `String` heap allocation) +
    // hash-to-uid index with rare overflow list for 64-bit hash collisions.
    let mut norm_arena: Vec<u8> = Vec::new();
    let mut norm_spans: Vec<(u32, u32)> = Vec::new();
    let mut custom_per_uid: Vec<u32> = Vec::new();
    let mut hash_dedup: FxHashMap<u64, u32> = FxHashMap::default();
    let mut hash_overflow: Vec<(u64, u32)> = Vec::new();
    let mut scratch = String::new();
    let is_custom = matches!(spec.mode, SortMode::Custom(_));

    let mut intern_text = |raw: &str, shared_ptr: Option<usize>| -> (u32, u32) {
        if let Some(ptr) = shared_ptr
            && let Some(&cached) = ptr_cache.get(&ptr)
        {
            return cached;
        }
        let norm: &str = if !spec.ignore_case
            || (raw.is_ascii() && !raw.bytes().any(|b| b.is_ascii_uppercase()))
        {
            raw
        } else {
            scratch.clear();
            if raw.is_ascii() {
                scratch.extend(raw.bytes().map(|b| b.to_ascii_lowercase() as char));
            } else {
                scratch.push_str(&raw.to_lowercase());
            }
            &scratch
        };
        let nb = norm.as_bytes();
        let h = hash_bytes_fx(nb);
        if let Some(&uid) = hash_dedup.get(&h) {
            let (off, blen) = norm_spans[uid as usize];
            if &norm_arena[off as usize..(off + blen) as usize] == nb {
                let custom = if is_custom { custom_per_uid[uid as usize] } else { u32::MAX };
                if let Some(ptr) = shared_ptr {
                    ptr_cache.insert(ptr, (uid, custom));
                }
                return (uid, custom);
            }
            for &(oh, ouid) in &hash_overflow {
                if oh == h {
                    let (ooff, olen) = norm_spans[ouid as usize];
                    if &norm_arena[ooff as usize..(ooff + olen) as usize] == nb {
                        let custom = if is_custom { custom_per_uid[ouid as usize] } else { u32::MAX };
                        if let Some(ptr) = shared_ptr {
                            ptr_cache.insert(ptr, (ouid, custom));
                        }
                        return (ouid, custom);
                    }
                }
            }
            let off = norm_arena.len() as u32;
            norm_arena.extend_from_slice(nb);
            let uid = norm_spans.len() as u32;
            norm_spans.push((off, nb.len() as u32));
            let custom = if is_custom {
                let c = custom_ranks
                    .get(&norm.trim().to_ascii_lowercase())
                    .map_or(u32::MAX, |&r| r as u32);
                custom_per_uid.push(c);
                c
            } else {
                u32::MAX
            };
            hash_overflow.push((h, uid));
            if let Some(ptr) = shared_ptr {
                ptr_cache.insert(ptr, (uid, custom));
            }
            return (uid, custom);
        }
        let off = norm_arena.len() as u32;
        norm_arena.extend_from_slice(nb);
        let uid = norm_spans.len() as u32;
        norm_spans.push((off, nb.len() as u32));
        let custom = if is_custom {
            let c = custom_ranks
                .get(&norm.trim().to_ascii_lowercase())
                .map_or(u32::MAX, |&r| r as u32);
            custom_per_uid.push(c);
            c
        } else {
            u32::MAX
        };
        hash_dedup.insert(h, uid);
        if let Some(ptr) = shared_ptr {
            ptr_cache.insert(ptr, (uid, custom));
        }
        (uid, custom)
    };

    let mut push_val = |v: &Value, keys: &mut Vec<CompactKey>| {
        match v {
            Value::Number(n) => keys.push(CompactKey {
                kind: CompactKey::KIND_NUM,
                custom: u32::MAX,
                payload: n.to_bits(),
            }),
            Value::Empty => keys.push(CompactKey {
                kind: CompactKey::KIND_EMPTY,
                custom: u32::MAX,
                payload: 0,
            }),
            Value::Text(t) => {
                let shared = (Arc::strong_count(t) > 1)
                    .then(|| Arc::as_ptr(t) as *const () as usize);
                let (uid, custom) = intern_text(t.as_ref(), shared);
                keys.push(CompactKey {
                    kind: CompactKey::KIND_TEXT,
                    custom,
                    payload: uid as u64,
                });
            }
            Value::Bool(b) => {
                let disp = if *b { "TRUE" } else { "FALSE" };
                let (uid, custom) = intern_text(disp, None);
                keys.push(CompactKey {
                    kind: CompactKey::KIND_BOOL,
                    custom,
                    payload: (u64::from(*b) << 32) | (uid as u64),
                });
            }
            Value::Error(e) => {
                let (uid, custom) = intern_text(e.text(), None);
                keys.push(CompactKey {
                    kind: CompactKey::KIND_TEXT,
                    custom,
                    payload: uid as u64,
                });
            }
        }
    };

    // Detect contiguous ascending `rows = first..=last` (always true for primary sort key!)
    // so we can read straight from `ColSlab` pages without 65k `sheet.value_ref` lookups.
    let contiguous = !rows.is_empty()
        && rows.last().unwrap().checked_sub(rows[0]).map_or(false, |d| d as usize + 1 == rows.len())
        && (rows.len() <= 2 || rows.windows(2).all(|w| w[1] == w[0] + 1));

    if contiguous {
        let first = rows[0];
        let last = *rows.last().unwrap();
        let p_lo = first / PAGE_ROWS;
        let p_hi = last / PAGE_ROWS;
        let slabs = sheet.cells().col_page_slices(spec.col, p_lo, p_hi);
        let empty_key = CompactKey {
            kind: CompactKey::KIND_EMPTY,
            custom: u32::MAX,
            payload: 0,
        };
        for (page_idx, slab_opt) in slabs.into_iter().enumerate() {
            let base = (p_lo + page_idx as u32) * PAGE_ROWS;
            let lo = first.saturating_sub(base) as usize;
            let hi = (last - base).min(PAGE_ROWS - 1) as usize;
            let count = hi - lo + 1;
            let Some(slab) = slab_opt else {
                keys.resize(keys.len() + count, empty_key);
                continue;
            };
            let slab_len = slab.len();
            let valid_end = (hi + 1).min(slab_len);
            if lo < valid_end {
                match slab {
                    ColSlab::Numbers(ns) => {
                        if let Some(vals) = ns.contiguous_slice(lo, valid_end) {
                            for &n in vals {
                                keys.push(CompactKey {
                                    kind: CompactKey::KIND_NUM,
                                    custom: u32::MAX,
                                    payload: n.to_bits(),
                                });
                            }
                        } else {
                            for r_off in lo..valid_end {
                                if let Some(n) = ns.get(r_off as u32) {
                                    keys.push(CompactKey {
                                        kind: CompactKey::KIND_NUM,
                                        custom: u32::MAX,
                                        payload: n.to_bits(),
                                    });
                                } else {
                                    keys.push(empty_key);
                                }
                            }
                        }
                    }
                    ColSlab::Values(vs) => {
                        if let Some((codes, dict)) = vs.dict_text() {
                            let mut dict_keys: [Option<CompactKey>; crate::store::DICT_TEXT_TABLE_LEN] =
                                [None; crate::store::DICT_TEXT_TABLE_LEN];
                            for &code in &codes[lo..valid_end] {
                                let ci = code as usize;
                                if ci == 0 {
                                    keys.push(empty_key);
                                } else if let Some(ck) = dict_keys[ci] {
                                    keys.push(ck);
                                } else {
                                    let before_len = keys.len();
                                    push_val(&dict[ci], &mut keys);
                                    dict_keys[ci] = Some(keys[before_len]);
                                }
                            }
                        } else {
                            for r_off in lo..valid_end {
                                if let Some(v) = vs.get_val(r_off) {
                                    push_val(v, &mut keys);
                                } else {
                                    keys.push(empty_key);
                                }
                            }
                        }
                    }
                    ColSlab::Mixed(cs) => {
                        for r_off in lo..valid_end {
                            if let Some(cell) = cs.get_cell(r_off) {
                                push_val(&cell.value, &mut keys);
                            } else {
                                keys.push(empty_key);
                            }
                        }
                    }
                }
            }
            if valid_end <= hi {
                keys.resize(keys.len() + (hi + 1 - valid_end.max(lo)), empty_key);
            }
        }
    } else {
        for &r in rows {
            let v_cow = sheet.value_ref(r, spec.col);
            push_val(v_cow.as_ref(), &mut keys);
        }
    }

    let n_uniques = norm_spans.len();
    if n_uniques > 1 {
        let mut dense_rank = vec![0u32; n_uniques];
        match spec.mode {
            SortMode::Default => {
                let mut uids: Vec<(u64, u32)> = norm_spans
                    .iter()
                    .enumerate()
                    .map(|(id, &(off, blen))| {
                        (prefix_u64(&norm_arena[off as usize..(off + blen) as usize]), id as u32)
                    })
                    .collect();
                let na = norm_arena.as_slice();
                let ns = norm_spans.as_slice();
                parallel_stable_sort(&mut uids, &|a, b| {
                    a.0.cmp(&b.0).then_with(|| {
                        let (oa, la) = ns[a.1 as usize];
                        let (ob, lb) = ns[b.1 as usize];
                        na[oa as usize..(oa + la) as usize]
                            .cmp(&na[ob as usize..(ob + lb) as usize])
                    })
                });
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0 {
                        let (op, lp) = ns[uids[i - 1].1 as usize];
                        let (oc, lc) = ns[uids[i].1 as usize];
                        if na[op as usize..(op + lp) as usize]
                            != na[oc as usize..(oc + lc) as usize]
                        {
                            rank += 1;
                        }
                    }
                    dense_rank[uids[i].1 as usize] = rank;
                }
            }
            SortMode::Stroke => {
                let (key_arena, key_spans) =
                    crate::collate::build_sort_key_arena_from_spans(&norm_arena, &norm_spans);
                let strokes: Vec<Box<[Option<u16>]>> = norm_spans
                    .iter()
                    .map(|&(off, blen)| {
                        let s = std::str::from_utf8(
                            &norm_arena[off as usize..(off + blen) as usize],
                        )
                        .unwrap_or("");
                        s.chars().map(crate::collate::stroke_rank).collect()
                    })
                    .collect();
                let ka = key_arena.as_slice();
                let ks = key_spans.as_slice();
                let sref = strokes.as_slice();
                let cmp_stroke_uid = |a: usize, b: usize| -> Ordering {
                    for (x, y) in sref[a].iter().zip(sref[b].iter()) {
                        match (x, y) {
                            (Some(rx), Some(ry)) if rx != ry => return rx.cmp(ry),
                            (Some(_), Some(_)) => {}
                            _ => {
                                let (oa, la) = ks[a];
                                let (ob, lb) = ks[b];
                                return ka[oa as usize..(oa + la) as usize]
                                    .cmp(&ka[ob as usize..(ob + lb) as usize]);
                            }
                        }
                    }
                    sref[a].len().cmp(&sref[b].len()).then_with(|| {
                        let (oa, la) = ks[a];
                        let (ob, lb) = ks[b];
                        ka[oa as usize..(oa + la) as usize]
                            .cmp(&ka[ob as usize..(ob + lb) as usize])
                    })
                };
                let mut uids: Vec<u32> = (0..n_uniques as u32).collect();
                parallel_stable_sort(&mut uids, &|&a, &b| cmp_stroke_uid(a as usize, b as usize));
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0
                        && cmp_stroke_uid(uids[i - 1] as usize, uids[i] as usize)
                            != Ordering::Equal
                    {
                        rank += 1;
                    }
                    dense_rank[uids[i] as usize] = rank;
                }
            }
            _ => {
                // Pinyin / Custom: batch-compute exact zh-CN sort keys into one flat arena
                // (ASCII fast path + parallel workers on large sets), then sort by (prefix_u64, uid).
                let (key_arena, key_spans) =
                    crate::collate::build_sort_key_arena_from_spans(&norm_arena, &norm_spans);
                let mut uids: Vec<(u64, u32)> = key_spans
                    .iter()
                    .enumerate()
                    .map(|(id, &(off, blen))| {
                        (prefix_u64(&key_arena[off as usize..(off + blen) as usize]), id as u32)
                    })
                    .collect();
                let ka = key_arena.as_slice();
                let ks = key_spans.as_slice();
                parallel_stable_sort(&mut uids, &|a, b| {
                    a.0.cmp(&b.0).then_with(|| {
                        let (oa, la) = ks[a.1 as usize];
                        let (ob, lb) = ks[b.1 as usize];
                        ka[oa as usize..(oa + la) as usize]
                            .cmp(&ka[ob as usize..(ob + lb) as usize])
                    })
                });
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0 {
                        let (op, lp) = ks[uids[i - 1].1 as usize];
                        let (oc, lc) = ks[uids[i].1 as usize];
                        if ka[op as usize..(op + lp) as usize]
                            != ka[oc as usize..(oc + lc) as usize]
                        {
                            rank += 1;
                        }
                    }
                    dense_rank[uids[i].1 as usize] = rank;
                }
            }
        }
        for k in &mut keys {
            match k.kind {
                CompactKey::KIND_TEXT => {
                    k.payload = dense_rank[k.payload as usize] as u64;
                }
                CompactKey::KIND_BOOL => {
                    let b_hi = k.payload & 0xffff_ffff_0000_0000;
                    let uid = (k.payload & 0xffff_ffff) as usize;
                    k.payload = b_hi | (dense_rank[uid] as u64);
                }
                _ => {}
            }
        }
    }
    keys
}

/// Ordered cells to change, suitable for one undo action. Every value is read
/// before mutation, including destinations that were empty before the operation.
pub type LinePermutation = ((u32,u32,u32,u32), bool, Vec<u32>);

#[derive(Debug, Default)]
pub struct RowChanges {
    pub permutation: Option<LinePermutation>,
    pub deltas: Vec<CellDelta>,
    pub notes: crate::undo::NoteUndoEdit,
    pub hidden_rows_user: Vec<(u32, bool, bool)>,
    pub count: usize,
}

/// 规划排序/去重期间矩形区内批注（`notes`）与线程会话（`threads`）的坐标重排差异。
/// 仅在工作表存在批注或线程时扫描，空表零开销。
pub fn plan_reorder_notes(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    order: &[u32],
    horizontal: bool,
) -> crate::undo::NoteUndoEdit {
    plan_reorder_metadata(sheet, sheet_idx, rect, order, horizontal, true)
}

fn plan_reorder_metadata(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    order: &[u32],
    horizontal: bool,
    include_vm: bool,
) -> crate::undo::NoteUndoEdit {
    let mut out = crate::undo::NoteUndoEdit::default();
    let has_vm = include_vm && !sheet.rich_vm.is_empty();
    if sheet.notes.is_empty() && sheet.threads.is_empty() && sheet.hyperlinks.is_empty()
        && sheet.rich.is_empty() && !has_vm
    {
        return out;
    }
    let (r1, c1, r2, c2) = rect;
    if r1 > r2 || c1 > c2 {
        return out;
    }
    let (first, last) = if horizontal { (c1, c2) } else { (r1, r2) };
    let in_rect = |k: &crate::model::CellRef| {
        k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2
    };
    let has_note_in_rect = sheet.notes.keys().any(in_rect);
    let has_thread_in_rect = sheet.threads.keys().any(in_rect);
    if !has_note_in_rect && !has_thread_in_rect && sheet.hyperlinks.is_empty() && sheet.rich.is_empty() && !has_vm
    {
        return out;
    }
    let mut inverse: HashMap<u32, u32> = HashMap::with_capacity(order.len());
    for (i, &src) in order.iter().enumerate() {
        let dst = first + i as u32;
        inverse.insert(src, dst);
    }
    out.links = crate::hyperlinks::reorder_links(sheet, sheet_idx, rect, order, &inverse, horizontal);
    let collect_coords = |keys: Vec<crate::model::CellRef>| -> Vec<(u32, u32)> {
        let mut coords = Vec::with_capacity(keys.len() * 2);
        for k in keys {
            coords.push((k.row, k.col));
            let line = if horizontal { k.col } else { k.row };
            if let Some(&dst_line) = inverse.get(&line) {
                if dst_line <= last {
                    let dst = if horizontal { (k.row, dst_line) } else { (dst_line, k.col) };
                    coords.push(dst);
                }
            }
        }
        coords.sort_unstable();
        coords.dedup();
        coords
    };
    if has_vm {
        let coords = sheet.rich_vm.keys().copied().filter(in_rect).collect();
        for (r, c) in collect_coords(coords) {
            let line = if horizontal { c } else { r };
            let before = sheet.rich_vm.get(&crate::CellRef::new(r, c)).copied();
            let after = order.get((line - first) as usize).and_then(|&src| {
                let from = if horizontal { (r, src) } else { (src, c) };
                sheet.rich_vm.get(&crate::CellRef::new(from.0, from.1)).copied()
            });
            if before != after { out.vm.push((sheet_idx, (r, c), before, after)); }
        }
    }
    if !sheet.rich.is_empty() {
        let coords = sheet.rich.keys().map(|&(r,c)| crate::CellRef::new(r,c)).filter(in_rect).collect();
        for (r,c) in collect_coords(coords) {
            let line = if horizontal { c } else { r };
            let source = order.get((line-first) as usize).map(|&src| if horizontal { (r,src) } else { (src,c) });
            let before = sheet.rich.get(&(r,c));
            let after = source.and_then(|key| sheet.rich.get(&key));
            if before != after { out.rich.push((sheet_idx,(r,c),before.cloned(),after.cloned())); }
        }
    }
    if has_note_in_rect {
        let keys: Vec<_> = sheet.notes.keys().copied().filter(in_rect).collect();
        for (dst_r, dst_c) in collect_coords(keys) {
            let dst_key = crate::model::CellRef::new(dst_r, dst_c);
            let before = sheet.notes.get(&dst_key).cloned();
            let dst_line = if horizontal { dst_c } else { dst_r };
            let src_line = order.get((dst_line - first) as usize).copied();
            let after = src_line.and_then(|sl| {
                let src_key = if horizontal {
                    crate::model::CellRef::new(dst_r, sl)
                } else {
                    crate::model::CellRef::new(sl, dst_c)
                };
                sheet.notes.get(&src_key).cloned().map(|mut n| {
                    n.r = dst_r;
                    n.c = dst_c;
                    n
                })
            });
            if before != after {
                out.notes.push((sheet_idx, (dst_r, dst_c), before, after));
            }
        }
    }
    if has_thread_in_rect {
        let keys: Vec<_> = sheet.threads.keys().copied().filter(in_rect).collect();
        for (dst_r, dst_c) in collect_coords(keys) {
            let dst_key = crate::model::CellRef::new(dst_r, dst_c);
            let before = sheet.threads.get(&dst_key).cloned();
            let dst_line = if horizontal { dst_c } else { dst_r };
            let src_line = order.get((dst_line - first) as usize).copied();
            let after = src_line.and_then(|sl| {
                let src_key = if horizontal {
                    crate::model::CellRef::new(dst_r, sl)
                } else {
                    crate::model::CellRef::new(sl, dst_c)
                };
                sheet.threads.get(&src_key).cloned().map(|mut tc| {
                    tc.r = dst_r;
                    tc.c = dst_c;
                    tc
                })
            });
            if before != after {
                out.threads.push((sheet_idx, (dst_r, dst_c), before, after));
            }
        }
    }
    out.retain_unchanged_note_baselines(|_, k| sheet.notes.get(&k));
    out
}

/// Dense numeric sorts retain one row-major value snapshot and the permutation.
/// Deltas for audit, undo and collaboration are reconstructed in destination order.
pub struct NumericSort {
    pub sheet: usize,
    first_row: u32,
    first_col: u32,
    width: usize,
    values: Vec<f64>,
    styles: Vec<u16>,
    order: Vec<u32>,
}

impl NumericSort {
    /// The general planner handles mixed types, formulas, sparse ranges and column sorts.
    pub fn plan(
        sheet: &Sheet, index: usize, region: (u32, u32, u32, u32), key: u32, asc: bool,
    ) -> Result<Option<Self>, String> {
        Self::plan_with_min_area(sheet, index, region, key, asc, 100_000)
    }

    pub(crate) fn plan_with_min_area(
        sheet: &Sheet, index: usize, region: (u32, u32, u32, u32), key: u32, asc: bool, min_area: u64,
    ) -> Result<Option<Self>, String> {
        let (r1, c1, r2, c2) = region;
        if r1 >= r2 || c1 > c2 || !(c1..=c2).contains(&key) { return Ok(None); }
        let rows = (r2 - r1 + 1) as usize;
        let width = (c2 - c1 + 1) as usize;
        let area = width as u64 * rows as u64;
        if area <= min_area || area > sheet.len() as u64 { return Ok(None); }
        crate::sort_filter::validate_sort_region(sheet, region)?;

        // Fast O(pages * cols) bitmap & slab-kind pre-check: reject trailing blanks, DictText,
        // or formulas in microseconds BEFORE allocating any multi-megabyte row-major buffers!
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        let cells = sheet.cells();
        for pi in p_lo..=p_hi {
            let Some(page) = cells.page(pi) else {
                return Ok(None);
            };
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
            let span_len = hi - lo + 1;
            for c in c1..=c2 {
                let Some(slab) = page.cols.get(c) else {
                    return Ok(None);
                };
                match slab.as_ref() {
                    ColSlab::Numbers(ns) => {
                        if ns.len() <= hi || !NumberSlab::all_present_in(&ns.present, lo, span_len) {
                            return Ok(None);
                        }
                    }
                    ColSlab::Values(vs) => {
                        if vs.is_dict_text()
                            || vs.len() <= hi
                            || !NumberSlab::all_present_in(&vs.present, lo, span_len)
                        {
                            return Ok(None);
                        }
                    }
                    ColSlab::Mixed(cs) => {
                        if cs.len() <= hi
                            || cs.has_formulas()
                            || !NumberSlab::all_present_in(&cs.row_mask(), lo, span_len)
                        {
                            return Ok(None);
                        }
                    }
                }
            }
        }

        let total = rows * width;
        let mut values = vec![0.0f64; total];
        for pi in p_lo..=p_hi {
            let page = cells.page(pi).unwrap();
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
            for c in c1..=c2 {
                let col_off = (c - c1) as usize;
                let slab = page.cols.get(c).unwrap();
                match slab.as_ref() {
                    ColSlab::Numbers(ns) => {
                        if let Some(vals) = ns.contiguous_slice(lo, hi + 1) {
                            for (i, &n) in vals.iter().enumerate() {
                                if !n.is_finite() {
                                    return Ok(None);
                                }
                                let dst_row = (base as usize + lo + i) - r1 as usize;
                                values[dst_row * width + col_off] = n;
                            }
                        } else {
                            for r_off in lo..=hi {
                                let Some(n) = ns.get(r_off as u32) else {
                                    return Ok(None);
                                };
                                if !n.is_finite() {
                                    return Ok(None);
                                }
                                let dst_row = (base as usize + r_off) - r1 as usize;
                                values[dst_row * width + col_off] = n;
                            }
                        }
                    }
                    _ => {
                        for r_off in lo..=hi {
                            let Some(n) = slab.get_f64_plain(r_off as u32) else {
                                return Ok(None);
                            };
                            if !n.is_finite() {
                                return Ok(None);
                            }
                            let dst_row = (base as usize + r_off) - r1 as usize;
                            values[dst_row * width + col_off] = n;
                        }
                    }
                }
            }
        }

        let has_styles = !sheet.styles.is_empty() || !sheet.row_styles.is_empty() || !sheet.col_styles.is_empty();
        let mut styles = Vec::new();
        if has_styles {
            styles.resize(total, 0u16);
            let has_row_styles = !sheet.row_styles.is_empty();
            for c in c1..=c2 {
                let col_off = (c - c1) as usize;
                let col_fb = sheet.col_styles.get(&c).copied().unwrap_or(0);
                for pi in p_lo..=p_hi {
                    let base = pi * PAGE_ROWS;
                    let lo = r1.saturating_sub(base) as usize;
                    let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
                    let sc = sheet.styles.page_col(pi, c);
                    match sc.map(Arc::as_ref) {
                        Some(StyleColumn::Uniform(sid)) => {
                            for r_off in lo..=hi {
                                let dst_row = (base as usize + r_off) - r1 as usize;
                                styles[dst_row * width + col_off] = *sid;
                            }
                        }
                        None if !has_row_styles => {
                            if col_fb != 0 {
                                for r_off in lo..=hi {
                                    let dst_row = (base as usize + r_off) - r1 as usize;
                                    styles[dst_row * width + col_off] = col_fb;
                                }
                            }
                        }
                        _ => {
                            for r_off in lo..=hi {
                                let r = base + r_off as u32;
                                let sid = sc
                                    .and_then(|s| s.get(r_off as u32).copied())
                                    .or_else(|| has_row_styles.then(|| sheet.row_styles.get(&r).copied()).flatten())
                                    .unwrap_or(col_fb);
                                let dst_row = (base as usize + r_off) - r1 as usize;
                                styles[dst_row * width + col_off] = sid;
                            }
                        }
                    }
                }
            }
        }

        let key_col = (key - c1) as usize;
        let mut keys: Vec<f64> = Vec::with_capacity(rows);
        for r in 0..rows {
            keys.push(values[r * width + key_col]);
        }
        let mut order: Vec<u32> = (0..rows as u32).collect();
        let keys_ref = keys.as_slice();
        parallel_stable_sort(&mut order, &|&a, &b| {
            let left = keys_ref[a as usize];
            let right = keys_ref[b as usize];
            let cmp = left.partial_cmp(&right).expect("numeric sort has finite keys");
            if asc { cmp } else { cmp.reverse() }
        });
        Ok(Some(Self { sheet: index, first_row: r1, first_col: c1, width, values, styles, order }))
    }

    pub fn moved_rows(&self) -> usize {
        self.order.iter().enumerate().filter(|&(dst, src)| dst != *src as usize).count()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.values.capacity() * size_of::<f64>() + self.styles.capacity() * size_of::<u16>()
            + self.order.capacity() * size_of::<u32>()
    }

    /// Parallel columnar gather directly into `sheet` (no per-cell `CellDelta` / `sheet.set` loop).
    /// Returns exact count of changed cells (matching `self.deltas().count()`).
    pub fn apply_to_sheet(&self, sheet: &mut Sheet) -> usize {
        let rows = self.order.len();
        if rows == 0 || self.width == 0 || self.moved_rows() == 0 {
            return 0;
        }
        let r1 = self.first_row;
        let r2 = r1 + rows as u32 - 1;
        let c1 = self.first_col;
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        let n_pages = (p_hi - p_lo + 1) as usize;
        let has_styles = !self.styles.is_empty();
        let width = self.width;

        struct NumericColResult {
            col_data: GatheredColumn,
            style_slabs: Option<Vec<Option<Arc<StyleColumn>>>>,
            style_edits: Vec<(u32, [u64; 4])>,
            changed: usize,
            style_changed: bool,
        }

        let build_col = |col_off: usize| -> NumericColResult {
            let col = c1 + col_off as u32;
            let old_slabs = sheet.cells().col_page_slices(col, p_lo, p_hi);
            let mut new_slabs: Vec<Option<GatheredSlab>> = Vec::with_capacity(n_pages);
            let mut style_slabs = has_styles.then(|| Vec::with_capacity(n_pages));
            let mut style_edits: Vec<(u32, [u64; 4])> = Vec::new();
            let mut occupied_masks: Vec<(u32, [u64; 4])> = Vec::new();
            let mut len_delta: isize = 0;
            let mut has_formula = false;
            let mut has_qual_formula = false;
            let mut changed = 0usize;
            let mut style_changed = false;
            let has_col_style = has_styles && sheet.col_styles.contains_key(&col);
            let track_cleared = !sheet.cleared.is_empty();

            for page_idx in 0..n_pages {
                let pi = p_lo + page_idx as u32;
                let base = pi * PAGE_ROWS;
                let lo = r1.saturating_sub(base) as usize;
                let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
                let old_slab = old_slabs[page_idx];
                let old_len = old_slab.map_or(0, ColSlab::len);
                let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                let target_len = old_len.max(hi + 1);
                let push_mode = lo == 0 && hi + 1 >= old_len;
                let keep_numbers = push_mode || old_slab.is_none_or(ColSlab::is_numbers);

                let mut style_dense = [None::<u16>; PAGE_ROWS as usize];
                let mut st_edit_mask = [0u64; 4];
                let old_style_col = if has_styles {
                    sheet.styles.page_col(pi, col)
                } else {
                    None
                };
                if let Some(osc) = old_style_col {
                    for r in 0..lo {
                        style_dense[r] = osc.get(r as u32).copied();
                    }
                    for r in (hi + 1)..PAGE_ROWS as usize {
                        style_dense[r] = osc.get(r as u32).copied();
                    }
                }

                let mut occ_mask = [0u64; 4];
                if keep_numbers {
                    let mut out_vals = if push_mode {
                        Vec::with_capacity(target_len)
                    } else {
                        vec![0.0; target_len]
                    };
                    let mut present = [0u64; 4];
                    let mut new_count: isize = 0;
                    if !push_mode
                        && let Some(ColSlab::Numbers(ons)) = old_slab
                    {
                        ons.for_each_occupied_in(0, lo, |r, n| {
                            out_vals[r] = n;
                            present[r / 64] |= 1u64 << (r % 64);
                            new_count += 1;
                        });
                        ons.for_each_occupied_in(hi + 1, ons.len(), |r, n| {
                            out_vals[r] = n;
                            present[r / 64] |= 1u64 << (r % 64);
                            new_count += 1;
                        });
                    }

                    for r_off in lo..=hi {
                        let dst_r = base + r_off as u32;
                        let dst = (dst_r - r1) as usize;
                        let src = self.order[dst] as usize;
                        let a_idx = dst * width + col_off;
                        let b_idx = src * width + col_off;
                        let val = self.values[b_idx];
                        let val_diff = dst != src && self.values[a_idx] != val;
                        let mut st_diff = false;
                        if has_styles {
                            let before_st = self.styles[a_idx];
                            let after_st = self.styles[b_idx];
                            if dst != src && before_st != after_st {
                                st_diff = true;
                                style_changed = true;
                                st_edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                let explicit = (after_st != 0
                                    || has_col_style
                                    || (!sheet.row_styles.is_empty()
                                        && sheet.row_styles.contains_key(&dst_r)))
                                .then_some(after_st);
                                style_dense[r_off] = explicit;
                            } else {
                                style_dense[r_off] =
                                    old_style_col.and_then(|osc| osc.get(r_off as u32).copied());
                            }
                        }
                        if val_diff || st_diff {
                            changed += 1;
                        }
                        new_count += 1;
                        present[r_off / 64] |= 1u64 << (r_off % 64);
                        if track_cleared {
                            occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        }
                        if push_mode {
                            out_vals.push(val);
                        } else {
                            out_vals[r_off] = val;
                        }
                    }

                    len_delta += new_count - old_count;
                    if track_cleared && occ_mask != [0; 4] {
                        occupied_masks.push((pi, occ_mask));
                    }
                    new_slabs.push((present != [0; 4]).then(|| GatheredSlab {
                        cells: Arc::new(ColSlab::Numbers(NumberSlab::from_parts(present, out_vals))),
                        row_mask: present,
                    }));
                } else {
                    let mut out_vec = vec![Cell::default(); target_len];
                    let mut new_count: isize = 0;
                    let mut row_mask = [0u64; 4];
                    if let Some(os) = old_slab {
                        for r in 0..lo.min(old_len) {
                            if let Some(v) = os.get_view(r as u32) {
                                if let Some(f) = v.formula() {
                                    has_formula = true;
                                    if f.contains('!') {
                                        has_qual_formula = true;
                                    }
                                }
                                new_count += 1;
                                row_mask[r / 64] |= 1u64 << (r % 64);
                                out_vec[r] = v.to_cell();
                            }
                        }
                        for r in (hi + 1)..old_len {
                            if let Some(v) = os.get_view(r as u32) {
                                if let Some(f) = v.formula() {
                                    has_formula = true;
                                    if f.contains('!') {
                                        has_qual_formula = true;
                                    }
                                }
                                new_count += 1;
                                row_mask[r / 64] |= 1u64 << (r % 64);
                                out_vec[r] = v.to_cell();
                            }
                        }
                    }
                    for r_off in lo..=hi {
                        let dst_r = base + r_off as u32;
                        let dst = (dst_r - r1) as usize;
                        let src = self.order[dst] as usize;
                        let a_idx = dst * width + col_off;
                        let b_idx = src * width + col_off;
                        let val = self.values[b_idx];
                        let val_diff = dst != src && self.values[a_idx] != val;
                        let mut st_diff = false;
                        if has_styles {
                            let before_st = self.styles[a_idx];
                            let after_st = self.styles[b_idx];
                            if dst != src && before_st != after_st {
                                st_diff = true;
                                style_changed = true;
                                st_edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                let explicit = (after_st != 0
                                    || has_col_style
                                    || (!sheet.row_styles.is_empty()
                                        && sheet.row_styles.contains_key(&dst_r)))
                                .then_some(after_st);
                                style_dense[r_off] = explicit;
                            } else {
                                style_dense[r_off] =
                                    old_style_col.and_then(|osc| osc.get(r_off as u32).copied());
                            }
                        }
                        if val_diff || st_diff {
                            changed += 1;
                        }
                        new_count += 1;
                        row_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        if track_cleared {
                            occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        }
                        out_vec[r_off] = Cell {
                            value: Value::Number(val),
                            formula: None,
                        };
                    }
                    while out_vec.last().is_some_and(Cell::is_blank) {
                        out_vec.pop();
                    }
                    len_delta += new_count - old_count;
                    if track_cleared && occ_mask != [0; 4] {
                        occupied_masks.push((pi, occ_mask));
                    }
                    let slab = if has_formula {
                        ColSlab::Mixed(out_vec.into())
                    } else {
                        ColSlab::Values(out_vec.into_iter().map(|c| c.value).collect())
                    };
                    new_slabs.push((!slab.is_empty()).then(|| GatheredSlab {
                        cells: Arc::new(slab),
                        row_mask,
                    }));
                }

                if let Some(ref mut slabs) = style_slabs {
                    slabs.push(StyleColumn::from_dense(&style_dense));
                    if st_edit_mask != [0; 4] {
                        style_edits.push((pi, st_edit_mask));
                    }
                }
            }

            NumericColResult {
                col_data: GatheredColumn {
                    col,
                    slabs: new_slabs,
                    len_delta,
                    has_formula,
                    has_qual_formula,
                    vacated_masks: Vec::new(),
                    occupied_masks,
                },
                style_slabs,
                style_edits,
                changed,
                style_changed,
            }
        };

        let area = rows as u64 * width as u64;
        let results: Vec<NumericColResult> = if area >= 16_384 && width >= 2 {
            let n_threads = data_pool::max_workers().min(width);
            let mut slots: Vec<Option<NumericColResult>> = (0..width).map(|_| None).collect();
            let slots_ptr = slots.as_mut_ptr() as usize;
            let next_c = AtomicUsize::new(0);
            data_pool::run_parallel(n_threads, |_| {
                loop {
                    let c = next_c.fetch_add(1, AtomicOrdering::Relaxed);
                    if c >= width {
                        break;
                    }
                    let res = build_col(c);
                    // Safety: each column index `c` is claimed at most once.
                    unsafe {
                        *(slots_ptr as *mut Option<NumericColResult>).add(c) = Some(res);
                    }
                }
            });
            slots.into_iter().map(Option::unwrap).collect()
        } else {
            (0..width).map(build_col).collect()
        };

        let mut total_changed = 0usize;
        let mut any_style_changed = false;
        let mut gathered = Vec::with_capacity(results.len());
        let mut style_updates = Vec::new();
        for res in results {
            total_changed += res.changed;
            any_style_changed |= res.style_changed;
            let col = res.col_data.col;
            gathered.push(res.col_data);
            if let Some(slabs) = res.style_slabs {
                style_updates.push((col, slabs, res.style_edits));
            }
        }
        let (cells, cleared) = sheet.cells_and_cleared_mut();
        cells.install_gathered_columns(p_lo, p_hi, gathered, cleared);
        if any_style_changed {
            for (col, slabs, edits) in style_updates {
                sheet.styles.install_col_pages(col, p_lo, slabs);
                for (pi, mask) in edits {
                    sheet.style_edits.or_page_mask(pi, col, mask);
                }
            }
            sheet.bump_display_style_revision();
            if !sheet.loading {
                sheet.styles_dirty = true;
            }
        }
        if !sheet.notes.is_empty() || !sheet.threads.is_empty() || !sheet.hyperlinks.is_empty() || !sheet.rich.is_empty() {
            let abs_order: Vec<u32> = self.order.iter().map(|&line| self.first_row + line).collect();
            let rect = (
                self.first_row,
                self.first_col,
                self.first_row + self.order.len() as u32 - 1,
                self.first_col + self.width as u32 - 1,
            );
            let note_edit = plan_reorder_notes(sheet, self.sheet, rect, &abs_order, false);
            if !note_edit.is_empty() {
                note_edit.apply_on_sheet(sheet, true);
            }
        }
        if !sheet.rich_vm.is_empty() {
            let abs_order: Vec<u32> = self.order.iter().map(|&line| self.first_row + line).collect();
            let rect = (
                self.first_row,
                self.first_col,
                self.first_row + self.order.len() as u32 - 1,
                self.first_col + self.width as u32 - 1,
            );
            let source_vm = sheet.rich_vm.clone();
            sheet.gather_rich_vm(&source_vm, rect, &abs_order, false);
        }
        if total_changed > 0 && !sheet.loading {
            sheet.edited = true;
        }
        total_changed
    }

    pub fn deltas(&self) -> impl DoubleEndedIterator<Item = CellDelta> + '_ {
        self.order.iter().enumerate().filter(|&(dst, src)| dst != *src as usize)
            .flat_map(move |(dst, &src)| (0..self.width).filter_map(move |col| {
                let (a, b) = (dst * self.width + col, src as usize * self.width + col);
                let (before_style, after_style) = if self.styles.is_empty() {
                    (0, 0)
                } else {
                    (self.styles[a], self.styles[b])
                };
                if self.values[a] == self.values[b] && before_style == after_style { return None; }
                let number = |i: usize| Cell { value: Value::Number(self.values[i]), formula: None };
                Some(CellDelta {
                    dynamic: None,
                    sheet: self.sheet, row: self.first_row + dst as u32, col: self.first_col + col as u32,
                    before: number(a), after: number(b), before_style, after_style,
                })
            }))
    }
}

/// Numeric regions use packed f64s. Other dense regions share the original cell
/// slabs and translate each affected formula when its delta is requested.
pub enum CompactSort {
    Numeric(NumericSort),
    Mixed { source: Box<Sheet>, index: usize, region: (u32,u32,u32,u32), order: Vec<u32>, horizontal: bool, bytes: usize },
}

/// Return `Some(sid)` when every cell in `col` across `r1..=r2` resolves to the exact same
/// style ID (allowing sort/reorder to skip per-row style diffing on uniform columns).
fn uniform_col_style_in_range(sheet: &Sheet, col: u32, r1: u32, r2: u32) -> Option<u16> {
    if !sheet.row_styles.is_empty() || r1 > r2 {
        return None;
    }
    let fallback = sheet.col_styles.get(&col).copied().unwrap_or(0);
    let p_lo = r1 / PAGE_ROWS;
    let p_hi = r2 / PAGE_ROWS;
    let mut expected: Option<u16> = None;
    let mut check = |sid: u16| -> bool {
        match expected {
            Some(e) => e == sid,
            None => {
                expected = Some(sid);
                true
            }
        }
    };
    for pi in p_lo..=p_hi {
        let base = pi * PAGE_ROWS;
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(PAGE_ROWS - 1);
        match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
            None => {
                if !check(fallback) {
                    return None;
                }
            }
            Some(StyleColumn::Uniform(sid)) => {
                if !check(*sid) {
                    return None;
                }
            }
            Some(sc @ StyleColumn::Sparse { .. }) => {
                for ro in lo..=hi {
                    let sid = sc.get(ro).copied().unwrap_or(fallback);
                    if !check(sid) {
                        return None;
                    }
                }
            }
        }
    }
    expected
}

#[inline]
fn cell_views_eq(
    a: Option<crate::store::CellView<'_>>,
    b: Option<crate::store::CellView<'_>>,
) -> bool {
    use crate::store::CellView;
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.formula() == y.formula()
                && match (x, y) {
                    (CellView::Number(an), CellView::Number(bn)) => an == bn,
                    (CellView::Value(av), CellView::Value(bv)) => av == bv,
                    (CellView::Cell(ac), CellView::Cell(bc)) => ac.value == bc.value,
                    _ => x.value().as_ref() == y.value().as_ref(),
                }
        }
        _ => false,
    }
}

/// Apply a row/column permutation directly to `sheet` using parallel columnar slab gather
/// on dense regions (zero `CellDelta` materialization) and sparse `reorder_lines` fallback
/// on ultra-sparse selections. Returns the number of moved lines.
pub(crate) fn apply_line_permutation(
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    order: Vec<u32>,
    horizontal: bool,
) -> usize {
    let (r1, c1, r2, c2) = region;
    if r1 > r2 || c1 > c2 || order.is_empty() {
        return 0;
    }
    let first = if horizontal { c1 } else { r1 };
    let moved_lines = order
        .iter()
        .enumerate()
        .filter(|&(i, &src)| src != first + i as u32)
        .count();
    if moved_lines == 0 {
        return 0;
    }
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    let stored = (sheet.len() + sheet.styles.len()) as u64;
    if area <= 4096 || area <= stored.saturating_mul(4) {
        let source = sheet.search_snapshot();
        apply_mixed_gather(&source, 0, region, &order, horizontal, sheet);
    } else {
        let changes = reorder_lines(sheet, 0, region, order, horizontal, false);
        changes.apply(sheet);
    }
    moved_lines
}

fn apply_mixed_gather(
    source: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    order: &[u32],
    horizontal: bool,
    sheet: &mut Sheet,
) -> usize {
    apply_mixed_gather_inner(source, sheet_idx, region, order, horizontal, sheet, true)
}

// The columnar gather only moves cell storage. Move explicit array declarations
// from the same immutable source and count only changes not already counted by
// the cell/style gather. A permutation can move a declaration between two
// identical formulas, or replace one declared formula with another.
fn gather_dynamic_declarations(
    source: &Sheet,
    sheet: &mut Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    order: &[u32],
    horizontal: bool,
) -> usize {
    let mut anchors = source.dynamic_formula_declarations().iter()
        .filter(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
        .peekable();
    if anchors.peek().is_none() { return 0; }
    let first = if horizontal { c1 } else { r1 };
    let mut inverse = vec![0; order.len()];
    for (dst, &src) in order.iter().enumerate() {
        inverse[(src - first) as usize] = first + dst as u32;
    }
    let mut extra = 0;
    let mut update = |(r, c), declared| {
        if cell_views_eq(source.get_view(r, c), sheet.get_view(r, c))
            && source.style_of(r, c) == sheet.style_of(r, c)
        {
            extra += 1;
        }
        sheet.set_dynamic_formula_declaration(r, c, declared);
    };
    for k in anchors {
        let line = if horizontal { k.col } else { k.row };
        let i = (line - first) as usize;
        let coords = |line| if horizontal { (k.row, line) } else { (line, k.col) };
        let (sr, sc) = coords(order[i]);
        let (dr, dc) = coords(inverse[i]);
        if !source.is_declared_dynamic_formula(sr, sc) {
            update((k.row, k.col), false);
        }
        if !source.is_declared_dynamic_formula(dr, dc) {
            update((dr, dc), true);
        }
    }
    extra
}

fn apply_mixed_gather_inner(
    source: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    order: &[u32],
    horizontal: bool,
    sheet: &mut Sheet,
    apply_notes: bool,
) -> usize {
    let (r1, c1, r2, c2) = region;
    if r1 > r2 || c1 > c2 || order.is_empty() {
        return 0;
    }
    let first = if horizontal { c1 } else { r1 };
    if order
        .iter()
        .enumerate()
        .all(|(i, &src)| src == first + i as u32)
    {
        return 0;
    }
    // Gather applies VM once from the immutable source even when notes are absent.
    // Plan all other metadata against the same pre-move coordinates.
    let metadata = apply_notes
        .then(|| plan_reorder_metadata(sheet, sheet_idx, region, order, horizontal, false))
        .filter(|edit| !edit.is_empty());
    if horizontal {
        let changed = apply_horizontal_gather(source, sheet, region, order);
        sheet.gather_rich_vm(&source.rich_vm, region, order, true);
        if let Some(edit) = metadata {
            edit.apply_on_sheet(sheet, true);
        }
        return changed + gather_dynamic_declarations(source, sheet, region, order, true);
    }
    let (cells, cleared) = sheet.cells_and_cleared_mut();
    let cell_changed = cells.gather_rows(
        source.cells(),
        region,
        order,
        &source.name,
        cleared,
    );
    let has_styles = !source.styles.is_empty()
        || !source.row_styles.is_empty()
        || !source.col_styles.is_empty()
        || !sheet.styles.is_empty();
    let mut style_only_changed = 0usize;
    if has_styles {
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        let n_pages = (p_hi - p_lo + 1) as usize;
        let cols: Vec<u32> = (c1..=c2).collect();

        let build_style_col = |col: u32| -> (u32, Vec<Option<Arc<StyleColumn>>>, Vec<(u32, [u64; 4])>, usize, bool) {
            if uniform_col_style_in_range(source, col, r1, r2).is_some() {
                return (col, Vec::new(), Vec::new(), 0, false);
            }
            let mut slabs = Vec::with_capacity(n_pages);
            let mut edits = Vec::new();
            let mut extra_changed = 0usize;
            let mut col_changed = false;
            let has_col_style = sheet.col_styles.contains_key(&col);
            let has_row_styles = !sheet.row_styles.is_empty();

            for page_idx in 0..n_pages {
                let pi = p_lo + page_idx as u32;
                let base = pi * PAGE_ROWS;
                let lo = r1.saturating_sub(base) as usize;
                let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
                let mut dense = [None::<u16>; PAGE_ROWS as usize];
                let old_sc = sheet.styles.page_col(pi, col);
                if let Some(osc) = old_sc {
                    for r in 0..lo {
                        dense[r] = osc.get(r as u32).copied();
                    }
                    for r in (hi + 1)..PAGE_ROWS as usize {
                        dense[r] = osc.get(r as u32).copied();
                    }
                }
                let mut edit_mask = [0u64; 4];
                for r_off in lo..=hi {
                    let dst_r = base + r_off as u32;
                    let src_r = order[(dst_r - r1) as usize];
                    if dst_r == src_r {
                        dense[r_off] =
                            old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                        continue;
                    }
                    let before_st = source.style_of(dst_r, col);
                    let after_st = source.style_of(src_r, col);
                    if before_st != after_st {
                        col_changed = true;
                        edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        let explicit = (after_st != 0
                            || has_col_style
                            || (has_row_styles && sheet.row_styles.contains_key(&dst_r)))
                        .then_some(after_st);
                        dense[r_off] = explicit;
                        let same_cell = match (source.get_view(dst_r, col), sheet.get_view(dst_r, col)) {
                            (Some(a), Some(b)) => {
                                a.formula() == b.formula()
                                    && a.value().as_ref() == b.value().as_ref()
                            }
                            (None, None) => true,
                            _ => false,
                        };
                        if same_cell {
                            extra_changed += 1;
                        }
                    } else {
                        dense[r_off] =
                            old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                    }
                }
                slabs.push(StyleColumn::from_dense(&dense));
                if edit_mask != [0; 4] {
                    edits.push((pi, edit_mask));
                }
            }
            (col, slabs, edits, extra_changed, col_changed)
        };

        let area = u64::from(r2 - r1 + 1) * cols.len() as u64;
        let results: Vec<_> = if area >= 16_384 && cols.len() >= 2 {
            let n_threads = data_pool::max_workers().min(cols.len());
            let mut slots: Vec<Option<_>> = (0..cols.len()).map(|_| None).collect();
            let slots_ptr = slots.as_mut_ptr() as usize;
            let next_i = AtomicUsize::new(0);
            data_pool::run_parallel(n_threads, |_| {
                loop {
                    let i = next_i.fetch_add(1, AtomicOrdering::Relaxed);
                    if i >= cols.len() {
                        break;
                    }
                    let res = build_style_col(cols[i]);
                    // Safety: each index `i` is claimed at most once.
                    unsafe {
                        *(slots_ptr
                            as *mut Option<(
                                u32,
                                Vec<Option<Arc<StyleColumn>>>,
                                Vec<(u32, [u64; 4])>,
                                usize,
                                bool,
                            )>)
                            .add(i) = Some(res);
                    }
                }
            });
            slots.into_iter().map(Option::unwrap).collect()
        } else {
            cols.iter().map(|&c| build_style_col(c)).collect()
        };

        let mut any_style_changed = false;
        for (col, slabs, edits, extra, changed) in results {
            style_only_changed += extra;
            if changed {
                any_style_changed = true;
                sheet.styles.install_col_pages(col, p_lo, slabs);
                for (pi, mask) in edits {
                    sheet.style_edits.or_page_mask(pi, col, mask);
                }
            }
        }
        if any_style_changed {
            sheet.bump_display_style_revision();
            if !sheet.loading {
                sheet.styles_dirty = true;
            }
        }
    }
    sheet.gather_rich_vm(&source.rich_vm, region, order, false);
    if let Some(edit) = metadata {
        edit.apply_on_sheet(sheet, true);
    }
    let total = cell_changed + style_only_changed
        + gather_dynamic_declarations(source, sheet, region, order, false);
    if total > 0 && !sheet.loading {
        sheet.edited = true;
    }
    total
}

impl CompactSort {
    pub fn plan(source: &Sheet, index: usize, region: (u32,u32,u32,u32), key: u32, asc: bool,
                horizontal: bool) -> Result<Option<Self>, String> {
        Self::plan_with_min_area(source, index, region, key, asc, horizontal, 100_000)
    }

    pub(crate) fn plan_with_min_area(
        source: &Sheet, index: usize, region: (u32,u32,u32,u32), key: u32, asc: bool,
        horizontal: bool, min_area: u64,
    ) -> Result<Option<Self>, String> {
        let (r1,c1,r2,c2) = region;
        if r1 > r2 || c1 > c2 { return Ok(None); }
        let area = u64::from(r2-r1+1) * u64::from(c2-c1+1);
        if area <= min_area { return Ok(None); }
        if !horizontal && let Some(n) = NumericSort::plan_with_min_area(source,index,region,key,asc,min_area)? {
            return Ok(Some(Self::Numeric(n)));
        }
        if !Self::retain_mixed_sheet_min_area(source,region,min_area) { return Ok(None); }
        let order = crate::sort_filter::sort_order(source,region,key,asc,horizontal)?;
        if order.is_empty() { return Ok(None); }
        Ok(Some(Self::mixed(source,index,(region,horizontal,order))))
    }

    fn retain_mixed_sheet(source: &Sheet, rect: (u32,u32,u32,u32)) -> bool {
        Self::retain_mixed_sheet_min_area(source, rect, 100_000)
    }

    fn retain_mixed_sheet_min_area(source: &Sheet, (r1,c1,r2,c2): (u32,u32,u32,u32), min_area: u64) -> bool {
        let area = u64::from(r2-r1+1) * u64::from(c2-c1+1);
        let stored = (source.len() + source.styles.len()) as u64;
        area > min_area && area <= stored.saturating_mul(4) && stored <= area.saturating_mul(4)
    }

    fn mixed(source: &Sheet, index: usize, (region,horizontal,order): LinePermutation) -> Self {
        let source = Box::new(source.search_snapshot());
        // This snapshot outlives the worker as undo history. Account for heap text
        // and styles as well as the page buffers before handing it to the UI.
        let bytes = source.allocated_bytes() + order.capacity()*size_of::<u32>()
            + source.styles.payload_bytes()
            + source.row_styles.heap_bytes()
            + source.col_styles.heap_bytes()
            + source.cells().total_cell_heap_bytes();
        Self::Mixed { source, index, region, order, horizontal, bytes }
    }

    /// Parallel columnar gather directly into `sheet` (no per-cell `CellDelta` / `sheet.set` loop).
    /// Returns exact count of changed cells (value, formula, declaration or style).
    pub fn apply_to_sheet(&self, sheet: &mut Sheet) -> usize {
        match self {
            Self::Numeric(n) => n.apply_to_sheet(sheet),
            Self::Mixed {
                source,
                index,
                region,
                order,
                horizontal,
                ..
            } => apply_mixed_gather(source, *index, *region, order, *horizontal, sheet),
        }
    }

    /// Apply via parallel columnar gather AND collect up to `max_sample` leading `CellDelta`s
    /// for revision audit logs without materializing millions of deltas.
    pub fn apply_to_sheet_with_sample(
        &self,
        sheet: &mut Sheet,
        max_sample: usize,
    ) -> (usize, Vec<CellDelta>) {
        let sample: Vec<CellDelta> = if max_sample == 0 {
            Vec::new()
        } else {
            self.deltas().take(max_sample).collect()
        };
        let changed = self.apply_to_sheet(sheet);
        (changed, sample)
    }

    /// 规划本次大表排序涉及的批注/线程重排差异（供撤销栈与协作广播复用）。
    pub fn plan_notes(&self, sheet: &Sheet) -> crate::undo::NoteUndoEdit {
        let (region, horizontal, order) = self.permutation();
        plan_reorder_notes(sheet, self.sheet(), region, &order, horizontal)
    }

    /// Absolute source line for each destination, in the same order as deltas().
    pub fn permutation(&self) -> ((u32,u32,u32,u32), bool, Vec<u32>) {
        match self {
            Self::Numeric(n) => ((n.first_row, n.first_col, n.first_row + n.order.len() as u32 - 1,
                                  n.first_col + n.width as u32 - 1), false,
                                  n.order.iter().map(|line| n.first_row + line).collect()),
            Self::Mixed { region, horizontal, order, .. } => (*region, *horizontal, order.clone()),
        }
    }

    pub fn moved_lines(&self) -> usize {
        match self {
            Self::Numeric(n) => n.moved_rows(),
            Self::Mixed { order, region, horizontal, .. } => {
                let first = if *horizontal { region.1 } else { region.0 };
                order.iter().enumerate().filter(|&(i,k)| first+i as u32 != *k).count()
            }
        }
    }

    pub(crate) fn region(&self) -> (u32, u32, u32, u32) {
        match self {
            Self::Numeric(n) => (
                n.first_row,
                n.first_col,
                n.first_row + n.order.len() as u32 - 1,
                n.first_col + n.width as u32 - 1,
            ),
            Self::Mixed { region, .. } => *region,
        }
    }

    pub(crate) fn sheet(&self) -> usize {
        match self { Self::Numeric(n) => n.sheet, Self::Mixed { index,.. } => *index }
    }

    pub(crate) fn bytes(&self) -> usize {
        match self {
            Self::Numeric(n) => n.bytes(),
            Self::Mixed { bytes,.. } => *bytes,
        }
    }

    pub fn deltas(&self) -> Box<dyn DoubleEndedIterator<Item=CellDelta> + '_> {
        match self {
            Self::Numeric(n) => Box::new(n.deltas()),
            Self::Mixed { source,index,region,order,horizontal,.. } => {
                let (r1,c1,r2,c2) = *region;
                let (first, start, end) = if *horizontal { (c1,r1,r2) } else { (r1,c1,c2) };
                let has_styles = !source.styles.is_empty()
                    || !source.row_styles.is_empty()
                    || !source.col_styles.is_empty();
                let has_formulas = source.cells().has_formulas();
                let cache = std::rc::Rc::new(std::cell::RefCell::new(crate::refs::FillFormulas::default()));
                Box::new(order.iter().copied().enumerate().filter(move |&(dst,src)| first+dst as u32 != src)
                    .flat_map(move |(dst,src)| {
                        let cache = cache.clone();
                        (start..=end).filter_map(move |offset| {
                            if !has_styles && !has_formulas {
                                let (row, col) = if *horizontal { (offset, first + dst as u32) } else { (first + dst as u32, offset) };
                                let (sr, sc) = if *horizontal { (offset, src) } else { (src, offset) };
                                let before = source.get(row, col);
                                let after = source.get(sr, sc);
                                if before == after {
                                    return None;
                                }
                                return Some(CellDelta {
                                    dynamic: None,
                                    sheet: *index,
                                    row,
                                    col,
                                    before: before.map(|c| c.into_owned()).unwrap_or_default(),
                                    after: after.map(|c| c.into_owned()).unwrap_or_default(),
                                    before_style: 0,
                                    after_style: 0,
                                });
                            }
                            let mut fill = cache.borrow_mut();
                            reorder_delta_cached(source,*index,first+dst as u32,Some(src),offset,*horizontal,false,&mut fill)
                        })
                    }))
            }
        }
    }
}

fn apply_horizontal_gather(
    source: &Sheet,
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    order: &[u32],
) -> usize {
    let (r1, c1, r2, c2) = region;
    let p_lo = r1 / PAGE_ROWS;
    let p_hi = r2 / PAGE_ROWS;
    let n_pages = (p_hi - p_lo + 1) as usize;
    let has_styles = !source.styles.is_empty()
        || !source.row_styles.is_empty()
        || !source.col_styles.is_empty()
        || !sheet.styles.is_empty();
    let cols: Vec<u32> = (c1..=c2).collect();

    let build_col = |dst_c: u32| -> (GatheredColumn, Option<Vec<Option<Arc<StyleColumn>>>>, Vec<(u32, [u64; 4])>, usize, bool) {
        let src_c = order[(dst_c - c1) as usize];
        let src_slabs = source.cells().col_page_slices(src_c, p_lo, p_hi);
        let old_slabs = sheet.cells().col_page_slices(dst_c, p_lo, p_hi);
        let mut fill_cache = crate::refs::FillFormulas::default();
        let mut new_slabs = Vec::with_capacity(n_pages);
        let mut style_slabs = has_styles.then(|| Vec::with_capacity(n_pages));
        let mut style_edits = Vec::new();
        let mut vacated_masks = Vec::new();
        let mut occupied_masks = Vec::new();
        let mut len_delta: isize = 0;
        let mut has_formula = false;
        let mut has_qual_formula = false;
        let mut changed = 0usize;
        let mut style_changed = false;
        let has_col_style = has_styles && sheet.col_styles.contains_key(&dst_c);
        let has_row_styles = has_styles && !sheet.row_styles.is_empty();
        let dc = i64::from(dst_c) - i64::from(src_c);

        for page_idx in 0..n_pages {
            let pi = p_lo + page_idx as u32;
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
            let old_slab = old_slabs[page_idx];
            let src_slab = src_slabs[page_idx];
            let old_len = old_slab.map_or(0, ColSlab::len);
            let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;

            let target_len = old_len.max(hi + 1);
            let mut out_vec = vec![Cell::default(); target_len];
            let mut new_count: isize = 0;
            let mut row_mask = [0u64; 4];
            let mut slab_has_formula = false;
            let mut slab_all_numbers = true;
            if let Some(os) = old_slab {
                for r in 0..lo.min(old_len) {
                    if let Some(v) = os.get_view(r as u32) {
                        if let Some(f) = v.formula() {
                            has_formula = true;
                            slab_has_formula = true;
                            slab_all_numbers = false;
                            if f.contains('!') {
                                has_qual_formula = true;
                            }
                        } else if v.as_f64().is_none() {
                            slab_all_numbers = false;
                        }
                        new_count += 1;
                        row_mask[r / 64] |= 1u64 << (r % 64);
                        out_vec[r] = v.to_cell();
                    }
                }
                for r in (hi + 1)..old_len {
                    if let Some(v) = os.get_view(r as u32) {
                        if let Some(f) = v.formula() {
                            has_formula = true;
                            slab_has_formula = true;
                            slab_all_numbers = false;
                            if f.contains('!') {
                                has_qual_formula = true;
                            }
                        } else if v.as_f64().is_none() {
                            slab_all_numbers = false;
                        }
                        new_count += 1;
                        row_mask[r / 64] |= 1u64 << (r % 64);
                        out_vec[r] = v.to_cell();
                    }
                }
            }

            let mut vac_mask = [0u64; 4];
            let mut occ_mask = [0u64; 4];
            let mut dense_st = [None::<u16>; PAGE_ROWS as usize];
            let mut st_edit_mask = [0u64; 4];
            let old_sc = if has_styles { sheet.styles.page_col(pi, dst_c) } else { None };
            if let Some(osc) = old_sc {
                for r in 0..lo {
                    dense_st[r] = osc.get(r as u32).copied();
                }
                for r in (hi + 1)..PAGE_ROWS as usize {
                    dense_st[r] = osc.get(r as u32).copied();
                }
            }

            for r_off in lo..=hi {
                let row = base + r_off as u32;
                let src_view = src_slab.and_then(|s| s.get_view(r_off as u32));
                let old_view = old_slab.and_then(|s| s.get_view(r_off as u32));
                let mut cell_diff = false;
                if let Some(sv) = src_view {
                    let mut cell = sv.to_cell();
                    if dc != 0
                        && let Some(f) = cell.formula.as_deref()
                    {
                        let nf: Arc<str> = if !f.contains('!') {
                            fill_cache.translate(f, 0, dc).into()
                        } else {
                            crate::refs::translate(f, 0, dc, &source.name).into()
                        };
                        cell.formula = Some(nf);
                    }
                    if old_view.is_none_or(|ov| !ov.eq_cell(&cell)) {
                        cell_diff = true;
                    }
                    if let Some(f) = cell.formula.as_deref() {
                        has_formula = true;
                        slab_has_formula = true;
                        slab_all_numbers = false;
                        if f.contains('!') {
                            has_qual_formula = true;
                        }
                    } else if !matches!(cell.value, Value::Number(_)) {
                        slab_all_numbers = false;
                    }
                    new_count += 1;
                    row_mask[r_off / 64] |= 1u64 << (r_off % 64);
                    occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                    out_vec[r_off] = cell;
                } else if old_view.is_some() {
                    cell_diff = true;
                    vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                }

                let mut st_diff = false;
                if has_styles {
                    if dc != 0 {
                        let before_st = source.style_of(row, dst_c);
                        let after_st = source.style_of(row, src_c);
                        if before_st != after_st {
                            st_diff = true;
                            style_changed = true;
                            st_edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            let explicit = (after_st != 0
                                || has_col_style
                                || (has_row_styles && sheet.row_styles.contains_key(&row)))
                            .then_some(after_st);
                            dense_st[r_off] = explicit;
                        } else {
                            dense_st[r_off] = old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                        }
                    } else {
                        dense_st[r_off] = old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                    }
                }
                if cell_diff || st_diff {
                    changed += 1;
                }
            }

            while out_vec.last().is_some_and(Cell::is_blank) {
                out_vec.pop();
            }
            len_delta += new_count - old_count;
            if vac_mask != [0; 4] {
                vacated_masks.push((pi, vac_mask));
            }
            if occ_mask != [0; 4] {
                occupied_masks.push((pi, occ_mask));
            }
            let slab = if out_vec.is_empty() {
                None
            } else if slab_has_formula {
                Some(ColSlab::Mixed(out_vec.into()))
            } else if slab_all_numbers {
                let mut vals = vec![0.0; out_vec.len()];
                for (r, c) in out_vec.iter().enumerate() {
                    if let Value::Number(n) = c.value {
                        vals[r] = n;
                    }
                }
                Some(ColSlab::Numbers(NumberSlab::from_parts(row_mask, vals)))
            } else {
                Some(ColSlab::Values(out_vec.into_iter().map(|c| c.value).collect()))
            };
            new_slabs.push(slab.map(|s| GatheredSlab {
                cells: Arc::new(s),
                row_mask,
            }));
            if let Some(ref mut slabs) = style_slabs {
                slabs.push(StyleColumn::from_dense(&dense_st));
                if st_edit_mask != [0; 4] {
                    style_edits.push((pi, st_edit_mask));
                }
            }
        }

        (
            GatheredColumn {
                col: dst_c,
                slabs: new_slabs,
                len_delta,
                has_formula,
                has_qual_formula,
                vacated_masks,
                occupied_masks,
            },
            style_slabs,
            style_edits,
            changed,
            style_changed,
        )
    };

    let area = u64::from(r2 - r1 + 1) * cols.len() as u64;
    let results: Vec<_> = if area >= 16_384 && cols.len() >= 2 {
        let n_threads = data_pool::max_workers().min(cols.len());
        let mut slots: Vec<Option<_>> = (0..cols.len()).map(|_| None).collect();
        let slots_ptr = slots.as_mut_ptr() as usize;
        let next_i = AtomicUsize::new(0);
        data_pool::run_parallel(n_threads, |_| {
            loop {
                let i = next_i.fetch_add(1, AtomicOrdering::Relaxed);
                if i >= cols.len() {
                    break;
                }
                let res = build_col(cols[i]);
                // Safety: each index `i` is claimed at most once.
                unsafe {
                    *(slots_ptr
                        as *mut Option<(
                            GatheredColumn,
                            Option<Vec<Option<Arc<StyleColumn>>>>,
                            Vec<(u32, [u64; 4])>,
                            usize,
                            bool,
                        )>)
                        .add(i) = Some(res);
                }
            }
        });
        slots.into_iter().map(Option::unwrap).collect()
    } else {
        cols.iter().map(|&c| build_col(c)).collect()
    };

    let mut total_changed = 0usize;
    let mut any_style_changed = false;
    let mut gathered = Vec::with_capacity(results.len());
    let mut style_updates = Vec::new();
    for (gc, st_slabs, st_edits, ch, st_ch) in results {
        total_changed += ch;
        let col = gc.col;
        gathered.push(gc);
        if st_ch
            && let Some(slabs) = st_slabs
        {
            any_style_changed = true;
            style_updates.push((col, slabs, st_edits));
        }
    }
    let (cells, cleared) = sheet.cells_and_cleared_mut();
    cells.install_gathered_columns(p_lo, p_hi, gathered, cleared);
    if any_style_changed {
        for (col, slabs, edits) in style_updates {
            sheet.styles.install_col_pages(col, p_lo, slabs);
            for (pi, mask) in edits {
                sheet.style_edits.or_page_mask(pi, col, mask);
            }
        }
        sheet.bump_display_style_revision();
        if !sheet.loading {
            sheet.styles_dirty = true;
        }
    }
    if total_changed > 0 && !sheet.loading {
        sheet.edited = true;
    }
    total_changed
}

fn reorder_dynamic_flags(
    sheet: &Sheet, dst: (u32, u32), src: Option<(u32, u32)>,
) -> Option<(bool, bool)> {
    if sheet.dynamic_formula_declarations().is_empty() { return None; }
    let before = sheet.is_declared_dynamic_formula(dst.0, dst.1);
    let after = src.is_some_and(|(r, c)| sheet.is_declared_dynamic_formula(r, c));
    (before || after).then_some((before, after))
}

fn reorder_delta_cached(
    sheet: &Sheet,
    sheet_idx: usize,
    dst: u32,
    src: Option<u32>,
    offset: u32,
    horizontal: bool,
    _dedup: bool,
    fill_cache: &mut crate::refs::FillFormulas,
) -> Option<CellDelta> {
    if src == Some(dst) {
        return None;
    }
    let coords = |line| if horizontal { (offset, line) } else { (line, offset) };
    let (row, col) = coords(dst);
    let before = sheet.get_view(row, col);
    let before_style = sheet.style_of(row, col);
    let (source, after_style) = match src.map(coords) {
        Some((r, c)) => (sheet.get_view(r, c), sheet.style_of(r, c)),
        None => (None, before_style),
    };
    let translated: Option<Arc<str>> = source.and_then(|v| v.formula()).map(|formula| {
        let shift = i64::from(dst) - i64::from(src.unwrap());
        let dr = if horizontal { 0 } else { shift };
        let dc = if horizontal { shift } else { 0 };
        if !formula.contains('!') {
            fill_cache.translate(formula, dr, dc).into()
        } else {
            crate::refs::translate(formula, dr, dc, &sheet.name).into()
        }
    });
    if translated.is_none() && cell_views_eq(before, source) && before_style == after_style {
        return None;
    }
    let mut after = source.map(|v| v.to_cell()).unwrap_or_default();
    if let Some(f) = translated {
        after.formula = Some(f);
    }
    let before = before.map(|v| v.to_cell()).unwrap_or_default();
    let dynamic = reorder_dynamic_flags(sheet, (row, col), src.map(coords));
    if before != after || before_style != after_style || dynamic.is_some_and(|(a,b)| a != b) {
        return Some(CellDelta {
            dynamic,
            sheet: sheet_idx,
            row,
            col,
            before,
            after,
            before_style,
            after_style,
        });
    }
    None
}

impl RowChanges {
    pub fn apply(&self, sheet: &mut Sheet) {
        // Fast parallel columnar gather path for large sort permutations instead of
        // calling `sheet.set` / `sheet.set_style` cell-by-cell up to 1.57M times.
        if self.deltas.len() >= 1_024
            && let Some((rect, horizontal, ref order)) = self.permutation
        {
            let (r1, c1, r2, c2) = rect;
            let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
            let stored = (sheet.len() + sheet.styles.len()) as u64;
            let first_ok = self.deltas.first().is_some_and(|d| {
                sheet.style_of(d.row, d.col) == d.before_style
                    && match sheet.get_view(d.row, d.col) {
                        Some(v) => v.eq_cell(&d.before),
                        None => d.before.is_blank(),
                    }
            });
            if first_ok && (area <= 4_096 || area <= stored.saturating_mul(4)) {
                let source = sheet.search_snapshot();
                apply_mixed_gather_inner(&source, 0, rect, order, horizontal, sheet, false);
                if !self.notes.is_empty() {
                    self.notes.apply_on_sheet(sheet, true);
                }
                return;
            }
        }
        let saved_rich_vm = (!sheet.rich_vm.is_empty() && self.permutation.is_some())
            .then(|| sheet.rich_vm.clone());
        for d in &self.deltas {
            if d.before != d.after {
                sheet.set(d.row, d.col, d.after.clone());
            }
            if let Some((_, declared)) = d.dynamic {
                sheet.set_dynamic_formula_declaration(d.row, d.col, declared);
            }
            if d.before_style != d.after_style {
                sheet.set_style(d.row, d.col, d.after_style);
            }
        }
        if let (Some(source_vm), Some((rect, horizontal, order))) =
            (saved_rich_vm, self.permutation.as_ref())
        {
            sheet.gather_rich_vm(&source_vm, *rect, order, *horizontal);
        }
        if !self.notes.is_empty() {
            self.notes.apply_on_sheet(sheet, true);
        }
        if !self.hidden_rows_user.is_empty() {
            for &(row, _, after) in &self.hidden_rows_user {
                if after {
                    sheet.hidden_rows_user.insert(row);
                } else {
                    sheet.hidden_rows_user.remove(&row);
                }
            }
            sheet.layout_dirty = true;
            sheet.bump_display_style_revision();
        }
    }
}

/// `order` contains source lines in destination order. Fewer lines than the
/// region means deduplication: clear the tail's contents but retain its styles.
pub(crate) fn reorder_lines(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    order: Vec<u32>,
    horizontal: bool,
    dedup: bool,
) -> RowChanges {
    let (r1, c1, r2, c2) = rect;
    let (first, last, start, end) = if horizontal { (c1, c2, r1, r2) } else { (r1, r2, c1, c2) };
    let lines = (last - first + 1) as usize;
    let mut changes = RowChanges::default();
    changes.count = if dedup {
        lines - order.len()
    } else {
        order
            .iter()
            .enumerate()
            .filter(|&(i, &src)| src != first + i as u32)
            .count()
    };
    if changes.count == 0 {
        return changes;
    }

    // Dense data: fast pre-fetched columnar slab indexing + parallel chunking on vertical regions.
    // Sparse data: only the union of occupied source/destination coordinates
    // can change, except where different inherited line styles cross.
    let area = lines as u64 * (end - start + 1) as u64;
    if area <= 4096 || area <= (sheet.len() + sheet.styles.len()) as u64 * 4 {
        let width = (end - start + 1) as usize;
        if !horizontal && width <= 256 {
            let p_lo = r1 / PAGE_ROWS;
            let p_hi = r2 / PAGE_ROWS;
            let col_slabs: Vec<Vec<Option<&ColSlab>>> = (c1..=c2)
                .map(|col| sheet.cells().col_page_slices(col, p_lo, p_hi))
                .collect();
            let col_uniform_style: Vec<Option<u16>> = (c1..=c2)
                .map(|col| uniform_col_style_in_range(sheet, col, r1, r2))
                .collect();
            let has_formulas = sheet.cells().has_formulas();
            let build_row_range = |dst_start: u32, dst_end: u32| -> Vec<CellDelta> {
                let est_rows = (dst_end - dst_start + 1) as usize;
                let mut out = Vec::with_capacity(est_rows.saturating_mul(width).min(262_144));
                let mut fill_cache = crate::refs::FillFormulas::default();
                for dst in dst_start..=dst_end {
                    let src = order.get((dst - r1) as usize).copied();
                    if src == Some(dst) {
                        continue;
                    }
                    let dp = ((dst / PAGE_ROWS) - p_lo) as usize;
                    let dro = dst % PAGE_ROWS;
                    let src_pos = src.map(|sr| (sr, ((sr / PAGE_ROWS) - p_lo) as usize, sr % PAGE_ROWS));
                    for col_off in 0..width {
                        let col = c1 + col_off as u32;
                        let slabs = &col_slabs[col_off];
                        // Fast path for uniform-style pure-Numbers slabs (zero CellView/Cow dispatch)
                        if let Some(sid) = col_uniform_style[col_off]
                            && let Some(ColSlab::Numbers(dns)) = slabs[dp]
                            && let Some((_, sp, sro)) = src_pos
                            && let Some(ColSlab::Numbers(sns)) = slabs[sp]
                        {
                            let bv_opt = dns.get(dro);
                            let sv_opt = sns.get(sro);
                            if let (Some(bv), Some(sv)) = (bv_opt, sv_opt) {
                                if bv == sv {
                                    continue;
                                }
                                out.push(CellDelta {
                                    dynamic: None,
                                    sheet: sheet_idx,
                                    row: dst,
                                    col,
                                    before: Cell { value: Value::Number(bv), formula: None },
                                    after: Cell { value: Value::Number(sv), formula: None },
                                    before_style: sid,
                                    after_style: sid,
                                });
                                continue;
                            } else if bv_opt.is_none() && sv_opt.is_none() {
                                continue;
                            }
                        }
                        let before = slabs[dp].and_then(|s| s.get_view(dro));
                        let source = src_pos.and_then(|(_, sp, sro)| {
                            slabs[sp].and_then(|s| s.get_view(sro))
                        });
                        let (before_style, after_style) = match col_uniform_style[col_off] {
                            Some(sid) => (sid, sid),
                            None => {
                                let bs = sheet.style_of(dst, col);
                                let as_ = match src_pos {
                                    Some((sr, _, _)) => sheet.style_of(sr, col),
                                    None => bs,
                                };
                                (bs, as_)
                            }
                        };
                        let translated: Option<Arc<str>> = if has_formulas {
                            source.and_then(|v| v.formula()).map(|formula| {
                                let dr = i64::from(dst) - i64::from(src.unwrap());
                                if !formula.contains('!') {
                                    fill_cache.translate(formula, dr, 0).into()
                                } else {
                                    crate::refs::translate(formula, dr, 0, &sheet.name).into()
                                }
                            })
                        } else {
                            None
                        };
                        if translated.is_none()
                            && before_style == after_style
                            && cell_views_eq(before, source)
                        {
                            continue;
                        }
                        let mut after = source.map(|v| v.to_cell()).unwrap_or_default();
                        if let Some(f) = translated {
                            after.formula = Some(f);
                        }
                        let before_cell = before.map(|v| v.to_cell()).unwrap_or_default();
                        let dynamic = reorder_dynamic_flags(sheet, (dst, col), src.map(|sr| (sr, col)));
                        if before_cell != after || before_style != after_style || dynamic.is_some_and(|(a,b)| a != b) {
                            out.push(CellDelta {
                                dynamic,
                                sheet: sheet_idx,
                                row: dst,
                                col,
                                before: before_cell,
                                after,
                                before_style,
                                after_style,
                            });
                        }
                    }
                }
                out
            };

            if area >= 32_768 && lines >= 512 {
                let n_threads = data_pool::max_workers().min(lines / 256);
                if n_threads >= 2 {
                    let n_chunks = (n_threads * 2).min(lines.div_ceil(256));
                    let chunk_rows = (lines.div_ceil(n_chunks)) as u32;
                    let mut parts: Vec<Vec<CellDelta>> = vec![Vec::new(); n_chunks];
                    let parts_ptr = parts.as_mut_ptr() as usize;
                    let next_ci = AtomicUsize::new(0);
                    data_pool::run_parallel(n_threads, |_| {
                        loop {
                            let ci = next_ci.fetch_add(1, AtomicOrdering::Relaxed);
                            if ci >= n_chunks {
                                break;
                            }
                            let cur = r1.saturating_add((ci as u32).saturating_mul(chunk_rows));
                            if cur > r2 {
                                continue;
                            }
                            let hi = cur.saturating_add(chunk_rows - 1).min(r2);
                            let local = build_row_range(cur, hi);
                            // Safety: each chunk index `ci` is claimed at most once.
                            unsafe {
                                *(parts_ptr as *mut Vec<CellDelta>).add(ci) = local;
                            }
                        }
                    });
                    let total_deltas: usize = parts.iter().map(Vec::len).sum();
                    changes.deltas.reserve(total_deltas);
                    for part in parts {
                        changes.deltas.extend(part);
                    }
                } else {
                    changes.deltas = build_row_range(r1, r2);
                }
            } else {
                changes.deltas = build_row_range(r1, r2);
            }
        } else {
            let mut fill_cache = crate::refs::FillFormulas::default();
            for dst in first..=last {
                if order.get((dst - first) as usize) == Some(&dst) {
                    continue;
                }
                for offset in start..=end {
                    let src = order.get((dst - first) as usize).copied();
                    if let Some(d) = reorder_delta_cached(
                        sheet,
                        sheet_idx,
                        dst,
                        src,
                        offset,
                        horizontal,
                        dedup,
                        &mut fill_cache,
                    ) {
                        changes.deltas.push(d);
                    }
                }
            }
        }
    } else {
        let mut fill_cache = crate::refs::FillFormulas::default();
        let mut collect = |dst: u32, offset: u32| {
            let src = order.get((dst - first) as usize).copied();
            if let Some(d) = reorder_delta_cached(
                sheet,
                sheet_idx,
                dst,
                src,
                offset,
                horizontal,
                dedup,
                &mut fill_cache,
            ) {
                changes.deltas.push(d);
            }
        };
        let mut inverse = vec![None; lines];
        for (i, &src) in order.iter().enumerate() {
            inverse[(src - first) as usize] = Some(first + i as u32);
        }
        let mut candidates = Vec::new();
        for k in sheet
            .cells()
            .stored_cells_in(rect)
            .map(|(k, _)| k)
            .chain(sheet.styles.iter_rect(rect).map(|(k, _)| k))
        {
            let (line, offset) = if horizontal { (k.col, k.row) } else { (k.row, k.col) };
            if order.get((line - first) as usize) != Some(&line) {
                candidates.push((line, offset));
            }
            if let Some(dst) = inverse[(line - first) as usize] {
                if dst != line {
                    candidates.push((dst, offset));
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        let inherited = if horizontal {
            &sheet.col_styles
        } else {
            &sheet.row_styles
        };
        let different_style = |dst: u32| {
            order
                .get((dst - first) as usize)
                .is_some_and(|src| inherited.get(src) != inherited.get(&dst))
        };
        for (dst, offset) in candidates {
            if !different_style(dst) {
                collect(dst, offset);
            }
        }
        if !inherited.is_empty() {
            for dst in first..=last {
                if different_style(dst) {
                    for offset in start..=end {
                        collect(dst, offset);
                    }
                }
            }
        }
    }
    changes.notes = plan_reorder_notes(sheet, sheet_idx, rect, &order, horizontal);
    if !dedup { changes.permutation = Some((rect, horizontal, order)); }
    changes
}

pub enum MultiSortPlan {
    Cells(RowChanges),
    Compact(CompactSort),
}

pub fn plan_large_sort_multi(sheet: &Sheet, index: usize, region: (u32,u32,u32,u32),
                            keys: &[SortKey], header: bool) -> Result<MultiSortPlan,String> {
    plan_large_sort_multi_with_context(sheet, None, None, index, region, keys, header, false)
}

/// 完整多级大表排序规划：对所有多级排序模式（含区分大小写、填充/字体颜色、图标集、按行水平排序）
/// 在稠密大选区自动走 `CompactSort` 零 `CellDelta` 并行列聚集路径。
#[allow(clippy::too_many_arguments)]
pub fn plan_large_sort_multi_with_context(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    workbook: Option<&crate::Workbook>,
    index: usize,
    region: (u32, u32, u32, u32),
    keys: &[SortKey],
    header: bool,
    horizontal: bool,
) -> Result<MultiSortPlan, String> {
    // A worker's rule snapshot has CF and its calculation inputs but omits record attachments.
    // Read sort keys there, then plan all record movement against the original sheet.
    let key_sheet = workbook.and_then(|book| book.sheets.get(index)).unwrap_or(sheet);
    let Some((rect, horiz, order)) =
        multi_sort_order_with_context(key_sheet, styles, workbook, index, region, keys, header, horizontal)?
    else {
        return Ok(MultiSortPlan::Cells(RowChanges::default()));
    };
    let first = if horiz { rect.1 } else { rect.0 };
    if order
        .iter()
        .enumerate()
        .all(|(i, &src)| src == first + i as u32)
    {
        return Ok(MultiSortPlan::Cells(RowChanges::default()));
    }
    if CompactSort::retain_mixed_sheet(sheet, rect) {
        Ok(MultiSortPlan::Compact(CompactSort::mixed(
            sheet,
            index,
            (rect, horiz, order),
        )))
    } else {
        Ok(MultiSortPlan::Cells(reorder_lines(
            sheet, index, rect, order, horiz, false,
        )))
    }
}

pub fn plan_sort_multi(sheet: &Sheet, index: usize, region: (u32,u32,u32,u32),
                       keys: &[SortKey], header: bool) -> Result<RowChanges,String> {
    plan_sort_multi_with_styles(sheet, None, index, region, keys, header, false)
}

/// 完整多级排序规划：支持填充色/字体色排序、区分大小写、中文拼音/笔画/自定义序列、以及按行（水平）多级排序！
pub fn plan_sort_multi_with_styles(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    index: usize,
    region: (u32, u32, u32, u32),
    keys: &[SortKey],
    header: bool,
    horizontal: bool,
) -> Result<RowChanges, String> {
    plan_sort_multi_with_context(sheet,styles,None,index,region,keys,header,horizontal)
}

pub fn plan_sort_multi_with_context(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    workbook: Option<&crate::Workbook>,
    index: usize,
    region: (u32, u32, u32, u32),
    keys: &[SortKey],
    header: bool,
    horizontal: bool,
) -> Result<RowChanges, String> {
    Ok(
        multi_sort_order_with_context(sheet, styles, workbook, index, region, keys, header, horizontal)?
            .map_or_else(RowChanges::default, |(rect, horiz, order)| {
                reorder_lines(sheet, index, rect, order, horiz, false)
            }),
    )
}

#[allow(clippy::too_many_arguments)]
fn multi_sort_order_with_context(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    workbook: Option<&crate::Workbook>,
    index: usize,
    region: (u32, u32, u32, u32),
    keys: &[SortKey],
    header: bool,
    horizontal: bool,
) -> Result<Option<LinePermutation>, String> {
    let needs_color_or_horiz = horizontal
        || keys.iter().any(|k| matches!(k.mode, SortMode::FillColor(_) | SortMode::FontColor(_) | SortMode::Icon { .. }));
    if !needs_color_or_horiz {
        return multi_sort_order(sheet, region, keys, header);
    }
    let uses_cf = !sheet.cf.blocks.is_empty() && keys.iter().any(|k| matches!(k.mode,
        SortMode::Icon{..} | SortMode::FillColor(_) | SortMode::FontColor(_)));
    let local_book = (uses_cf && workbook.is_none()).then(|| {
        let mut book = crate::Workbook::new_blank();
        book.sheets = vec![sheet.clone()];
        book
    });
    let mut conditional_format = uses_cf.then(|| {
        let mut stats = crate::cf::CfStats::default();
        crate::cf::compute_stats(&sheet.cf, sheet, &mut stats);
        let rule_index = crate::cf::RuleIndex::new(&sheet.cf);
        let sheet_index = if workbook.is_some() { index } else { 0 };
        let mut formulas = crate::formula::RuleFormulas::default();
        let mut calc = crate::formula::Calc::new(workbook.or(local_book.as_ref()).unwrap());
        stats.precompute_formula_cfvos(&sheet.cf, sheet, |f, dr, dc| {
            formulas.shifted(f, dr, dc).ok().map(|node| {
                crate::formula::from_fvalue(&calc.eval_node(&node, sheet_index))
            })
        });
        SortFormatting {
            stats,
            rule_index,
            formulas,
            calc,
            sheet_index,
            date_system: workbook.map_or(crate::model::DateSystem::D1900, |w| w.date_system),
        }
    });
    let (mut r1, mut c1, mut r2, mut c2) = region;
    if horizontal {
        if header {
            c1 = c1.saturating_add(1);
        }
        if c2 <= c1 || r2 < r1 || keys.is_empty() {
            return Ok(None);
        }
        crate::sort_filter::validate_sort_region(sheet, (r1, c1, r2, c2))?;
    } else {
        if header {
            let skip = crate::sort_filter::sort_header_rows(sheet, (r1, c1, r2, c2)).max(1);
            r1 = r1.saturating_add(skip);
        }
        if r2 <= r1 || c2 < c1 || keys.is_empty() {
            return Ok(None);
        }
        crate::sort_filter::validate_sort_region(sheet, (r1, c1, r2, c2))?;
    }
    if (r2.saturating_sub(r1) as u64 + 1) * (c2.saturating_sub(c1) as u64 + 1) > 200_000 {
        let mut bound = record_move_bounds(sheet, (r1, c1, r2, c2));
        if uses_cf {
            let mut max_r = bound.map_or(r1, |b| b.2);
            let mut max_c = bound.map_or(c1, |b| b.3);
            let mut any_cf = bound.is_some();
            for blk in &sheet.cf.blocks {
                for &(br1, bc1, br2, bc2) in &blk.ranges {
                    if br1 <= r2 && br2 >= r1 && bc1 <= c2 && bc2 >= c1 {
                        // Do not expand a whole-column CF rule to 1M rows beyond used extent if it covers the entire sheet.
                        if !(br1 == 0 && br2 >= 1_048_575) {
                            max_r = max_r.max(br2.min(r2));
                            any_cf = true;
                        }
                        if !(bc1 == 0 && bc2 >= 16_383) {
                            max_c = max_c.max(bc2.min(c2));
                            any_cf = true;
                        }
                    }
                }
            }
            if any_cf {
                bound = Some((r1, c1, max_r, max_c));
            }
        }
        let Some((_, _, tr2, tc2)) = bound else {
            return Ok(None);
        };
        r2 = r2.min(tr2);
        c2 = c2.min(tc2);
    }
    if horizontal {
        if c2 <= c1 || r2 < r1 || keys.is_empty() {
            return Ok(None);
        }
        let active: Vec<&SortKey> = keys.iter().filter(|k| (r1..=r2).contains(&k.col)).collect();
        if active.is_empty() {
            return Ok(None);
        }
        let mut order: Vec<u32> = (c1..=c2).collect();
        msd_sort_lines_compact(
            sheet,
            styles,
            conditional_format.as_mut(),
            &mut order,
            &active,
            true,
        );
        return Ok(Some(((r1, c1, r2, c2), true, order)));
    }
    // 垂直排序（含颜色/图标排序键）
    if r2 <= r1 || c2 < c1 || keys.is_empty() {
        return Ok(None);
    }
    let active: Vec<&SortKey> = keys.iter().filter(|k| (c1..=c2).contains(&k.col)).collect();
    if active.is_empty() {
        return Ok(None);
    }
    let mut order: Vec<u32> = (r1..=r2).collect();
    msd_sort_lines_compact(
        sheet,
        styles,
        conditional_format.as_mut(),
        &mut order,
        &active,
        false,
    );
    Ok(Some(((r1, c1, r2, c2), false, order)))
}

struct SortFormatting<'a> {
    stats: crate::cf::CfStats,
    rule_index: crate::cf::RuleIndex,
    formulas: crate::formula::RuleFormulas,
    calc: crate::formula::Calc<'a>,
    sheet_index: usize,
    date_system: crate::model::DateSystem,
}
impl SortFormatting<'_> {
    #[inline]
    fn overlay(&mut self, sheet: &Sheet, r: u32, c: u32) -> crate::cf::Overlay {
        let row_rules = self.rule_index.row(&sheet.cf, r);
        self.overlay_with_row_rules(&row_rules, sheet, c)
    }

    #[inline]
    fn overlay_with_row_rules(
        &mut self,
        row_rules: &crate::cf::RowRules<'_>,
        sheet: &Sheet,
        c: u32,
    ) -> crate::cf::Overlay {
        row_rules.overlay_at_with_eval_in(
            &self.stats,
            sheet,
            c,
            |f, dr, dc| {
                self.formulas.shifted(f, dr, dc).ok().map(|node| {
                    crate::formula::from_fvalue(
                        &self.calc.eval_node_at(&node, self.sheet_index, (row_rules.row, c)),
                    )
                })
            },
            self.date_system,
        )
    }
}

#[inline]
fn color_hit_key(hit: bool) -> CompactKey {
    CompactKey {
        kind: CompactKey::KIND_NUM,
        custom: u32::MAX,
        payload: (if hit { 0.0f64 } else { 1.0f64 }).to_bits(),
    }
}

/// Build `CompactKey`s for a color/icon sort key over vertical `rows` (`horizontal == false`)
/// or horizontal `cols` (`horizontal == true`), using O(1) style-id LUTs when no CF applies
/// and pre-indexed `cf::RuleIndex` when CF is active.
fn build_format_compact_keys(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    mut conditional_format: Option<&mut SortFormatting>,
    lines: &[u32],
    spec: &SortKey,
    horizontal: bool,
) -> Vec<CompactKey> {
    let mut keys = Vec::with_capacity(lines.len());
    match &spec.mode {
        SortMode::Icon { set, level } => {
            if let Some(cf) = conditional_format.as_deref_mut() {
                if horizontal {
                    let row = spec.col;
                    let row_rules = cf.rule_index.row(&sheet.cf, row);
                    for &col in lines {
                        let hit = cf
                            .overlay_with_row_rules(&row_rules, sheet, col)
                            .icon
                            .is_some_and(|mark| {
                                mark.idx == *level
                                    && matches!(
                                        &sheet.cf.blocks[mark.rule.0].rules[mark.rule.1].kind,
                                        crate::cf::CfKind::IconSet { set: source, .. } if source == set
                                    )
                            });
                        keys.push(color_hit_key(hit));
                    }
                } else {
                    let col = spec.col;
                    for &row in lines {
                        let hit = cf.overlay(sheet, row, col).icon.is_some_and(|mark| {
                            mark.idx == *level
                                && matches!(
                                    &sheet.cf.blocks[mark.rule.0].rules[mark.rule.1].kind,
                                    crate::cf::CfKind::IconSet { set: source, .. } if source == set
                                )
                        });
                        keys.push(color_hit_key(hit));
                    }
                }
            } else {
                keys.resize(lines.len(), color_hit_key(false));
            }
        }
        SortMode::FillColor(target) => {
            let static_lut: Option<Vec<bool>> = styles.map(|st| {
                (0..st.len() as u16)
                    .map(|sid| st.get(sid).fill == *target)
                    .collect()
            });
            let static_hit = |r: u32, c: u32| -> bool {
                static_lut
                    .as_ref()
                    .map_or(target.is_none(), |lut| {
                        let sid = sheet.style_of(r, c) as usize;
                        lut.get(sid).copied().unwrap_or(target.is_none())
                    })
            };
            if let Some(cf) = conditional_format.as_deref_mut() {
                if horizontal {
                    let row = spec.col;
                    let row_rules = cf.rule_index.row(&sheet.cf, row);
                    for &col in lines {
                        let hit = match cf.overlay_with_row_rules(&row_rules, sheet, col).fill {
                            Some(rgb) => Some(rgb) == *target,
                            None => static_hit(row, col),
                        };
                        keys.push(color_hit_key(hit));
                    }
                } else {
                    let col = spec.col;
                    for &row in lines {
                        let hit = match cf.overlay(sheet, row, col).fill {
                            Some(rgb) => Some(rgb) == *target,
                            None => static_hit(row, col),
                        };
                        keys.push(color_hit_key(hit));
                    }
                }
            } else if horizontal {
                let row = spec.col;
                for &col in lines {
                    keys.push(color_hit_key(static_hit(row, col)));
                }
            } else {
                let col = spec.col;
                for &row in lines {
                    keys.push(color_hit_key(static_hit(row, col)));
                }
            }
        }
        SortMode::FontColor(target) => {
            let static_lut: Option<Vec<bool>> = styles.map(|st| {
                (0..st.len() as u16)
                    .map(|sid| st.get(sid).color == *target)
                    .collect()
            });
            let static_hit = |r: u32, c: u32| -> bool {
                static_lut
                    .as_ref()
                    .is_some_and(|lut| lut.get(sheet.style_of(r, c) as usize).copied().unwrap_or(false))
            };
            if let Some(cf) = conditional_format.as_deref_mut() {
                if horizontal {
                    let row = spec.col;
                    let row_rules = cf.rule_index.row(&sheet.cf, row);
                    for &col in lines {
                        let hit = match cf.overlay_with_row_rules(&row_rules, sheet, col).color {
                            Some(rgb) => rgb == *target,
                            None => static_hit(row, col),
                        };
                        keys.push(color_hit_key(hit));
                    }
                } else {
                    let col = spec.col;
                    for &row in lines {
                        let hit = match cf.overlay(sheet, row, col).color {
                            Some(rgb) => rgb == *target,
                            None => static_hit(row, col),
                        };
                        keys.push(color_hit_key(hit));
                    }
                }
            } else if horizontal {
                let row = spec.col;
                for &col in lines {
                    keys.push(color_hit_key(static_hit(row, col)));
                }
            } else {
                let col = spec.col;
                for &row in lines {
                    keys.push(color_hit_key(static_hit(row, col)));
                }
            }
        }
        _ => unreachable!(),
    }
    keys
}

/// Build `CompactKey`s along a single row `row` over columns `cols` for horizontal sort.
fn build_compact_keys_for_cols(
    sheet: &Sheet,
    row: u32,
    cols: &[u32],
    spec: &SortKey,
    custom_ranks: &HashMap<String, usize>,
) -> Vec<CompactKey> {
    let mut keys = Vec::with_capacity(cols.len());
    let mut norm_arena: Vec<u8> = Vec::new();
    let mut norm_spans: Vec<(u32, u32)> = Vec::new();
    let mut custom_per_uid: Vec<u32> = Vec::new();
    let mut hash_dedup: FxHashMap<u64, u32> = FxHashMap::default();
    let mut hash_overflow: Vec<(u64, u32)> = Vec::new();
    let mut scratch = String::new();
    let is_custom = matches!(spec.mode, SortMode::Custom(_));

    let mut intern_text = |raw: &str| -> (u32, u32) {
        let norm: &str = if !spec.ignore_case
            || (raw.is_ascii() && !raw.bytes().any(|b| b.is_ascii_uppercase()))
        {
            raw
        } else {
            scratch.clear();
            if raw.is_ascii() {
                scratch.extend(raw.bytes().map(|b| b.to_ascii_lowercase() as char));
            } else {
                scratch.push_str(&raw.to_lowercase());
            }
            &scratch
        };
        let nb = norm.as_bytes();
        let h = hash_bytes_fx(nb);
        if let Some(&uid) = hash_dedup.get(&h) {
            let (off, blen) = norm_spans[uid as usize];
            if &norm_arena[off as usize..(off + blen) as usize] == nb {
                let custom = if is_custom { custom_per_uid[uid as usize] } else { u32::MAX };
                return (uid, custom);
            }
            for &(oh, ouid) in &hash_overflow {
                if oh == h {
                    let (ooff, olen) = norm_spans[ouid as usize];
                    if &norm_arena[ooff as usize..(ooff + olen) as usize] == nb {
                        let custom = if is_custom { custom_per_uid[ouid as usize] } else { u32::MAX };
                        return (ouid, custom);
                    }
                }
            }
            let off = norm_arena.len() as u32;
            norm_arena.extend_from_slice(nb);
            let uid = norm_spans.len() as u32;
            norm_spans.push((off, nb.len() as u32));
            let custom = if is_custom {
                let c = custom_ranks
                    .get(&norm.trim().to_ascii_lowercase())
                    .map_or(u32::MAX, |&r| r as u32);
                custom_per_uid.push(c);
                c
            } else {
                u32::MAX
            };
            hash_overflow.push((h, uid));
            return (uid, custom);
        }
        let off = norm_arena.len() as u32;
        norm_arena.extend_from_slice(nb);
        let uid = norm_spans.len() as u32;
        norm_spans.push((off, nb.len() as u32));
        let custom = if is_custom {
            let c = custom_ranks
                .get(&norm.trim().to_ascii_lowercase())
                .map_or(u32::MAX, |&r| r as u32);
            custom_per_uid.push(c);
            c
        } else {
            u32::MAX
        };
        hash_dedup.insert(h, uid);
        (uid, custom)
    };

    for &c in cols {
        let v_cow = sheet.value_ref(row, c);
        match v_cow.as_ref() {
            Value::Number(n) => keys.push(CompactKey {
                kind: CompactKey::KIND_NUM,
                custom: u32::MAX,
                payload: n.to_bits(),
            }),
            Value::Empty => keys.push(CompactKey {
                kind: CompactKey::KIND_EMPTY,
                custom: u32::MAX,
                payload: 0,
            }),
            Value::Text(t) => {
                let (uid, custom) = intern_text(t.as_ref());
                keys.push(CompactKey {
                    kind: CompactKey::KIND_TEXT,
                    custom,
                    payload: uid as u64,
                });
            }
            Value::Bool(b) => {
                let disp = if *b { "TRUE" } else { "FALSE" };
                let (uid, custom) = intern_text(disp);
                keys.push(CompactKey {
                    kind: CompactKey::KIND_BOOL,
                    custom,
                    payload: (u64::from(*b) << 32) | (uid as u64),
                });
            }
            Value::Error(e) => {
                let (uid, custom) = intern_text(e.text());
                keys.push(CompactKey {
                    kind: CompactKey::KIND_TEXT,
                    custom,
                    payload: uid as u64,
                });
            }
        }
    }

    let n_uniques = norm_spans.len();
    if n_uniques > 1 {
        let mut dense_rank = vec![0u32; n_uniques];
        match spec.mode {
            SortMode::Default => {
                let mut uids: Vec<(u64, u32)> = norm_spans
                    .iter()
                    .enumerate()
                    .map(|(id, &(off, blen))| {
                        (prefix_u64(&norm_arena[off as usize..(off + blen) as usize]), id as u32)
                    })
                    .collect();
                let na = norm_arena.as_slice();
                let ns = norm_spans.as_slice();
                parallel_stable_sort(&mut uids, &|a, b| {
                    a.0.cmp(&b.0).then_with(|| {
                        let (oa, la) = ns[a.1 as usize];
                        let (ob, lb) = ns[b.1 as usize];
                        na[oa as usize..(oa + la) as usize]
                            .cmp(&na[ob as usize..(ob + lb) as usize])
                    })
                });
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0 {
                        let (op, lp) = ns[uids[i - 1].1 as usize];
                        let (oc, lc) = ns[uids[i].1 as usize];
                        if na[op as usize..(op + lp) as usize]
                            != na[oc as usize..(oc + lc) as usize]
                        {
                            rank += 1;
                        }
                    }
                    dense_rank[uids[i].1 as usize] = rank;
                }
            }
            SortMode::Stroke => {
                let (key_arena, key_spans) =
                    crate::collate::build_sort_key_arena_from_spans(&norm_arena, &norm_spans);
                let strokes: Vec<Box<[Option<u16>]>> = norm_spans
                    .iter()
                    .map(|&(off, blen)| {
                        let s = std::str::from_utf8(
                            &norm_arena[off as usize..(off + blen) as usize],
                        )
                        .unwrap_or("");
                        s.chars().map(crate::collate::stroke_rank).collect()
                    })
                    .collect();
                let ka = key_arena.as_slice();
                let ks = key_spans.as_slice();
                let sref = strokes.as_slice();
                let cmp_stroke_uid = |a: usize, b: usize| -> Ordering {
                    for (x, y) in sref[a].iter().zip(sref[b].iter()) {
                        match (x, y) {
                            (Some(rx), Some(ry)) if rx != ry => return rx.cmp(ry),
                            (Some(_), Some(_)) => {}
                            _ => {
                                let (oa, la) = ks[a];
                                let (ob, lb) = ks[b];
                                return ka[oa as usize..(oa + la) as usize]
                                    .cmp(&ka[ob as usize..(ob + lb) as usize]);
                            }
                        }
                    }
                    sref[a].len().cmp(&sref[b].len()).then_with(|| {
                        let (oa, la) = ks[a];
                        let (ob, lb) = ks[b];
                        ka[oa as usize..(oa + la) as usize]
                            .cmp(&ka[ob as usize..(ob + lb) as usize])
                    })
                };
                let mut uids: Vec<u32> = (0..n_uniques as u32).collect();
                parallel_stable_sort(&mut uids, &|&a, &b| cmp_stroke_uid(a as usize, b as usize));
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0
                        && cmp_stroke_uid(uids[i - 1] as usize, uids[i] as usize)
                            != Ordering::Equal
                    {
                        rank += 1;
                    }
                    dense_rank[uids[i] as usize] = rank;
                }
            }
            _ => {
                let (key_arena, key_spans) =
                    crate::collate::build_sort_key_arena_from_spans(&norm_arena, &norm_spans);
                let mut uids: Vec<(u64, u32)> = key_spans
                    .iter()
                    .enumerate()
                    .map(|(id, &(off, blen))| {
                        (prefix_u64(&key_arena[off as usize..(off + blen) as usize]), id as u32)
                    })
                    .collect();
                let ka = key_arena.as_slice();
                let ks = key_spans.as_slice();
                parallel_stable_sort(&mut uids, &|a, b| {
                    a.0.cmp(&b.0).then_with(|| {
                        let (oa, la) = ks[a.1 as usize];
                        let (ob, lb) = ks[b.1 as usize];
                        ka[oa as usize..(oa + la) as usize]
                            .cmp(&ka[ob as usize..(ob + lb) as usize])
                    })
                });
                let mut rank = 0u32;
                for i in 0..uids.len() {
                    if i > 0 {
                        let (op, lp) = ks[uids[i - 1].1 as usize];
                        let (oc, lc) = ks[uids[i].1 as usize];
                        if ka[op as usize..(op + lp) as usize]
                            != ka[oc as usize..(oc + lc) as usize]
                        {
                            rank += 1;
                        }
                    }
                    dense_rank[uids[i].1 as usize] = rank;
                }
            }
        }
        for k in &mut keys {
            if k.kind == CompactKey::KIND_TEXT {
                k.payload = dense_rank[k.payload as usize] as u64;
            } else if k.kind == CompactKey::KIND_BOOL {
                let hi = k.payload & 0xFFFF_FFFF_0000_0000;
                k.payload = hi | (dense_rank[(k.payload as u32) as usize] as u64);
            }
        }
    }
    keys
}

/// Top-down MSD tie-refinement using `CompactKey` + `parallel_stable_sort`, shared by
/// color/icon vertical sorts and all horizontal multi-level sorts.
fn msd_sort_lines_compact(
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    mut conditional_format: Option<&mut SortFormatting>,
    order: &mut [u32],
    active: &[&SortKey],
    horizontal: bool,
) {
    let mut ties: Vec<std::ops::Range<usize>> = vec![0..order.len()];
    for &key in active {
        if ties.is_empty() {
            break;
        }
        let is_format_key = matches!(
            key.mode,
            SortMode::FillColor(_) | SortMode::FontColor(_) | SortMode::Icon { .. }
        );
        let mut ranks = HashMap::new();
        if let SortMode::Custom(values) = &key.mode {
            for (idx, value) in values.iter().enumerate() {
                ranks.entry(value.trim().to_ascii_lowercase()).or_insert(idx);
            }
        }
        let mut key_cache = crate::collate::SortKeyCache::new();
        let mut next_ties: Vec<std::ops::Range<usize>> = Vec::new();
        let asc = key.asc;

        for span in ties {
            let slice = &order[span.clone()];
            let prepared = if is_format_key {
                build_format_compact_keys(
                    sheet,
                    styles,
                    conditional_format.as_deref_mut(),
                    slice,
                    key,
                    horizontal,
                )
            } else if horizontal {
                build_compact_keys_for_cols(sheet, key.col, slice, key, &ranks)
            } else {
                build_compact_keys_for_rows(sheet, slice, key, &ranks, &mut key_cache)
            };
            let mut local: Vec<(CompactKey, u32)> = prepared
                .into_iter()
                .zip(slice.iter().copied())
                .collect();
            parallel_stable_sort(&mut local, &|a, b| a.0.compare(b.0, asc));
            let mut i = 0usize;
            while i < local.len() {
                let mut j = i + 1;
                while j < local.len() && local[i].0.compare(local[j].0, asc) == Ordering::Equal {
                    j += 1;
                }
                if j - i > 1 {
                    next_ties.push((span.start + i)..(span.start + j));
                }
                i = j;
            }
            for (dst, (_, line_id)) in order[span].iter_mut().zip(local) {
                *dst = line_id;
            }
        }
        ties = next_ties;
    }
}

fn multi_sort_order(sheet: &Sheet, region: (u32,u32,u32,u32), keys: &[SortKey], header: bool)
                    -> Result<Option<LinePermutation>,String> {
    let (mut r1, c1, mut r2, mut c2) = region;
    if header {
        let skip = crate::sort_filter::sort_header_rows(sheet, (r1, c1, r2, c2)).max(1);
        r1 = r1.saturating_add(skip);
    }
    if r2 <= r1 || c2 < c1 || keys.is_empty() {
        return Ok(None);
    }
    // Validate merges/arrays/spills across the full post-header selection BEFORE trimming >200k tails.
    crate::sort_filter::validate_sort_region(sheet, (r1, c1, r2, c2))?;
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
        let Some((_, _, tr2, tc2)) = record_move_bounds(sheet, (r1, c1, r2, c2)) else {
            return Ok(None);
        };
        let max_key_col = keys
            .iter()
            .filter(|k| (c1..=c2).contains(&k.col))
            .map(|k| k.col)
            .max()
            .unwrap_or(c1);
        r2 = r2.min(tr2);
        c2 = c2.min(tc2.max(max_key_col));
        if r2 <= r1 || c2 < c1 {
            return Ok(None);
        }
    }
    let mut order: Vec<u32> = (r1..=r2).collect();
    let active: Vec<&SortKey> = keys.iter().filter(|k| (c1..=c2).contains(&k.col)).collect();
    if active.is_empty() {
        return Ok(Some(((r1, c1, r2, c2), false, order)));
    }

    // Top-down MSD tie-refinement: sort all rows by primary key once, then evaluate
    // secondary/tertiary keys ONLY on tied sub-slices (`len > 1`).
    let mut ties: Vec<std::ops::Range<usize>> = vec![0..order.len()];
    for key in active {
        if ties.is_empty() {
            break;
        }
        let mut ranks = HashMap::new();
        if let SortMode::Custom(values) = &key.mode {
            for (idx, value) in values.iter().enumerate() {
                ranks.entry(value.trim().to_ascii_lowercase()).or_insert(idx);
            }
        }
        let mut key_cache = crate::collate::SortKeyCache::new();
        let mut next_ties: Vec<std::ops::Range<usize>> = Vec::new();

        if ties.len() == 1 && ties[0] == (0..order.len()) {
            let prepared = build_compact_keys_for_rows(sheet, &order, key, &ranks, &mut key_cache);
            let mut indexed: Vec<(CompactKey, u32)> = prepared
                .into_iter()
                .zip(order.iter().copied())
                .collect();
            let asc = key.asc;
            parallel_stable_sort(&mut indexed, &|a, b| a.0.compare(b.0, asc));
            let mut i = 0usize;
            while i < indexed.len() {
                let mut j = i + 1;
                while j < indexed.len() && indexed[i].0.compare(indexed[j].0, asc) == Ordering::Equal
                {
                    j += 1;
                }
                if j - i > 1 {
                    next_ties.push(i..j);
                }
                i = j;
            }
            for (dst, (_, row_id)) in order.iter_mut().zip(indexed) {
                *dst = row_id;
            }
        } else {
            for span in ties {
                let slice = &order[span.clone()];
                let prepared = build_compact_keys_for_rows(sheet, slice, key, &ranks, &mut key_cache);
                let mut local: Vec<(CompactKey, u32)> = prepared
                    .into_iter()
                    .zip(slice.iter().copied())
                    .collect();
                let asc = key.asc;
                parallel_stable_sort(&mut local, &|a, b| a.0.compare(b.0, asc));
                let mut i = 0usize;
                while i < local.len() {
                    let mut j = i + 1;
                    while j < local.len() && local[i].0.compare(local[j].0, asc) == Ordering::Equal {
                        j += 1;
                    }
                    if j - i > 1 {
                        next_ties.push((span.start + i)..(span.start + j));
                    }
                    i = j;
                }
                for (dst, (_, row_id)) in order[span].iter_mut().zip(local) {
                    *dst = row_id;
                }
            }
        }
        ties = next_ties;
    }
    Ok(Some(((r1, c1, r2, c2), false, order)))
}

pub fn sort_multi(sheet: &mut Sheet, region: (u32, u32, u32, u32), keys: &[SortKey], header: bool) -> usize {
    match multi_sort_order_with_context(sheet, None, None, 0, region, keys, header, false) {
        Ok(Some((rect, horiz, order))) => apply_line_permutation(sheet, rect, order, horiz),
        _ => 0,
    }
}

#[inline]
fn fnv_mix(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
fn hash_display_field(h: u64, col: u32, v: &Value) -> u64 {
    match v {
        Value::Empty => h,
        Value::Text(t) if t.is_empty() => h,
        Value::Text(t) => {
            let mut h = fnv_mix(h, &col.to_le_bytes());
            h = fnv_mix(h, &(t.len() as u64).to_le_bytes());
            fnv_mix(h, t.as_bytes())
        }
        Value::Bool(b) => {
            let s = if *b { b"TRUE".as_slice() } else { b"FALSE".as_slice() };
            let mut h = fnv_mix(h, &col.to_le_bytes());
            h = fnv_mix(h, &(s.len() as u64).to_le_bytes());
            fnv_mix(h, s)
        }
        Value::Error(e) => {
            let s = e.text().as_bytes();
            let mut h = fnv_mix(h, &col.to_le_bytes());
            h = fnv_mix(h, &(s.len() as u64).to_le_bytes());
            fnv_mix(h, s)
        }
        Value::Number(n) => crate::model::with_formatted_number(*n, |text| {
            if text.is_empty() {
                h
            } else {
                let mut h = fnv_mix(h, &col.to_le_bytes());
                h = fnv_mix(h, &(text.len() as u64).to_le_bytes());
                fnv_mix(h, text.as_bytes())
            }
        }),
    }
}

#[inline]
fn values_same_display(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Empty, Value::Empty) => true,
        (Value::Empty, Value::Text(t)) | (Value::Text(t), Value::Empty) => t.is_empty(),
        (Value::Text(x), Value::Text(y)) => Arc::ptr_eq(x, y) || x == y,
        (Value::Number(x), Value::Number(y)) if x == y => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Error(x), Value::Error(y)) => x == y,
        _ => a.with_display_str(|sa| b.with_display_str(|sb| sa == sb)),
    }
}

fn rows_match_on_cols(sheet: &Sheet, r_a: u32, r_b: u32, cols: &[u32]) -> bool {
    cols.iter()
        .all(|&c| values_same_display(sheet.value_ref(r_a, c).as_ref(), sheet.value_ref(r_b, c).as_ref()))
}

fn rows_match_on_slabs(
    col_slabs: &[(u32, Vec<Option<&ColSlab>>)],
    p_lo: u32,
    r_a: u32,
    r_b: u32,
) -> bool {
    let pa = ((r_a / PAGE_ROWS) - p_lo) as usize;
    let oa = r_a % PAGE_ROWS;
    let pb = ((r_b / PAGE_ROWS) - p_lo) as usize;
    let ob = r_b % PAGE_ROWS;
    for (_, slabs) in col_slabs {
        let va = slabs[pa].and_then(|s| s.value_ref(oa));
        let vb = slabs[pb].and_then(|s| s.value_ref(ob));
        let a_ref = va.as_deref().unwrap_or(&Value::Empty);
        let b_ref = vb.as_deref().unwrap_or(&Value::Empty);
        if !values_same_display(a_ref, b_ref) {
            return false;
        }
    }
    true
}

/// Trim large record selections without discarding fields that only carry metadata.
pub fn record_move_bounds(
    sheet: &Sheet,
    (r1,c1,mut r2,mut c2): (u32,u32,u32,u32),
) -> Option<(u32,u32,u32,u32)> {
    if r2 < r1 || c2 < c1 {
        return None;
    }
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
        // Trim the genuinely empty tail. Notes, links, and explicit formats can
        // belong to a record even when its last field contains no cell value.
        let mut extent = sheet.used_bounds().map(|(_, _, r, c)| (r.min(r2), c.min(c2)));
        let include = |extent: &mut Option<(u32, u32)>, r: u32, c: u32| {
            if (r1..=r2).contains(&r) && (c1..=c2).contains(&c) {
                *extent = Some(extent.map_or((r, c), |(er, ec)| (er.max(r), ec.max(c))));
            }
        };
        for k in sheet.notes.keys().chain(sheet.threads.keys()) {
            include(&mut extent, k.row, k.col);
        }
        for &(r, c) in sheet.rich.keys() {
            include(&mut extent, r, c);
        }
        if let Some((sr, sc)) = sheet.styles.max_coords()
            && sr >= r1
            && sc >= c1
        {
            let already_covered =
                extent.is_some_and(|(er, ec)| er >= sr.min(r2) && ec >= sc.min(c2));
            if !already_covered {
                for (k, _) in sheet.styles.iter_rect((r1, c1, sr.min(r2), sc.min(c2))) {
                    include(&mut extent, k.row, k.col);
                }
            }
        }
        for (&pos, link) in &sheet.hyperlinks {
            let (r, c, er, ec) = link.rect(pos);
            if r <= r2 && c <= c2 && er >= r1 && ec >= c1 {
                include(&mut extent, er.min(r2), ec.min(c2));
            }
        }
        (r2,c2) = extent?;
        if r2 < r1 || c2 < c1 {
            return None;
        }
    }
    Some((r1,c1,r2,c2))
}

/// Zero-bucket-`Vec` hash index for `distinct_rows`:
/// - The first row seen for each 64-bit hash `h` is stored inline in `first: FxHashMap<u64, u32>`,
///   achieving **0** per-row `Vec<u32>` heap allocations in the normal collision-free case.
/// - Only when an actual 64-bit hash collision occurs (`matches(first_row, row) == false`)
///   does the hash spill into `overflow: FxHashMap<u64, Vec<u32>>`.
struct RowHashBuckets {
    first: FxHashMap<u64, u32>,
    overflow: FxHashMap<u64, Vec<u32>>,
}

impl RowHashBuckets {
    #[inline]
    fn new() -> Self {
        Self {
            first: FxHashMap::default(),
            overflow: FxHashMap::default(),
        }
    }

    /// Insert `row` under hash `h` if no existing row in the bucket satisfies `matches(prev, row)`.
    /// Returns `true` when `row` is distinct (first occurrence) and should be kept.
    #[inline]
    fn insert_if_distinct(
        &mut self,
        h: u64,
        row: u32,
        mut matches: impl FnMut(u32, u32) -> bool,
    ) -> bool {
        use std::collections::hash_map::Entry;
        match self.first.entry(h) {
            Entry::Vacant(slot) => {
                slot.insert(row);
                true
            }
            Entry::Occupied(slot) => {
                let first_row = *slot.get();
                if matches(first_row, row) {
                    return false;
                }
                let extra = self.overflow.entry(h).or_default();
                if extra.iter().any(|&prev| matches(prev, row)) {
                    return false;
                }
                extra.push(row);
                true
            }
        }
    }

    #[cfg(test)]
    fn overflow_bucket_count(&self) -> usize {
        self.overflow.len()
    }
}

struct DedupPlan {
    rect: (u32, u32, u32, u32),
    /// `Some(vis_rows)` when active `sheet.hidden_rows` intersects `rect.0..=rect.2`;
    /// only visible rows participate in deduplication and compact strictly within visible slots,
    /// leaving filter-hidden rows completely untouched in place.
    visible_rows: Option<Vec<u32>>,
    keep: Vec<u32>,
    #[cfg(test)]
    overflow_buckets: usize,
}

impl DedupPlan {
    #[inline]
    fn removed_count(&self) -> usize {
        match &self.visible_rows {
            Some(vis) => vis.len().saturating_sub(self.keep.len()),
            None => (self.rect.2 - self.rect.0 + 1) as usize - self.keep.len(),
        }
    }
}

fn distinct_rows_plan(
    sheet: &Sheet,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
    pictures: &RowPictures,
) -> Option<DedupPlan> {
    let (mut r1, c1, r2, c2) = record_move_bounds(sheet, region)?;
    if header && r2 > r1 {
        r1 += 1;
    }
    let mut use_cols: Vec<u32> = if cols.is_empty() {
        (c1..=c2).collect()
    } else {
        cols.to_vec()
    };
    // Deduplicate column list preserving first occurrence so repeated col specs behave identically.
    let mut col_seen = HashSet::with_capacity(use_cols.len());
    use_cols.retain(|c| col_seen.insert(*c));

    let has_filter_hidden = sheet.hidden_rows.intersects_range(r1, r2);
    let visible_rows: Option<Vec<u32>> = if has_filter_hidden {
        let mut vis = Vec::new();
        for (lo, hi) in sheet.hidden_rows.complement_in(r1, r2) {
            vis.extend(lo..=hi);
        }
        if vis.is_empty() {
            return None;
        }
        Some(vis)
    } else {
        None
    };

    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    let mut buckets = RowHashBuckets::new();
    let mut keep = Vec::new();
    let row_count = visible_rows
        .as_ref()
        .map_or((r2 - r1 + 1) as u64, |v| v.len() as u64);
    let area = row_count * use_cols.len() as u64;
    if area > 4096 && area > sheet.len() as u64 * 4 {
        let selected: HashSet<u32> = use_cols.iter().copied().collect();
        let min_sel = use_cols.iter().copied().min().unwrap_or(c1);
        let max_sel = use_cols.iter().copied().max().unwrap_or(c2);
        let mut row_hashes: FxHashMap<u32, u64> = FxHashMap::default();
        // `sheet.iter_rect_views` visits in ascending `(row, col)` order!
        let mut sorted_cols = use_cols.clone();
        sorted_cols.sort_unstable();
        for (k, cell) in sheet.iter_rect_views((r1, min_sel, r2, max_sel)) {
            if has_filter_hidden && sheet.hidden_rows.contains(&k.row) {
                continue;
            }
            if selected.contains(&k.col) {
                let entry = row_hashes.entry(k.row).or_insert(FNV_OFFSET);
                *entry = hash_display_field(*entry, k.col, cell.value().as_ref());
            }
        }
        let mut occupied_rows: Vec<(u32, u64)> = row_hashes.into_iter().collect();
        occupied_rows.sort_unstable_by_key(|&(r, _)| r);
        // Find the first completely blank candidate row (not in `occupied_rows`), if any.
        let mut first_blank: Option<u32> = None;
        if let Some(vis) = &visible_rows {
            let mut occ_i = 0usize;
            for &vr in vis {
                while occ_i < occupied_rows.len() && occupied_rows[occ_i].0 < vr {
                    occ_i += 1;
                }
                if occ_i < occupied_rows.len() && occupied_rows[occ_i].0 == vr {
                    occ_i += 1;
                } else {
                    first_blank = Some(vr);
                    break;
                }
            }
        } else {
            let mut expected_r = r1;
            for &(r, _) in &occupied_rows {
                if r > expected_r {
                    first_blank = Some(expected_r);
                    break;
                }
                expected_r = r.saturating_add(1);
            }
            if first_blank.is_none() && expected_r <= r2 {
                first_blank = Some(expected_r);
            }
        }
        let same_row = |a: u32, b: u32| {
            rows_match_on_cols(sheet, a, b, &sorted_cols) && pictures.same_row(a, b, &sorted_cols)
        };
        let mut blank_emitted = false;
        for (row, h) in occupied_rows {
            let h = pictures.hash_row(h, row, &sorted_cols);
            if let Some(br) = first_blank
                && !blank_emitted
                && br < row
            {
                blank_emitted = true;
                if buckets.insert_if_distinct(FNV_OFFSET, br, same_row) {
                    keep.push(br);
                }
            }
            if buckets.insert_if_distinct(h, row, same_row) {
                keep.push(row);
            }
        }
        if let Some(br) = first_blank
            && !blank_emitted
            && buckets.insert_if_distinct(FNV_OFFSET, br, same_row)
        {
            keep.push(br);
        }
    } else {
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        let col_slabs: Vec<(u32, Vec<Option<&ColSlab>>)> = use_cols
            .iter()
            .map(|&c| (c, sheet.cells().col_page_slices(c, p_lo, p_hi)))
            .collect();
        let mut check_row = |row: u32| {
            let pi_idx = ((row / PAGE_ROWS) - p_lo) as usize;
            let r_off = row % PAGE_ROWS;
            let mut h = FNV_OFFSET;
            for &(c, ref slabs) in &col_slabs {
                if let Some(slab) = slabs[pi_idx]
                    && let Some(val) = slab.value_ref(r_off)
                {
                    h = hash_display_field(h, c, val.as_ref());
                }
            }
            h = pictures.hash_row(h, row, &use_cols);
            if buckets.insert_if_distinct(h, row, |prev, cur| {
                rows_match_on_slabs(&col_slabs, p_lo, prev, cur)
                    && pictures.same_row(prev, cur, &use_cols)
            }) {
                keep.push(row);
            }
        };
        if let Some(vis) = &visible_rows {
            for &row in vis {
                check_row(row);
            }
        } else {
            for row in r1..=r2 {
                check_row(row);
            }
        }
    }
    #[cfg(test)]
    let overflow_buckets = buckets.overflow.len();
    Some(DedupPlan {
        rect: (r1, c1, r2, c2),
        visible_rows,
        keep,
        #[cfg(test)]
        overflow_buckets,
    })
}

#[cfg(test)]
fn distinct_rows_with_stats(
    sheet: &Sheet,
    region: (u32,u32,u32,u32),
    cols: &[u32],
    header: bool,
) -> Option<((u32,u32,u32,u32),Vec<u32>, usize)> {
    distinct_rows_plan(sheet, region, cols, header, &RowPictures::default())
        .map(|p| (p.rect, p.keep, p.overflow_buckets))
}

/// Compute exact `hidden_rows_user` row transitions `(row, before, after)` when deduplication
/// compacts surviving rows in `r1..=r2`. Rows outside `r1..=r2` and filter-hidden rows in
/// `sheet.hidden_rows` remain untouched.
fn compute_dedup_hidden_rows_user_diff(
    sheet: &Sheet,
    r1: u32,
    r2: u32,
    visible_rows: Option<&[u32]>,
    keep: &[u32],
) -> Vec<(u32, bool, bool)> {
    if !sheet.hidden_rows_user.intersects_range(r1, r2) {
        return Vec::new();
    }
    let has_filter_hidden = visible_rows.is_some();
    let mut old_hidden: Vec<u32> = Vec::new();
    for &(lo, hi) in sheet.hidden_rows_user.intervals() {
        if hi < r1 {
            continue;
        }
        if lo > r2 {
            break;
        }
        for r in lo.max(r1)..=hi.min(r2) {
            if has_filter_hidden && sheet.hidden_rows.contains(&r) {
                continue;
            }
            old_hidden.push(r);
        }
    }
    if old_hidden.is_empty() {
        return Vec::new();
    }
    let mut new_hidden: Vec<u32> = Vec::with_capacity(old_hidden.len());
    for &src in &old_hidden {
        if let Ok(idx) = keep.binary_search(&src) {
            let dst = match visible_rows {
                Some(vis) => vis[idx],
                None => r1 + idx as u32,
            };
            new_hidden.push(dst);
        }
    }
    new_hidden.sort_unstable();
    let mut diff: Vec<(u32, bool, bool)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old_hidden.len() || j < new_hidden.len() {
        match (old_hidden.get(i), new_hidden.get(j)) {
            (Some(&a), Some(&b)) if a == b => {
                i += 1;
                j += 1;
            }
            (Some(&a), Some(&b)) if a < b => {
                diff.push((a, true, false));
                i += 1;
            }
            (Some(&a), None) => {
                diff.push((a, true, false));
                i += 1;
            }
            (_, Some(&b)) => {
                diff.push((b, false, true));
                j += 1;
            }
            (None, None) => break,
        }
    }
    diff
}

fn plan_reorder_notes_visible_dedup(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    vis_rows: &[u32],
    keep: &[u32],
) -> crate::undo::NoteUndoEdit {
    let mut out = crate::undo::NoteUndoEdit::default();
    if sheet.notes.is_empty()
        && sheet.threads.is_empty()
        && sheet.hyperlinks.is_empty()
        && sheet.rich.is_empty()
        && sheet.rich_vm.is_empty()
    {
        return out;
    }
    let (r1, c1, r2, c2) = rect;
    let in_rect_vis = |r: u32, c: u32| {
        r >= r1 && r <= r2 && c >= c1 && c <= c2 && !sheet.hidden_rows.contains(&r)
    };
    let mut inverse: HashMap<u32, u32> = HashMap::with_capacity(keep.len());
    let mut dst_to_src: HashMap<u32, Option<u32>> = HashMap::with_capacity(vis_rows.len());
    for (k, &dst) in vis_rows.iter().enumerate() {
        let src = keep.get(k).copied();
        dst_to_src.insert(dst, src);
        if let Some(s) = src {
            inverse.insert(s, dst);
        }
    }
    out.links = crate::hyperlinks::reorder_links_mapped_rows(sheet, sheet_idx, rect, &inverse);
    let collect_coords = |keys: Vec<(u32, u32)>| -> Vec<(u32, u32)> {
        let mut coords = Vec::with_capacity(keys.len() * 2);
        for (r, c) in keys {
            coords.push((r, c));
            if let Some(&dst_r) = inverse.get(&r) {
                coords.push((dst_r, c));
            }
        }
        coords.sort_unstable();
        coords.dedup();
        coords
    };
    if !sheet.rich_vm.is_empty() {
        let keys = sheet
            .rich_vm
            .keys()
            .map(|k| (k.row, k.col))
            .filter(|&(r, c)| in_rect_vis(r, c))
            .collect();
        let vm_at = |r: u32, c: u32| sheet.rich_vm.get(&crate::CellRef::new(r, c)).copied();
        for (r, c) in collect_coords(keys) {
            let before = vm_at(r, c);
            let after = dst_to_src.get(&r).copied().flatten().and_then(|src| vm_at(src, c));
            if before != after {
                out.vm.push((sheet_idx, (r, c), before, after));
            }
        }
    }
    if !sheet.rich.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .rich
            .keys()
            .copied()
            .filter(|&(r, c)| in_rect_vis(r, c))
            .collect();
        for (dst_r, dst_c) in collect_coords(keys) {
            let src_r = dst_to_src.get(&dst_r).copied().flatten();
            let before = sheet.rich.get(&(dst_r, dst_c));
            let after = src_r.and_then(|sr| sheet.rich.get(&(sr, dst_c)));
            if before != after {
                out.rich
                    .push((sheet_idx, (dst_r, dst_c), before.cloned(), after.cloned()));
            }
        }
    }
    if !sheet.notes.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .notes
            .keys()
            .filter(|k| in_rect_vis(k.row, k.col))
            .map(|k| (k.row, k.col))
            .collect();
        for (dst_r, dst_c) in collect_coords(keys) {
            let dst_key = crate::model::CellRef::new(dst_r, dst_c);
            let before = sheet.notes.get(&dst_key).cloned();
            let src_r = dst_to_src.get(&dst_r).copied().flatten();
            let after = src_r.and_then(|sr| {
                sheet
                    .notes
                    .get(&crate::model::CellRef::new(sr, dst_c))
                    .cloned()
                    .map(|mut n| {
                        n.r = dst_r;
                        n.c = dst_c;
                        n
                    })
            });
            if before != after {
                out.notes.push((sheet_idx, (dst_r, dst_c), before, after));
            }
        }
    }
    if !sheet.threads.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .threads
            .keys()
            .filter(|k| in_rect_vis(k.row, k.col))
            .map(|k| (k.row, k.col))
            .collect();
        for (dst_r, dst_c) in collect_coords(keys) {
            let dst_key = crate::model::CellRef::new(dst_r, dst_c);
            let before = sheet.threads.get(&dst_key).cloned();
            let src_r = dst_to_src.get(&dst_r).copied().flatten();
            let after = src_r.and_then(|sr| {
                sheet
                    .threads
                    .get(&crate::model::CellRef::new(sr, dst_c))
                    .cloned()
                    .map(|mut tc| {
                        tc.r = dst_r;
                        tc.c = dst_c;
                        tc
                    })
            });
            if before != after {
                out.threads.push((sheet_idx, (dst_r, dst_c), before, after));
            }
        }
    }
    out.retain_unchanged_note_baselines(|_, k| sheet.notes.get(&k));
    out
}

fn reorder_visible_dedup_lines(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    vis_rows: &[u32],
    keep: &[u32],
) -> RowChanges {
    let (r1, c1, r2, c2) = rect;
    let removed = vis_rows.len().saturating_sub(keep.len());
    let mut changes = RowChanges::default();
    changes.count = removed;
    if removed == 0 {
        return changes;
    }
    let mut fill_cache = crate::refs::FillFormulas::default();
    for (k, &dst) in vis_rows.iter().enumerate() {
        let src = keep.get(k).copied();
        if src == Some(dst) {
            continue;
        }
        for col in c1..=c2 {
            if let Some(d) =
                reorder_delta_cached(sheet, sheet_idx, dst, src, col, false, true, &mut fill_cache)
            {
                changes.deltas.push(d);
            }
        }
    }
    changes.notes = plan_reorder_notes_visible_dedup(sheet, sheet_idx, rect, vis_rows, keep);
    changes.hidden_rows_user =
        compute_dedup_hidden_rows_user_diff(sheet, r1, r2, Some(vis_rows), keep);
    changes
}

/// Compares cell values only. A sheet of a workbook that may hold in-cell pictures needs
/// [`count_duplicates_with_pictures`].
pub fn count_duplicates(sheet: &Sheet, region: (u32, u32, u32, u32), cols: &[u32], header: bool) -> usize {
    count_duplicates_with_pictures(sheet, region, cols, header, &RowPictures::default())
}

pub fn count_duplicates_with_pictures(
    sheet: &Sheet,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
    pictures: &RowPictures,
) -> usize {
    distinct_rows_plan(sheet, region, cols, header, pictures).map_or(0, |plan| plan.removed_count())
}

/// Compares cell values only, like [`count_duplicates`].
pub fn plan_remove_duplicates(
    sheet: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
) -> RowChanges {
    plan_remove_duplicates_with_pictures(sheet, sheet_idx, region, cols, header, &RowPictures::default())
}

pub fn plan_remove_duplicates_with_pictures(
    sheet: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
    pictures: &RowPictures,
) -> RowChanges {
    let Some(plan) = distinct_rows_plan(sheet, region, cols, header, pictures) else {
        return RowChanges::default();
    };
    if let Some(vis_rows) = &plan.visible_rows {
        return reorder_visible_dedup_lines(sheet, sheet_idx, plan.rect, vis_rows, &plan.keep);
    }
    let (r1, _, r2, _) = plan.rect;
    let hidden_diff = compute_dedup_hidden_rows_user_diff(sheet, r1, r2, None, &plan.keep);
    let mut changes = reorder_lines(sheet, sheet_idx, plan.rect, plan.keep, false, true);
    changes.hidden_rows_user = hidden_diff;
    changes
}

/// Result summary for columnar in-place duplicate removal (`remove_duplicates_with_sample`).
#[derive(Debug, Default)]
pub struct DedupApplyReport {
    /// Number of duplicate rows removed.
    pub removed_rows: usize,
    /// Exact count of cells changed (value, formula, declaration, or style).
    pub changed_cells: usize,
    /// Up to `max_sample` leading `CellDelta`s for revision audit logging.
    pub sample: Vec<CellDelta>,
    /// True if any notes, threaded comments, hyperlinks, or rich-text runs changed.
    pub notes_changed: bool,
}

fn gather_dynamic_declarations_dedup(
    source: &Sheet,
    sheet: &mut Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    keep: &[u32],
) -> usize {
    let mut anchors = source
        .dynamic_formula_declarations()
        .iter()
        .filter(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
        .peekable();
    if anchors.peek().is_none() {
        return 0;
    }
    let mut extra = 0usize;
    let mut update = |(r, c), declared| {
        if cell_views_eq(source.get_view(r, c), sheet.get_view(r, c))
            && source.style_of(r, c) == sheet.style_of(r, c)
        {
            extra += 1;
        }
        sheet.set_dynamic_formula_declaration(r, c, declared);
    };
    for k in anchors {
        let src_into = keep.get((k.row - r1) as usize).copied();
        if !src_into.is_some_and(|sr| source.is_declared_dynamic_formula(sr, k.col)) {
            update((k.row, k.col), false);
        }
        // `keep` from `distinct_rows` is strictly increasing.
        if let Ok(dst_idx) = keep.binary_search(&k.row) {
            let dst_r = r1 + dst_idx as u32;
            if !source.is_declared_dynamic_formula(dst_r, k.col) {
                update((dst_r, k.col), true);
            }
        }
    }
    extra
}

fn collect_dedup_sample(
    sheet: &Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    keep: &[u32],
    max_sample: usize,
) -> Vec<CellDelta> {
    if max_sample == 0 {
        return Vec::new();
    }
    let (r1, c1, r2, c2) = rect;
    let lines = (r2 - r1 + 1) as usize;
    let area = lines as u64 * (c2 - c1 + 1) as u64;
    let mut sample = Vec::with_capacity(max_sample.min(64));
    let mut fill_cache = crate::refs::FillFormulas::default();
    if area <= 4096 || area <= (sheet.len() + sheet.styles.len()) as u64 * 4 {
        let first_moved = keep
            .iter()
            .enumerate()
            .position(|(i, &src)| src != r1 + i as u32)
            .unwrap_or(keep.len());
        'dense: for dst in (r1 + first_moved as u32)..=r2 {
            let src = keep.get((dst - r1) as usize).copied();
            if src == Some(dst) {
                continue;
            }
            for col in c1..=c2 {
                if let Some(d) =
                    reorder_delta_cached(sheet, sheet_idx, dst, src, col, false, true, &mut fill_cache)
                {
                    sample.push(d);
                    if sample.len() >= max_sample {
                        break 'dense;
                    }
                }
            }
        }
        return sample;
    }

    // Sparse path: gather candidate `(row, col)` coordinates in ascending row-major order.
    let mut candidates = Vec::new();
    for k in sheet
        .cells()
        .stored_cells_in(rect)
        .map(|(k, _)| k)
        .chain(sheet.styles.iter_rect(rect).map(|(k, _)| k))
    {
        if keep.get((k.row - r1) as usize) != Some(&k.row) {
            candidates.push((k.row, k.col));
        }
        if let Ok(dst_idx) = keep.binary_search(&k.row) {
            let dst = r1 + dst_idx as u32;
            if dst != k.row {
                candidates.push((dst, k.col));
            }
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    let different_row_style = |dst: u32| {
        keep.get((dst - r1) as usize)
            .is_some_and(|src| sheet.row_styles.get(src) != sheet.row_styles.get(&dst))
    };
    for (dst, col) in candidates {
        if !different_row_style(dst) {
            let src = keep.get((dst - r1) as usize).copied();
            if let Some(d) =
                reorder_delta_cached(sheet, sheet_idx, dst, src, col, false, true, &mut fill_cache)
            {
                sample.push(d);
                if sample.len() >= max_sample {
                    return sample;
                }
            }
        }
    }
    if !sheet.row_styles.is_empty() {
        for dst in r1..=r2 {
            if different_row_style(dst) {
                let src = keep.get((dst - r1) as usize).copied();
                for col in c1..=c2 {
                    if let Some(d) = reorder_delta_cached(
                        sheet,
                        sheet_idx,
                        dst,
                        src,
                        col,
                        false,
                        true,
                        &mut fill_cache,
                    ) {
                        sample.push(d);
                        if sample.len() >= max_sample {
                            return sample;
                        }
                    }
                }
            }
        }
    }
    sample
}

/// Apply duplicate removal directly to `sheet` using parallel columnar gather (zero full
/// `CellDelta` materialization) and optionally collect up to `max_sample` leading `CellDelta`s
/// for revision audit logging. Compares cell values only, like [`count_duplicates`].
pub fn remove_duplicates_with_sample(
    sheet: &mut Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
    max_sample: usize,
) -> DedupApplyReport {
    let pictures = RowPictures::default();
    remove_duplicates_with_pictures(sheet, sheet_idx, region, cols, header, &pictures, max_sample)
}

pub fn remove_duplicates_with_pictures(
    sheet: &mut Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    cols: &[u32],
    header: bool,
    pictures: &RowPictures,
    max_sample: usize,
) -> DedupApplyReport {
    let Some(plan) = distinct_rows_plan(sheet, region, cols, header, pictures) else {
        return DedupApplyReport::default();
    };
    let rect = plan.rect;
    let (r1, c1, r2, c2) = rect;
    let removed = plan.removed_count();
    if removed == 0 {
        return DedupApplyReport::default();
    }
    if let Some(vis_rows) = plan.visible_rows {
        let changes = reorder_visible_dedup_lines(sheet, sheet_idx, rect, &vis_rows, &plan.keep);
        let changed_cells = changes.deltas.len();
        let notes_changed = !changes.notes.is_empty();
        let hidden_changed = !changes.hidden_rows_user.is_empty();
        let sample = if max_sample == 0 {
            Vec::new()
        } else {
            changes.deltas.iter().take(max_sample).cloned().collect()
        };
        changes.apply(sheet);
        if (changed_cells > 0 || notes_changed || hidden_changed) && !sheet.loading {
            sheet.edited = true;
        }
        return DedupApplyReport {
            removed_rows: removed,
            changed_cells,
            sample,
            notes_changed,
        };
    }
    let keep = plan.keep;
    let hidden_diff = compute_dedup_hidden_rows_user_diff(sheet, r1, r2, None, &keep);
    let sample = collect_dedup_sample(sheet, sheet_idx, rect, &keep, max_sample);
    let p_lo = r1 / PAGE_ROWS;
    let p_hi = r2 / PAGE_ROWS;
    let metadata = plan_reorder_notes(sheet, sheet_idx, rect, &keep, false);
    let notes_changed = !metadata.is_empty();
    let source = sheet.search_snapshot();
    let (cells, cleared) = sheet.cells_and_cleared_mut();
    let cell_changed = cells.gather_rows(source.cells(), rect, &keep, &source.name, cleared);
    let has_styles = !source.styles.is_empty()
        || !source.row_styles.is_empty()
        || !source.col_styles.is_empty()
        || !sheet.styles.is_empty();
    let mut style_only_changed = 0usize;
    let mut any_style_changed = false;
    if has_styles {
        let n_pages = (p_hi - p_lo + 1) as usize;
        let col_list: Vec<u32> = (c1..=c2).collect();
        let build_style_col = |col: u32| -> (
            u32,
            Vec<Option<Arc<StyleColumn>>>,
            Vec<(u32, [u64; 4])>,
            usize,
            bool,
        ) {
            if uniform_col_style_in_range(&source, col, r1, r2).is_some() {
                return (col, Vec::new(), Vec::new(), 0, false);
            }
            let has_col_style = sheet.col_styles.contains_key(&col);
            let has_row_styles = !sheet.row_styles.is_empty();
            let mut slabs = Vec::with_capacity(n_pages);
            let mut edits = Vec::new();
            let mut extra_changed = 0usize;
            let mut col_ch = false;
            for page_idx in 0..n_pages {
                let pi = p_lo + page_idx as u32;
                let base = pi * PAGE_ROWS;
                let lo = r1.saturating_sub(base) as usize;
                let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
                let mut dense = [None::<u16>; PAGE_ROWS as usize];
                let old_sc = sheet.styles.page_col(pi, col);
                if let Some(osc) = old_sc {
                    for r in 0..PAGE_ROWS as usize {
                        dense[r] = osc.get(r as u32).copied();
                    }
                }
                let mut edit_mask = [0u64; 4];
                for r_off in lo..=hi {
                    let dst_r = base + r_off as u32;
                    let ord_idx = (dst_r - r1) as usize;
                    // Cleared tail retains existing styles; moved surviving rows carry their source style.
                    let Some(&src_r) = keep.get(ord_idx) else {
                        continue;
                    };
                    if src_r == dst_r {
                        continue;
                    }
                    let before_st = source.style_of(dst_r, col);
                    let after_st = source.style_of(src_r, col);
                    if before_st != after_st {
                        col_ch = true;
                        edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        dense[r_off] = (after_st != 0
                            || has_col_style
                            || (has_row_styles && sheet.row_styles.contains_key(&dst_r)))
                        .then_some(after_st);
                        if cell_views_eq(source.get_view(dst_r, col), sheet.get_view(dst_r, col)) {
                            extra_changed += 1;
                        }
                    }
                }
                slabs.push(StyleColumn::from_dense(&dense));
                if edit_mask != [0; 4] {
                    edits.push((pi, edit_mask));
                }
            }
            (col, slabs, edits, extra_changed, col_ch)
        };

        let area = u64::from(r2 - r1 + 1) * col_list.len() as u64;
        let results: Vec<_> = if area >= 16_384 && col_list.len() >= 2 {
            let n_threads = data_pool::max_workers().min(col_list.len());
            let mut slots: Vec<Option<_>> = (0..col_list.len()).map(|_| None).collect();
            let slots_ptr = slots.as_mut_ptr() as usize;
            let next_i = AtomicUsize::new(0);
            data_pool::run_parallel(n_threads, |_| {
                loop {
                    let i = next_i.fetch_add(1, AtomicOrdering::Relaxed);
                    if i >= col_list.len() {
                        break;
                    }
                    let res = build_style_col(col_list[i]);
                    // Safety: each index `i` is claimed at most once.
                    unsafe {
                        *(slots_ptr
                            as *mut Option<(
                                u32,
                                Vec<Option<Arc<StyleColumn>>>,
                                Vec<(u32, [u64; 4])>,
                                usize,
                                bool,
                            )>)
                            .add(i) = Some(res);
                    }
                }
            });
            slots.into_iter().map(Option::unwrap).collect()
        } else {
            col_list.iter().map(|&c| build_style_col(c)).collect()
        };

        for (col, slabs, edits, extra, col_ch) in results {
            style_only_changed += extra;
            if col_ch {
                any_style_changed = true;
                sheet.styles.install_col_pages(col, p_lo, slabs);
                for (pi, mask) in edits {
                    sheet.style_edits.or_page_mask(pi, col, mask);
                }
            }
        }
        if any_style_changed {
            sheet.bump_display_style_revision();
            if !sheet.loading {
                sheet.styles_dirty = true;
            }
        }
    }
    // Binding a picture validates the destination value. Install it only after gather.
    if notes_changed {
        metadata.apply_on_sheet(sheet, true);
    }
    let dyn_extra = gather_dynamic_declarations_dedup(&source, sheet, rect, &keep);
    let hidden_changed = !hidden_diff.is_empty();
    if hidden_changed {
        for &(row, _, after) in &hidden_diff {
            if after {
                sheet.hidden_rows_user.insert(row);
            } else {
                sheet.hidden_rows_user.remove(&row);
            }
        }
        sheet.layout_dirty = true;
        sheet.bump_display_style_revision();
    }
    let changed_cells = cell_changed + style_only_changed + dyn_extra;
    if (changed_cells > 0 || any_style_changed || hidden_changed || notes_changed) && !sheet.loading {
        sheet.edited = true;
    }
    DedupApplyReport {
        removed_rows: removed,
        changed_cells,
        sample,
        notes_changed,
    }
}

pub fn remove_duplicates(sheet: &mut Sheet, region: (u32, u32, u32, u32), cols: &[u32], header: bool) -> usize {
    remove_duplicates_with_sample(sheet, 0, region, cols, header, 0).removed_rows
}

/// 分列：按分隔符把每格拆到右边相邻列（右侧内容整体右移腾位置）
/// 分列选项（Excel“分列”向导里的那些开关）
#[derive(Clone, Debug)]
pub struct SplitOpts {
    pub delim: char,
    /// 额外分隔符集合（支持同时勾选逗号/分号/制表符/空格等）
    pub extra_delims: Vec<char>,
    /// 连续分隔符当一个（“a,,b” 或 “a   b” 不产生空列）
    pub merge_consecutive: bool,
    /// 双引号包起来的字段里不拆，`""` 表示一个引号
    pub quote: bool,
    /// 识别数字/日期；前导零（00123）保留为文本
    pub detect_types: bool,
    pub date_system: crate::model::DateSystem,
    /// 固定宽度模式：每列占几个字符（按字符数，不按字节）；None = 按分隔符拆
    pub fixed_widths: Option<Vec<usize>>,
    /// 逐列格式（Excel「列数据格式」）：None = 全部走 detect_types
    pub col_modes: Option<Vec<ColMode>>,
    /// 目标起始位置（Excel 分列第 3 步“目标区域”）；None = 原地覆盖
    pub destination: Option<(u32, u32)>,
}

/// 分列的逐列格式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColMode {
    /// 常规：按 detect_types 猜
    General,
    /// 文本：原样保留字符串（不转数字/日期）
    Text,
    /// 日期：能解析成日期就写序列号
    Date,
    /// 不导入此列：该列丢掉，后面的列左移
    Skip,
}

impl Default for SplitOpts {
    fn default() -> Self {
        Self {
            delim: ',',
            extra_delims: Vec::new(),
            merge_consecutive: false,
            quote: true,
            detect_types: true,
            date_system: crate::model::DateSystem::D1900,
            fixed_widths: None,
            col_modes: None,
            destination: None,
        }
    }
}

/// 分列结果
#[derive(Clone, Debug, Default)]
pub struct SplitReport {
    /// 写出去的格子数
    pub written: usize,
    /// 会覆盖掉右边原有非空格子的个数（执行前用于提示）
    pub overwritten: usize,
    /// 拆出来的最大列数
    pub width: usize,
    /// 识别出日期、百分比、金额的格子及其建议数字格式
    pub formatted_cells: Vec<(u32, u32, String)>,
}

/// Preview and execution both split the stored scalar. The displayed value
/// may be a formatted date or amount; it must not change the input grammar.
pub fn split_source_fields(
    value: &Value,
    has_formula: bool,
    in_place: bool,
    opts: &SplitOpts,
) -> Option<Vec<String>> {
    value.with_display_str(|text| {
        if text.is_empty() {
            return None;
        }
        let fields = split_fields(text, opts);
        if in_place && has_formula && fields.len() <= 1 {
            return None;
        }
        Some(fields)
    })
}

/// 按选项拆一行文本
pub fn split_fields(line: &str, opts: &SplitOpts) -> Vec<String> {
    if let Some(widths) = &opts.fixed_widths {
        return split_fixed(line, widths);
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if opts.quote && ch == '"' {
            if in_quote && chars.peek() == Some(&'"') {
                cur.push('"');
                chars.next();
            } else {
                in_quote = !in_quote;
            }
            continue;
        }
        if !in_quote && (ch == opts.delim || opts.extra_delims.contains(&ch)) {
            if opts.merge_consecutive && cur.trim().is_empty() {
                cur.clear();
                continue;
            }
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(ch);
    }
    out.push(cur);
    if opts.merge_consecutive {
        out.retain(|x| !x.trim().is_empty());
    }
    out
}

/// 返回值和建议数字格式；与粘贴、CSV 等入口共用同一套外来文字规则。
/// 「常规」列会把原来按文本存的数字转成数值，所以这里不看目标格的 `@` 格式。
fn detect_value(text: &str, opts: &SplitOpts) -> (Value, Option<String>) {
    if !opts.detect_types || text.trim().is_empty() {
        return (Value::text(crate::model::intern_short_str(text)), None);
    }
    let parsed = crate::input_parse::parse_external_text(text, "", opts.date_system);
    (parsed.value, parsed.auto_format)
}

/// 单次分列展开后的最大单元格上限（与 UI 权限/撤销批量展开上限对齐）。
pub const MAX_SPLIT_OUTPUT_CELLS: u64 = 200_000;

/// 分列展开矩形超出 `max_output_cells` 上限时由流式规划提前中止返回。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitLimitExceeded {
    pub estimated_cells: u64,
    pub limit: u64,
    /// 流式扫描实际已拆分的行数（前置快检拦截时为 0）。
    pub rows_split: usize,
}

/// 分列规划前置校验失败原因（在修改工作表前原子拒绝）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitPlanError {
    LimitExceeded(SplitLimitExceeded),
    OutOfBounds(String),
    MergeConflict(String),
    ArrayConflict(String),
}

impl SplitPlanError {
    pub fn message(&self) -> String {
        match self {
            Self::LimitExceeded(_) => "分列展开后超过 20 万格，请分批处理".to_string(),
            Self::OutOfBounds(m) | Self::MergeConflict(m) | Self::ArrayConflict(m) => m.clone(),
        }
    }
}

impl std::fmt::Display for SplitPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for SplitPlanError {}

/// 预拆分计划：一次扫描拆分整列、流式校验输出规模并统计覆盖格数，
/// 供调用方确认与预检后直接应用，消除 `dry_run=true` + `dry_run=false` 重复拆两遍的开销。
#[derive(Clone, Debug)]
pub struct SplitPlan {
    region: (u32, u32, u32, u32),
    opts: SplitOpts,
    rows: Vec<(u32, Vec<String>)>,
    /// 原地拆分时在 `non_empty_row_span` 行范围内、源列 `c1` 右侧实际存在内容/样式/元数据的最右列号。
    right_shift_last_col: Option<u32>,
    /// 源列实际非空行的最小/最大行号（无非空行时为 `None`）。
    pub non_empty_row_span: Option<(u32, u32)>,
    /// 预估报告（`width` 与 `overwritten` 已计算，`written == 0`）。
    pub preview: SplitReport,
}

/// Exact physical move performed by in-place split. Absence means independent
/// output, a single field, or no cells to the right. No movement is inferred
/// from the before/after display (e.g. two identical #VALUE! image cells).
#[derive(Clone, Debug)]
pub(crate) struct SplitRight {
    source_id: u64,
    source_version: crate::store::CellVersion,
    rect: (u32, u32, u32, u32),
    dx: u32,
    images: Vec<(crate::CellRef, u32)>,
}

impl SplitRight {
    fn capture(sheet: &Sheet, rect: (u32, u32, u32, u32), dx: u32) -> Self {
        let (r, c, b, d) = rect;
        let images = sheet
            .rich_vm
            .iter()
            .filter(|(k, _)| {
                (r..=b).contains(&k.row) && (c..=d).contains(&k.col) && !sheet.hidden_rows.contains(&k.row)
            })
            .map(|(&key, &vm)| (key, vm))
            .collect();
        Self { rect, dx, images, source_id: sheet.identity, source_version: sheet.cell_version().clone() }
    }

    pub(crate) fn fits(&self, sheet: &Sheet) -> bool {
        // Capture and compare all old bindings, not just the count.
        if self.source_id != sheet.identity
            || &self.source_version != sheet.cell_version()
            || self.rect.3.saturating_add(self.dx) >= crate::sync::MAX_COLS
            || self.images.iter().any(|(k, vm)| sheet.rich_vm.get(k) != Some(vm))
        {
            return false;
        }
        let (r, c, b, d) = self.rect;
        self.images.len()
            == sheet
                .rich_vm
                .keys()
                .filter(|k| {
                    (r..=b).contains(&k.row)
                        && (c..=d).contains(&k.col)
                        && !sheet.hidden_rows.contains(&k.row)
                })
                .count()
    }

    pub(crate) fn install_images(&self, sheet: &mut Sheet) {
        // Clear all old bindings first. Destination D may itself be a source.
        for &(key, _) in &self.images {
            crate::undo::NoteUndoEdit::apply_vm(sheet, (key.row, key.col), None);
        }
        for &(key, vm) in &self.images {
            if let Some(col) = key.col.checked_add(self.dx).filter(|c| *c < crate::sync::MAX_COLS) {
                crate::undo::NoteUndoEdit::apply_vm(sheet, (key.row, col), Some(vm));
            }
        }
    }

    pub(crate) fn rewrites(&self, sheets: &[Sheet], index: usize) -> Vec<(usize, u32, u32, String)> {
        let owner = &sheets[index];
        let (r1, _, r2, _) = self.rect;
        // Visible rows do not compact when splitting. The client rejects a
        // filtered band; direct core callers still keep hidden rows in place.
        let visible = owner.hidden_rows.intersects_range(r1, r2).then(|| {
            owner
                .hidden_rows
                .complement_in(r1, r2)
                .into_iter()
                .flat_map(|(first, last)| first..=last)
                .collect::<Vec<_>>()
        });
        crate::Workbook::moved_observers(sheets, index, |_, _, text, name| {
            Some(crate::refs::relocate_mapped_rows(
                text,
                name,
                &owner.name,
                self.rect,
                &owner.name,
                0,
                i64::from(self.dx),
                visible.as_deref(),
                visible.as_deref(),
                false,
                false,
            ))
        })
    }
}

/// 原子分列事务载荷（供上层走 `WorkbookTx` / `SheetPasteIntent` 统一预检、撤销与协同同步）。
#[derive(Clone, Debug)]
pub struct SplitPastePlan {
    pub intent: crate::tx::SheetPasteIntent,
    pub report: SplitReport,
    pub expanded_rect: Option<(u32, u32, u32, u32)>,
    pub has_style_or_rich_change: bool,
    pub has_thread_change: bool,
}

#[inline]
fn split_expanded_rect_checked(
    region: (u32, u32, u32, u32),
    row_span: (u32, u32),
    width: usize,
    destination: Option<(u32, u32)>,
    right_shift_last_col: Option<u32>,
) -> Result<(u32, u32, u32, u32), String> {
    let (r1, c1, _r2, c2) = region;
    let (min_row, max_row) = row_span;
    let (dst_r0, dst_c0) = destination.unwrap_or((r1, c1));
    let in_place = destination.is_none() || destination == Some((r1, c1));
    let shift = width.saturating_sub(1) as u32;
    let dst_r1 = dst_r0
        .checked_add(min_row.saturating_sub(r1))
        .filter(|&r| r < crate::sync::MAX_ROWS)
        .ok_or_else(|| "分列结果超出工作表最大行数，无法执行".to_string())?;
    let dst_r2 = dst_r0
        .checked_add(max_row.saturating_sub(r1))
        .filter(|&r| r < crate::sync::MAX_ROWS)
        .ok_or_else(|| "分列结果超出工作表最大行数，无法执行".to_string())?;
    if dst_c0 >= crate::sync::MAX_COLS {
        return Err("分列目标列超出工作表最大列数，无法执行".to_string());
    }
    let expanded_c2 = if width == 0 {
        dst_c0
    } else {
        dst_c0
            .checked_add(shift)
            .filter(|&c| c < crate::sync::MAX_COLS)
            .ok_or_else(|| "分列结果超出工作表最大列数，无法执行".to_string())?
    };
    let mut dst_c2 = if in_place {
        expanded_c2.max(c2.min(crate::sync::MAX_COLS - 1))
    } else {
        expanded_c2
    };
    if in_place && shift > 0 {
        if let Some(last) = right_shift_last_col.filter(|&l| l > c1) {
            let shifted_last = last
                .checked_add(shift)
                .filter(|&c| c < crate::sync::MAX_COLS)
                .ok_or_else(|| "分列右移后右侧单元格超出工作表最大列数，无法执行".to_string())?;
            dst_c2 = dst_c2.max(shifted_last);
        }
    }
    Ok((dst_r1, dst_c0, dst_r2.max(dst_r1), dst_c2.max(dst_c0)))
}

/// 稀疏扫描行区间 `min_row..=max_row` 内位于源列 `c1` 右侧（`col > c1`）的最右已占列号
/// （综合单元格、显式样式、富文本、批注、线程批注与超链接，并跳过筛选隐藏行）。
fn right_shift_last_col_in_rows(
    sheet: &Sheet,
    min_row: u32,
    max_row: u32,
    c1: u32,
) -> Option<u32> {
    if min_row > max_row || c1 >= 16_383 {
        return None;
    }
    let has_hidden = sheet.hidden_rows.intersects_range(min_row, max_row);
    let mut last: Option<u32> = None;
    let p_lo = min_row / PAGE_ROWS;
    let p_hi = max_row / PAGE_ROWS;
    for (pi, page) in sheet.cells().iter_pages_in(p_lo, p_hi) {
        let base = pi * PAGE_ROWS;
        let lo = min_row.saturating_sub(base);
        let hi = (max_row - base).min(PAGE_ROWS - 1);
        for (col, slab) in page.cols.iter_entries_in(c1 + 1, 16_383) {
            if last.is_some_and(|m| col <= m) {
                continue;
            }
            let mask = slab.row_mask();
            let start_w = (lo / 64) as usize;
            let end_w = (hi / 64) as usize;
            'words: for w in start_w..=end_w {
                let mut bits = mask[w];
                if w == start_w && lo % 64 != 0 {
                    bits &= !((1u64 << (lo % 64)) - 1);
                }
                if w == end_w && hi % 64 != 63 {
                    bits &= (1u64 << ((hi % 64) + 1)) - 1;
                }
                while bits != 0 {
                    let ro = w as u32 * 64 + bits.trailing_zeros();
                    bits &= bits - 1;
                    if has_hidden && sheet.hidden_rows.contains(&(base + ro)) {
                        continue;
                    }
                    last = Some(last.map_or(col, |m| m.max(col)));
                    break 'words;
                }
            }
        }
    }
    let mut bump = |col: u32| {
        if col > c1 {
            last = Some(last.map_or(col, |m| m.max(col)));
        }
    };
    if !sheet.styles.is_empty() {
        for (k, _) in sheet.styles.iter_rect((min_row, c1 + 1, max_row, 16_383)) {
            if has_hidden && sheet.hidden_rows.contains(&k.row) {
                continue;
            }
            bump(k.col);
        }
    }
    for k in sheet.rich_vm.keys() {
        if (min_row..=max_row).contains(&k.row) && (!has_hidden || !sheet.hidden_rows.contains(&k.row)) {
            bump(k.col);
        }
    }
    if !sheet.rich.is_empty() {
        for &(r, c) in sheet.rich.keys() {
            if r >= min_row
                && r <= max_row
                && c > c1
                && (!has_hidden || !sheet.hidden_rows.contains(&r))
            {
                bump(c);
            }
        }
    }
    if !sheet.notes.is_empty() {
        for k in sheet.notes.keys() {
            if k.row >= min_row
                && k.row <= max_row
                && k.col > c1
                && (!has_hidden || !sheet.hidden_rows.contains(&k.row))
            {
                bump(k.col);
            }
        }
    }
    if !sheet.threads.is_empty() {
        for k in sheet.threads.keys() {
            if k.row >= min_row
                && k.row <= max_row
                && k.col > c1
                && (!has_hidden || !sheet.hidden_rows.contains(&k.row))
            {
                bump(k.col);
            }
        }
    }
    if !sheet.hyperlinks.is_empty() {
        for (&pos, link) in &sheet.hyperlinks {
            let (lr1, _lc1, lr2, lc2) = link.rect(pos);
            if lr1 <= max_row && lr2 >= min_row && lc2 > c1 {
                let ov_r1 = lr1.max(min_row);
                let ov_r2 = lr2.min(max_row);
                let any_vis =
                    !has_hidden || (ov_r1..=ov_r2).any(|r| !sheet.hidden_rows.contains(&r));
                if any_vis {
                    bump(lc2);
                }
            }
        }
    }
    last
}

#[inline]
fn split_rect_cells(rect: (u32, u32, u32, u32)) -> u64 {
    let (r1, c1, r2, c2) = rect;
    (u64::from(r2.saturating_sub(r1)) + 1).saturating_mul(u64::from(c2.saturating_sub(c1)) + 1)
}

#[inline]
fn slab_first_non_empty_in(
    slab: &ColSlab,
    base: u32,
    lo: u32,
    hi: u32,
    hidden_rows: Option<&crate::layout::HiddenIndices>,
) -> Option<u32> {
    let mask = slab.row_mask();
    let start_w = (lo / 64) as usize;
    let end_w = (hi / 64) as usize;
    for w in start_w..=end_w {
        let mut bits = mask[w];
        if w == start_w && lo % 64 != 0 {
            bits &= !((1u64 << (lo % 64)) - 1);
        }
        if w == end_w && hi % 64 != 63 {
            bits &= (1u64 << ((hi % 64) + 1)) - 1;
        }
        while bits != 0 {
            let ro = w as u32 * 64 + bits.trailing_zeros();
            bits &= bits - 1;
            if hidden_rows.is_some_and(|hr| hr.contains(&(base + ro))) {
                continue;
            }
            if matches!(slab, ColSlab::Numbers(_))
                || slab
                    .get_view(ro)
                    .is_some_and(|v| v.value().with_display_str(|s| !s.is_empty()))
            {
                return Some(ro);
            }
        }
    }
    None
}

#[inline]
fn slab_last_non_empty_in(
    slab: &ColSlab,
    base: u32,
    lo: u32,
    hi: u32,
    hidden_rows: Option<&crate::layout::HiddenIndices>,
) -> Option<u32> {
    let mask = slab.row_mask();
    let start_w = (lo / 64) as usize;
    let end_w = (hi / 64) as usize;
    for w in (start_w..=end_w).rev() {
        let mut bits = mask[w];
        if w == start_w && lo % 64 != 0 {
            bits &= !((1u64 << (lo % 64)) - 1);
        }
        if w == end_w && hi % 64 != 63 {
            bits &= (1u64 << ((hi % 64) + 1)) - 1;
        }
        while bits != 0 {
            let bit = 63 - bits.leading_zeros();
            let ro = w as u32 * 64 + bit;
            bits &= !(1u64 << bit);
            if hidden_rows.is_some_and(|hr| hr.contains(&(base + ro))) {
                continue;
            }
            if matches!(slab, ColSlab::Numbers(_))
                || slab
                    .get_view(ro)
                    .is_some_and(|v| v.value().with_display_str(|s| !s.is_empty()))
            {
                return Some(ro);
            }
        }
    }
    None
}

/// 快速 O(pages) 从两端探测列 `c1` 在 `r1..=r2` 内的首个与末个非空可见显示值行号。
/// 无非空单元格时返回 `None`，避免对整列稀疏选区误拒，也能在微秒级拦截百万满行选区。
pub fn split_column_non_empty_bounds(
    sheet: &Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
) -> Option<(u32, u32)> {
    if r1 > r2 {
        return None;
    }
    let hidden = sheet
        .hidden_rows
        .intersects_range(r1, r2)
        .then_some(&sheet.hidden_rows);
    let p_lo = r1 / PAGE_ROWS;
    let p_hi = r2 / PAGE_ROWS;
    let mut col_pages: Vec<(u32, &ColSlab)> = Vec::new();
    for (pi, page) in sheet.cells().iter_pages_in(p_lo, p_hi) {
        if let Some(slab) = page.cols.get(c1) {
            col_pages.push((pi, slab.as_ref()));
        }
    }
    if col_pages.is_empty() {
        return None;
    }
    let mut first_row: Option<u32> = None;
    for &(pi, slab) in &col_pages {
        let base = pi * PAGE_ROWS;
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(PAGE_ROWS - 1);
        if let Some(ro) = slab_first_non_empty_in(slab, base, lo, hi, hidden) {
            first_row = Some(base + ro);
            break;
        }
    }
    let first = first_row?;
    let mut last = first;
    for &(pi, slab) in col_pages.iter().rev() {
        let base = pi * PAGE_ROWS;
        if base + (PAGE_ROWS - 1) < first {
            break;
        }
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(PAGE_ROWS - 1);
        if let Some(ro) = slab_last_non_empty_in(slab, base, lo, hi, hidden) {
            last = base + ro;
            break;
        }
    }
    Some((first, last))
}

impl SplitPastePlan {
    /// Formula cells outside the already checked destination. Moving formula cells
    /// within the band are covered by the content rectangle, including their new locations.
    pub fn observer_cells(&self, wb: &crate::Workbook) -> Vec<(usize, u32, u32)> {
        let Some(move_right) = &self.intent.split_right else {
            return Vec::new();
        };
        let Some((r, c, b, d)) = self.expanded_rect else {
            return Vec::new();
        };
        let idx = self.intent.sheet;
        move_right
            .rewrites(&wb.sheets, idx)
            .into_iter()
            .filter_map(|(si, y, x, _)| {
                (si != idx || !(r..=b).contains(&y) || !(c..=d).contains(&x)).then_some((si, y, x))
            })
            .collect()
    }
}

impl SplitPlan {
    /// 返回本次分列实际受影响的目标矩形 `(dst_r1, dst_c1, dst_r2, dst_c2)`
    /// （原地拆分时覆盖所有被整体右移的列 `c1..=last + shift`）。
    pub fn expanded_rect(&self) -> Option<(u32, u32, u32, u32)> {
        let span = self.non_empty_row_span?;
        split_expanded_rect_checked(
            self.region,
            span,
            self.preview.width,
            self.opts.destination,
            self.right_shift_last_col,
        )
        .ok()
    }

    /// 直接把已规划好的拆分结果写回工作表，不再重复拆分源列文本。
    /// 原地右移前先清空原占格与原样式，并同步原子右移 `rich` / `notes` / `threads` / `hyperlinks`，
    /// 同时跳过筛选隐藏行，杜绝残留重复数据或孤儿元数据。
    pub fn apply(self, sheet: &mut Sheet) -> SplitReport {
        let (report, moved) = self.apply_with_move(sheet);
        if let Some(right) = moved {
            for (_, row, col, text) in right.rewrites(std::slice::from_ref(sheet), 0) {
                sheet.apply_moved_formula(row, col, &text);
            }
        }
        report
    }

    fn apply_with_move(self, sheet: &mut Sheet) -> (SplitReport, Option<SplitRight>) {
        let mut moved = None;
        let (r1, c1, _r2, c2) = self.region;
        let mut report = self.preview;
        report.written = 0;
        report.formatted_cells.clear();
        let Some((min_row, max_row)) = self.non_empty_row_span else {
            return (report, None);
        };
        let (dst_r0, dst_c0) = self.opts.destination.unwrap_or((r1, c1));
        let in_place = self.opts.destination.is_none() || self.opts.destination == Some((r1, c1));
        let shift = report.width.saturating_sub(1) as u32;
        let has_hidden_src = sheet.hidden_rows.intersects_range(min_row, max_row);
        // 仅原地拆分时把右侧原有列整体右移腾位置；指定了独立目标单元格时直接写目标区域
        if in_place && shift > 0 {
            let last = right_shift_last_col_in_rows(sheet, min_row, max_row, c1)
                .into_iter()
                .chain(self.right_shift_last_col)
                .chain((c2 > c1).then_some(c2))
                .max();
            if let Some(last) = last
                && c1 + 1 <= last
            {
                let shift_rect = (min_row, c1 + 1, max_row, last);
                moved = Some(SplitRight::capture(sheet, shift_rect, shift));
                let shifted_cells: Vec<(u32, u32, Cell, u16, bool)> = sheet
                    .iter_rect_views(shift_rect)
                    .filter(|(k, _)| !has_hidden_src || !sheet.hidden_rows.contains(&k.row))
                    .map(|(k, v)| {
                        (
                            k.row,
                            k.col,
                            v.to_cell(),
                            sheet.style_of(k.row, k.col),
                            sheet.is_declared_dynamic_formula(k.row, k.col),
                        )
                    })
                    .collect();
                let shifted_explicit_styles: Vec<(u32, u32, u16)> = if sheet.styles.is_empty() {
                    Vec::new()
                } else {
                    sheet
                        .styles
                        .iter_rect(shift_rect)
                        .filter(|(k, _)| !has_hidden_src || !sheet.hidden_rows.contains(&k.row))
                        .map(|(k, sid)| (k.row, k.col, sid))
                        .collect()
                };
                let shifted_rich: Vec<(u32, u32, Vec<crate::richtext::RichRun>)> =
                    if sheet.rich.is_empty() {
                        Vec::new()
                    } else {
                        sheet
                            .rich
                            .iter()
                            .filter(|&(&(rr, cc), _)| {
                                rr >= min_row
                                    && rr <= max_row
                                    && cc > c1
                                    && cc <= last
                                    && (!has_hidden_src || !sheet.hidden_rows.contains(&rr))
                            })
                            .map(|(&(rr, cc), runs)| (rr, cc, runs.clone()))
                            .collect()
                    };
                let shifted_notes: Vec<(u32, u32, crate::notes::Note)> =
                    if sheet.notes.is_empty() {
                        Vec::new()
                    } else {
                        sheet
                            .notes
                            .iter()
                            .filter(|(k, _)| {
                                k.row >= min_row
                                    && k.row <= max_row
                                    && k.col > c1
                                    && k.col <= last
                                    && (!has_hidden_src || !sheet.hidden_rows.contains(&k.row))
                            })
                            .map(|(k, note)| (k.row, k.col, note.clone()))
                            .collect()
                    };
                let shifted_threads: Vec<(u32, u32, crate::notes::ThreadedComment)> =
                    if sheet.threads.is_empty() {
                        Vec::new()
                    } else {
                        sheet
                            .threads
                            .iter()
                            .filter(|(k, _)| {
                                k.row >= min_row
                                    && k.row <= max_row
                                    && k.col > c1
                                    && k.col <= last
                                    && (!has_hidden_src || !sheet.hidden_rows.contains(&k.row))
                            })
                            .map(|(k, tc)| (k.row, k.col, tc.clone()))
                            .collect()
                    };

                // 1) 先清空所有将被右移腾空的源单元、显式样式与元数据，防止短行或空行残留重复副本。
                for &(rr, cc, _, _, dyn_decl) in &shifted_cells {
                    sheet.remove(rr, cc);
                    if dyn_decl {
                        sheet.set_dynamic_formula_declaration(rr, cc, false);
                    }
                }
                for &(rr, cc, _) in &shifted_explicit_styles {
                    let inherited = sheet
                        .row_styles
                        .get(&rr)
                        .copied()
                        .or_else(|| sheet.col_styles.get(&cc).copied())
                        .unwrap_or(0);
                    sheet.set_style(rr, cc, inherited);
                }
                if !shifted_rich.is_empty() {
                    for &(rr, cc, _) in &shifted_rich {
                        sheet.rich.remove(&(rr, cc));
                    }
                    sheet.rich_dirty = true;
                    sheet.bump_display_style_revision();
                }
                if !shifted_notes.is_empty() {
                    for &(rr, cc, _) in &shifted_notes {
                        sheet.notes.remove(&crate::model::CellRef::new(rr, cc));
                    }
                    sheet.notes_dirty = true;
                    sheet.bump_display_style_revision();
                }
                if !shifted_threads.is_empty() {
                    for &(rr, cc, _) in &shifted_threads {
                        sheet.threads.remove(&crate::model::CellRef::new(rr, cc));
                    }
                    sheet.threads_dirty = true;
                    sheet.bump_display_style_revision();
                }

                // 2) 写出右移后的单元格、显式样式与元数据。
                for (rr, cc, sid) in shifted_explicit_styles {
                    let dst_c = cc.saturating_add(shift);
                    if dst_c < 16_384 {
                        sheet.set_style(rr, dst_c, sid);
                    }
                }
                for (rr, cc, cell, st, dyn_decl) in shifted_cells {
                    let dst_c = cc.saturating_add(shift);
                    if dst_c < 16_384 {
                        sheet.set_with_dynamic_declaration(rr, dst_c, cell, dyn_decl);
                        if st != 0 || sheet.style_of(rr, dst_c) != st {
                            sheet.set_style(rr, dst_c, st);
                        }
                    }
                }
                for (rr, cc, runs) in shifted_rich {
                    let dst_c = cc.saturating_add(shift);
                    if dst_c < 16_384 {
                        sheet.rich.insert((rr, dst_c), runs);
                    }
                }
                for (rr, cc, mut note) in shifted_notes {
                    let dst_c = cc.saturating_add(shift);
                    if dst_c < 16_384 {
                        note.c = dst_c;
                        sheet.notes.insert(crate::model::CellRef::new(rr, dst_c), note);
                    }
                }
                for (rr, cc, mut tc) in shifted_threads {
                    let dst_c = cc.saturating_add(shift);
                    if dst_c < 16_384 {
                        tc.c = dst_c;
                        sheet.threads.insert(crate::model::CellRef::new(rr, dst_c), tc);
                    }
                }

                // 3) 原子右移与 `shift_rect` 相交的超链接（支持单格与跨格超链接，并避开筛选隐藏行）。
                if !sheet.hyperlinks.is_empty() {
                    let vis_row_bands: Vec<(u32, u32)> = if has_hidden_src {
                        sheet.hidden_rows.complement_in(min_row, max_row)
                    } else {
                        vec![(min_row, max_row)]
                    };
                    let mut remove_keys: Vec<(u32, u32)> = Vec::new();
                    let mut add_entries: Vec<((u32, u32), crate::hyperlinks::Hyperlink)> = Vec::new();
                    for (&pos, link) in &sheet.hyperlinks {
                        let src_rect = link.rect(pos);
                        if src_rect.0 > max_row
                            || src_rect.2 < min_row
                            || src_rect.3 <= c1
                            || src_rect.1 > last
                        {
                            continue;
                        }
                        let mut overlaps: Vec<(u32, u32, u32, u32)> = Vec::new();
                        let ov_c1 = src_rect.1.max(c1 + 1);
                        let ov_c2 = src_rect.3.min(last);
                        for &(br1, br2) in &vis_row_bands {
                            let or1 = src_rect.0.max(br1);
                            let or2 = src_rect.2.min(br2);
                            if or1 <= or2 {
                                overlaps.push((or1, ov_c1, or2, ov_c2));
                            }
                        }
                        if overlaps.is_empty() {
                            continue;
                        }
                        remove_keys.push(pos);
                        let mut rem = vec![src_rect];
                        for &ov in &overlaps {
                            rem = crate::cf::subtract_rect(&rem, ov);
                        }
                        for (pr1, pc1, pr2, pc2) in rem {
                            let mut part = link.clone();
                            part.span = (pr2 - pr1, pc2 - pc1);
                            add_entries.push(((pr1, pc1), part));
                        }
                        for (or1, oc1, or2, oc2) in overlaps {
                            let sc1 = oc1.saturating_add(shift);
                            if sc1 < 16_384 {
                                let sc2 = oc2.saturating_add(shift).min(16_383);
                                let mut moved = link.clone();
                                moved.span = (or2 - or1, sc2 - sc1);
                                add_entries.push(((or1, sc1), moved));
                            }
                        }
                    }
                    if !remove_keys.is_empty() {
                        for k in remove_keys {
                            sheet.hyperlinks.remove(&k);
                        }
                        for (k, v) in add_entries {
                            sheet.hyperlinks.insert(k, v);
                        }
                        sheet.hyperlinks_dirty = true;
                        sheet.bump_display_style_revision();
                    }
                }
            }
        }
        let has_hidden_dst = !sheet.hidden_rows.is_empty();
        for (r, fields) in &self.rows {
            let dr = dst_r0.saturating_add(*r - r1);
            if dr >= 1_048_576 || (has_hidden_dst && sheet.hidden_rows.contains(&dr)) {
                continue;
            }
            let mut out_c = dst_c0;
            for (i, f) in fields.iter().enumerate() {
                let mode = self
                    .opts
                    .col_modes
                    .as_ref()
                    .and_then(|m| m.get(i).copied())
                    .unwrap_or(ColMode::General);
                if mode == ColMode::Skip {
                    continue;
                }
                if out_c >= 16_384 {
                    break;
                }
                let (v, format) = match mode {
                    ColMode::Text => (Value::text(crate::model::intern_short_str(f)), None),
                    ColMode::Date => match detect_value(f, &self.opts) {
                        (v, Some(fmt)) if crate::style::is_date_format(&fmt) => (v, Some(fmt)),
                        _ => (Value::text(crate::model::intern_short_str(f)), None),
                    },
                    _ => detect_value(f, &self.opts),
                };
                if let Some(format) = format {
                    report.formatted_cells.push((dr, out_c, format));
                }
                let new_cell = Cell { value: v, formula: None };
                let keep_rich = sheet.rich.get(&(dr, out_c)).is_some_and(|runs| {
                    matches!(&new_cell.value, Value::Text(t) if crate::richtext::runs_text(runs) == t.as_ref())
                });
                if !keep_rich && sheet.rich.remove(&(dr, out_c)).is_some() {
                    sheet.rich_dirty = true;
                    sheet.bump_display_style_revision();
                }
                sheet.set_with_dynamic_declaration(dr, out_c, new_cell, false);
                report.written += 1;
                out_c += 1;
            }
        }
        if let Some(right) = &moved { right.install_images(sheet); }
        (report, moved)
    }

    /// 在 CoW 副本上暂存分列并构造声明式 [`crate::tx::SheetPasteIntent`]，
    /// 供应用层统一走 `execute_sheet_paste_edit` 实现保护预检、单步原子撤销/重做、重算与协作同步。
    pub fn into_sheet_paste_intent(
        self,
        before: &Sheet,
        styles: &crate::style::StyleTable,
        sheet_idx: usize,
    ) -> SplitPastePlan {
        let expanded_rect = self.expanded_rect();
        let mut staged = before.clone();
        let (report, moved) = self.apply_with_move(&mut staged);

        let formats: HashMap<(u32, u32), &str> = report
            .formatted_cells
            .iter()
            .map(|(r, c, fmt)| ((*r, *c), fmt.as_str()))
            .collect();
        let mut coords: Vec<(u32, u32)> = Vec::new();
        for k in before.changed_cells(&staged).chain(staged.changed_cells(before)) {
            coords.push((k.row, k.col));
        }
        for k in before
            .styles
            .changed_keys(&staged.styles)
            .chain(staged.styles.changed_keys(&before.styles))
        {
            coords.push((k.row, k.col));
        }
        for k in before
            .dynamic_formula_declarations()
            .symmetric_difference(staged.dynamic_formula_declarations())
        {
            coords.push((k.row, k.col));
        }
        coords.extend(formats.keys().copied());
        if before.rich != staged.rich {
            for &pos in before.rich.keys().chain(staged.rich.keys()) {
                if before.rich.get(&pos) != staged.rich.get(&pos) {
                    coords.push(pos);
                }
            }
        }
        coords.sort_unstable();
        coords.dedup();

        let mut intent = crate::tx::SheetPasteIntent::new(sheet_idx);
        intent.split_right = moved.map(Box::new);
        let mut has_style_or_rich_change = false;
        intent.writes.reserve(coords.len());
        for (r, c) in coords {
            let b_cell = before.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let a_cell = staged.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let b_dyn = before.is_declared_dynamic_formula(r, c);
            let a_dyn = staged.is_declared_dynamic_formula(r, c);
            let cell = if b_cell != a_cell || !b_cell.same_input(&a_cell) || b_dyn != a_dyn {
                Some(a_cell)
            } else {
                None
            };
            let dynamic = (b_dyn != a_dyn).then_some(a_dyn);
            let a_st = staged.style_of(r, c);
            let derived = formats.get(&(r, c)).filter(|fmt| {
                let current = styles.get(a_st).format.trim();
                current == "@" || crate::input_parse::applies_external_format(current, fmt)
            });
            let style = if let Some(fmt) = derived {
                // 由内容推断的格式与手动输入一样，只需要内容权限。
                let mut style = styles.get(a_st).clone();
                style.format = (*fmt).to_owned();
                Some(crate::tx::PasteStyleWrite::Style { style, quote_prefix: false })
            } else {
                let b_st = before.style_of(r, c);
                if b_st != a_st {
                    has_style_or_rich_change = true;
                    Some(crate::tx::PasteStyleWrite::Id(a_st))
                } else {
                    None
                }
            };
            let rich = if before.rich.get(&(r, c)) != staged.rich.get(&(r, c)) {
                has_style_or_rich_change = true;
                match staged.rich.get(&(r, c)) {
                    Some(runs) => crate::tx::PasteRichWrite::Set(runs.clone()),
                    None => crate::tx::PasteRichWrite::Clear,
                }
            } else {
                crate::tx::PasteRichWrite::Preserve
            };
            if cell.is_some()
                || style.is_some()
                || dynamic.is_some()
                || !matches!(rich, crate::tx::PasteRichWrite::Preserve)
            {
                intent.writes.push(crate::tx::PasteCellWrite {
                    row: r,
                    col: c,
                    cell,
                    style,
                    dynamic,
                    rich,
                });
            }
        }
        if before.notes != staged.notes {
            let mut keys: Vec<(u32, u32)> = before
                .notes
                .keys()
                .chain(staged.notes.keys())
                .map(|k| (k.row, k.col))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for (r, c) in keys {
                let k = crate::model::CellRef::new(r, c);
                if before.notes.get(&k) != staged.notes.get(&k) {
                    intent.notes.push(((r, c), staged.notes.get(&k).cloned()));
                }
            }
        }
        let mut has_thread_change = false;
        if before.threads != staged.threads {
            let mut keys: Vec<(u32, u32)> = before
                .threads
                .keys()
                .chain(staged.threads.keys())
                .map(|k| (k.row, k.col))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for (r, c) in keys {
                let k = crate::model::CellRef::new(r, c);
                if before.threads.get(&k) != staged.threads.get(&k) {
                    has_thread_change = true;
                    intent.threads.push(((r, c), staged.threads.get(&k).cloned()));
                }
            }
        }
        if before.hyperlinks != staged.hyperlinks {
            let mut keys: Vec<(u32, u32)> = before
                .hyperlinks
                .keys()
                .chain(staged.hyperlinks.keys())
                .copied()
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for pos in keys {
                if before.hyperlinks.get(&pos) != staged.hyperlinks.get(&pos) {
                    intent.hyperlinks.push((pos, staged.hyperlinks.get(&pos).cloned()));
                }
            }
        }
        SplitPastePlan {
            intent,
            report,
            expanded_rect,
            has_style_or_rich_change,
            has_thread_change,
        }
    }
}

/// 规划分列（只读扫描一次）：
/// - 在任何修改前校验边界、合并单元格与 CSE 数组冲突；
/// - 若提供 `max_output_cells`：先以 O(pages) 探测源列实际非空可见行跨度做前置快检，
///   并在逐行拆分循环中流式维护 `min_row..=max_row` 与 `max_cols`，一旦展开后单元格数超过上限
///   立即提前中止返回 `Err(SplitPlanError::LimitExceeded(..))`，绝不拆完百万行后再拒绝。
/// - 未超限时同时统计覆盖格数并返回可直接 `apply` 的 [`SplitPlan`]。
pub fn plan_text_to_columns(
    sheet: &Sheet,
    region: (u32, u32, u32, u32),
    opts: &SplitOpts,
    max_output_cells: Option<u64>,
) -> Result<SplitPlan, SplitPlanError> {
    let (r1, c1, r2, c2) = region;
    let Some((first_non_empty, last_non_empty)) = split_column_non_empty_bounds(sheet, r1, c1, r2)
    else {
        return Ok(SplitPlan {
            region,
            opts: opts.clone(),
            rows: Vec::new(),
            right_shift_last_col: None,
            non_empty_row_span: None,
            preview: SplitReport::default(),
        });
    };
    let in_place = opts.destination.is_none() || opts.destination == Some((r1, c1));
    let right_shift_last_col = if in_place {
        right_shift_last_col_in_rows(sheet, first_non_empty, last_non_empty, c1)
    } else {
        None
    };
    let min_rect = split_expanded_rect_checked(
        region,
        (first_non_empty, last_non_empty),
        1,
        opts.destination,
        right_shift_last_col,
    )
    .map_err(SplitPlanError::OutOfBounds)?;
    if let Some(limit) = max_output_cells {
        let min_cells = split_rect_cells(min_rect);
        if min_cells > limit {
            return Err(SplitPlanError::LimitExceeded(SplitLimitExceeded {
                estimated_cells: min_cells,
                limit,
                rows_split: 0,
            }));
        }
    }

    let has_hidden_src = sheet.hidden_rows.intersects_range(first_non_empty, last_non_empty);
    let mut report = SplitReport::default();
    let mut rows: Vec<(u32, Vec<String>)> = Vec::new();
    let mut min_row: Option<u32> = None;
    let mut max_row: u32 = first_non_empty;
    for (k, cell) in sheet.iter_rect_views((first_non_empty, c1, last_non_empty, c1)) {
        if has_hidden_src && sheet.hidden_rows.contains(&k.row) {
            continue;
        }
        let fields = split_source_fields(cell.value().as_ref(), cell.has_formula(), in_place, opts);
        let Some(fields) = fields else {
            continue;
        };
        let kept = match &opts.col_modes {
            Some(modes) => fields
                .iter()
                .enumerate()
                .filter(|(i, _)| modes.get(*i).copied().unwrap_or(ColMode::General) != ColMode::Skip)
                .count(),
            None => fields.len(),
        };
        let cur_min = *min_row.get_or_insert(k.row);
        max_row = k.row;
        report.width = report.width.max(kept);
        rows.push((k.row, fields));

        let cur_rect = split_expanded_rect_checked(
            region,
            (cur_min, max_row),
            report.width,
            opts.destination,
            right_shift_last_col,
        )
        .map_err(SplitPlanError::OutOfBounds)?;
        let known_end_rect = split_expanded_rect_checked(
            region,
            (cur_min, last_non_empty),
            report.width,
            opts.destination,
            right_shift_last_col,
        )
        .map_err(SplitPlanError::OutOfBounds)?;
        if let Some(limit) = max_output_cells {
            let est = split_rect_cells(cur_rect).max(split_rect_cells(known_end_rect));
            if est > limit {
                return Err(SplitPlanError::LimitExceeded(SplitLimitExceeded {
                    estimated_cells: est,
                    limit,
                    rows_split: rows.len(),
                }));
            }
        }
    }

    let non_empty_row_span = min_row.map(|lo| (lo, max_row));
    let right_shift_last_col = if in_place {
        if let Some((lo, hi)) = non_empty_row_span
            && (lo, hi) != (first_non_empty, last_non_empty)
        {
            right_shift_last_col_in_rows(sheet, lo, hi, c1)
        } else {
            right_shift_last_col
        }
    } else {
        None
    };

    let (dst_r0, dst_c0) = opts.destination.unwrap_or((r1, c1));
    let has_hidden_dst = !sheet.hidden_rows.is_empty();
    if let Some((lo, hi)) = non_empty_row_span {
        let (dst_r1, dst_c1, dst_r2, dst_c2) = split_expanded_rect_checked(
            region,
            (lo, hi),
            report.width,
            opts.destination,
            right_shift_last_col,
        )
        .map_err(SplitPlanError::OutOfBounds)?;

        let row_count_kept = |fields: &[String]| -> usize {
            match &opts.col_modes {
                Some(modes) => fields
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| {
                        modes.get(*i).copied().unwrap_or(ColMode::General) != ColMode::Skip
                    })
                    .count(),
                None => fields.len(),
            }
        };

        // 1) Merge conflict checks (source rows, output cells, and in-place shifted column span).
        if !sheet.merges.is_empty() {
            if in_place {
                let vis_bands: Vec<(u32, u32)> = if has_hidden_src {
                    sheet.hidden_rows.complement_in(lo, hi)
                } else {
                    vec![(lo, hi)]
                };
                for &(br1, br2) in &vis_bands {
                    if !sheet.merges.overlapping_rect(br1, c1, br2, dst_c2).is_empty() {
                        return Err(SplitPlanError::MergeConflict(
                            "分列源区域或右移区域包含合并单元格，请先取消合并后再分列".into(),
                        ));
                    }
                }
            } else {
                let src_hits = sheet.merges.overlapping_rect(lo, c1, hi, c1);
                if !src_hits.is_empty()
                    && rows.iter().any(|&(r, _)| {
                        src_hits.iter().any(|&(mr1, mc1, mr2, mc2)| {
                            r >= mr1 && r <= mr2 && c1 >= mc1 && c1 <= mc2
                        })
                    })
                {
                    return Err(SplitPlanError::MergeConflict(
                        "分列源区域包含合并单元格，请先取消合并后再分列".into(),
                    ));
                }
                let dst_hits = sheet.merges.overlapping_rect(dst_r1, dst_c1, dst_r2, dst_c2);
                if !dst_hits.is_empty() {
                    for (r, fields) in &rows {
                        let dr = dst_r0 + (*r - r1);
                        if has_hidden_dst && sheet.hidden_rows.contains(&dr) {
                            continue;
                        }
                        let kept = row_count_kept(fields);
                        if kept == 0 {
                            continue;
                        }
                        let oc2 = dst_c0 + (kept as u32 - 1);
                        if dst_hits.iter().any(|&(mr1, mc1, mr2, mc2)| {
                            dr >= mr1 && dr <= mr2 && dst_c0 <= mc2 && oc2 >= mc1
                        }) {
                            return Err(SplitPlanError::MergeConflict(
                                "分列目标区域包含合并单元格，请先取消合并或更换目标位置".into(),
                            ));
                        }
                    }
                }
            }
        }

        // 2) CSE array conflict checks (in-place shifted span or destination output cells).
        if !sheet.arrays.is_empty() {
            if in_place {
                let vis_bands: Vec<(u32, u32)> = if has_hidden_src {
                    sheet.hidden_rows.complement_in(lo, hi)
                } else {
                    vec![(lo, hi)]
                };
                for &(br1, br2) in &vis_bands {
                    if sheet.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                        ar1 <= br2 && ar2 >= br1 && ac1 <= dst_c2 && ac2 >= c1
                    }) {
                        return Err(SplitPlanError::ArrayConflict(
                            "分列源区域或右移区域包含数组公式，无法执行分列".into(),
                        ));
                    }
                }
            } else {
                let any_overlap = sheet.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                    ar1 <= dst_r2 && ar2 >= dst_r1 && ac1 <= dst_c2 && ac2 >= dst_c1
                });
                if any_overlap {
                    for (r, fields) in &rows {
                        let dr = dst_r0 + (*r - r1);
                        if has_hidden_dst && sheet.hidden_rows.contains(&dr) {
                            continue;
                        }
                        let kept = row_count_kept(fields);
                        if kept == 0 {
                            continue;
                        }
                        let oc2 = dst_c0 + (kept as u32 - 1);
                        if sheet.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                            dr >= ar1 && dr <= ar2 && dst_c0 <= ac2 && oc2 >= ac1
                        }) {
                            return Err(SplitPlanError::ArrayConflict(
                                "分列目标区域包含数组公式，无法执行分列".into(),
                            ));
                        }
                    }
                }
            }
        }
    }

    let skip_n = if in_place { 1 } else { 0 };
    for (r, fields) in &rows {
        let dr = dst_r0.saturating_add(*r - r1);
        if dr >= 1_048_576 || (has_hidden_dst && sheet.hidden_rows.contains(&dr)) {
            continue;
        }
        let mut kept_idx = 0usize;
        for (i, _) in fields.iter().enumerate() {
            let mode = opts
                .col_modes
                .as_ref()
                .and_then(|m| m.get(i).copied())
                .unwrap_or(ColMode::General);
            if mode == ColMode::Skip {
                continue;
            }
            let out_idx = kept_idx;
            kept_idx += 1;
            if out_idx < skip_n {
                // Converting a formula result to constants is a real overwrite.
                if sheet.formula_of(dr, dst_c0).is_some() {
                    report.overwritten += 1;
                }
                continue;
            }
            let c = dst_c0.saturating_add(out_idx as u32);
            if c >= 16_384 {
                break;
            }
            // A formula with an empty result still owns its destination.
            let occupied = sheet.get_view(dr, c).is_some_and(|cell| !cell.is_blank());
            if occupied {
                report.overwritten += 1;
            }
        }
    }
    let _ = c2;
    Ok(SplitPlan {
        region,
        opts: opts.clone(),
        rows,
        right_shift_last_col,
        non_empty_row_span,
        preview: report,
    })
}

/// 分列：把区域每一行按分隔符拆开写回，右边原有的内容整体右移。
///
/// `dry_run` 为真时只统计会覆盖多少非空格子，不改表。
pub fn text_to_columns_ex(
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    opts: &SplitOpts,
    dry_run: bool,
) -> SplitReport {
    let Ok(plan) = plan_text_to_columns(sheet, region, opts, None) else {
        return SplitReport::default();
    };
    if dry_run {
        plan.preview
    } else {
        plan.apply(sheet)
    }
}

/// 兼容旧调用：单分隔符、不合并、不识别类型
pub fn text_to_columns(sheet: &mut Sheet, region: (u32, u32, u32, u32), delim: char) -> usize {
    let opts = SplitOpts {
        delim,
        extra_delims: Vec::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        date_system: crate::model::DateSystem::D1900,
        fixed_widths: None,
        col_modes: None,
        destination: None,
    };
    text_to_columns_ex(sheet, region, &opts, false).width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reordering_equal_summaries_keeps_the_note_when_thread_ownership_changes() {
        use crate::{CellRef, notes::{Note, ThreadedComment, ThreadEntry}};
        let discussion = ThreadedComment {
            r: 1, c: 0, resolved: false,
            entries: vec![ThreadEntry {
                id: "{00000000-0000-4000-8000-000000000007}".into(),
                author: "Dan".into(), timestamp: "2026-11-26T08:00:00Z".into(), text: "same".into(),
            }],
        };
        let a1 = CellRef::new(0, 0);
        let a2 = CellRef::new(1, 0);
        let summary = discussion.summary_note();
        let legacy = Note { r: 0, ..summary.clone() };
        let mut original = Sheet::new("Transfer");
        original.notes.insert(a1, legacy.clone());
        original.notes.insert(a2, summary.clone());
        original.threads.insert(a2, discussion.clone());
        for compact in [false, true] {
            let mut sheet = original.clone();
            let edit = if compact {
                plan_reorder_notes_visible_dedup(&sheet, 0, (0, 0, 1, 0), &[0, 1], &[1])
            } else {
                plan_reorder_notes(&sheet, 0, (0, 0, 1, 0), &[1, 0], false)
            };
            for redo in [true, false, true] {
                let sent = edit.apply(std::slice::from_mut(&mut sheet), redo);
                assert_eq!(sent.len(), 2, "compact={compact} redo={redo}");
                assert_eq!(sheet.notes.get(&a1), Some(&legacy));
                assert_eq!(sheet.notes.get(&a2), (!redo || !compact).then_some(&summary));
                let key = if redo { a1 } else { a2 };
                assert_eq!(sheet.threads.len(), 1);
                assert_eq!(sheet.threads[&key].entries, discussion.entries);
                assert_eq!(sheet.threads[&key].r, key.row);
            }
        }
    }

    #[test]
    fn sort_moves_dynamic_declarations_even_when_formula_and_cache_match() {
        let mut wb = crate::Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for (row, key) in [(0, 2.0), (1, 1.0)] {
            sh.set(row, 0, Cell { value: Value::Number(key), formula: None });
            // The two records differ only by the sort key and the formula declaration.
            sh.set_with_dynamic_declaration(row, 1, Cell {
                value: Value::Number(2.0), formula: Some("=1+1".into()),
            }, row == 0);
        }
        let declarations = |sheet: &Sheet| {
            [0, 1].map(|row| sheet.is_declared_dynamic_formula(row, 1))
        };
        let region = (0, 0, 1, 1);
        let changes = crate::sort_filter::plan_sort_axis(sh, 0, region, 0, true, false).unwrap();
        let mut gathered = sh.clone();
        crate::sort_filter::sort_range(&mut gathered, 0, 0, 1, 1, 0, true).unwrap();
        changes.apply(sh);
        assert_eq!(sh.value(0, 0), Value::Number(1.0));
        assert_eq!(gathered.value(0, 0), Value::Number(1.0));
        assert_eq!([declarations(sh), declarations(&gathered)], [[false, true]; 2]);

        let mut undo = crate::undo::UndoStack::new();
        undo.push(crate::undo::Action {
            label: "排序".into(),
            deltas: changes.deltas,
            focus: (0, 0, 0),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        });
        undo.tag_sorted_cells(changes.permutation.unwrap());
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(declarations(wb.sheet(0)), [true, false]);
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(declarations(wb.sheet(0)), [false, true]);
    }

    #[test]
    fn horizontal_sort_preserves_distinct_declared_formulas_and_compact_history() {
        let mut wb = crate::Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for (col, key, formula) in [(2, 2.0, "=1+1"), (3, 1.0, "=1+0")] {
            sh.set(0, col, Cell { value: Value::Number(key), formula: None });
            sh.set_with_dynamic_declaration(1, col, Cell {
                value: Value::Number(key), formula: Some(formula.into()),
            }, true);
            sh.set_with_dynamic_declaration(2, col, Cell {
                value: Value::Number(4.0), formula: Some("=2+2".into()),
            }, col == 2);
        }
        let check = |sheet: &Sheet, sorted| {
            let (a, b) = if sorted { (3, 2) } else { (2, 3) };
            assert_eq!(sheet.formula_of(1, a), Some("=1+1"));
            assert_eq!(sheet.formula_of(1, b), Some("=1+0"));
            assert!(sheet.is_declared_dynamic_formula(1, a));
            assert!(sheet.is_declared_dynamic_formula(1, b));
            assert!(sheet.is_declared_dynamic_formula(2, a));
            assert!(!sheet.is_declared_dynamic_formula(2, b));
        };
        let region = (0, 2, 2, 3);
        let changes = crate::sort_filter::plan_sort_axis(sh, 0, region, 0, true, true).unwrap();
        let mut normal = sh.clone();
        changes.apply(&mut normal);
        check(&normal, true);
        let compact = CompactSort::plan_with_min_area(sh, 0, region, 0, true, true, 0).unwrap().unwrap();
        assert_eq!(compact.deltas().count(), 6);
        assert_eq!(compact.apply_to_sheet(sh), 6);
        check(sh, true);
        let mut undo = crate::undo::UndoStack::new();
        undo.push_compact_sort("排序", compact, (0, 0, 2));
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        check(wb.sheet(0), false);
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        check(wb.sheet(0), true);
    }

    #[test]
    fn compact_mixed_sort_matches_formula_and_style_deltas_in_both_directions() {
        let mut sheet = Sheet::new("Mixed");
        for row in 0..321 {
            for col in 0..320 {
                let n = f64::from(321-row + 320-col);
                sheet.set(row,col,Cell { value: Value::Number(n), formula: None });
            }
        }
        sheet.set(1,1, Cell { value: Value::Text("mixed".into()), formula: None });
        sheet.set(4,7, Cell { value: Value::Number(3.0), formula: Some("=A1+$B$2".into()) });
        sheet.set_style(1,1,8);
        let region = (0,0,320,319);
        for horizontal in [false,true] {
            let compact = CompactSort::plan(&sheet,0,region,0,true,horizontal).unwrap().unwrap();
            let full = crate::sort_filter::plan_sort_axis(&sheet,0,region,0,true,horizontal).unwrap();
            let mut iter = compact.deltas();
            for expected in full.deltas {
                let d = iter.next().unwrap();
                assert_eq!((d.row,d.col,d.before,d.after,d.before_style,d.after_style),
                    (expected.row,expected.col,expected.before,expected.after,expected.before_style,expected.after_style));
            }
            assert!(iter.next().is_none());
        }
    }

    #[test]
    fn dense_numeric_sort_replays_style_and_value_deltas_under_undo_guard() {
        let mut wb = crate::Workbook::new_blank();
        let sheet = &mut wb.sheets[0];
        let (rows, cols) = (1001, 101);
        for row in 0..rows {
            for col in 0..cols {
                sheet.set(row, col, Cell { value: Value::Number((rows - row + col) as f64), formula: None });
            }
        }
        sheet.set_style(rows - 1, 2, 4);
        let rect = (0, 0, rows - 1, cols - 1);
        let sort = NumericSort::plan(sheet, 0, rect, 0, true).unwrap().unwrap();
        let standard = crate::sort_filter::plan_sort_axis(sheet, 0, rect, 0, true, false).unwrap();
        assert_eq!(sort.deltas().count(), standard.deltas.len());
        for (d, expected) in sort.deltas().zip(&standard.deltas) {
            assert_eq!((d.row, d.col, d.before, d.after, d.before_style, d.after_style),
                (expected.row, expected.col, expected.before.clone(), expected.after.clone(),
                 expected.before_style, expected.after_style));
        }
        assert!(sort.bytes() < standard.deltas.len() * size_of::<CellDelta>() / 3);
        standard.apply(sheet);
        let mut undo = crate::undo::UndoStack::new();
        undo.push_numeric_sort("sort", sort, (0,0,0));
        let reverted = undo.undo_workbook(&mut wb, |_,r,c,_| (r,c) != (0,0)).unwrap();
        assert_eq!(reverted.skipped, 1);
        assert_eq!(wb.sheets[0].value(0,0), Value::Number(1.0));
        assert_eq!(wb.sheets[0].style_of(rows-1,2), 4);
        undo.redo_workbook(&mut wb, |_,_,_,_| true).unwrap();
        assert_eq!(wb.sheets[0].style_of(0,2), 4);
    }

    fn sheet_with(rows: &[&[&str]]) -> Sheet {
        let mut s = Sheet::new("T");
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                s.set(
                    r as u32,
                    c as u32,
                    Cell { value: Value::parse_input(v), formula: None },
                );
            }
        }
        s
    }

    fn col(s: &Sheet, c: u32, r1: u32, r2: u32) -> Vec<String> {
        (r1..=r2)
            .map(|r| s.get(r, c).map(|x| x.value.display()).unwrap_or_default())
            .collect()
    }

    #[test]
    fn multi_level_sort() {
        let mut s = sheet_with(&[
            &["部门", "姓名", "金额"],
            &["研发", "甲", "300"],
            &["销售", "乙", "100"],
            &["研发", "丙", "200"],
        ]);
        let moved = sort_multi(
            &mut s,
            (0, 0, 3, 2),
            &[
                SortKey::text(0, true),
                SortKey::text(2, false),
            ],
            true,
        );
        assert!(moved > 0);
        assert_eq!(col(&s, 0, 1, 3), vec!["研发", "研发", "销售"]);
        // 同部门内按金额降序
        assert_eq!(col(&s, 2, 1, 3), vec!["300", "200", "100"]);
    }

    #[test]
    fn sort_puts_empty_last() {
        let mut s = sheet_with(&[&["3"], &[""], &["1"]]);
        sort_multi(&mut s, (0, 0, 2, 0), &[SortKey::text(0, true)], false);
        assert_eq!(col(&s, 0, 0, 2), vec!["1", "3", ""]);
    }

    #[test]
    fn remove_duplicates_keeps_first() {
        let mut s = sheet_with(&[
            &["a", "1"],
            &["b", "2"],
            &["a", "1"],
            &["c", "3"],
            &["a", "1"],
        ]);
        let removed = remove_duplicates(&mut s, (0, 0, 4, 1), &[0, 1], false);
        assert_eq!(removed, 2);
        assert_eq!(col(&s, 0, 0, 2), vec!["a", "b", "c"]);
        assert_eq!(col(&s, 0, 3, 4), vec!["", ""]);
    }

    #[test]
    fn text_to_columns_splits_and_shifts() {
        let mut s = sheet_with(&[&["甲,100", "备注A"], &["乙,200", "备注B"]]);
        let n = text_to_columns(&mut s, (0, 0, 1, 1), ',');
        assert_eq!(n, 2);
        assert_eq!(col(&s, 0, 0, 1), vec!["甲", "乙"]);
        assert_eq!(col(&s, 1, 0, 1), vec!["100", "200"]);
        // 原来的备注被推到右边
        assert_eq!(col(&s, 2, 0, 1), vec!["备注A", "备注B"]);
    }

    fn col_text(s: &Sheet, c: u32, n: u32) -> Vec<String> {
        (0..n)
            .map(|r| s.get(r, c).map(|x| x.value.display()).unwrap_or_default())
            .collect()
    }

    #[test]
    fn pinyin_sort_matches_chinese_windows_order() {
        let mut s = Sheet::new("S");
        for (i, n) in ["张三", "李四", "王五", "赵六", "陈七"].iter().enumerate() {
            s.set(i as u32, 0, Cell { value: Value::Text((*n).into()), formula: None });
        }
        let mut k = SortKey::text(0, true);
        k.mode = SortMode::Pinyin;
        sort_multi(&mut s, (0, 0, 4, 0), &[k], false);
        let got = col_text(&s, 0, 5);
        assert_eq!(got, vec!["陈七", "李四", "王五", "张三", "赵六"], "拼音序：{got:?}");
    }

    #[test]
    fn custom_sequence_orders_by_list_position() {
        let mut s = Sheet::new("S");
        for (i, n) in ["低", "高", "中", "未知", "高"].iter().enumerate() {
            s.set(i as u32, 0, Cell { value: Value::Text((*n).into()), formula: None });
        }
        let mut k = SortKey::text(0, true);
        k.mode = SortMode::Custom(vec!["高".into(), "中".into(), "低".into()]);
        sort_multi(&mut s, (0, 0, 4, 0), &[k], false);
        let got = col_text(&s, 0, 5);
        assert_eq!(got, vec!["高", "高", "中", "低", "未知"], "自定义序列：{got:?}");
    }


    #[test]
    fn split_respects_quotes_and_consecutive_delims() {
        let opts = SplitOpts { delim: ',', merge_consecutive: false, quote: true, ..Default::default() };
        assert_eq!(
            split_fields(r#"甲,"乙,丙",丁"#, &opts),
            vec!["甲", "乙,丙", "丁"]
        );
        assert_eq!(split_fields(r#""他说""好""#, &opts), vec![r#"他说"好"#]);
        let opts2 = SplitOpts { delim: ' ', merge_consecutive: true, quote: false, ..Default::default() };
        assert_eq!(split_fields("甲   乙  丙", &opts2), vec!["甲", "乙", "丙"]);
    }

    #[test]
    fn split_keeps_leading_zeros_and_detects_dates() {
        let mut s = Sheet::new("S");
        s.set(0, 0, Cell { value: Value::Text("00123".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("2026-03-05".into()), formula: None });
        s.set(2, 0, Cell { value: Value::Text("12.50".into()), formula: None });
        let opts = SplitOpts::default();
        let rep = text_to_columns_ex(&mut s, (0, 0, 2, 0), &opts, false);
        match &s.get(0, 0).unwrap().value {
            Value::Text(t) => assert_eq!(t.as_ref(), "00123", "前导零必须保留为文本"),
            v => panic!("00123 不应变成数字：{v:?}"),
        }
        match &s.get(1, 0).unwrap().value {
            Value::Number(n) => assert!((*n - 46086.0).abs() < 0.001, "2026-03-05 的序列值：{n}"),
            v => panic!("日期应识别为日期序列：{v:?}"),
        }
        assert_eq!(rep.formatted_cells, vec![(1, 0, "yyyy-mm-dd".to_string())]);
        assert!(matches!(s.get(2, 0).unwrap().value, Value::Number(_)));
    }

    #[test]
    fn split_warns_before_overwriting_non_empty_cells() {
        let mut s = Sheet::new("S");
        s.set(0, 0, Cell { value: Value::Text("甲,乙".into()), formula: None });
        s.set(0, 1, Cell { value: Value::Text("原有".into()), formula: None });
        s.set(0, 2, Cell { value: Value::Text("也有".into()), formula: None });
        let opts = SplitOpts::default();
        let dry = text_to_columns_ex(&mut s, (0, 0, 0, 0), &opts, true);
        assert_eq!(dry.overwritten, 1, "只有紧邻的一格被覆盖，后面的整体右移");
        assert_eq!(dry.written, 0);
        assert_eq!(s.get(0, 1).unwrap().value.display(), "原有", "试算不能改表");
        let rep = text_to_columns_ex(&mut s, (0, 0, 0, 0), &opts, false);
        assert_eq!(rep.width, 2);
        assert_eq!(s.get(0, 1).unwrap().value.display(), "乙");
        assert_eq!(s.get(0, 2).unwrap().value.display(), "原有", "原有内容右移一列");
        assert_eq!(s.get(0, 3).unwrap().value.display(), "也有");
    }

}

/// 固定宽度分列：按字符数切（Excel 的「固定宽度」也是按显示宽度，这里按字符数，
/// 中日韩全角字符一个算一个，够用且可预测）。空段保留成空串，行为与 Excel 一致。
pub fn split_fixed(line: &str, widths: &[usize]) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut at = 0usize;
    for &w in widths {
        if w == 0 {
            continue;
        }
        let end = (at + w).min(chars.len());
        out.push(chars[at..end].iter().collect::<String>());
        at = end;
        if at >= chars.len() {
            break;
        }
    }
    // Excel 里最后一列的右边界是「文本末尾」，断点之后的剩余部分留在最后一列
    if at < chars.len() {
        let tail: String = chars[at..].iter().collect();
        match out.last_mut() {
            Some(last) => last.push_str(&tail),
            None => out.push(tail),
        }
    }
    out
}

/// 「10,20,30」→ [10,20,30]；有任何非正数或非数字就返回 None。
pub fn parse_fixed_widths(s: &str) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for part in s.split([',', '，', ' ']).filter(|p| !p.trim().is_empty()) {
        let v: usize = part.trim().parse().ok()?;
        if v == 0 {
            return None;
        }
        out.push(v);
    }
    if out.is_empty() { None } else { Some(out) }
}

#[cfg(test)]
mod fixed_width_tests {
    use super::*;

    #[test]
    fn fixed_width_splits_by_char_count() {
        // 断点之后的剩余部分并入最后一列（Excel 的最后一列右边界到文本末尾）
        assert_eq!(split_fixed("ABCDEFG", &[3, 2]), vec!["ABC", "DEFG"]);
        assert_eq!(split_fixed("甲1乙2丙", &[2, 2]), vec!["甲1", "乙2丙"]);
        assert_eq!(split_fixed("AB", &[4, 4]), vec!["AB"], "短于宽度时不补空格");
        assert_eq!(split_fixed("", &[3]), vec![""]);
    }

    #[test]
    fn fixed_width_parse_rejects_zero_and_garbage() {
        assert_eq!(parse_fixed_widths("10,20,15"), Some(vec![10, 20, 15]));
        assert_eq!(parse_fixed_widths(" 10 ， 20 "), Some(vec![10, 20]));
        assert_eq!(parse_fixed_widths("10,0"), None);
        assert_eq!(parse_fixed_widths("10,x"), None);
        assert_eq!(parse_fixed_widths(""), None);
    }

    #[test]
    fn fixed_width_mode_bypasses_delimiters() {
        let opts = SplitOpts {
            fixed_widths: Some(vec![3, 3]),
            ..Default::default()
        };
        assert_eq!(split_fields("AB,CD,EF", &opts), vec!["AB,", "CD,EF"]);
    }
}

#[cfg(test)]
mod col_mode_tests {
    use super::*;
    use crate::model::Cell;

    fn sheet_with(line: &str) -> Sheet {
        let mut s = Sheet::new("T");
        s.set(0, 0, Cell { value: Value::Text(line.into()), formula: None });
        s
    }

    #[test]
    fn col_modes_text_date_skip() {
        let mut s = sheet_with("00123,2024-01-02,尾巴");
        let opts = SplitOpts {
            delim: ',',
            col_modes: Some(vec![ColMode::Text, ColMode::Date, ColMode::Skip]),
            ..Default::default()
        };
        let rep = text_to_columns_ex(&mut s, (0, 0, 0, 0), &opts, false);
        assert_eq!(rep.width, 2, "跳过列不计宽度");
        assert_eq!(s.get(0, 0).unwrap().value.display(), "00123", "文本列保留前导零");
        assert!(matches!(s.get(0, 0).unwrap().value, Value::Text(_)), "文本列是字符串");
        assert!(matches!(s.get(0, 1).unwrap().value, Value::Number(_)), "日期列是序列号");
        assert!(matches!(s.get(0, 2).map(|c| c.value.clone()), None | Some(Value::Empty)), "跳过列不写");
        assert_eq!(rep.written, 2);
    }

    #[test]
    fn col_modes_none_keeps_previous_behaviour() {
        let mut s = sheet_with("1,2");
        let opts = SplitOpts { delim: ',', ..Default::default() };
        let rep = text_to_columns_ex(&mut s, (0, 0, 0, 0), &opts, false);
        assert_eq!(rep.width, 2);
        assert!(matches!(s.get(0, 1).unwrap().value, Value::Number(_)), "默认仍识别数字");
    }
}

#[cfg(test)]
mod compact_sort_gather_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn apply_to_sheet_matches_deltas_on_numeric_mixed_formulas_styles_and_horizontal() {
        // 1) Mixed vertical sort (text keys + numbers + formulas + explicit & row styles + boundary rows outside rect)
        let mut base = Sheet::new("Data");
        base.set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
        base.set_row_style(10, 4);
        for r in 1..=20_005u32 {
            let key = format!("SKU-{:05}", (20_006 - r) % 777);
            base.set(r, 0, Cell { value: Value::Text(key.into()), formula: None });
            base.set(r, 1, Cell { value: Value::Number((r % 97) as f64), formula: None });
            if r % 13 == 0 {
                base.set(r, 2, Cell { value: Value::Number(0.0), formula: Some(format!("=B{}", r + 1).into()) });
            } else if r % 5 != 0 {
                base.set(r, 2, Cell { value: Value::Number((r * 2) as f64), formula: None });
            }
            base.set(r, 3, Cell { value: Value::Number((r * 3) as f64), formula: None });
            base.set(r, 4, Cell { value: Value::Number((r * 4) as f64), formula: None });
            base.set(r, 5, Cell { value: Value::Number((r * 5) as f64), formula: None });
            if r % 3 == 0 {
                base.set_style(r, 0, 2);
            }
        }
        // Row outside sort rect on boundary page
        base.set(20_006, 0, Cell { value: Value::Text("Footer".into()), formula: None });
        base.set_style(20_006, 0, 9);

        let rect = (1, 0, 20_005, 5);
        let plan = CompactSort::plan(&base, 0, rect, 0, true, false).unwrap().unwrap();

        let mut via_deltas = base.clone();
        let mut expected_count = 0usize;
        for d in plan.deltas() {
            if d.before != d.after {
                via_deltas.set(d.row, d.col, d.after);
            }
            if d.before_style != d.after_style {
                via_deltas.set_style(d.row, d.col, d.after_style);
            }
            expected_count += 1;
        }

        let mut via_gather = base.clone();
        let (gather_count, sample) = plan.apply_to_sheet_with_sample(&mut via_gather, 100);
        assert_eq!(gather_count, expected_count);
        assert_eq!(sample.len(), 100);
        assert_eq!(via_gather.len(), via_deltas.len());
        for r in 0..=20_006u32 {
            for c in 0..=5u32 {
                assert_eq!(via_gather.get(r, c), via_deltas.get(r, c), "cell mismatch at ({r},{c})");
                assert_eq!(via_gather.style_of(r, c), via_deltas.style_of(r, c), "style mismatch at ({r},{c})");
            }
        }
        assert_eq!(via_gather.get(0, 0).unwrap().value, Value::Text("Header".into()));
        assert_eq!(via_gather.get(20_006, 0).unwrap().value, Value::Text("Footer".into()));
        assert_eq!(via_gather.style_of(20_006, 0), 9);

        // 2) Dense NumericSort path (25,000 x 5 = 125,000 > 100,000)
        let mut num_base = Sheet::new("Num");
        for r in 0..25_000u32 {
            for c in 0..5u32 {
                num_base.set(r, c, Cell { value: Value::Number(((25_000 - r) + c * 3) as f64), formula: None });
            }
            if r % 4 == 0 {
                num_base.set_style(r, 0, 3);
            }
        }
        let num_plan = CompactSort::plan(&num_base, 0, (0, 0, 24_999, 4), 0, true, false)
            .unwrap()
            .unwrap();
        assert!(matches!(num_plan, CompactSort::Numeric(_)));
        let mut num_deltas = num_base.clone();
        let mut num_expected = 0usize;
        for d in num_plan.deltas() {
            if d.before != d.after {
                num_deltas.set(d.row, d.col, d.after);
            }
            if d.before_style != d.after_style {
                num_deltas.set_style(d.row, d.col, d.after_style);
            }
            num_expected += 1;
        }
        let mut num_gather = num_base.clone();
        let num_got = num_plan.apply_to_sheet(&mut num_gather);
        assert_eq!(num_got, num_expected);
        for r in [0u32, 1, 255, 256, 12_345, 24_999] {
            for c in 0..5u32 {
                assert_eq!(num_gather.get(r, c), num_deltas.get(r, c));
                assert_eq!(num_gather.style_of(r, c), num_deltas.style_of(r, c));
            }
        }

        // 3) Horizontal CompactSort path (20,001 rows x 6 cols = 120,006 > 100,000)
        let mut h_base = Sheet::new("Horiz");
        for c in 0..6u32 {
            h_base.set(0, c, Cell { value: Value::Number((6 - c) as f64), formula: None });
            for r in 1..=20_000u32 {
                h_base.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
            }
        }
        let h_plan = CompactSort::plan(&h_base, 0, (0, 0, 20_000, 5), 0, true, true)
            .unwrap()
            .unwrap();
        let mut h_deltas = h_base.clone();
        let mut h_expected = 0usize;
        for d in h_plan.deltas() {
            h_deltas.set(d.row, d.col, d.after);
            h_expected += 1;
        }
        let mut h_gather = h_base.clone();
        let h_got = h_plan.apply_to_sheet(&mut h_gather);
        assert_eq!(h_got, h_expected);
        for r in [0u32, 1, 255, 256, 20_000] {
            for c in 0..6u32 {
                assert_eq!(h_gather.get(r, c), h_deltas.get(r, c));
            }
        }
    }

    #[test]
    fn apply_to_sheet_200k_x10_gather_verify_and_timing() {
        let rows = 200_000u32;
        let cols = 10u32;
        let mut sheet = Sheet::new("Bench");
        for r in 0..rows {
            sheet.set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("SKU-{:06}", rows - r).into()),
                    formula: None,
                },
            );
            for c in 1..cols {
                sheet.set(
                    r,
                    c,
                    Cell {
                        value: Value::Number(((r + c * 7) % 10_000) as f64),
                        formula: None,
                    },
                );
            }
        }
        let t_plan = std::time::Instant::now();
        let plan = CompactSort::plan(&sheet, 0, (0, 0, rows - 1, cols - 1), 0, true, false)
            .unwrap()
            .unwrap();
        let plan_ms = t_plan.elapsed().as_secs_f64() * 1000.0;

        let t_apply = std::time::Instant::now();
        let changed = plan.apply_to_sheet(&mut sheet);
        let apply_ms = t_apply.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "COMPACT_SORT_GATHER_200K_X10: plan_ms={plan_ms:.2} apply_ms={apply_ms:.2} total_ms={:.2} changed={changed}",
            plan_ms + apply_ms
        );
        assert_eq!(changed, 2_000_000);
        assert_eq!(sheet.get(0, 0).unwrap().value, Value::Text("SKU-000001".into()));
        assert_eq!(sheet.get(rows - 1, 0).unwrap().value, Value::Text("SKU-200000".into()));
        assert_eq!(sheet.len(), (rows * cols) as usize);
    }
}


#[cfg(test)]
mod wave5_data_tools_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn numeric_sort_precheck_falls_back_cleanly_on_trailing_blank_and_dedup_gathers_columns() {
        // 1) 25,000 x 5 numeric sheet with last row key blank -> precheck falls back to General and puts blank last
        let mut sh = Sheet::new("SortPrecheck");
        for r in 0..25_000u32 {
            if r < 24_999 {
                sh.set(r, 0, Cell { value: Value::Number((25_000 - r) as f64), formula: None });
            }
            for c in 1..5u32 {
                sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
            }
        }
        let plan = CompactSort::plan(&sh, 0, (0, 0, 24_999, 4), 0, true, false)
            .unwrap()
            .unwrap();
        assert!(matches!(plan, CompactSort::Mixed { .. }));
        plan.apply_to_sheet(&mut sh);
        assert_eq!(sh.get(0, 0).unwrap().value, Value::Number(2.0));
        assert!(sh.get(24_999, 0).is_none(), "blank key must remain at bottom row");
        assert_eq!(sh.get(24_999, 1).unwrap().value, Value::Number(249_991.0));

        // 2) Columnar remove_duplicates preserves first rows, styles, and translates surviving formulas
        let mut dedup_sh = Sheet::new("Dedup");
        dedup_sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
        dedup_sh.set(0, 1, Cell { value: Value::Text("基数".into()), formula: None });
        dedup_sh.set(0, 2, Cell { value: Value::Text("十倍".into()), formula: None });
        for r in 1..=600u32 {
            let dept = format!("D{}", r % 15);
            dedup_sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
            dedup_sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
            dedup_sh.set(
                r,
                2,
                Cell {
                    value: Value::Number((r * 10) as f64),
                    formula: Some(format!("=B{}*10", r + 1).into()),
                },
            );
            dedup_sh.set_style(r, 0, ((r % 5) + 1) as u16);
        }
        let removed = remove_duplicates(&mut dedup_sh, (0, 0, 600, 2), &[0], true);
        assert_eq!(removed, 585);
        assert_eq!(dedup_sh.used_bounds(), Some((0, 0, 15, 2)));
        for r in 1..=15u32 {
            assert_eq!(dedup_sh.formula_of(r, 2), Some(format!("=B{}*10", r + 1).as_str()));
            assert_eq!(dedup_sh.style_of(r, 0), ((r % 5) + 1) as u16);
        }

        // 3) Formula-free columnar gather_rows fast path (`!rect_has_formulas`) + tail style retention
        let mut pure_sh = Sheet::new("PureDedup");
        pure_sh.set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        pure_sh.set(0, 1, Cell { value: Value::Text("销量".into()), formula: None });
        let regions = ["华东", "华南", "华北", "西南"];
        for r in 1..=1_000u32 {
            pure_sh.set(r, 0, Cell { value: Value::Text(regions[(r as usize) % 4].into()), formula: None });
            pure_sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
            pure_sh.set_style(r, 0, ((r % 4) + 10) as u16);
        }
        let pure_removed = remove_duplicates(&mut pure_sh, (0, 0, 1_000, 1), &[0], true);
        assert_eq!(pure_removed, 996);
        assert_eq!(pure_sh.used_bounds(), Some((0, 0, 4, 1)));
        assert_eq!(pure_sh.get(1, 0).unwrap().value, Value::Text("华南".into()));
        assert_eq!(pure_sh.get(4, 0).unwrap().value, Value::Text("华东".into()));
        assert!(pure_sh.get(5, 0).is_none());
        // Cleared tail retains existing styles while moved surviving rows keep their source styles
        assert_eq!(pure_sh.style_of(1, 0), 11);
        assert_eq!(pure_sh.style_of(500, 0), ((500 % 4) + 10) as u16);
    }

    #[test]
    fn split_plan_early_aborts_on_large_column_and_streaming_width_and_applies_once() {
        let opts = SplitOpts::default();

        // 1. Pre-check abort: 200,005 full rows -> fails before splitting even 1 row (`rows_split == 0`)
        let mut full_col = Sheet::new("BigSplit");
        for r in 0..200_005u32 {
            full_col.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let SplitPlanError::LimitExceeded(err) = plan_text_to_columns(
            &full_col,
            (0, 0, 200_004, 0),
            &opts,
            Some(MAX_SPLIT_OUTPUT_CELLS),
        )
        .unwrap_err() else {
            panic!("expected LimitExceeded");
        };
        assert_eq!(err.rows_split, 0, "must fail in O(pages) pre-check before splitting any row");
        assert_eq!(err.limit, MAX_SPLIT_OUTPUT_CELLS);
        assert_eq!(err.estimated_cells, 200_005);

        // 2. Streaming width abort on row 0: 80,000 rows x 3 cols = 240,000 > 200,000
        let mut wide_first = Sheet::new("WideFirst");
        let three_col = Value::Text("a,b,c".into());
        for r in 0..80_000u32 {
            wide_first.set(r, 0, Cell { value: three_col.clone(), formula: None });
        }
        let SplitPlanError::LimitExceeded(err_wide) = plan_text_to_columns(
            &wide_first,
            (0, 0, 79_999, 0),
            &opts,
            Some(MAX_SPLIT_OUTPUT_CELLS),
        )
        .unwrap_err() else {
            panic!("expected LimitExceeded");
        };
        assert_eq!(err_wide.rows_split, 1, "must abort immediately once first 3-col row pushes span*width > 200k");
        assert_eq!(err_wide.estimated_cells, 240_000);

        // 3. Mid-stream width jump abort: rows 0..=99 have 2 cols (160k <= 200k), row 100 jumps to 3 cols (240k > 200k)
        let mut mid_jump = Sheet::new("MidJump");
        let two_col = Value::Text("a,b".into());
        for r in 0..80_000u32 {
            let v = if r == 100 { three_col.clone() } else { two_col.clone() };
            mid_jump.set(r, 0, Cell { value: v, formula: None });
        }
        let SplitPlanError::LimitExceeded(err_mid) = plan_text_to_columns(
            &mid_jump,
            (0, 0, 79_999, 0),
            &opts,
            Some(MAX_SPLIT_OUTPUT_CELLS),
        )
        .unwrap_err() else {
            panic!("expected LimitExceeded");
        };
        assert_eq!(err_mid.rows_split, 101, "must abort immediately at row 100 instead of scanning all 80,000 rows");
        assert_eq!(err_mid.estimated_cells, 240_000);

        // 4. Sparse whole-column selection where col A only has rows 0..=4 while Z500000 exists -> MUST succeed
        let mut sparse = Sheet::new("SparseSplit");
        for r in 0..5u32 {
            sparse.set(
                r,
                0,
                Cell { value: Value::Text(format!("R{r},2026-03-0{}", r + 1).into()), formula: None },
            );
            sparse.set(r, 1, Cell { value: Value::Text(format!("Note{r}").into()), formula: None });
        }
        sparse.set(499_999, 25, Cell { value: Value::Text("far".into()), formula: None });
        let plan = plan_text_to_columns(
            &sparse,
            (0, 0, 499_999, 0),
            &opts,
            Some(MAX_SPLIT_OUTPUT_CELLS),
        )
        .expect("sparse column must not be falsely rejected by far cell in another column");
        assert_eq!(plan.non_empty_row_span, Some((0, 4)));
        // Col 1 ("Note0..4") shifts right by 1 to col 2 -> expanded bounding box covers cols 0..=2.
        assert_eq!(plan.expanded_rect(), Some((0, 0, 4, 2)));
        assert_eq!(plan.preview.width, 2);
        assert_eq!(plan.preview.overwritten, 5);

        let mut via_ex = sparse.clone();
        let rep_plan = plan.apply(&mut sparse);
        let rep_ex = text_to_columns_ex(&mut via_ex, (0, 0, 4, 0), &opts, false);
        assert_eq!(rep_plan.written, rep_ex.written);
        assert_eq!(rep_plan.width, rep_ex.width);
        assert_eq!(rep_plan.formatted_cells, rep_ex.formatted_cells);
        for r in 0..5u32 {
            for c in 0..=2u32 {
                assert_eq!(sparse.get(r, c), via_ex.get(r, c), "mismatch at ({r},{c})");
            }
        }
        assert_eq!(sparse.value(499_999, 25), Value::Text("far".into()));
    }

    #[test]
    fn distinct_rows_zero_overflow_buckets_and_forced_hash_collision_parity() {
        // 1. 50,000 distinct rows + 10,000 duplicates -> exact first-occurrence keep with 0 overflow Vec buckets
        let mut sh = Sheet::new("HighCardDedup");
        for r in 0..50_000u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("ID-{r:06}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r % 997) as f64), formula: None });
        }
        for i in 0..10_000u32 {
            let r = 50_000 + i;
            let src = i * 5;
            sh.set(r, 0, Cell { value: Value::Text(format!("ID-{src:06}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((src % 997) as f64), formula: None });
        }
        let (rect, keep, overflow_buckets) =
            distinct_rows_with_stats(&sh, (0, 0, 59_999, 1), &[0, 1], false).unwrap();
        assert_eq!(rect, (0, 0, 59_999, 1));
        assert_eq!(keep.len(), 50_000);
        assert_eq!(keep[0], 0);
        assert_eq!(keep[49_999], 49_999);
        assert_eq!(
            overflow_buckets, 0,
            "collision-free high-cardinality dedup must allocate 0 overflow Vec buckets"
        );

        // 2. Forced 64-bit hash collision test on `RowHashBuckets`:
        //    5 distinct values sharing identical hash + duplicates of primary & overflow entries.
        let labels = ["alpha", "beta", "alpha", "gamma", "beta", "delta", "gamma", "epsilon", "epsilon"];
        let mut buckets = RowHashBuckets::new();
        let mut kept_rows = Vec::new();
        for row in 0..labels.len() as u32 {
            if buckets.insert_if_distinct(0xDEAD_BEEF_CAFE_BABE, row, |a, b| {
                labels[a as usize] == labels[b as usize]
            }) {
                kept_rows.push(row);
            }
        }
        assert_eq!(kept_rows, vec![0, 1, 3, 5, 7]);
        assert_eq!(buckets.overflow_bucket_count(), 1);
    }

    #[test]
    fn remove_duplicates_with_sample_matches_plan_remove_duplicates_with_styles_formulas_dynamic_and_notes() {
        let mut base = Sheet::new("DedupParity");
        base.set_row_style(4, 7);
        let keys = ["A", "B", "A", "C", "B", "D", "A", "E"];
        for (i, k) in keys.iter().enumerate() {
            let r = i as u32;
            base.set(r, 0, Cell { value: Value::Text((*k).into()), formula: None });
            base.set(r, 1, Cell { value: Value::Number((r + 10) as f64), formula: None });
            base.set(
                r,
                2,
                Cell {
                    value: Value::Number(((r + 10) * 2) as f64),
                    formula: Some(format!("=B{}*2", r + 1).into()),
                },
            );
            base.set_style(r, 0, (r % 3 + 1) as u16);
        }
        // Dynamic declaration on surviving moved row 5 ("D") and deleted duplicate row 2 ("A")
        base.set_dynamic_formula_declaration(5, 2, true);
        base.set_dynamic_formula_declaration(2, 2, true);
        base.notes.insert(
            crate::model::CellRef::new(5, 0),
            crate::notes::Note { r: 5, c: 0, text: "D-note".into(), author: "T".into() },
        );
        base.hyperlinks.insert(
            (7, 1),
            crate::hyperlinks::Hyperlink {
                target: "https://example.invalid/e".into(),
                external: true,
                tooltip: "E".into(),
                ..Default::default()
            },
        );
        base.rich.insert(
            (7, 0),
            vec![crate::richtext::RichRun { bold: true, ..crate::richtext::RichRun::plain("E") }],
        );

        let rect = (0, 0, 7, 2);
        let expected_plan = plan_remove_duplicates(&base, 0, rect, &[0], false);
        let mut expected = base.clone();
        expected_plan.apply(&mut expected);

        let mut actual = base.clone();
        let rep = remove_duplicates_with_sample(&mut actual, 0, rect, &[0], false, 5);
        assert_eq!(rep.removed_rows, expected_plan.count);
        assert_eq!(rep.changed_cells, expected_plan.deltas.len());
        assert_eq!(rep.notes_changed, !expected_plan.notes.is_empty());
        assert_eq!(rep.sample.len(), expected_plan.deltas.len().min(5));
        for (got, want) in rep.sample.iter().zip(expected_plan.deltas.iter()) {
            assert_eq!(
                (got.row, got.col, &got.before, &got.after, got.before_style, got.after_style, got.dynamic),
                (want.row, want.col, &want.before, &want.after, want.before_style, want.after_style, want.dynamic)
            );
        }
        for r in 0..=7u32 {
            for c in 0..=2u32 {
                assert_eq!(actual.get(r, c), expected.get(r, c), "cell mismatch at ({r},{c})");
                assert_eq!(actual.style_of(r, c), expected.style_of(r, c), "style mismatch at ({r},{c})");
                assert_eq!(
                    actual.is_declared_dynamic_formula(r, c),
                    expected.is_declared_dynamic_formula(r, c),
                    "dynamic decl mismatch at ({r},{c})"
                );
            }
        }
        assert_eq!(actual.notes, expected.notes);
        assert_eq!(actual.hyperlinks, expected.hyperlinks);
        assert_eq!(actual.rich, expected.rich);
    }

    #[test]
    fn color_cf_and_horizontal_compact_msd_sort_exact() {
        let mut wb = crate::Workbook::new_blank();
        let red = [255u8, 0, 0];
        let red_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(red),
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        // Vertical color + secondary numeric tie-breaker (row 0 header)
        sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Score".into()), formula: None });
        for (i, (name, score, is_red)) in [
            ("A", 30.0, false),
            ("B", 20.0, true),
            ("C", 10.0, false),
            ("D", 5.0, true),
        ]
        .into_iter()
        .enumerate()
        {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Text(name.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(score), formula: None });
            if is_red {
                sh.set_style(r, 0, red_sid);
            }
        }
        let keys = vec![
            SortKey { col: 0, asc: true, ignore_case: true, mode: SortMode::FillColor(Some(red)) },
            SortKey { col: 1, asc: true, ignore_case: true, mode: SortMode::Default },
        ];
        let plan = plan_sort_multi_with_context(
            &wb.sheets[0],
            Some(&wb.styles),
            Some(&wb),
            0,
            (0, 0, 4, 1),
            &keys,
            true,
            false,
        )
        .unwrap();
        plan.apply(&mut wb.sheets[0]);
        let names: Vec<String> = (1..=4).map(|r| wb.sheets[0].value(r, 0).display()).collect();
        assert_eq!(names, vec!["D", "B", "C", "A"]);

        // Horizontal multi-level sort
        let mut sh2 = Sheet::new("Horiz");
        sh2.set(0, 0, Cell { value: Value::Text("K1".into()), formula: None });
        sh2.set(1, 0, Cell { value: Value::Text("K2".into()), formula: None });
        for (idx, (k1, k2)) in [(2.0, "b"), (1.0, "z"), (2.0, "a"), (1.0, "a")].into_iter().enumerate() {
            let c = idx as u32 + 1;
            sh2.set(0, c, Cell { value: Value::Number(k1), formula: None });
            sh2.set(1, c, Cell { value: Value::Text(k2.into()), formula: None });
        }
        let hkeys = vec![
            SortKey { col: 0, asc: true, ignore_case: true, mode: SortMode::Default },
            SortKey { col: 1, asc: true, ignore_case: true, mode: SortMode::Default },
        ];
        let hplan = plan_sort_multi_with_styles(&sh2, None, 0, (0, 0, 1, 4), &hkeys, true, true).unwrap();
        hplan.apply(&mut sh2);
        let hvals: Vec<(String, String)> = (1..=4)
            .map(|c| (sh2.value(0, c).display(), sh2.value(1, c).display()))
            .collect();
        assert_eq!(
            hvals,
            vec![
                ("1".into(), "a".into()),
                ("1".into(), "z".into()),
                ("2".into(), "a".into()),
                ("2".into(), "b".into()),
            ]
        );
    }

    #[test]
    fn text_to_columns_shifts_metadata_clears_vacated_cells_expands_rect_and_skips_hidden_rows() {
        use crate::hyperlinks::Hyperlink;
        use crate::model::{CellRef, Workbook};
        use crate::notes::{Note, ThreadEntry, ThreadedComment};
        use crate::richtext::RichRun;
        use crate::tx::{TxIntent, WorkbookTx};
        use crate::undo::UndoStack;

        let mut wb = Workbook::new_blank();
        let bold_sid = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let italic_sid = wb.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        let rich_a1 = vec![
            RichRun { bold: true, ..RichRun::plain("a,") },
            RichRun::plain("b,c"),
        ];
        let rich_b1 = vec![
            RichRun { bold: true, ..RichRun::plain("Keep") },
            RichRun::plain("B1"),
        ];
        let note_b1 = Note { r: 0, c: 1, text: "note-b1".into(), author: "alice".into() };
        let thread_b2 = ThreadedComment {
            r: 1,
            c: 1,
            resolved: false,
            entries: vec![ThreadEntry {
                id: "t1".into(),
                author: "bob".into(),
                timestamp: "2026-12-20T00:00:00Z".into(),
                text: "thread-b2".into(),
            }],
        };
        let link_c1 = Hyperlink {
            target: "https://example.com/c1".into(),
            external: true,
            span: (0, 0),
            ..Default::default()
        };
        let link_b_span = Hyperlink {
            target: "https://example.com/span".into(),
            external: true,
            span: (1, 0), // covers B2:B3 (rows 1..=2, col 1)
            ..Default::default()
        };
        let note_hidden = Note { r: 4, c: 1, text: "hidden-note".into(), author: "carol".into() };
        let link_hidden = Hyperlink {
            target: "https://example.com/hidden".into(),
            external: true,
            span: (0, 0),
            ..Default::default()
        };
        {
            let sh = &mut wb.sheets[0];
            // Row 0: splits into 3 cols ("a", "b", "c") -> shift = 2
            sh.set(0, 0, Cell { value: Value::Text("a,b,c".into()), formula: None });
            sh.rich.insert((0, 0), rich_a1.clone());
            sh.set(0, 1, Cell { value: Value::Text("KeepB1".into()), formula: None });
            sh.set_style(0, 1, bold_sid);
            sh.rich.insert((0, 1), rich_b1.clone());
            sh.notes.insert(CellRef::new(0, 1), note_b1.clone());
            sh.set_with_dynamic_declaration(
                0,
                2,
                Cell { value: Value::Number(9.0), formula: Some("=9".into()) },
                true,
            );
            sh.set_style(0, 2, italic_sid);
            sh.hyperlinks.insert((0, 2), link_c1.clone());

            // Row 1: shorter row ("solo", 1 col) -> B2 MUST move to D2 and vacate B2 (no duplicate!)
            sh.set(1, 0, Cell { value: Value::Text("solo".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("KeepB2".into()), formula: None });
            sh.set_style(1, 1, bold_sid);
            sh.threads.insert(CellRef::new(1, 1), thread_b2.clone());
            sh.hyperlinks.insert((1, 1), link_b_span.clone());

            // Row 2: empty col A, non-empty col B -> B3 MUST move to D3 and vacate B3!
            sh.set(2, 1, Cell { value: Value::Text("KeepB3".into()), formula: None });

            // Row 3: 2 cols ("x", "y")
            sh.set(3, 0, Cell { value: Value::Text("x,y".into()), formula: None });

            // Row 4: filter-hidden row -> MUST NOT be split, shifted, or modified!
            sh.set(4, 0, Cell { value: Value::Text("h1,h2,h3".into()), formula: None });
            sh.set(4, 1, Cell { value: Value::Text("HiddenB5".into()), formula: None });
            sh.notes.insert(CellRef::new(4, 1), note_hidden.clone());
            sh.hyperlinks.insert((4, 1), link_hidden.clone());
            sh.hidden_rows.insert(4);
        }

        let opts = SplitOpts::default();
        let plan = plan_text_to_columns(&wb.sheets[0], (0, 0, 4, 0), &opts, Some(MAX_SPLIT_OUTPUT_CELLS))
            .expect("split plan succeeds");
        assert_eq!(plan.non_empty_row_span, Some((0, 3)), "filter-hidden row 4 skipped");
        // Max col in rows 0..=3 is col 2, shift = 2 -> expanded bounding box must cover col 0..=4!
        assert_eq!(plan.expanded_rect(), Some((0, 0, 3, 4)));

        // Direct `apply` on a clone matches `into_sheet_paste_intent` executed via `WorkbookTx`.
        let mut direct_sh = wb.sheets[0].clone();
        plan.clone().apply(&mut direct_sh);

        let before_wb = wb.clone();
        let split_paste = plan.into_sheet_paste_intent(&wb.sheets[0], &wb.styles, 0);
        assert!(split_paste.has_style_or_rich_change);
        assert!(split_paste.has_thread_change);

        let mut undo = UndoStack::new();
        let commit = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::SheetPaste(Box::new(split_paste.intent)),
            Some("分列".into()),
            (0, 0, 0),
        )
        .expect("tx executes");
        undo.push_tx(commit);

        for (label, sh) in [("direct", &direct_sh), ("tx", &wb.sheets[0])] {
            // Row 0 split + shifted B1->D1, C1->E1
            assert_eq!(sh.value(0, 0), Value::Text("a".into()), "{label}");
            assert_eq!(sh.value(0, 1), Value::Text("b".into()), "{label}");
            assert_eq!(sh.value(0, 2), Value::Text("c".into()), "{label}");
            assert_eq!(sh.value(0, 3), Value::Text("KeepB1".into()), "{label}");
            assert_eq!(sh.style_of(0, 3), bold_sid, "{label}");
            assert!(!sh.rich.contains_key(&(0, 0)), "{label}: stale A1 rich cleared");
            assert!(!sh.rich.contains_key(&(0, 1)), "{label}: vacated B1 rich cleared");
            assert_eq!(sh.rich.get(&(0, 3)), Some(&rich_b1), "{label}: B1 rich shifted to D1");
            assert!(!sh.notes.contains_key(&CellRef::new(0, 1)), "{label}: B1 note moved");
            assert_eq!(sh.notes.get(&CellRef::new(0, 3)).map(|n| (n.r, n.c, n.text.as_str())), Some((0, 3, "note-b1")), "{label}");
            assert_eq!(sh.value(0, 4), Value::Number(9.0), "{label}");
            assert_eq!(sh.style_of(0, 4), italic_sid, "{label}");
            assert!(sh.is_declared_dynamic_formula(0, 4), "{label}: dyn decl shifted to E1");
            assert!(!sh.is_declared_dynamic_formula(0, 2), "{label}: vacated C1 dyn decl cleared");
            assert!(!sh.hyperlinks.contains_key(&(0, 2)), "{label}: C1 link moved");
            assert_eq!(sh.hyperlinks.get(&(0, 4)), Some(&link_c1), "{label}: C1 link shifted to E1");

            // Row 1 shorter row: NO duplicate KeepB2 left in B2!
            assert_eq!(sh.value(1, 0), Value::Text("solo".into()), "{label}");
            assert_eq!(sh.value(1, 1), Value::Empty, "{label}: B2 MUST be vacated");
            assert_eq!(sh.style_of(1, 1), 0, "{label}: B2 style MUST be cleared");
            assert_eq!(sh.value(1, 2), Value::Empty, "{label}");
            assert_eq!(sh.value(1, 3), Value::Text("KeepB2".into()), "{label}");
            assert_eq!(sh.style_of(1, 3), bold_sid, "{label}");
            assert!(!sh.threads.contains_key(&CellRef::new(1, 1)), "{label}: B2 thread moved");
            assert_eq!(sh.threads.get(&CellRef::new(1, 3)).map(|t| (t.r, t.c, t.entries[0].text.as_str())), Some((1, 3, "thread-b2")), "{label}");

            // Row 2 empty col A: B3 moved to D3 and vacated!
            assert_eq!(sh.value(2, 1), Value::Empty, "{label}: B3 vacated");
            assert_eq!(sh.value(2, 3), Value::Text("KeepB3".into()), "{label}");
            assert!(!sh.hyperlinks.contains_key(&(1, 1)), "{label}: B2:B3 span link moved");
            assert_eq!(sh.hyperlinks.get(&(1, 3)), Some(&link_b_span), "{label}: B2:B3 span link shifted to D2:D3");

            // Row 3: 2 cols -> C4 empty
            assert_eq!(sh.value(3, 0), Value::Text("x".into()), "{label}");
            assert_eq!(sh.value(3, 1), Value::Text("y".into()), "{label}");
            assert_eq!(sh.value(3, 2), Value::Empty, "{label}");

            // Row 4 filter-hidden: 100% untouched!
            assert_eq!(sh.value(4, 0), Value::Text("h1,h2,h3".into()), "{label}");
            assert_eq!(sh.value(4, 1), Value::Text("HiddenB5".into()), "{label}");
            assert_eq!(sh.notes.get(&CellRef::new(4, 1)), Some(&note_hidden), "{label}");
            assert_eq!(sh.hyperlinks.get(&(4, 1)), Some(&link_hidden), "{label}");
        }

        // 1-step Undo restores every cell, style, dynamic declaration, rich, note, thread, and hyperlink!
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 0), Value::Text("a,b,c".into()));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Text("KeepB1".into()));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Empty);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Text("KeepB2".into()));
        assert_eq!(wb.sheets[0].value(1, 3), Value::Empty);
        assert_eq!(wb.sheets[0].rich, before_wb.sheets[0].rich);
        assert_eq!(wb.sheets[0].notes, before_wb.sheets[0].notes);
        assert_eq!(wb.sheets[0].threads, before_wb.sheets[0].threads);
        assert_eq!(wb.sheets[0].hyperlinks, before_wb.sheets[0].hyperlinks);
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 2));
        assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 4));

        // Redo restores the split + shifted metadata cleanly!
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 3), Value::Text("KeepB1".into()));
        assert_eq!(wb.sheets[0].value(1, 1), Value::Empty);
        assert_eq!(wb.sheets[0].rich.get(&(0, 3)), Some(&rich_b1));
        assert_eq!(wb.sheets[0].notes.get(&CellRef::new(0, 3)).map(|n| n.text.as_str()), Some("note-b1"));
        assert_eq!(wb.sheets[0].threads.get(&CellRef::new(1, 3)).map(|t| t.entries[0].text.as_str()), Some("thread-b2"));
        assert_eq!(wb.sheets[0].hyperlinks.get(&(0, 4)), Some(&link_c1));
        assert_eq!(wb.sheets[0].hyperlinks.get(&(1, 3)), Some(&link_b_span));
    }

    #[test]
    fn remove_duplicates_preserves_filter_hidden_rows_and_permutes_hidden_rows_user() {
        use crate::hyperlinks::Hyperlink;
        use crate::model::CellRef;
        use crate::notes::Note;

        // 1) Active filter (`hidden_rows`) + manual hide (`hidden_rows_user`) + notes/links.
        let mut sh = Sheet::new("FilteredDedup");
        let rows_seed: &[(u32, &str, f64)] = &[
            (0, "Key", 0.0), // Header
            (1, "A", 1.0),   // visible
            (2, "A", 2.0),   // FILTER-HIDDEN: must NOT be deleted or compared!
            (3, "A", 3.0),   // visible duplicate of row 1 -> removed
            (4, "B", 4.0),   // visible, manually hidden in hidden_rows_user -> moves to row 3
            (5, "B", 5.0),   // FILTER-HIDDEN: must NOT be deleted or moved!
            (6, "C", 6.0),   // visible -> moves to row 4
        ];
        for &(r, k, v) in rows_seed {
            sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(v), formula: None });
        }
        sh.hidden_rows.insert(2);
        sh.hidden_rows.insert(5);
        sh.hidden_rows_user.insert(4); // manually hidden row 4 ("B", 4)
        sh.hidden_rows_user.insert(10); // outside region -> stays untouched
        let hidden_note = Note { r: 2, c: 0, text: "keep-filter-hidden".into(), author: "u".into() };
        let b_note = Note { r: 4, c: 0, text: "note-b".into(), author: "u".into() };
        let hidden_link = Hyperlink { target: "https://hidden.example".into(), external: true, ..Default::default() };
        let c_link = Hyperlink { target: "https://c.example".into(), external: true, ..Default::default() };
        sh.notes.insert(CellRef::new(2, 0), hidden_note.clone());
        sh.notes.insert(CellRef::new(4, 0), b_note);
        sh.hyperlinks.insert((2, 0), hidden_link.clone());
        sh.hyperlinks.insert((6, 0), c_link.clone());

        let rect = (0, 0, 6, 1);
        assert_eq!(count_duplicates(&sh, rect, &[0], true), 1, "only visible row 3 is a duplicate");

        let mut via_plan = sh.clone();
        let changes = plan_remove_duplicates(&via_plan, 0, rect, &[0], true);
        assert_eq!(changes.count, 1);
        changes.apply(&mut via_plan);

        let mut via_sample = sh.clone();
        let rep = remove_duplicates_with_sample(&mut via_sample, 0, rect, &[0], true, 10);
        assert_eq!(rep.removed_rows, 1);

        for (label, s) in [("plan", &via_plan), ("sample", &via_sample)] {
            // Visible rows compacted strictly within visible slots [1, 3, 4, 6]:
            assert_eq!((s.value(1, 0), s.value(1, 1)), (Value::Text("A".into()), Value::Number(1.0)), "{label}");
            assert_eq!((s.value(3, 0), s.value(3, 1)), (Value::Text("B".into()), Value::Number(4.0)), "{label}");
            assert_eq!((s.value(4, 0), s.value(4, 1)), (Value::Text("C".into()), Value::Number(6.0)), "{label}");
            assert_eq!((s.value(6, 0), s.value(6, 1)), (Value::Empty, Value::Empty), "{label}: cleared tail");

            // Filter-hidden rows 2 & 5 completely untouched in place!
            assert_eq!((s.value(2, 0), s.value(2, 1)), (Value::Text("A".into()), Value::Number(2.0)), "{label}");
            assert_eq!((s.value(5, 0), s.value(5, 1)), (Value::Text("B".into()), Value::Number(5.0)), "{label}");
            assert!(s.hidden_rows.contains(&2) && s.hidden_rows.contains(&5), "{label}");
            assert_eq!(s.notes.get(&CellRef::new(2, 0)), Some(&hidden_note), "{label}");
            assert_eq!(s.hyperlinks.get(&(2, 0)), Some(&hidden_link), "{label}");

            // Metadata on surviving visible rows moved with them!
            assert_eq!(s.notes.get(&CellRef::new(3, 0)).map(|n| (n.r, n.text.as_str())), Some((3, "note-b")), "{label}");
            assert!(!s.notes.contains_key(&CellRef::new(4, 0)), "{label}");
            assert_eq!(s.hyperlinks.get(&(4, 0)), Some(&c_link), "{label}");
            assert!(!s.hyperlinks.contains_key(&(6, 0)), "{label}");

            // `hidden_rows_user` permuted cleanly: row 4 ("B") moved to row 3; row 4 now visible; row 10 untouched!
            assert!(s.hidden_rows_user.contains(&3), "{label}: B's manual hide followed it to row 3");
            assert!(!s.hidden_rows_user.contains(&4), "{label}: C at row 4 must not inherit B's manual hide");
            assert!(s.hidden_rows_user.contains(&10), "{label}: outside manual hide untouched");
        }

        // 2) Unfiltered dedup where a manually hidden row is itself deleted as duplicate + another survives:
        let mut sh2 = Sheet::new("UnfilteredManualHide");
        for (r, k) in [(0u32, "K"), (1, "A"), (2, "A"), (3, "B"), (4, "C")] {
            sh2.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
        }
        sh2.hidden_rows_user.insert(2); // duplicate row 2 (removed)
        sh2.hidden_rows_user.insert(4); // surviving row 4 ("C") -> moves to row 3
        let mut sh2_plan = sh2.clone();
        plan_remove_duplicates(&sh2_plan, 0, (0, 0, 4, 0), &[0], true).apply(&mut sh2_plan);
        let rep2 = remove_duplicates_with_sample(&mut sh2, 0, (0, 0, 4, 0), &[0], true, 10);
        assert_eq!(rep2.removed_rows, 1);
        for (label, s) in [("unfiltered_plan", &sh2_plan), ("unfiltered_sample", &sh2)] {
            assert_eq!(s.value(1, 0), Value::Text("A".into()), "{label}");
            assert_eq!(s.value(2, 0), Value::Text("B".into()), "{label}");
            assert_eq!(s.value(3, 0), Value::Text("C".into()), "{label}");
            assert_eq!(s.value(4, 0), Value::Empty, "{label}");
            assert!(!s.hidden_rows_user.contains(&2), "{label}: removed dup's hide cleared");
            assert!(s.hidden_rows_user.contains(&3), "{label}: C's hide moved from 4 to 3");
            assert!(!s.hidden_rows_user.contains(&4), "{label}: cleared tail not hidden");
        }
    }

    #[test]
    fn async_reorder_snapshot_checks_in_range_hidden_rows_and_rebases_outside_hidden_rows_user() {
        let mut live = Sheet::new("AsyncDedupRebase");
        for &(r, k, v) in &[
            (2u32, "Key", 0.0),
            (3, "A", 1.0),
            (4, "A", 2.0), // filter-hidden
            (5, "A", 3.0), // visible dup
            (6, "B", 4.0), // manually hidden -> moves to row 5
        ] {
            live.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
            live.set(r, 1, Cell { value: Value::Number(v), formula: None });
        }
        live.hidden_rows.insert(4);
        live.hidden_rows_user.insert(0);  // outside (< r1)
        live.hidden_rows_user.insert(6);  // inside
        live.hidden_rows_user.insert(20); // outside (> r2)

        let rect = (2, 0, 6, 1);
        let source = live.reorder_snapshot();
        assert_eq!(source.hidden_rows, live.hidden_rows, "reorder_snapshot must preserve hidden_rows");
        assert_eq!(source.hidden_rows_user, live.hidden_rows_user, "reorder_snapshot must preserve hidden_rows_user");

        // 1) In-range AutoFilter (`hidden_rows`) change invalidates `same_sort_region`.
        let mut filter_changed = live.clone();
        filter_changed.hidden_rows.insert(5);
        assert!(!filter_changed.same_sort_region(&source, rect));

        // 2) In-range manual hide (`hidden_rows_user`) change invalidates `same_sort_region`.
        let mut manual_changed = live.clone();
        manual_changed.hidden_rows_user.insert(3);
        assert!(!manual_changed.same_sort_region(&source, rect));

        // 3) Outside-range `hidden_rows` and `hidden_rows_user` changes keep `same_sort_region` valid
        //    and `rebase_reorder_changes` + `take_reorder_changes` preserves them!
        let mut prepared = source.clone();
        let rep = remove_duplicates_with_sample(&mut prepared, 0, rect, &[0], true, 16);
        assert_eq!(rep.removed_rows, 1);
        assert!(prepared.hidden_rows_user.contains(&5));
        assert!(!prepared.hidden_rows_user.contains(&6));

        live.hidden_rows.insert(15);      // outside filter change
        live.hidden_rows_user.remove(&0); // outside unhide
        live.hidden_rows_user.insert(1);  // outside new hide (< r1)
        live.hidden_rows_user.insert(25); // outside new hide (> r2)
        assert!(live.same_sort_region(&source, rect));

        live.rebase_reorder_changes(&source, &mut prepared, rect);
        live.take_reorder_changes(&mut prepared);

        assert_eq!(live.value(4, 1), Value::Number(2.0), "filter-hidden row 4 preserved");
        assert_eq!(live.value(5, 0), Value::Text("B".into()));
        assert_eq!(live.value(6, 0), Value::Empty);
        assert!(live.hidden_rows_user.contains(&5), "in-range permuted hide applied");
        assert!(!live.hidden_rows_user.contains(&6), "old in-range hide cleared");
        assert!(!live.hidden_rows_user.contains(&0), "concurrent outside unhide preserved");
        assert!(live.hidden_rows_user.contains(&1), "concurrent outside hide (< r1) preserved");
        assert!(live.hidden_rows_user.contains(&20), "existing outside hide preserved");
        assert!(live.hidden_rows_user.contains(&25), "concurrent outside hide (> r2) preserved");
    }

    #[test]
    fn split_plan_rejects_merges_and_cse_arrays_before_mutation() {
        let opts = SplitOpts::default();

        // 1) Source merge rejected (both in-place and explicit destination)
        let mut sh = Sheet::new("SrcMerge");
        sh.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh.merges.push((0, 0, 1, 0));
        assert!(matches!(
            plan_text_to_columns(&sh, (0, 0, 1, 0), &opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::MergeConflict(_))
        ));
        let dst_opts = SplitOpts { destination: Some((0, 5)), ..opts.clone() };
        assert!(matches!(
            plan_text_to_columns(&sh, (0, 0, 1, 0), &dst_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::MergeConflict(_))
        ));

        // 2) In-place shifted column span intersecting a merge rejected
        let mut sh_shift_merge = Sheet::new("ShiftMerge");
        sh_shift_merge.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh_shift_merge.set(0, 1, Cell { value: Value::Text("right".into()), formula: None });
        sh_shift_merge.merges.push((0, 2, 0, 3)); // C1:D1 intersects expanded_c2=2
        assert!(matches!(
            plan_text_to_columns(&sh_shift_merge, (0, 0, 0, 0), &opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::MergeConflict(_))
        ));

        // 3) Destination output cell intersecting a merge rejected
        let mut sh_dst_merge = Sheet::new("DstMerge");
        sh_dst_merge.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh_dst_merge.merges.push((0, 6, 1, 6)); // G1:G2 hits second output col (0, 6)
        assert!(matches!(
            plan_text_to_columns(&sh_dst_merge, (0, 0, 0, 0), &dst_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::MergeConflict(_))
        ));

        // 4) In-place shift overlapping CSE array rejected
        let mut sh_arr = Sheet::new("ShiftArray");
        sh_arr.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh_arr.set(0, 2, Cell { value: Value::Number(1.0), formula: Some("=1".into()) });
        sh_arr.arrays.push((crate::CellRef::new(0, 2), (0, 2, 0, 3)));
        assert!(matches!(
            plan_text_to_columns(&sh_arr, (0, 0, 0, 0), &opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::ArrayConflict(_))
        ));

        // 5) Destination output overlapping CSE array rejected
        let mut sh_dst_arr = Sheet::new("DstArray");
        sh_dst_arr.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh_dst_arr.arrays.push((crate::CellRef::new(0, 6), (0, 6, 0, 7)));
        assert!(matches!(
            plan_text_to_columns(&sh_dst_arr, (0, 0, 0, 0), &dst_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::ArrayConflict(_))
        ));
    }

    #[test]
    fn split_plan_rejects_out_of_bounds_without_clamping() {
        let base_opts = SplitOpts::default();

        // 1) Row overflow: dest_r + span_r >= MAX_ROWS
        let mut sh_row = Sheet::new("RowOob");
        sh_row.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh_row.set(2, 0, Cell { value: Value::Text("c,d".into()), formula: None });
        let row_opts = SplitOpts {
            destination: Some((crate::sync::MAX_ROWS - 2, 0)),
            ..base_opts.clone()
        };
        assert!(matches!(
            plan_text_to_columns(&sh_row, (0, 0, 2, 0), &row_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::OutOfBounds(_))
        ));

        // 2) Column overflow: dest_c + max_cols > MAX_COLS
        let mut sh_col = Sheet::new("ColOob");
        sh_col.set(0, 0, Cell { value: Value::Text("a,b,c".into()), formula: None });
        let col_opts = SplitOpts {
            destination: Some((0, crate::sync::MAX_COLS - 2)),
            ..base_opts.clone()
        };
        assert!(matches!(
            plan_text_to_columns(&sh_col, (0, 0, 0, 0), &col_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
            Err(SplitPlanError::OutOfBounds(_))
        ));

        // 3) In-place right-shift overflow: occupied rightmost col + shift >= MAX_COLS
        let last_col = crate::sync::MAX_COLS - 1;
        for kind in ["cell", "style", "rich", "note", "thread", "hyperlink"] {
            let mut sh = Sheet::new(kind);
            sh.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
            match kind {
                "cell" => sh.set(0, last_col, Cell { value: Value::Number(1.0), formula: None }),
                "style" => sh.set_style(0, last_col, 3),
                "rich" => {
                    sh.rich.insert(
                        (0, last_col),
                        vec![crate::richtext::RichRun::plain("x")],
                    );
                }
                "note" => {
                    sh.notes.insert(
                        crate::CellRef::new(0, last_col),
                        crate::notes::Note { r: 0, c: last_col, text: "n".into(), author: "a".into() },
                    );
                }
                "thread" => {
                    sh.threads.insert(
                        crate::CellRef::new(0, last_col),
                        crate::notes::ThreadedComment {
                            r: 0,
                            c: last_col,
                            resolved: false,
                            entries: vec![crate::notes::ThreadEntry {
                                id: "1".into(),
                                author: "a".into(),
                                timestamp: "2026-01-01T00:00:00Z".into(),
                                text: "t".into(),
                            }],
                        },
                    );
                }
                "hyperlink" => {
                    sh.hyperlinks.insert(
                        (0, last_col),
                        crate::hyperlinks::Hyperlink {
                            target: "https://example.com".into(),
                            external: true,
                            ..Default::default()
                        },
                    );
                }
                _ => unreachable!(),
            }
            assert!(
                matches!(
                    plan_text_to_columns(&sh, (0, 0, 0, 0), &base_opts, Some(MAX_SPLIT_OUTPUT_CELLS)),
                    Err(SplitPlanError::OutOfBounds(_))
                ),
                "in-place right-shift overflow for {kind} must return OutOfBounds instead of clamping"
            );
        }
    }

    #[test]
    fn multi_sort_order_uses_record_move_bounds_and_validates_before_trimming() {
        // 1) Metadata-only trailing column (col 2 has only notes, no cells) on >200,000-cell selection
        let mut sh = Sheet::new("SortMetaBound");
        sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(1.0), formula: None });
        sh.notes.insert(
            crate::CellRef::new(1, 2),
            crate::notes::Note { r: 1, c: 2, text: "row1-note".into(), author: "u".into() },
        );
        sh.notes.insert(
            crate::CellRef::new(2, 2),
            crate::notes::Note { r: 2, c: 2, text: "row2-note".into(), author: "u".into() },
        );
        let keys = [SortKey {
            col: 0,
            asc: true,
            ignore_case: true,
            mode: SortMode::Default,
        }];
        let changes = plan_sort_multi(&sh, 0, (0, 0, 100_000, 2), &keys, true).unwrap();
        let (rect, horiz, order) = changes.permutation.clone().expect("permutation present");
        assert!(!horiz);
        assert_eq!(rect, (1, 0, 2, 2), "must preserve metadata-only col 2 via record_move_bounds");
        assert_eq!(order, vec![2, 1]);
        assert_eq!(changes.notes.notes.len(), 2, "notes in col 2 must move with sorted rows");

        // 2) Merge located beyond used_bounds() inside the >200,000 selection MUST still be rejected
        sh.merges.push((50, 0, 50, 1));
        let err = plan_sort_multi(&sh, 0, (0, 0, 100_000, 2), &keys, true).unwrap_err();
        assert!(err.contains("合并单元格"), "must catch merge beyond used_bounds before trimming: {err}");

        // 3) CSE array located beyond used_bounds() inside >200,000 selection MUST still be rejected
        sh.merges.clear();
        sh.arrays.push((crate::CellRef::new(60, 0), (60, 0, 61, 1)));
        let err_arr = plan_sort_multi(&sh, 0, (0, 0, 100_000, 2), &keys, true).unwrap_err();
        assert!(err_arr.contains("数组公式"), "must catch array beyond used_bounds before trimming: {err_arr}");
    }
}
