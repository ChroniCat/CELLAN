//! Bounded syntax-only caches. Syntax never captures a workbook, evaluation state or a date system.
use super::fxhash::{FxHashMap, fx_hash_one};
use super::{ErrKind, FValue, Node, RefExpr, bin_scalar, parse, parse_a1, parse_normalized};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, LazyLock, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

type Parsed = Result<Arc<Node>, ErrKind>;
const MAX_SOURCE: usize = 2048;
const SHARDS: usize = 128;
const PER_SHARD: usize = 2048;
/// 256 buckets × 2-way associative = 512 TLS relative template slots (O(1) lookup, zero Vec shifts,
/// low conflict rate even on wide 60–80 formula-column sheets).
const TLS_BUCKETS: usize = 256;
/// 512-slot hash-only second-chance filter so one-shot unique-literal formulas
/// (e.g. `VLOOKUP(unique_key, ...)`) never pollute `RECENT` or churn heap allocations.
const TLS_SEEN_SLOTS: usize = 512;
const TLS_PTR_SLOTS: usize = 256;

struct ExactPayload {
    node: Arc<Node>,
    scalar: bool,
    cross_scalar: bool,
    ref_summary: TemplateRefSummary,
}

#[derive(Clone)]
enum ExactEntry {
    Ok(Arc<ExactPayload>),
    Tpl(Arc<Template>),
    Err(ErrKind),
}

impl ExactEntry {
    fn from_parsed(parsed: Parsed) -> Self {
        match parsed {
            Ok(node) => {
                let scalar = projectable(&node, false);
                let cross_scalar = projectable(&node, true);
                let ref_summary = summarize_template_refs(&node);
                Self::Ok(Arc::new(ExactPayload {
                    node,
                    scalar,
                    cross_scalar,
                    ref_summary,
                }))
            }
            Err(e) => Self::Err(e),
        }
    }

    #[inline]
    fn parsed(&self) -> Parsed {
        match self {
            Self::Ok(p) => Ok(p.node.clone()),
            Self::Tpl(t) => Ok(t.node.clone()),
            Self::Err(e) => Err(*e),
        }
    }
}

#[derive(Default)]
struct Cache {
    exact: FxHashMap<Arc<str>, ExactEntry>,
    relative: FxHashMap<Box<[u8]>, Arc<Template>>,
    evict_clock: u64,
}

#[repr(align(128))]
struct AlignedShard(RwLock<Cache>);

static CACHE_INITIALIZED: AtomicBool = AtomicBool::new(false);

static CACHE: LazyLock<[AlignedShard; SHARDS]> = LazyLock::new(|| {
    CACHE_INITIALIZED.store(true, Ordering::Release);
    std::array::from_fn(|_| AlignedShard(RwLock::new(Cache::default())))
});

#[inline]
fn shard_by_hash(hash: u64) -> &'static RwLock<Cache> {
    &CACHE[((hash >> 32) as usize) & (SHARDS - 1)].0
}

#[inline]
fn shard<T: std::hash::Hash + ?Sized>(key: &T) -> &'static RwLock<Cache> {
    shard_by_hash(fx_hash_one(key))
}

/// Bounded partial eviction for `Cache::relative`: prefers evicting cold entries
/// (`Arc::strong_count == 1`, not pinned in any worker thread's TLS `RECENT`) so a
/// stream of unique-literal formulas never wipes hot templates out of the shard.
fn evict_relative_if_full(cache: &mut Cache) {
    if cache.relative.len() < PER_SHARD {
        return;
    }
    let target = PER_SHARD / 2;
    let mut to_drop = cache.relative.len().saturating_sub(target);
    let phase = (cache.evict_clock & 1) as usize;
    cache.evict_clock = cache.evict_clock.wrapping_add(1);
    let mut seen = 0usize;
    cache.relative.retain(|_, tpl| {
        if to_drop == 0 {
            return true;
        }
        if Arc::strong_count(tpl) == 1 {
            seen += 1;
            if (seen & 1) == phase {
                to_drop -= 1;
                return false;
            }
        }
        true
    });
    if cache.relative.len() > target {
        to_drop = cache.relative.len() - target;
        let mut seen2 = 0usize;
        cache.relative.retain(|_, tpl| {
            if to_drop > 0 && Arc::strong_count(tpl) <= 2 {
                seen2 += 1;
                if (seen2 & 1) == phase {
                    to_drop -= 1;
                    return false;
                }
            }
            true
        });
    }
    if cache.relative.len() > target {
        to_drop = cache.relative.len() - target;
        cache.relative.retain(|_, tpl| {
            if to_drop > 0 && Arc::strong_count(tpl) <= 2 {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }
    if cache.relative.len() >= PER_SHARD {
        to_drop = cache.relative.len() - target;
        cache.relative.retain(|_, _| {
            if to_drop > 0 {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// Bounded partial eviction for `Cache::exact`.
fn evict_exact_if_full(cache: &mut Cache) {
    if cache.exact.len() < PER_SHARD {
        return;
    }
    let target = PER_SHARD / 2;
    let mut to_drop = cache.exact.len().saturating_sub(target);
    let phase = (cache.evict_clock & 1) as usize;
    cache.evict_clock = cache.evict_clock.wrapping_add(1);
    let mut seen = 0usize;
    cache.exact.retain(|_, entry| {
        if to_drop == 0 {
            return true;
        }
        let cold = match entry {
            ExactEntry::Ok(p) => Arc::strong_count(p) == 1,
            ExactEntry::Tpl(t) => Arc::strong_count(t) <= 2,
            ExactEntry::Err(_) => true,
        };
        if cold {
            seen += 1;
            if (seen & 1) == phase {
                to_drop -= 1;
                return false;
            }
        }
        true
    });
    if cache.exact.len() > target {
        to_drop = cache.exact.len() - target;
        cache.exact.retain(|_, entry| {
            let cold = match entry {
                ExactEntry::Ok(p) => Arc::strong_count(p) == 1,
                ExactEntry::Tpl(t) => Arc::strong_count(t) <= 2,
                ExactEntry::Err(_) => true,
            };
            if to_drop > 0 && cold {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }
    if cache.exact.len() >= PER_SHARD {
        to_drop = cache.exact.len() - target;
        cache.exact.retain(|_, _| {
            if to_drop > 0 {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// Clear all entries in a single global shard and release backing map capacity.
fn clear_cache_shard(cache: &mut Cache) {
    cache.exact.clear();
    cache.exact.shrink_to_fit();
    cache.relative.clear();
    cache.relative.shrink_to_fit();
}

/// Trim unreferenced (`strong_count == 1`) entries in a shard above a small hot floor.
fn trim_cache_shard_cold(cache: &mut Cache, exact_keep: usize, relative_keep: usize) {
    if cache.exact.len() > exact_keep {
        let mut to_drop = cache.exact.len() - exact_keep;
        cache.exact.retain(|_, entry| {
            if to_drop == 0 {
                return true;
            }
            let cold = match entry {
                ExactEntry::Ok(p) => Arc::strong_count(p) == 1,
                ExactEntry::Tpl(t) => Arc::strong_count(t) <= 2,
                ExactEntry::Err(_) => true,
            };
            if cold {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
        if cache.exact.capacity() > cache.exact.len().saturating_mul(4).max(exact_keep * 2) {
            cache.exact.shrink_to(cache.exact.len().max(exact_keep));
        }
    }
    if cache.relative.len() > relative_keep {
        let mut to_drop = cache.relative.len() - relative_keep;
        cache.relative.retain(|_, tpl| {
            if to_drop > 0 && Arc::strong_count(tpl) == 1 {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
        if cache.relative.capacity() > cache.relative.len().saturating_mul(4).max(relative_keep * 2)
        {
            cache.relative.shrink_to(cache.relative.len().max(relative_keep));
        }
    }
}

/// Clear all thread-local formula compilation caches on the calling thread, releasing
/// cached `Arc<Template>` / `Arc<ExactPayload>` / `Weak<str>` handles and `SHIFTED` ASTs.
pub(crate) fn clear_tls() {
    let _ = RECENT.try_with(|cell| {
        if let Ok(mut recent) = cell.try_borrow_mut() {
            for bucket in recent.buckets.iter_mut() {
                for way in &mut bucket.ways {
                    way.hash = 0;
                    way.key = Vec::new();
                    way.tpl = None;
                }
            }
            recent.seen_hashes.fill(0);
            recent.scratch.clear();
            recent.scratch.shrink_to(256);
        }
    });
    let _ = PTR_CACHE.try_with(|cell| {
        if let Ok(mut cache) = cell.try_borrow_mut() {
            for slot in cache.slots.iter_mut() {
                *slot = None;
            }
        }
    });
    let _ = SHARED_TPL_CACHE.try_with(|cell| {
        if let Ok(mut cache) = cell.try_borrow_mut() {
            for slot in cache.slots.iter_mut() {
                *slot = None;
            }
        }
    });
    let _ = SHARED_RENDER_BUF.try_with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            buf.shrink_to(128);
        }
    });
    let _ = EVAL_HANDOFF.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None;
        }
    });
    let _ = SHIFTED.try_with(|cell| {
        if let Ok(mut slots) = cell.try_borrow_mut() {
            slots.clear();
            slots.shrink_to_fit();
        }
    });
}

/// Drop all entries from the global 128-shard compiled cache and release backing capacity.
/// Intended for all-workbooks-closed or explicit idle cleanup.
pub(crate) fn clear_global_cache() {
    if !CACHE_INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    for shard in CACHE.iter() {
        if let Ok(mut cache) = shard.0.write() {
            clear_cache_shard(&mut cache);
        }
    }
}

/// Trim cold unreferenced entries from bloated global shards during heap collection
/// (e.g. after workbook close or large store disposal) without evicting actively-pinned templates.
pub(crate) fn trim_global_cache_cold() {
    if !CACHE_INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    const EXACT_KEEP: usize = 32;
    const RELATIVE_KEEP: usize = 64;
    for shard in CACHE.iter() {
        if let Ok(mut cache) = shard.0.write() {
            trim_cache_shard_cold(&mut cache, EXACT_KEEP, RELATIVE_KEEP);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TemplateSpan {
    pub sheet: Option<Arc<str>>,
    pub r1: i64,
    pub c1: i64,
    pub r2: i64,
    pub c2: i64,
    pub r1_abs: bool,
    pub c1_abs: bool,
    pub r2_abs: bool,
    pub c2_abs: bool,
}

impl TemplateSpan {
    #[inline]
    pub fn resolve(&self, dr: i64, dc: i64) -> (i64, i64, i64, i64) {
        let ar = if self.r1_abs { self.r1 } else { self.r1 + dr };
        let ac = if self.c1_abs { self.c1 } else { self.c1 + dc };
        let br = if self.r2_abs { self.r2 } else { self.r2 + dr };
        let bc = if self.c2_abs { self.c2 } else { self.c2 + dc };
        (
            ar.min(br).max(0),
            ac.min(bc).max(0),
            ar.max(br).max(0),
            ac.max(bc).max(0),
        )
    }
}

pub(crate) const TEMPLATE_FLAG_VOLATILE: u8 = 1 << 0;
pub(crate) const TEMPLATE_FLAG_NONDET_VOLATILE: u8 = 1 << 1;
pub(crate) const TEMPLATE_FLAG_HAS_TODAY: u8 = 1 << 2;
pub(crate) const TEMPLATE_FLAG_HAS_OTHER_VOLATILE: u8 = 1 << 3;
pub(crate) const TEMPLATE_FLAG_VISIBILITY: u8 = 1 << 4;
pub(crate) const TEMPLATE_FLAG_READS_ENV: u8 = 1 << 5;
pub(crate) const TEMPLATE_FLAG_STRUCTURAL_SENSITIVE: u8 = 1 << 6;
pub(crate) const TEMPLATE_FLAG_READS_STYLE: u8 = 1 << 7;

pub(super) fn reads_cell_style(id: super::FuncId, first: Option<&Node>) -> bool {
    id == super::FuncId::Cell
        && match first {
            Some(Node::Text(kind)) => {
                kind.eq_ignore_ascii_case("format") || kind.eq_ignore_ascii_case("protect")
            }
            Some(_) => true,
            None => false,
        }
}

#[derive(Clone, Debug)]
pub(crate) enum TemplateRefSummary {
    Simple {
        flags: u8,
        spans: Arc<[TemplateSpan]>,
    },
    Complex,
}

/// The part of a `VLOOKUP`/`HLOOKUP` table a literal column/row index actually reads.
///
/// `VLOOKUP(key, Sheet2!A:Z, 3, FALSE)` only observes the first column (`A`, matched against
/// `key`) and the result column (`C`); edits anywhere else in `B`, `D:Z` cannot change its
/// value. Dependency tracking registers just those columns so unrelated edits in a wide table
/// no longer dirty every lookup, and a lookup placed inside its own table (`=VLOOKUP(B2,B:Z,5,0)`
/// in column `D`) is no longer mistaken for a self-reference that disables parallel scheduling.
///
/// Narrowing only applies to a static same-sheet rectangle whose width (height) is fixed under
/// fill (both edges share the same absolute flag) and a literal integer index inside it; any
/// other shape keeps the conservative whole-table dependency.
pub(crate) struct LookupNarrowing<'a> {
    pub a: &'a RefExpr,
    pub b: &'a RefExpr,
    /// Distance of the result column (row) from the first one, i.e. `index - 1`.
    pub offset: i64,
    /// `true` for `VLOOKUP` (narrow columns), `false` for `HLOOKUP` (narrow rows).
    pub vertical: bool,
    /// `true` if `args[2]` folded a position/layout function (`COLUMN`/`COLUMNS`/`ROW`/`ROWS`),
    /// so callers must mark the formula structurally sensitive while skipping value deps on `args[2]`.
    pub uses_pos_fn: bool,
}

/// Evaluate a static integer `VLOOKUP`/`HLOOKUP` index expression.
///
/// Returns `(index_value, uses_position_fn)`.
/// When `cell_shift` is `None`, only shift-invariant expressions are folded (safe for
/// template-wide `TemplateRefSummary::Simple` caching across arbitrary fill offsets).
/// When `cell_shift` is `Some((cur_row, cur_col, dr, dc))`, cell-position functions such as
/// `COLUMN()`, `COLUMN(B1)`, `COLUMNS($A$1:B1)`, `ROW()`, `ROW(A2)`, `ROWS($A$1:A2)` and
/// `+/-` integer arithmetic are also folded for that exact cell.
fn eval_static_lookup_index(
    node: &Node,
    cell_shift: Option<(u32, u32, i64, i64)>,
) -> Option<(i64, bool)> {
    // Runtime arithmetic is binary64. Once a single operand or intermediate can
    // lose units, narrowing dependencies by the integer result is unsound.
    let (value, position) = fold_exact_lookup_index(node, cell_shift)?;
    (value.unsigned_abs() < (1u64 << 53)).then_some((value, position))
}

fn fold_exact_lookup_index(
    node: &Node,
    cell_shift: Option<(u32, u32, i64, i64)>,
) -> Option<(i64, bool)> {
    match node {
        Node::Number(n) => (n.is_finite()
            && n.fract() == 0.0
            && *n >= (i64::MIN as f64)
            && *n <= (i64::MAX as f64))
            .then_some((*n as i64, false)),
        Node::Unary(true, inner) => {
            let (v, p) = eval_static_lookup_index(inner, cell_shift)?;
            Some((v.checked_neg()?, p))
        }
        Node::Unary(false, inner) => eval_static_lookup_index(inner, cell_shift),
        Node::Binary(op, l, r) => {
            let (lv, lp) = eval_static_lookup_index(l, cell_shift)?;
            let (rv, rp) = eval_static_lookup_index(r, cell_shift)?;
            let val = match op {
                super::BinOp::Add | super::BinOp::FinalAdd => lv.checked_add(rv)?,
                super::BinOp::Sub | super::BinOp::FinalSub => lv.checked_sub(rv)?,
                _ => return None,
            };
            Some((val, lp || rp))
        }
        Node::Func(f, items)
            if f.id() == super::FuncId::InternalBinChain
                && items.len() >= 3
                && items.len() % 2 == 1 =>
        {
            let (mut acc, mut uses_pos) = eval_static_lookup_index(&items[0], cell_shift)?;
            let mut i = 1usize;
            while i + 1 < items.len() {
                let (rv, rp) = eval_static_lookup_index(&items[i + 1], cell_shift)?;
                acc = match super::binop_from_node(&items[i]) {
                    Some(super::BinOp::Add | super::BinOp::FinalAdd) => acc.checked_add(rv)?,
                    Some(super::BinOp::Sub | super::BinOp::FinalSub) => acc.checked_sub(rv)?,
                    _ => return None,
                };
                if acc.unsigned_abs() >= (1u64 << 53) {
                    return None;
                }
                uses_pos |= rp;
                i += 2;
            }
            Some((acc, uses_pos))
        }
        Node::Func(f, items) => match f.id() {
            super::FuncId::Column => match items.as_slice() {
                [] => cell_shift.map(|(_, cur_col, _, _)| (i64::from(cur_col) + 1, true)),
                [Node::Ref(r)] if r.book.is_none() && r.sheet.is_none() && r.sheet2.is_none() => {
                    if r.col_abs {
                        (r.col >= 0).then_some((r.col + 1, true))
                    } else {
                        let (_, _, _, dc) = cell_shift?;
                        let c = r.col + dc;
                        (c >= 0).then_some((c + 1, true))
                    }
                }
                _ => None,
            },
            super::FuncId::Row => match items.as_slice() {
                [] => cell_shift.map(|(cur_row, _, _, _)| (i64::from(cur_row) + 1, true)),
                [Node::Ref(r)] if r.book.is_none() && r.sheet.is_none() && r.sheet2.is_none() => {
                    if r.row_abs {
                        (r.row >= 0).then_some((r.row + 1, true))
                    } else {
                        let (_, _, dr, _) = cell_shift?;
                        let rr = r.row + dr;
                        (rr >= 0).then_some((rr + 1, true))
                    }
                }
                _ => None,
            },
            super::FuncId::Columns => match items.as_slice() {
                [Node::Ref(r)] if r.book.is_none() && r.sheet.is_none() && r.sheet2.is_none() => {
                    Some((1, true))
                }
                [Node::Range(a, b)]
                    if a.book.is_none()
                        && b.book.is_none()
                        && a.sheet.is_none()
                        && b.sheet.is_none()
                        && a.sheet2.is_none()
                        && b.sheet2.is_none() =>
                {
                    if a.col_abs == b.col_abs {
                        (a.col >= 0 && b.col >= 0).then(|| ((b.col - a.col).abs() + 1, true))
                    } else {
                        let (_, _, _, dc) = cell_shift?;
                        let ca = if a.col_abs { a.col } else { a.col + dc };
                        let cb = if b.col_abs { b.col } else { b.col + dc };
                        (ca >= 0 && cb >= 0).then(|| ((cb - ca).abs() + 1, true))
                    }
                }
                _ => None,
            },
            super::FuncId::Rows => match items.as_slice() {
                [Node::Ref(r)] if r.book.is_none() && r.sheet.is_none() && r.sheet2.is_none() => {
                    Some((1, true))
                }
                [Node::Range(a, b)]
                    if a.book.is_none()
                        && b.book.is_none()
                        && a.sheet.is_none()
                        && b.sheet.is_none()
                        && a.sheet2.is_none()
                        && b.sheet2.is_none() =>
                {
                    if a.row_abs == b.row_abs {
                        (a.row >= 0 && b.row >= 0).then(|| ((b.row - a.row).abs() + 1, true))
                    } else {
                        let (_, _, dr, _) = cell_shift?;
                        let ra = if a.row_abs { a.row } else { a.row + dr };
                        let rb = if b.row_abs { b.row } else { b.row + dr };
                        (ra >= 0 && rb >= 0).then(|| ((rb - ra).abs() + 1, true))
                    }
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// Returns `true` when `VLOOKUP`/`HLOOKUP` has a static table and a shift-dependent
/// `COLUMN`/`COLUMNS`/`ROW`/`ROWS` index expression that can be narrowed cell-specifically
/// in `deps::Walker` instead of keeping a conservative whole-table `TemplateRefSummary::Simple`.
fn has_cell_specific_lookup_narrowing(id: super::FuncId, args: &[Node]) -> bool {
    if !matches!(id, super::FuncId::VLookup | super::FuncId::HLookup) || !(3..=4).contains(&args.len()) {
        return false;
    }
    let Node::Range(a, b) = &args[1] else {
        return false;
    };
    if a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some() {
        return false;
    }
    if let (Some(sa), Some(sb)) = (a.sheet.as_deref(), b.sheet.as_deref())
        && !sa.eq_ignore_ascii_case(sb)
    {
        return false;
    }
    // Only route to `Walker` when the index genuinely depends on cell position (failed
    // shift-invariant folding `None`, yet folds when given a concrete cell shift).
    eval_static_lookup_index(&args[2], None).is_none()
        && eval_static_lookup_index(&args[2], Some((0, 0, 0, 0))).is_some()
}

pub(crate) fn lookup_narrowing(id: super::FuncId, args: &[Node]) -> Option<LookupNarrowing<'_>> {
    let vertical = match id {
        super::FuncId::VLookup => true,
        super::FuncId::HLookup => false,
        _ => return None,
    };
    if !(3..=4).contains(&args.len()) {
        return None;
    }
    let Node::Range(a, b) = &args[1] else {
        return None;
    };
    if a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some() {
        return None;
    }
    if let (Some(sa), Some(sb)) = (a.sheet.as_deref(), b.sheet.as_deref())
        && !sa.eq_ignore_ascii_case(sb)
    {
        return None;
    }
    let (index, uses_pos_fn) = eval_static_lookup_index(&args[2], None)?;
    if index < 1 {
        return None;
    }
    let (first, last, first_abs, last_abs) = if vertical {
        (a.col, b.col, a.col_abs, b.col_abs)
    } else {
        (a.row, b.row, a.row_abs, b.row_abs)
    };
    if first_abs != last_abs || first > last || first < 0 {
        return None;
    }
    let extent = last - first + 1;
    if index > extent {
        return None;
    }
    Some(LookupNarrowing {
        a,
        b,
        offset: index - 1,
        vertical,
        uses_pos_fn,
    })
}

pub(crate) fn lookup_narrowing_at(
    id: super::FuncId,
    args: &[Node],
    cur_row: u32,
    cur_col: u32,
    dr: i64,
    dc: i64,
) -> Option<LookupNarrowing<'_>> {
    let vertical = match id {
        super::FuncId::VLookup => true,
        super::FuncId::HLookup => false,
        _ => return None,
    };
    if !(3..=4).contains(&args.len()) {
        return None;
    }
    let Node::Range(a, b) = &args[1] else {
        return None;
    };
    if a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some() {
        return None;
    }
    if let (Some(sa), Some(sb)) = (a.sheet.as_deref(), b.sheet.as_deref())
        && !sa.eq_ignore_ascii_case(sb)
    {
        return None;
    }
    let (index, uses_pos_fn) = eval_static_lookup_index(&args[2], Some((cur_row, cur_col, dr, dc)))?;
    if index < 1 {
        return None;
    }
    let (first, last) = if vertical {
        (
            if a.col_abs { a.col } else { a.col + dc },
            if b.col_abs { b.col } else { b.col + dc },
        )
    } else {
        (
            if a.row_abs { a.row } else { a.row + dr },
            if b.row_abs { b.row } else { b.row + dr },
        )
    };
    if first < 0 || first > last {
        return None;
    }
    let extent = last - first + 1;
    if index > extent {
        return None;
    }
    Some(LookupNarrowing {
        a,
        b,
        offset: index - 1,
        vertical,
        uses_pos_fn,
    })
}

impl LookupNarrowing<'_> {
    /// Template spans for the key line and (when distinct) the result line.
    fn spans(&self) -> impl Iterator<Item = TemplateSpan> + '_ {
        let (a, b) = (self.a, self.b);
        let sheet: Option<Arc<str>> = a.sheet.as_deref().or(b.sheet.as_deref()).map(Arc::from);
        let offsets = if self.offset == 0 { 0..1 } else { 0..2 };
        offsets.map(move |i| {
            let shift = if i == 0 { 0 } else { self.offset };
            if self.vertical {
                TemplateSpan {
                    sheet: sheet.clone(),
                    r1: a.row,
                    c1: a.col + shift,
                    r2: b.row,
                    c2: a.col + shift,
                    r1_abs: a.row_abs,
                    c1_abs: a.col_abs,
                    r2_abs: b.row_abs,
                    c2_abs: a.col_abs,
                }
            } else {
                TemplateSpan {
                    sheet: sheet.clone(),
                    r1: a.row + shift,
                    c1: a.col,
                    r2: a.row + shift,
                    c2: b.col,
                    r1_abs: a.row_abs,
                    c1_abs: a.col_abs,
                    r2_abs: a.row_abs,
                    c2_abs: b.col_abs,
                }
            }
        })
    }
}

pub(crate) fn summarize_template_refs(node: &Node) -> TemplateRefSummary {
    const MAX_SPANS: usize = 12;
    struct Acc {
        flags: u8,
        complex: bool,
        spans: Vec<TemplateSpan>,
    }
    fn walk(node: &Node, acc: &mut Acc) {
        if acc.complex {
            return;
        }
        match node {
            Node::Ref(r) => {
                if r.book.is_some() || r.sheet2.is_some() || acc.spans.len() >= MAX_SPANS {
                    acc.complex = true;
                    return;
                }
                acc.spans.push(TemplateSpan {
                    sheet: r.sheet.as_deref().map(Arc::from),
                    r1: r.row,
                    c1: r.col,
                    r2: r.row,
                    c2: r.col,
                    r1_abs: r.row_abs,
                    c1_abs: r.col_abs,
                    r2_abs: r.row_abs,
                    c2_abs: r.col_abs,
                });
            }
            Node::Range(a, b) => {
                if a.book.is_some()
                    || b.book.is_some()
                    || a.sheet2.is_some()
                    || b.sheet2.is_some()
                    || acc.spans.len() >= MAX_SPANS
                {
                    acc.complex = true;
                    return;
                }
                if let (Some(sa), Some(sb)) = (a.sheet.as_deref(), b.sheet.as_deref())
                    && !sa.eq_ignore_ascii_case(sb)
                {
                    acc.complex = true;
                    return;
                }
                acc.spans.push(TemplateSpan {
                    sheet: a.sheet.as_deref().or(b.sheet.as_deref()).map(Arc::from),
                    r1: a.row,
                    c1: a.col,
                    r2: b.row,
                    c2: b.col,
                    r1_abs: a.row_abs,
                    c1_abs: a.col_abs,
                    r2_abs: b.row_abs,
                    c2_abs: b.col_abs,
                });
            }
            Node::Spill(_)
            | Node::Name(_)
            | Node::ScopedName { .. }
            | Node::DynRange(..)
            | Node::Intersect(..)
            | Node::Union(_) => {
                acc.complex = true;
            }
            Node::Func(name, args) => {
                let id = name.id();
                if (!id.is_known_builtin() && id != super::FuncId::InternalBinChain)
                    || matches!(
                        id,
                        super::FuncId::Let
                            | super::FuncId::Lambda
                            | super::FuncId::InternalCall
                            | super::FuncId::ByRow
                            | super::FuncId::ByCol
                            | super::FuncId::Map
                            | super::FuncId::Reduce
                            | super::FuncId::Scan
                            | super::FuncId::MakeArray
                    )
                    || id.is_volatile_ref()
                    || matches!(name.as_str(), "GROUPBY" | "PIVOTBY")
                    || (matches!(id, super::FuncId::SumIf | super::FuncId::AverageIf)
                        && args.len() >= 3)
                {
                    acc.complex = true;
                    return;
                }
                if reads_cell_style(id, args.first()) {
                    acc.flags |= TEMPLATE_FLAG_READS_STYLE;
                }
                let reads_env = match (id, args.first(), args.get(1)) {
                    (super::FuncId::Info, ..) => true,
                    (super::FuncId::Cell, Some(Node::Text(kind)), Some(reference))
                        if !matches!(reference, Node::Empty) =>
                    {
                        kind.eq_ignore_ascii_case("filename")
                    }
                    (super::FuncId::Cell, ..) => true,
                    _ => false,
                };
                if reads_env {
                    acc.flags |= TEMPLATE_FLAG_READS_ENV;
                }
                if id.is_position_or_layout() {
                    acc.flags |= TEMPLATE_FLAG_STRUCTURAL_SENSITIVE;
                }
                if id.is_visibility() {
                    acc.flags |= TEMPLATE_FLAG_VISIBILITY;
                }
                if id.is_volatile() {
                    acc.flags |= TEMPLATE_FLAG_VOLATILE;
                    if id.is_nondeterministic_volatile() {
                        acc.flags |= TEMPLATE_FLAG_NONDET_VOLATILE;
                    }
                    if id == super::FuncId::Today {
                        acc.flags |= TEMPLATE_FLAG_HAS_TODAY;
                    } else {
                        acc.flags |= TEMPLATE_FLAG_HAS_OTHER_VOLATILE;
                    }
                }
                if let Some(narrow) = lookup_narrowing(id, args) {
                    if narrow.uses_pos_fn {
                        acc.flags |= TEMPLATE_FLAG_STRUCTURAL_SENSITIVE;
                    }
                    for (i, a) in args.iter().enumerate() {
                        if i == 1 || i == 2 {
                            continue;
                        }
                        walk(a, acc);
                        if acc.complex {
                            return;
                        }
                    }
                    for span in narrow.spans() {
                        if acc.spans.len() >= MAX_SPANS {
                            acc.complex = true;
                            return;
                        }
                        acc.spans.push(span);
                    }
                    return;
                }
                if has_cell_specific_lookup_narrowing(id, args) {
                    acc.complex = true;
                    return;
                }
                for a in args {
                    walk(a, acc);
                    if acc.complex {
                        return;
                    }
                }
            }
            Node::Implicit(x) => {
                acc.flags |= TEMPLATE_FLAG_STRUCTURAL_SENSITIVE;
                walk(x, acc);
            }
            Node::Unary(_, x) | Node::Percent(x) => walk(x, acc),
            Node::Binary(_, l, r) => {
                walk(l, acc);
                if !acc.complex {
                    walk(r, acc);
                }
            }
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(..) => {}
        }
    }

    let mut acc = Acc {
        flags: 0,
        complex: false,
        spans: Vec::new(),
    };
    walk(node, &mut acc);
    if acc.complex {
        TemplateRefSummary::Complex
    } else {
        TemplateRefSummary::Simple {
            flags: acc.flags,
            spans: Arc::from(acc.spans),
        }
    }
}

pub(super) struct Template {
    node: Arc<Node>,
    row: u32,
    col: u32,
    scalar: bool,
    cross_sheet_scalar: bool,
    ref_summary: TemplateRefSummary,
    min_rel_row: i64,
    max_rel_row: i64,
    min_rel_col: i64,
    max_rel_col: i64,
}

impl Template {
    fn from_node(node: Arc<Node>, row: u32, col: u32) -> Self {
        let mut bounds = RelBounds::default();
        collect_rel_bounds(&node, &mut bounds);
        let ref_summary = summarize_template_refs(&node);
        Self {
            scalar: projectable(&node, false),
            cross_sheet_scalar: projectable(&node, true),
            ref_summary,
            node,
            row,
            col,
            min_rel_row: bounds.min_row,
            max_rel_row: bounds.max_row,
            min_rel_col: bounds.min_col,
            max_rel_col: bounds.max_col,
        }
    }

    #[inline]
    fn offset_valid(&self, dr: i64, dc: i64) -> bool {
        (self.min_rel_row == i64::MAX
            || (self.min_rel_row + dr >= 0 && self.max_rel_row + dr < 1_048_576))
            && (self.min_rel_col == i64::MAX
                || (self.min_rel_col + dc >= 0 && self.max_rel_col + dc < 16_384))
    }
}

struct RelBounds {
    min_row: i64,
    max_row: i64,
    min_col: i64,
    max_col: i64,
}

impl Default for RelBounds {
    fn default() -> Self {
        Self {
            min_row: i64::MAX,
            max_row: i64::MIN,
            min_col: i64::MAX,
            max_col: i64::MIN,
        }
    }
}

fn collect_rel_bounds(node: &Node, b: &mut RelBounds) {
    let mut visit_ref = |r: &RefExpr| {
        if !r.row_abs {
            b.min_row = b.min_row.min(r.row);
            b.max_row = b.max_row.max(r.row);
        }
        if !r.col_abs {
            b.min_col = b.min_col.min(r.col);
            b.max_col = b.max_col.max(r.col);
        }
    };
    match node {
        Node::Ref(r) | Node::Spill(r) => visit_ref(r),
        Node::Range(x, y) => {
            visit_ref(x);
            visit_ref(y);
        }
        Node::Func(_, args) => {
            for a in args {
                collect_rel_bounds(a, b);
            }
        }
        Node::Implicit(n) | Node::Percent(n) | Node::Unary(_, n) => collect_rel_bounds(n, b),
        Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
            collect_rel_bounds(l, b);
            collect_rel_bounds(r, b);
        }
        Node::Union(items) => {
            for a in items {
                collect_rel_bounds(a, b);
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct TlsEntry {
    hash: u64,
    key: Vec<u8>,
    tpl: Option<Rc<Arc<Template>>>,
}

#[derive(Default)]
struct TlsBucket {
    ways: [TlsEntry; 2],
}

struct RecentTemplates {
    buckets: Box<[TlsBucket]>,
    seen_hashes: Box<[u64; TLS_SEEN_SLOTS]>,
    scratch: Vec<u8>,
}

impl Default for RecentTemplates {
    fn default() -> Self {
        Self {
            buckets: (0..TLS_BUCKETS).map(|_| TlsBucket::default()).collect(),
            seen_hashes: Box::new([0u64; TLS_SEEN_SLOTS]),
            scratch: Vec::with_capacity(256),
        }
    }
}

impl RecentTemplates {
    #[inline]
    fn bucket_idx(hash: u64) -> usize {
        ((hash >> 16) as usize) & (TLS_BUCKETS - 1)
    }

    #[inline]
    fn seen_idx(hash: u64) -> usize {
        ((hash >> 44) as usize) & (TLS_SEEN_SLOTS - 1)
    }

    #[inline]
    fn lookup_scratch(&mut self, hash: u64) -> Option<Rc<Arc<Template>>> {
        let key = self.scratch.as_slice();
        let b = &mut self.buckets[Self::bucket_idx(hash)];
        if b.ways[0].hash == hash
            && let Some(t0) = &b.ways[0].tpl
            && b.ways[0].key.as_slice() == key
        {
            return Some(Rc::clone(t0));
        }
        if b.ways[1].hash == hash
            && let Some(t1) = &b.ways[1].tpl
            && b.ways[1].key.as_slice() == key
        {
            let tpl = Rc::clone(t1);
            b.ways.swap(0, 1);
            return Some(tpl);
        }
        None
    }

    /// Second-chance scan-resistant admission: a formula template enters TLS `RECENT`
    /// only on its second sight of `hash`, and enters `ways[1]` (or `ways[0]` if empty)
    /// while reusing `Vec<u8>` capacity in place. One-shot unique-literal formulas never
    /// allocate `Rc`/`Box` or evict hot templates from `ways[0]`.
    #[inline]
    fn maybe_admit_scratch(
        &mut self,
        hash: u64,
        tpl: Arc<Template>,
    ) -> Result<Rc<Arc<Template>>, Arc<Template>> {
        let tag = hash | 1;
        let seen = &mut self.seen_hashes[Self::seen_idx(hash)];
        if *seen != tag {
            *seen = tag;
            return Err(tpl);
        }
        let b = &mut self.buckets[Self::bucket_idx(hash)];
        let dst = if b.ways[0].tpl.is_none() {
            &mut b.ways[0]
        } else {
            &mut b.ways[1]
        };
        dst.hash = hash;
        dst.key.clear();
        dst.key.extend_from_slice(&self.scratch);
        let rc = Rc::new(tpl);
        dst.tpl = Some(Rc::clone(&rc));
        Ok(rc)
    }

    #[inline]
    fn note_seen(&mut self, hash: u64) {
        self.seen_hashes[Self::seen_idx(hash)] = hash | 1;
    }
}

/// Thread-local compiled handle: `ExactLocal` / `ShiftedLocal` wrap `Arc<...>` in a
/// thread-local `Rc` so cloning and dropping across callbacks executes zero atomic
/// instructions and eliminates cross-core MESI refcount bouncing.
enum LocalCompiled {
    ExactLocal(Rc<Arc<ExactPayload>>),
    ExactOwned(Arc<ExactPayload>),
    ShiftedLocal {
        template: Rc<Arc<Template>>,
        dr: i64,
        dc: i64,
    },
    ShiftedOwned {
        template: Arc<Template>,
        dr: i64,
        dc: i64,
    },
    Err(ErrKind),
}

impl LocalCompiled {
    #[inline]
    fn into_local(self) -> Self {
        match self {
            Self::ExactOwned(p) => Self::ExactLocal(Rc::new(p)),
            Self::ShiftedOwned { template, dr, dc } => Self::ShiftedLocal {
                template: Rc::new(template),
                dr,
                dc,
            },
            other => other,
        }
    }

    #[inline]
    fn clone_local(&self) -> Self {
        match self {
            Self::ExactLocal(p) => Self::ExactLocal(Rc::clone(p)),
            Self::ExactOwned(p) => Self::ExactOwned(Arc::clone(p)),
            Self::ShiftedLocal { template, dr, dc } => Self::ShiftedLocal {
                template: Rc::clone(template),
                dr: *dr,
                dc: *dc,
            },
            Self::ShiftedOwned { template, dr, dc } => Self::ShiftedOwned {
                template: Arc::clone(template),
                dr: *dr,
                dc: *dc,
            },
            Self::Err(e) => Self::Err(*e),
        }
    }

    #[inline]
    fn as_parts(&self) -> Result<(&TemplateRefSummary, &Node, i64, i64, ScalarKind), ErrKind> {
        match self {
            Self::ExactLocal(p) => {
                let p = p.as_ref();
                let kind = if p.scalar {
                    ScalarKind::SameSheet
                } else if p.cross_scalar {
                    ScalarKind::CrossSheet
                } else {
                    ScalarKind::None
                };
                Ok((&p.ref_summary, &p.node, 0, 0, kind))
            }
            Self::ExactOwned(p) => {
                let kind = if p.scalar {
                    ScalarKind::SameSheet
                } else if p.cross_scalar {
                    ScalarKind::CrossSheet
                } else {
                    ScalarKind::None
                };
                Ok((&p.ref_summary, &p.node, 0, 0, kind))
            }
            Self::ShiftedLocal { template, dr, dc } => {
                let t = template.as_ref();
                let kind = if t.scalar {
                    ScalarKind::SameSheet
                } else if t.cross_sheet_scalar {
                    ScalarKind::CrossSheet
                } else {
                    ScalarKind::None
                };
                Ok((&t.ref_summary, &t.node, *dr, *dc, kind))
            }
            Self::ShiftedOwned { template, dr, dc } => {
                let kind = if template.scalar {
                    ScalarKind::SameSheet
                } else if template.cross_sheet_scalar {
                    ScalarKind::CrossSheet
                } else {
                    ScalarKind::None
                };
                Ok((&template.ref_summary, &template.node, *dr, *dc, kind))
            }
            Self::Err(e) => Err(*e),
        }
    }
}

struct PtrSlot {
    ptr: usize,
    weak: Weak<str>,
    entry: LocalCompiled,
}

struct TlsPtrCache {
    slots: Box<[Option<PtrSlot>]>,
}

impl Default for TlsPtrCache {
    fn default() -> Self {
        Self {
            slots: (0..TLS_PTR_SLOTS).map(|_| None).collect(),
        }
    }
}

impl TlsPtrCache {
    #[inline]
    fn slot_idx(ptr: usize) -> usize {
        ((ptr.wrapping_mul(0x9e37_79b9_7f4a_7c15)) >> 56) & (TLS_PTR_SLOTS - 1)
    }

    #[inline]
    fn get(&self, formula: &Arc<str>) -> Option<LocalCompiled> {
        let ptr = Arc::as_ptr(formula) as *const u8 as usize;
        let slot = self.slots[Self::slot_idx(ptr)].as_ref()?;
        if slot.ptr == ptr && slot.weak.strong_count() > 0 {
            Some(slot.entry.clone_local())
        } else {
            None
        }
    }

    #[inline]
    fn put(&mut self, formula: &Arc<str>, entry: LocalCompiled) {
        let ptr = Arc::as_ptr(formula) as *const u8 as usize;
        self.slots[Self::slot_idx(ptr)] = Some(PtrSlot {
            ptr,
            weak: Arc::downgrade(formula),
            entry,
        });
    }
}

struct SharedTplSlot {
    ptr: usize,
    weak: Weak<str>,
    entry: Result<Rc<Arc<Template>>, ErrKind>,
}

struct TlsSharedTplCache {
    slots: Box<[Option<SharedTplSlot>]>,
}

impl Default for TlsSharedTplCache {
    fn default() -> Self {
        Self {
            slots: (0..TLS_PTR_SLOTS).map(|_| None).collect(),
        }
    }
}

impl TlsSharedTplCache {
    #[inline]
    fn slot_idx(ptr: usize) -> usize {
        ((ptr.wrapping_mul(0x9e37_79b9_7f4a_7c15)) >> 56) & (TLS_PTR_SLOTS - 1)
    }

    #[inline]
    fn get(&self, master: &Arc<str>) -> Option<Result<Rc<Arc<Template>>, ErrKind>> {
        let ptr = Arc::as_ptr(master) as *const u8 as usize;
        let slot = self.slots[Self::slot_idx(ptr)].as_ref()?;
        if slot.ptr == ptr && slot.weak.strong_count() > 0 {
            Some(match &slot.entry {
                Ok(rc) => Ok(Rc::clone(rc)),
                Err(e) => Err(*e),
            })
        } else {
            None
        }
    }

    #[inline]
    fn put(&mut self, master: &Arc<str>, entry: Result<Rc<Arc<Template>>, ErrKind>) {
        let ptr = Arc::as_ptr(master) as *const u8 as usize;
        self.slots[Self::slot_idx(ptr)] = Some(SharedTplSlot {
            ptr,
            weak: Arc::downgrade(master),
            entry,
        });
    }
}

thread_local! {
    static RECENT: RefCell<RecentTemplates> = RefCell::new(RecentTemplates::default());
    static PTR_CACHE: RefCell<TlsPtrCache> = RefCell::new(TlsPtrCache::default());
    static SHARED_TPL_CACHE: RefCell<TlsSharedTplCache> = RefCell::new(TlsSharedTplCache::default());
    static SHARED_RENDER_BUF: RefCell<String> = RefCell::new(String::with_capacity(128));
    /// One-slot handoff from `dependency_batch`'s scalar probe to the immediate `Calc` fallback
    /// on the same thread for non-scalar formulas (`VLOOKUP`, `SUMIFS`, ...), avoiding a second
    /// `relative_key_opts` scan without causing `Arc<Template>` refcount contention in `Deps::build`.
    static EVAL_HANDOFF: RefCell<Option<PtrSlot>> = const { RefCell::new(None) };
}

fn parse_body(src: &str) -> Parsed {
    let norm = crate::normalize_formula_cow(src);
    if norm.as_bytes().contains(&b':') {
        let rows = crate::expand_whole_rows_cow(&norm);
        parse_normalized(&rows).map(Arc::new)
    } else {
        parse_normalized(&norm).map(Arc::new)
    }
}

fn template(src: &str, row: u32, col: u32) -> Option<Arc<Template>> {
    if src.len() > MAX_SOURCE {
        return None;
    }
    RECENT.with_borrow_mut(|recent| {
        relative_key_opts(src, row, col, true, true, &mut recent.scratch)?;
        let hash = fx_hash_one(recent.scratch.as_slice());
        if let Some(tpl) = recent.lookup_scratch(hash) {
            return Some(Arc::clone(&tpl));
        }
        let sh = shard_by_hash(hash);
        let cached = sh
            .read()
            .unwrap()
            .relative
            .get(recent.scratch.as_slice())
            .cloned();
        let tpl = match cached {
            Some(value) => value,
            None => {
                // Check exact cache before parsing in case this exact string was already compiled.
                let exact_hit = shard(src)
                    .read()
                    .unwrap()
                    .exact
                    .get(src)
                    .and_then(|e| match e {
                        ExactEntry::Ok(p) => Some(p.node.clone()),
                        ExactEntry::Tpl(t) => Some(t.node.clone()),
                        ExactEntry::Err(_) => None,
                    });
                let node = match exact_hit {
                    Some(n) => n,
                    None => parse_body(src).ok()?,
                };
                let value = Arc::new(Template::from_node(node, row, col));
                let mut cache = sh.write().unwrap();
                if let Some(existing) = cache.relative.get(recent.scratch.as_slice()) {
                    existing.clone()
                } else {
                    evict_relative_if_full(&mut cache);
                    cache
                        .relative
                        .entry(Box::<[u8]>::from(recent.scratch.as_slice()))
                        .or_insert(value)
                        .clone()
                }
            }
        };
        let out = match recent.maybe_admit_scratch(hash, tpl) {
            Ok(rc) => Arc::clone(&rc),
            Err(owned) => owned,
        };
        Some(out)
    })
}

/// Fast resolution returning either an exact `ExactPayload` or a `(Template, dr, dc)` pair
/// without mutating or cloning the AST and without atomic refcount bouncing on TLS hits.
fn resolve_compiled(src: &str, row: u32, col: u32) -> LocalCompiled {
    if src.len() > MAX_SOURCE {
        return match ExactEntry::from_parsed(parse_body(src)) {
            ExactEntry::Ok(p) => LocalCompiled::ExactOwned(p),
            ExactEntry::Tpl(t) => LocalCompiled::ShiftedOwned {
                template: t,
                dr: 0,
                dc: 0,
            },
            ExactEntry::Err(e) => LocalCompiled::Err(e),
        };
    }

    // 1. Lock-free 512-slot 2-way TLS relative cache -> global `rel_sh` BEFORE `exact_sh` (zero `Vec<u8>` clone on hit!)
    let rel_probe = RECENT.with_borrow_mut(|recent| {
        if relative_key_opts(src, row, col, true, true, &mut recent.scratch).is_none() {
            return None;
        }
        let hash = fx_hash_one(recent.scratch.as_slice());
        if let Some(tpl) = recent.lookup_scratch(hash) {
            let dr = i64::from(row) - i64::from(tpl.row);
            let dc = i64::from(col) - i64::from(tpl.col);
            if tpl.offset_valid(dr, dc) {
                return Some(Ok(LocalCompiled::ShiftedLocal {
                    template: tpl,
                    dr,
                    dc,
                }));
            }
            return None;
        }
        let rel_sh = shard_by_hash(hash);
        if let Some(tpl) = rel_sh
            .read()
            .unwrap()
            .relative
            .get(recent.scratch.as_slice())
            .cloned()
        {
            let dr = i64::from(row) - i64::from(tpl.row);
            let dc = i64::from(col) - i64::from(tpl.col);
            if tpl.offset_valid(dr, dc) {
                return Some(Ok(match recent.maybe_admit_scratch(hash, tpl) {
                    Ok(rc) => LocalCompiled::ShiftedLocal {
                        template: rc,
                        dr,
                        dc,
                    },
                    Err(owned) => LocalCompiled::ShiftedOwned {
                        template: owned,
                        dr,
                        dc,
                    },
                }));
            }
            return None;
        }
        Some(Err(hash))
    });

    if let Some(Ok(hit)) = rel_probe {
        return hit;
    }

    // 2. Check global exact shard (precomputed scalar/cross_scalar/ref_summary — zero AST re-walk
    //    and zero `Box<[u8]>` allocation when an identical formula repeats at a different offset!)
    let exact_sh = shard(src);
    if let Some(entry) = exact_sh.read().unwrap().exact.get(src) {
        return match entry {
            ExactEntry::Ok(p) => LocalCompiled::ExactOwned(Arc::clone(p)),
            ExactEntry::Tpl(t) => LocalCompiled::ShiftedOwned {
                template: Arc::clone(t),
                dr: 0,
                dc: 0,
            },
            ExactEntry::Err(e) => LocalCompiled::Err(*e),
        };
    }

    // 3. Cold parse with valid relative key: populate relative shard AND link the same
    //    `Arc<Template>` into exact shard (zero payload/AST duplication) so identical formulas
    //    at shifted offsets hit Step 2 without re-parsing.
    if let Some(Err(hash)) = rel_probe {
        let rel_key = RECENT.with_borrow(|recent| Box::<[u8]>::from(recent.scratch.as_slice()));
        let rel_sh = shard_by_hash(hash);
        match parse_body(src) {
            Ok(node) => {
                let tpl = Arc::new(Template::from_node(node, row, col));
                let stored = {
                    let mut cache = rel_sh.write().unwrap();
                    if let Some(existing) = cache.relative.get(rel_key.as_ref()) {
                        existing.clone()
                    } else {
                        evict_relative_if_full(&mut cache);
                        cache
                            .relative
                            .entry(rel_key)
                            .or_insert_with(|| tpl.clone())
                            .clone()
                    }
                };
                {
                    let mut cache = exact_sh.write().unwrap();
                    evict_exact_if_full(&mut cache);
                    cache
                        .exact
                        .entry(Arc::from(src))
                        .or_insert_with(|| ExactEntry::Tpl(Arc::clone(&tpl)));
                }
                RECENT.with_borrow_mut(|recent| {
                    recent.note_seen(hash);
                });
                let dr = i64::from(row) - i64::from(stored.row);
                let dc = i64::from(col) - i64::from(stored.col);
                if stored.offset_valid(dr, dc) {
                    return LocalCompiled::ShiftedOwned {
                        template: stored,
                        dr,
                        dc,
                    };
                }
                return LocalCompiled::ShiftedOwned {
                    template: tpl,
                    dr: 0,
                    dc: 0,
                };
            }
            Err(e) => {
                let mut cache = exact_sh.write().unwrap();
                evict_exact_if_full(&mut cache);
                cache
                    .exact
                    .entry(Arc::from(src))
                    .or_insert(ExactEntry::Err(e));
                return LocalCompiled::Err(e);
            }
        }
    }

    // 4. Non-relative formula: parse and cache in exact shard with precomputed metadata
    let parsed = parse_body(src);
    let entry = ExactEntry::from_parsed(parsed);
    let mut cache = exact_sh.write().unwrap();
    evict_exact_if_full(&mut cache);
    let stored = cache.exact.entry(Arc::from(src)).or_insert(entry).clone();
    match stored {
        ExactEntry::Ok(p) => LocalCompiled::ExactOwned(p),
        ExactEntry::Tpl(t) => LocalCompiled::ShiftedOwned {
            template: t,
            dr: 0,
            dc: 0,
        },
        ExactEntry::Err(e) => LocalCompiled::Err(e),
    }
}

/// Resolve an `Arc<str>` formula (with or without leading `'='`) using the lock-free TLS
/// pointer cache first (for shared `Arc<str>` formulas), falling back to `resolve_compiled`.
#[inline]
fn resolve_compiled_arc(formula: &Arc<str>, row: u32, col: u32) -> LocalCompiled {
    if Arc::strong_count(formula) > 1 {
        if let Some(hit) = PTR_CACHE.with_borrow(|c| c.get(formula)) {
            return hit;
        }
        let src = formula.strip_prefix('=').unwrap_or(formula);
        let compiled = resolve_compiled(src, row, col).into_local();
        PTR_CACHE.with_borrow_mut(|c| c.put(formula, compiled.clone_local()));
        return compiled;
    }
    let src = formula.strip_prefix('=').unwrap_or(formula);
    resolve_compiled(src, row, col)
}

/// Resolve a `FormulaRef` (either `&Arc<str>` or `SharedFormulaTemplate + (dr, dc)`)
/// without materializing per-cell formula strings. Shared templates compile their master
/// once per thread and apply `(dr, dc)` directly when all shifted refs stay in bounds.
#[inline]
fn resolve_compiled_ref(formula: crate::store::FormulaRef<'_>, row: u32, col: u32) -> LocalCompiled {
    match formula {
        crate::store::FormulaRef::Arc(a) => resolve_compiled_arc(a, row, col),
        crate::store::FormulaRef::Shared { template, dr, dc } => {
            let dr64 = i64::from(dr);
            let dc64 = i64::from(dc);
            // `parse_body` expands whole-column refs (`A:A`) to absolute `$A$1:$A$1048576`, so
            // horizontal shared offsets (`dc != 0`) on relative `ColRange` slots must render first.
            if (dc == 0 || !template.has_relative_col_range()) && template.in_bounds(dr64, dc64) {
                let master = template.master_arc();
                let entry = SHARED_TPL_CACHE
                    .with_borrow(|c| c.get(master))
                    .unwrap_or_else(|| {
                        let body = master.strip_prefix('=').unwrap_or(master);
                        let built = parse_body(body)
                            .map(|node| Rc::new(Arc::new(Template::from_node(node, 0, 0))));
                        let clone_for_cache = match &built {
                            Ok(rc) => Ok(Rc::clone(rc)),
                            Err(e) => Err(*e),
                        };
                        SHARED_TPL_CACHE.with_borrow_mut(|c| c.put(master, clone_for_cache));
                        built
                    });
                match entry {
                    Ok(rc) if rc.offset_valid(dr64, dc64) => {
                        return LocalCompiled::ShiftedLocal {
                            template: rc,
                            dr: dr64,
                            dc: dc64,
                        };
                    }
                    Err(e) => return LocalCompiled::Err(e),
                    _ => {}
                }
            }
            SHARED_RENDER_BUF.with_borrow_mut(|buf| {
                template.render_into(dr64, dc64, buf);
                let body = buf.strip_prefix('=').unwrap_or(buf.as_str());
                resolve_compiled(body, row, col)
            })
        }
    }
}

/// Zero-relocate visitor for `FormulaRef` formulas without materializing shared formulas.
#[inline]
pub(crate) fn with_shifted_ref<T>(
    formula: crate::store::FormulaRef<'_>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_ref(formula, row, col);
    let (_, node, dr, dc, _) = compiled.as_parts()?;
    Ok(visit(node, dr, dc))
}

/// Fast dependency inspection for `FormulaRef` without materializing shared formulas.
#[inline]
pub(crate) fn with_ref_summary_ref<T>(
    formula: crate::store::FormulaRef<'_>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&TemplateRefSummary, &Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_ref(formula, row, col);
    let (summary, node, dr, dc, _) = compiled.as_parts()?;
    Ok(visit(summary, node, dr, dc))
}

/// Single-lookup dispatch for `dependency_batch::Plan::build` over `FormulaRef`.
#[inline]
pub(super) fn with_plan_ref<T>(
    formula: crate::store::FormulaRef<'_>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&TemplateRefSummary, &Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_ref(formula, row, col);
    let (summary, node, dr, dc, kind) = compiled.as_parts()?;
    Ok(visit(summary, node, dr, dc, kind))
}

/// Probe `FormulaRef` for direct projected-scalar evaluation without materializing shared formulas.
#[inline]
pub(super) fn try_eval_scalar_ref<T>(
    formula: crate::store::FormulaRef<'_>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> Option<T>,
) -> Option<T> {
    match formula {
        crate::store::FormulaRef::Arc(a) => try_eval_scalar_arc(a, row, col, visit),
        crate::store::FormulaRef::Shared { .. } => {
            let compiled = resolve_compiled_ref(formula, row, col);
            match compiled.as_parts() {
                Ok((_, node, dr, dc, kind)) if kind != ScalarKind::None => visit(node, dr, dc, kind),
                _ => None,
            }
        }
    }
}

/// Single-lookup evaluation dispatch for `FormulaRef` without materializing shared formulas.
#[inline]
pub(super) fn with_eval_ref<T>(
    formula: crate::store::FormulaRef<'_>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    match formula {
        crate::store::FormulaRef::Arc(a) => with_eval_arc(a, row, col, visit),
        crate::store::FormulaRef::Shared { .. } => {
            let compiled = resolve_compiled_ref(formula, row, col);
            let (_, node, dr, dc, kind) = compiled.as_parts()?;
            Ok(visit(node, dr, dc, kind))
        }
    }
}

/// Zero-relocate visitor passing `(&Node, dr, dc)` directly to the caller.
#[inline]
pub(crate) fn with_shifted<T>(
    src: &str,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled(src, row, col);
    let (_, node, dr, dc, _) = compiled.as_parts()?;
    Ok(visit(node, dr, dc))
}

/// Zero-relocate visitor for `Arc<str>` formulas using lock-free pointer caching.
#[inline]
pub(crate) fn with_shifted_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_arc(formula, row, col);
    let (_, node, dr, dc, _) = compiled.as_parts()?;
    Ok(visit(node, dr, dc))
}

/// Fast dependency inspection using cached `&TemplateRefSummary` when available.
#[inline]
pub(crate) fn with_ref_summary_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&TemplateRefSummary, &Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_arc(formula, row, col);
    let (summary, node, dr, dc, _) = compiled.as_parts()?;
    Ok(visit(summary, node, dr, dc))
}

/// Single-lookup dispatch for `dependency_batch::Plan::build`, combining scalar projection,
/// named-lambda inspection, and `TemplateRefSummary` extraction in one cache probe.
#[inline]
pub(super) fn with_plan_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&TemplateRefSummary, &Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled_arc(formula, row, col);
    let (summary, node, dr, dc, kind) = compiled.as_parts()?;
    Ok(visit(summary, node, dr, dc, kind))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarKind {
    None,
    SameSheet,
    CrossSheet,
}

/// Probe `formula` for direct projected-scalar evaluation; if it is non-scalar (or the probe
/// defers to the full evaluator), move the resolved entry into `EVAL_HANDOFF` so the
/// immediately following `with_eval_arc` call on the same thread reuses it with zero rescan.
#[inline]
pub(super) fn try_eval_scalar_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> Option<T>,
) -> Option<T> {
    let compiled = resolve_compiled_arc(formula, row, col);
    let out = match compiled.as_parts() {
        Ok((_, node, dr, dc, kind)) if kind != ScalarKind::None => visit(node, dr, dc, kind),
        _ => None,
    };
    if out.is_none() {
        let ptr = Arc::as_ptr(formula) as *const u8 as usize;
        EVAL_HANDOFF.with_borrow_mut(|slot| {
            *slot = Some(PtrSlot {
                ptr,
                weak: Arc::downgrade(formula),
                entry: compiled,
            });
        });
    }
    out
}

/// Single-lookup evaluation dispatch: avoids scanning `src` twice for `scalar_at` + `with_node`,
/// and lets callers fast-evaluate both same-sheet and cross-sheet scalar expressions.
#[inline]
pub(super) fn with_eval_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    let ptr = Arc::as_ptr(formula) as *const u8 as usize;
    let handoff = EVAL_HANDOFF.with_borrow_mut(|slot| {
        if slot
            .as_ref()
            .is_some_and(|s| s.ptr == ptr && s.weak.strong_count() > 0)
        {
            slot.take().map(|s| s.entry)
        } else {
            None
        }
    });
    let compiled = handoff.unwrap_or_else(|| resolve_compiled_arc(formula, row, col));
    let (_, node, dr, dc, kind) = compiled.as_parts()?;
    Ok(visit(node, dr, dc, kind))
}

/// Single-lookup evaluation dispatch for `&str` (used after structured table expansion).
#[inline]
pub(super) fn with_eval_str<T>(
    src: &str,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    let compiled = resolve_compiled(src, row, col);
    let (_, node, dr, dc, kind) = compiled.as_parts()?;
    Ok(visit(node, dr, dc, kind))
}

/// Fast scalar evaluator on a shifted AST node whose `projectable(node, true)` holds.
#[inline]
pub(super) fn eval_projected_scalar(
    node: &Node,
    dr: i64,
    dc: i64,
    read: &mut impl FnMut(Option<&str>, u32, u32) -> Option<FValue>,
) -> Option<FValue> {
    Some(match node {
        Node::Number(v) => FValue::number(*v),
        Node::Bool(b) => FValue::Bool(*b),
        Node::Text(s) => FValue::text(s.clone()),
        Node::Err(e) => FValue::Error(*e),
        Node::Empty => FValue::Empty,
        Node::Ref(r) => {
            let row = r.row + if r.row_abs { 0 } else { dr };
            let col = r.col + if r.col_abs { 0 } else { dc };
            if row < 0 || col < 0 || row > 1_048_575 || col > 16_383 {
                return Some(FValue::Error(ErrKind::Ref));
            }
            read(r.sheet.as_deref(), row as u32, col as u32)?.scalar()
        }
        Node::Unary(neg, n) => eval_projected_scalar(n, dr, dc, read)?
            .to_number()
            .map(|v| FValue::number(if *neg { -v } else { v }))
            .unwrap_or_else(FValue::Error),
        Node::Percent(n) => eval_projected_scalar(n, dr, dc, read)?
            .to_number()
            .map(|v| FValue::number(v / 100.0))
            .unwrap_or_else(FValue::Error),
        Node::Binary(op, a, b) => bin_scalar(
            *op,
            &eval_projected_scalar(a, dr, dc, read)?,
            &eval_projected_scalar(b, dr, dc, read)?,
        ),
        Node::Func(name, args) => match name.id() {
            super::func_id::FuncId::If if (2..=3).contains(&args.len()) => {
                let cond = eval_projected_scalar(&args[0], dr, dc, read)?;
                match cond.to_bool() {
                    Ok(true) => eval_projected_scalar(&args[1], dr, dc, read)?,
                    Ok(false) => {
                        if args.len() >= 3 {
                            eval_projected_scalar(&args[2], dr, dc, read)?
                        } else {
                            FValue::Bool(false)
                        }
                    }
                    Err(e) => FValue::Error(e),
                }
            }
            super::func_id::FuncId::IfError if args.len() == 2 => {
                let v = eval_projected_scalar(&args[0], dr, dc, read)?;
                if v.is_error() {
                    eval_projected_scalar(&args[1], dr, dc, read)?
                } else {
                    v
                }
            }
            super::func_id::FuncId::IfNa if args.len() == 2 => {
                let v = eval_projected_scalar(&args[0], dr, dc, read)?;
                if matches!(v, FValue::Error(ErrKind::Na)) {
                    eval_projected_scalar(&args[1], dr, dc, read)?
                } else {
                    v
                }
            }
            super::func_id::FuncId::Abs if args.len() == 1 => {
                eval_projected_scalar(&args[0], dr, dc, read)?
                    .to_number()
                    .map(|v| FValue::number(v.abs()))
                    .unwrap_or_else(FValue::Error)
            }
            super::func_id::FuncId::Int if args.len() == 1 => {
                eval_projected_scalar(&args[0], dr, dc, read)?
                    .to_number()
                    .map(|v| FValue::number(v.floor()))
                    .unwrap_or_else(FValue::Error)
            }
            super::func_id::FuncId::Not if args.len() == 1 => {
                eval_projected_scalar(&args[0], dr, dc, read)?
                    .to_bool()
                    .map(|b| FValue::Bool(!b))
                    .unwrap_or_else(FValue::Error)
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// Visit references of a projected scalar AST node with `(dr, dc)` offset.
#[inline]
pub(super) fn visit_projected_refs(
    node: &Node,
    dr: i64,
    dc: i64,
    visit: &mut impl FnMut(Option<&str>, u32, u32),
) {
    match node {
        Node::Ref(r) => {
            let row = r.row + if r.row_abs { 0 } else { dr };
            let col = r.col + if r.col_abs { 0 } else { dc };
            if (0..=1_048_575).contains(&row) && (0..=16_383).contains(&col) {
                visit(r.sheet.as_deref(), row as u32, col as u32);
            }
        }
        Node::Unary(_, n) | Node::Percent(n) => visit_projected_refs(n, dr, dc, visit),
        Node::Binary(_, a, b) => {
            visit_projected_refs(a, dr, dc, visit);
            visit_projected_refs(b, dr, dc, visit);
        }
        Node::Func(_, args) => {
            for a in args {
                visit_projected_refs(a, dr, dc, visit);
            }
        }
        _ => {}
    }
}

pub(crate) fn compile_at(src: &str, row: u32, col: u32) -> Parsed {
    if src.len() > MAX_SOURCE {
        return parse_body(src);
    }
    let sh = shard(src);
    if let Some(value) = sh.read().unwrap().exact.get(src) {
        return value.parsed();
    }
    let value = match template(src, row, col) {
        Some(base) if (row, col) == (base.row, base.col) => Ok(base.node.clone()),
        Some(base) => {
            let mut translated = (*base.node).clone();
            if relocate(
                &mut translated,
                i64::from(row) - i64::from(base.row),
                i64::from(col) - i64::from(base.col),
            ) {
                Ok(Arc::new(translated))
            } else {
                parse_body(src)
            }
        }
        None => parse_body(src),
    };
    let entry = ExactEntry::from_parsed(value);
    let mut cache = sh.write().unwrap();
    if let Some(existing) = cache.exact.get(src) {
        return existing.parsed();
    }
    evict_exact_if_full(&mut cache);
    cache
        .exact
        .entry(Arc::from(src))
        .or_insert(entry)
        .parsed()
}

struct Shifted {
    template: Arc<Template>,
    row: u32,
    col: u32,
    tree: Node,
}

thread_local! { static SHIFTED: RefCell<Vec<Shifted>> = const { RefCell::new(Vec::new()) }; }

/// Most callers only borrow syntax for one evaluation. Rebind an already allocated
/// tree in place; take the slot out before visiting so nested formula evaluation
/// cannot borrow the same tree. Owned/long-lived callers still use compile_at.
pub(crate) fn with_node<T>(
    src: &str,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node) -> T,
) -> Result<T, ErrKind> {
    let Some(template) = template(src, row, col) else {
        return compile_at(src, row, col).map(|n| visit(&n));
    };
    if (row, col) == (template.row, template.col) {
        return Ok(visit(&template.node));
    }
    let mut slot = SHIFTED
        .with_borrow_mut(|slots| {
            let i = slots
                .iter()
                .rposition(|s| Arc::ptr_eq(&s.template, &template))?;
            Some(slots.swap_remove(i))
        })
        .unwrap_or_else(|| Shifted {
            tree: (*template.node).clone(),
            row: template.row,
            col: template.col,
            template,
        });
    if (row, col) != (slot.row, slot.col)
        && !relocate(
            &mut slot.tree,
            i64::from(row) - i64::from(slot.row),
            i64::from(col) - i64::from(slot.col),
        )
    {
        return parse_body(src).map(|node| visit(&node));
    }
    (slot.row, slot.col) = (row, col);
    let result = visit(&slot.tree);
    SHIFTED.with_borrow_mut(|slots| {
        if slots.len() >= 8 {
            slots.remove(0);
        }
        slots.push(slot);
    });
    Ok(result)
}

fn projectable(node: &Node, allow_sheet: bool) -> bool {
    match node {
        Node::Number(_) | Node::Bool(_) | Node::Text(_) | Node::Err(_) | Node::Empty => true,
        Node::Ref(r) => {
            (allow_sheet || r.sheet.is_none()) && r.sheet2.is_none() && r.book.is_none()
        }
        Node::Unary(_, n) | Node::Percent(n) => projectable(n, allow_sheet),
        Node::Binary(_, a, b) => projectable(a, allow_sheet) && projectable(b, allow_sheet),
        Node::Func(name, args) => match name.id() {
            super::func_id::FuncId::If if (2..=3).contains(&args.len()) => {
                args.iter().all(|a| projectable(a, allow_sheet))
            }
            super::func_id::FuncId::IfError | super::func_id::FuncId::IfNa if args.len() == 2 => {
                args.iter().all(|a| projectable(a, allow_sheet))
            }
            super::func_id::FuncId::Abs
            | super::func_id::FuncId::Int
            | super::func_id::FuncId::Not
                if args.len() == 1 =>
            {
                projectable(&args[0], allow_sheet)
            }
            _ => false,
        },
        _ => false,
    }
}

pub(super) struct BoundScalar {
    template: Arc<Template>,
    dr: i64,
    dc: i64,
}

#[allow(dead_code)]
pub(super) fn scalar_at(src: &str, row: u32, col: u32) -> Option<BoundScalar> {
    let template = template(src, row, col)?;
    let dr = i64::from(row) - i64::from(template.row);
    let dc = i64::from(col) - i64::from(template.col);
    (template.scalar && template.offset_valid(dr, dc)).then(|| BoundScalar {
        dr,
        dc,
        template,
    })
}

#[allow(dead_code)]
impl BoundScalar {
    fn coord(&self, r: &RefExpr) -> (u32, u32) {
        let row = r.row + if r.row_abs { 0 } else { self.dr };
        let col = r.col + if r.col_abs { 0 } else { self.dc };
        // Both template and current source were accepted by the same A1 tokenizer.
        (row as u32, col as u32)
    }

    pub(super) fn refs(&self, mut visit: impl FnMut(u32, u32)) {
        visit_projected_refs(&self.template.node, self.dr, self.dc, &mut |_, r, c| {
            visit(r, c);
        });
    }

    pub(super) fn evaluate(
        &self,
        mut read: impl FnMut(u32, u32) -> Option<FValue>,
    ) -> Option<FValue> {
        eval_projected_scalar(&self.template.node, self.dr, self.dc, &mut |_, r, c| {
            read(r, c)
        })
    }
}

#[inline]
fn col_letters_valid(s: &str) -> bool {
    let mut c = 0u32;
    for &b in s.as_bytes() {
        if !b.is_ascii_alphabetic() {
            return false;
        }
        c = c * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1);
    }
    (1..=16_384).contains(&c)
}

#[inline]
fn strip_xlfn_prefix(word: &str) -> Option<&str> {
    if word.len() > 12 && word.as_bytes()[..12].eq_ignore_ascii_case(b"_xlfn._xlws.") {
        return Some(&word[12..]);
    }
    if word.len() > 6 && word.as_bytes()[..6].eq_ignore_ascii_case(b"_xlfn.") {
        return Some(&word[6..]);
    }
    if word.len() >= 4 && word.as_bytes()[..4].eq_ignore_ascii_case(b"_xl") {
        return None;
    }
    Some(word)
}

#[inline]
fn scan_quoted_ident(bytes: &[u8], start: usize, allow_book: bool) -> Option<usize> {
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let mut j = start + 1;
    loop {
        let &b = bytes.get(j)?;
        if (b == b'[' || b == b']') && !allow_book {
            return None;
        }
        if b == b'\'' {
            if bytes.get(j + 1) == Some(&b'\'') {
                j += 2;
                continue;
            }
            return Some(j + 1);
        }
        j += 1;
    }
}

/// Encode a scalar formula into a relative R1C1-like byte key for OOXML shared-formula
/// grouping on save. Returns `None` if the formula cannot be safely shared (e.g. structured
/// table refs, external book refs, or syntax outside the fast relative encoder).
pub(crate) fn encode_relative_formula_key(
    src: &str,
    row: u32,
    col: u32,
    out: &mut Vec<u8>,
) -> Option<()> {
    let trimmed = src.trim();
    let body = trimmed.strip_prefix('=').unwrap_or(trimmed);
    if body.is_empty() || body.len() > MAX_SOURCE {
        return None;
    }
    // Shared-formula grouping on save keeps external-workbook references unshared.
    relative_key_opts(body, row, col, true, false, out)
}

/// Encode fill formulas with relative R1C1 offsets, supporting whitespace, string literals,
/// TRUE/FALSE, scientific notation, cross-sheet qualifiers (`Sheet!`, `'My Sheet'!`, 3D),
/// whole-column (`A:C`) and whole-row (`1:3`) references. With `allow_book`, external-workbook
/// qualifiers (`[1]Sheet1!`, `'[Book.xlsx]My Sheet'!`) are encoded verbatim as well, so a
/// filled `=VLOOKUP(A2,[1]Prices!$A:$D,3,FALSE)` column shares one parsed template.
fn relative_key_opts(
    src: &str,
    row: u32,
    col: u32,
    extended: bool,
    allow_book: bool,
    out: &mut Vec<u8>,
) -> Option<()> {
    let bytes = src.as_bytes();
    if bytes.len() > u16::MAX as usize {
        return None;
    }
    let has_colon = bytes.contains(&b':');
    out.clear();
    let (
        mut i,
        mut saw_ref,
        mut need_ref,
        mut was_ref,
        mut after_bang,
        mut after_3d_or_book_bang,
    ) = (0usize, false, false, false, false, false);
    while i < bytes.len() {
        let byte = bytes[i];

        // 1. Collapse ASCII whitespace
        if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            if !extended || need_ref || after_bang {
                return None;
            }
            out.push(b' ');
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }

        // 2. Double-quoted string literal "..."
        if byte == b'"' {
            if !extended || need_ref || after_bang {
                return None;
            }
            let start = i;
            i += 1;
            loop {
                let &c = bytes.get(i)?;
                if c == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(4);
            out.extend_from_slice(&((i - start) as u16).to_le_bytes());
            out.extend_from_slice(&bytes[start..i]);
            was_ref = false;
            continue;
        }

        // 3. Single-quoted sheet qualifier 'Sheet Name'! or 'First':'Last'!
        if byte == b'\'' {
            if !extended || need_ref || after_bang {
                return None;
            }
            let start = i;
            let mut end = scan_quoted_ident(bytes, start, allow_book)?;
            let mut is_3d = false;
            if bytes.get(end) == Some(&b':') {
                is_3d = true;
                if bytes.get(end + 1) == Some(&b'\'') {
                    end = scan_quoted_ident(bytes, end + 1, allow_book)?;
                } else {
                    let s2 = end + 1;
                    let mut j = s2;
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric()
                            || matches!(bytes[j], b'_' | b'.')
                            || bytes[j] >= 0x80)
                    {
                        j += 1;
                    }
                    if j == s2 {
                        return None;
                    }
                    end = j;
                }
            }
            if bytes.get(end) != Some(&b'!') {
                return None;
            }
            let has_book = bytes[start..end].contains(&b'[') || bytes[start..end].contains(&b':');
            i = end + 1;
            out.push(5);
            out.extend_from_slice(&((i - start) as u16).to_le_bytes());
            out.extend_from_slice(&bytes[start..i]);
            after_bang = true;
            after_3d_or_book_bang = is_3d || has_book;
            was_ref = false;
            continue;
        }

        // 3b. Unquoted external-workbook qualifier `[1]Sheet1!` / `[Book.xlsx]Sheet1!`
        // (template cache only). Structured references never reach here: an identifier
        // followed by `[` is rejected below, and table formulas are expanded beforehand.
        if byte == b'[' {
            if !allow_book || !extended || need_ref || after_bang {
                return None;
            }
            let start = i;
            let close = i + 1 + bytes[i + 1..].iter().position(|&b| b == b']')?;
            if close == i + 1
                || bytes[i + 1..close]
                    .iter()
                    .any(|&b| matches!(b, b'[' | b'\'' | b'"'))
            {
                return None;
            }
            let name_start = close + 1;
            let mut j = name_start;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || matches!(bytes[j], b'_' | b'.')
                    || bytes[j] >= 0x80)
            {
                j += 1;
            }
            if j == name_start || bytes.get(j) != Some(&b'!') {
                return None;
            }
            i = j + 1;
            out.push(5);
            out.extend_from_slice(&((i - start) as u16).to_le_bytes());
            out.extend_from_slice(&bytes[start..i]);
            after_bang = true;
            after_3d_or_book_bang = true;
            was_ref = false;
            continue;
        }

        // 4. Whole-row reference `1:3` / `$1:$3` (before numeric literal scan!)
        if extended
            && has_colon
            && !need_ref
            && (byte == b'$' || byte.is_ascii_digit())
            && let Some((end, r1, r2, a_abs, b_abs)) = crate::match_rows_bytes(bytes, i)
        {
            if r1 > 1_048_576 || r2 > 1_048_576 {
                return None;
            }
            let r1_0 = (r1 - 1) as i32;
            let r2_0 = (r2 - 1) as i32;
            let dr1 = if a_abs { r1_0 } else { r1_0 - row as i32 };
            let dr2 = if b_abs { r2_0 } else { r2_0 - row as i32 };
            let mut buf = [0u8; 14];
            buf[0] = 2;
            buf[1] = u8::from(a_abs) | (u8::from(b_abs) << 1);
            buf[2..6].copy_from_slice(&dr1.to_le_bytes());
            buf[6..10].copy_from_slice(&dr2.to_le_bytes());
            // Whole-row expansion uses relative columns A..XFD, so pin template per column (dc == 0).
            buf[10..14].copy_from_slice(&col.to_le_bytes());
            out.extend_from_slice(&buf);
            i = end;
            saw_ref = true;
            was_ref = false;
            after_bang = false;
            after_3d_or_book_bang = false;
            continue;
        }

        // 5. Whole-column reference `A:C` / `$A:$C`
        if extended
            && has_colon
            && !need_ref
            && (byte == b'$' || byte.is_ascii_alphabetic())
            && let Some((end, first, second)) = crate::match_cols_bytes(src, i)
        {
            if !col_letters_valid(first) || !col_letters_valid(second) {
                return None;
            }
            out.push(1);
            // match_cols_bytes returns just the letters. Keep each anchor
            // independently for shared-formula grouping and template reuse.
            out.push(u8::from(byte == b'$') | (u8::from(bytes[end - second.len() - 1] == b'$') << 1));
            out.push(first.len() as u8);
            for &b in first.as_bytes() {
                out.push(b.to_ascii_uppercase());
            }
            out.push(second.len() as u8);
            for &b in second.as_bytes() {
                out.push(b.to_ascii_uppercase());
            }
            i = end;
            saw_ref = true;
            was_ref = false;
            after_bang = false;
            after_3d_or_book_bang = false;
            continue;
        }

        // 6. Numeric literal (including scientific notation 1e3 / 1.5E-4)
        if byte.is_ascii_digit()
            || (byte == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            if need_ref || after_bang {
                return None;
            }
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if extended && i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                let save = i;
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                if i < bytes.len() && bytes[i].is_ascii_digit() {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i = save;
                }
            }
            if bytes.get(i).is_some_and(|c| {
                c.is_ascii_alphanumeric() || matches!(c, b'$' | b'_' | b'.' | b'!' | b':')
            }) {
                return None;
            }
            out.push(6);
            out.extend_from_slice(&((i - start) as u16).to_le_bytes());
            out.extend_from_slice(&bytes[start..i]);
            was_ref = false;
            continue;
        }

        // 7. Identifier / A1 ref / unquoted sheet qualifier / function call / TRUE / FALSE
        if byte.is_ascii_alphabetic() || matches!(byte, b'$' | b'_') || (extended && byte >= 0x80) {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'$' | b'.' | b'_')
                    || (extended && bytes[i] >= 0x80))
            {
                i += 1;
            }
            let word = &src[start..i];

            // Unquoted sheet qualifier `Sheet1!A1` or 3D `Sheet1:Sheet3!A1`
            if extended && !need_ref && !after_bang && !word.contains('$') {
                if bytes.get(i) == Some(&b'!') {
                    i += 1;
                    out.push(5);
                    out.extend_from_slice(&(i - start).to_le_bytes());
                    out.extend_from_slice(&bytes[start..i]);
                    after_bang = true;
                    after_3d_or_book_bang = false;
                    was_ref = false;
                    continue;
                }
                if bytes.get(i) == Some(&b':') {
                    let mut j = i + 1;
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric()
                            || matches!(bytes[j], b'_' | b'.')
                            || bytes[j] >= 0x80)
                    {
                        j += 1;
                    }
                    if j > i + 1 && bytes.get(j) == Some(&b'!') {
                        i = j + 1;
                        out.push(5);
                        out.extend_from_slice(&(i - start).to_le_bytes());
                        out.extend_from_slice(&bytes[start..i]);
                        after_bang = true;
                        after_3d_or_book_bang = true;
                        was_ref = false;
                        continue;
                    }
                }
            }

            // Function call `SUM(` / `_xlfn.XLOOKUP(` (with optional spaces before `(` in extended mode)
            let mut open_pos = i;
            if extended {
                while open_pos < bytes.len() && matches!(bytes[open_pos], b' ' | b'\t') {
                    open_pos += 1;
                }
            }
            if bytes.get(open_pos) == Some(&b'(') {
                if need_ref || after_bang || word.contains('$') {
                    return None;
                }
                let fn_name = if extended {
                    strip_xlfn_prefix(word)?
                } else {
                    if word
                        .as_bytes()
                        .windows(3)
                        .any(|w| w.eq_ignore_ascii_case(b"_xl"))
                    {
                        return None;
                    }
                    word
                };
                out.push(7);
                out.extend_from_slice(&(fn_name.len() as u16).to_le_bytes());
                for &b in fn_name.as_bytes() {
                    out.push(b.to_ascii_uppercase());
                }
                was_ref = false;
                continue;
            }

            // A1 Cell reference
            if word.is_ascii()
                && let Some(r) = parse_a1(word)
            {
                if r.row >= 1_048_576 || r.col >= 16_384 {
                    return None;
                }
                let er = if r.row_abs {
                    r.row as i32
                } else {
                    (r.row - i64::from(row)) as i32
                };
                let ec = if r.col_abs {
                    r.col as i32
                } else {
                    (r.col - i64::from(col)) as i32
                };
                let mut buf = [0u8; 10];
                buf[0] = 0;
                buf[1] = u8::from(r.row_abs) | (u8::from(r.col_abs) << 1);
                buf[2..6].copy_from_slice(&er.to_le_bytes());
                buf[6..10].copy_from_slice(&ec.to_le_bytes());
                out.extend_from_slice(&buf);
                saw_ref = true;
                was_ref = !need_ref;
                need_ref = false;
                after_bang = false;
                after_3d_or_book_bang = false;
                continue;
            }

            // Boolean literals TRUE / FALSE
            if extended
                && !need_ref
                && !after_bang
                && (word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE"))
            {
                out.push(3);
                out.push(u8::from(word.len() == 4));
                was_ref = false;
                continue;
            }

            // Defined Name, scoped name (`Sheet1!Rate`), or LET/LAMBDA local identifier:
            // syntax is coordinate-invariant (evaluated against `self.cur` / `env_stack`),
            // so homogeneous rows with `=A2*TaxRate` or `=LET(x, A2*1.13, ROUND(x, 2))` share 1 Template!
            if extended
                && !need_ref
                && !after_3d_or_book_bang
                && !word.contains('$')
                && !matches!(bytes.get(i), Some(b'[' | b':' | b'!'))
            {
                out.push(8);
                out.push(u8::from(after_bang));
                out.extend_from_slice(&(word.len() as u16).to_le_bytes());
                for &b in word.as_bytes() {
                    out.push(b.to_ascii_uppercase());
                }
                was_ref = false;
                after_bang = false;
                after_3d_or_book_bang = false;
                continue;
            }

            return None;
        }

        // 8. Spill operator `#` right after a single-cell reference (`A2#`)
        if extended
            && byte == b'#'
            && was_ref
            && !bytes
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'!' | b'_'))
        {
            out.push(b'#');
            i += 1;
            was_ref = false;
            continue;
        }

        // 8b. Error literal (`#N/A`, `#REF!`, `#DIV/0!`, `#VALUE!`, `#NAME?`, `#NUM!`, `#NULL!`, `#SPILL!`, `#CALC!`)
        if extended && byte == b'#' && !need_ref && !after_bang && !was_ref {
            let rest = &src[i..];
            let err_len = [
                "#N/A", "#REF!", "#DIV/0!", "#VALUE!", "#NAME?", "#NUM!", "#NULL!", "#SPILL!",
                "#CALC!",
            ]
            .iter()
            .find_map(|&lit| {
                (rest.len() >= lit.len() && rest.as_bytes()[..lit.len()].eq_ignore_ascii_case(lit.as_bytes()))
                    .then_some(lit.len())
            });
            if let Some(len) = err_len {
                out.push(9);
                out.push(len as u8);
                for &b in &bytes[i..i + len] {
                    out.push(b.to_ascii_uppercase());
                }
                i += len;
                was_ref = false;
                continue;
            }
            return None;
        }

        // 9. Operators and punctuation
        if need_ref || after_bang {
            return None;
        }
        let allowed_punct = matches!(
            byte,
            b'+' | b'-'
                | b'*'
                | b'/'
                | b'^'
                | b'&'
                | b'%'
                | b'='
                | b'>'
                | b'<'
                | b','
                | b'('
                | b')'
                | b':'
        ) || (extended && matches!(byte, b'@' | b'{' | b'}' | b';'));
        if !allowed_punct {
            return None;
        }
        if byte == b':' {
            if !was_ref {
                return None;
            }
            need_ref = true;
        }
        out.push(byte);
        i += 1;
        was_ref = false;
    }
    (saw_ref && !need_ref && !after_bang).then_some(())
}

fn node_has_whole_axis(node: &Node) -> bool {
    match node {
        Node::Range(a, b) => {
            (a.row == 0 && b.row == 1_048_575) || (a.col == 0 && b.col == 16_383)
        }
        Node::Func(_, args) => args.iter().any(node_has_whole_axis),
        Node::Implicit(n) | Node::Percent(n) | Node::Unary(_, n) => node_has_whole_axis(n),
        Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
            node_has_whole_axis(a) || node_has_whole_axis(b)
        }
        Node::Union(items) => items.iter().any(node_has_whole_axis),
        _ => false,
    }
}

/// Reuse the parsed template for relative A1 rules (including string literals,
/// sheet-qualified references, booleans, and defined names). Structured table
/// syntax (`[`), whole-axis ranges, and out-of-bounds shifts fall back to the
/// text translator.
#[derive(Default)]
pub struct RuleFormulas {
    templates: FxHashMap<String, Option<Node>>,
}

impl RuleFormulas {
    pub fn shifted(&mut self, src: &str, dr: u32, dc: u32) -> Result<Node, ErrKind> {
        let src = src.trim_start_matches('=');
        if !self.templates.contains_key(src) {
            let parsed = (!src.as_bytes().contains(&b'['))
                .then(|| parse(src).ok().filter(|n| !node_has_whole_axis(n)))
                .flatten();
            self.templates.insert(src.to_owned(), parsed);
        }
        if let Some(mut node) = self.templates.get(src).and_then(Option::as_ref).cloned() {
            if relocate(&mut node, i64::from(dr), i64::from(dc)) {
                return Ok(node);
            }
        }
        parse(&crate::cf::shift_formula(src, dr, dc))
    }
}

pub(super) fn relocate(node: &mut Node, dr: i64, dc: i64) -> bool {
    let shift = |r: &mut super::RefExpr| {
        if !r.row_abs {
            r.row += dr;
        }
        if !r.col_abs {
            r.col += dc;
        }
        (0..1_048_576).contains(&r.row) && (0..16_384).contains(&r.col)
    };
    match node {
        Node::Ref(r) | Node::Spill(r) => shift(r),
        Node::Range(a, b) => shift(a) & shift(b),
        Node::Func(_, args) => args
            .iter_mut()
            .fold(true, |valid, a| relocate(a, dr, dc) && valid),
        Node::Implicit(n) | Node::Percent(n) | Node::Unary(_, n) => relocate(n, dr, dc),
        Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
            relocate(a, dr, dc) & relocate(b, dr, dc)
        }
        Node::Union(items) => items
            .iter_mut()
            .fold(true, |valid, a| relocate(a, dr, dc) && valid),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_syntax_is_shared_across_worker_lifetimes_including_literal_arrays() {
        let source = "IF(TRUE,SUM({1,2;3,4}),'Other tab'!A7)";
        let first = std::thread::spawn(move || compile_at(source, 0, 0).unwrap())
            .join()
            .unwrap();
        let second = std::thread::spawn(move || compile_at(source, 999, 4).unwrap())
            .join()
            .unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(*first, parse(source).unwrap());
    }

    #[test]
    fn relative_formulas_reuse_tree_storage_and_preserve_offsets_and_nesting() {
        let src = |r: u32| format!("SUM($A{}:B$9)+$C{}", r + 1, r + 1);
        let original = template(&src(0), 0, 1).unwrap();
        let other = std::thread::spawn(move || template("SUM($A2:B$9)+$C2", 1, 1).unwrap())
            .join()
            .unwrap();
        assert!(Arc::ptr_eq(&original, &other));
        let mut previous = None;
        for r in [3, 91, 5, 409, 10] {
            let source = src(r);
            let ptr = with_node(&source, r, 1, |node| {
                assert_eq!(*node, parse(&source).unwrap());
                with_node(&src(r + 2), r + 2, 1, |inner| {
                    assert_eq!(*inner, parse(&src(r + 2)).unwrap())
                })
                .unwrap();
                assert_eq!(*node, parse(&source).unwrap());
                let Node::Binary(_, lhs, _) = node else {
                    panic!()
                };
                lhs.as_ref() as *const Node as usize
            })
            .unwrap();
            if let Some(p) = previous {
                assert_eq!(ptr, p);
            }
            previous = Some(ptr);
        }
        for (r, source) in [(1, "-($A2^2)+B$1%"), (5, "-($A6^2)+B$1%")] {
            let bound = scalar_at(source, r, 0).unwrap();
            let mut refs = Vec::new();
            bound.refs(|r, c| refs.push((r, c)));
            assert_eq!(refs, [(r, 0), (0, 1)]);
            let value = bound
                .evaluate(|r, c| Some(FValue::Number(f64::from(r + c + 1))))
                .unwrap();
            assert_eq!(value, FValue::Number(-f64::from(r + 1).powi(2) + 0.02));
        }
        assert!(scalar_at("'Other'!A1+1", 0, 0).is_none());
    }

    #[test]
    fn external_book_formulas_share_templates_but_stay_unshared_on_save() {
        let (mut k1, mut k2) = (Vec::new(), Vec::new());
        assert!(relative_key_opts("VLOOKUP(A2,[1]Prices!$A$1:$D$99,3,FALSE)", 1, 4, true, true, &mut k1).is_some());
        assert!(relative_key_opts("VLOOKUP(A3,[1]Prices!$A$1:$D$99,3,FALSE)", 2, 4, true, true, &mut k2).is_some());
        assert_eq!(k1, k2);
        assert!(relative_key_opts("VLOOKUP(A3,[2]Prices!$A$1:$D$99,3,FALSE)", 2, 4, true, true, &mut k2).is_some());
        assert_ne!(k1, k2);
        assert!(
            relative_key_opts("VLOOKUP(A3,'[Book 1.xlsx]My Prices'!$A$1:$D$9,3,0)", 2, 4, true, true, &mut k1)
                .is_some()
        );
        // Save-time shared-formula grouping and structured references are unchanged.
        assert!(relative_key_opts("VLOOKUP(A3,[1]Prices!$A$1:$D$99,3,FALSE)", 2, 4, true, false, &mut k2).is_none());
        assert!(encode_relative_formula_key("=VLOOKUP(A3,[1]Prices!$A$1:$D$99,3,FALSE)", 2, 4, &mut k2).is_none());
        assert!(relative_key_opts("SUM(Table1[Amount])", 2, 4, true, true, &mut k2).is_none());
        assert!(relative_key_opts("[1]!Rate*A2", 1, 4, true, true, &mut k2).is_none());
        let key_row = |src: &str, row: u32| {
            with_shifted(src, row, 4, |node, dr, _| match node {
                Node::Func(_, args) => match &args[0] {
                    Node::Ref(r) if !r.row_abs => r.row + dr,
                    _ => -1,
                },
                _ => -1,
            })
            .unwrap()
        };
        assert_eq!(key_row("VLOOKUP(A2,[1]Prices!$A$1:$D$99,3,FALSE)", 1), 1);
        assert_eq!(key_row("VLOOKUP(A9,[1]Prices!$A$1:$D$99,3,FALSE)", 8), 8);
    }

    #[test]
    fn lookup_summaries_list_only_key_and_result_lines() {
        let spans = |src: &str, row: u32, col: u32| {
            with_shifted(src, row, col, |node, dr, dc| match summarize_template_refs(node) {
                TemplateRefSummary::Simple { spans, .. } => {
                    spans.iter().map(|s| s.resolve(dr, dc)).collect::<Vec<_>>()
                }
                TemplateRefSummary::Complex => Vec::new(),
            })
            .unwrap()
        };
        let v = spans("VLOOKUP(A2,Data!$B$1:$Z$500,4,FALSE)", 1, 0);
        assert_eq!(v, vec![(1, 0, 1, 0), (0, 1, 499, 1), (0, 4, 499, 4)]);
        // Relative tables shift with the cell; index 1 keeps only the key column.
        let v = spans("VLOOKUP(A7,C7:F20,1)", 6, 7);
        assert_eq!(v, vec![(6, 0, 6, 0), (6, 2, 19, 2)]);
        let v = spans("HLOOKUP(5,$A$1:$K$9,3,0)", 0, 12);
        assert_eq!(v, vec![(0, 0, 0, 10), (2, 0, 2, 10)]);
        // Shift-invariant static expressions (`1+1`, `COLUMN($C$1)`, `COLUMNS($A$1:$C$1)`) narrow too.
        assert_eq!(
            spans("VLOOKUP(A2,B1:C9,1+1,FALSE)", 1, 0),
            vec![(1, 0, 1, 0), (0, 1, 8, 1), (0, 2, 8, 2)]
        );
        assert_eq!(
            spans("VLOOKUP(A2,Data!$B$1:$Z$500,COLUMN($D$1),FALSE)", 1, 0),
            vec![(1, 0, 1, 0), (0, 1, 499, 1), (0, 4, 499, 4)]
        );
        assert_eq!(
            spans("VLOOKUP(A2,Data!$B$1:$Z$500,COLUMNS($A$1:$D$1),FALSE)", 1, 0),
            vec![(1, 0, 1, 0), (0, 1, 499, 1), (0, 4, 499, 4)]
        );
        // Shift-dependent `COLUMN(B1)` / `COLUMNS($A$1:B1)` route to `Complex` for exact per-cell narrowing.
        assert!(spans("VLOOKUP(A2,Data!$B$1:$Z$500,COLUMN(D1),FALSE)", 1, 0).is_empty());
        assert!(spans("VLOOKUP(A2,Data!$B$1:$Z$500,COLUMNS($A$1:D1),FALSE)", 1, 0).is_empty());
        // Out-of-range, dynamic, mixed-anchor, or non-integer indexes keep the whole table.
        assert_eq!(spans("VLOOKUP(A2,B1:C9,3,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,B1:C9,D1+1,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,$B1:C9,2,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,B1:C9,2.5,FALSE)", 1, 0)[1], (0, 1, 8, 2));
    }

    #[test]
    fn tls_recent_hits_avoid_shared_arc_refcount_bounce_and_survive_unique_stream() {
        // Run on a dedicated thread with a test-unique formula so concurrent tests in the
        // same binary cannot alter this template's `Arc::strong_count`.
        std::thread::spawn(|| {
            let hot0: Arc<str> = Arc::from("=IF(A1>0,A1+7391,0)");
            let hot1: Arc<str> = Arc::from("=IF(A2>0,A2+7391,0)");
            let hot2: Arc<str> = Arc::from("=IF(A3>0,A3+7391,0)");
            // 1st sight records hash in `seen_hashes`, 2nd sight admits to `RECENT`.
            with_eval_arc(&hot0, 1, 0, |_, _, _, _| ()).unwrap();
            with_eval_arc(&hot1, 2, 0, |_, _, _, _| ()).unwrap();

            let tpl = template("IF(A1>0,A1+7391,0)", 1, 0).unwrap();
            let base_rc = Arc::strong_count(&tpl);

            // TLS hit must borrow via thread-local `Rc<Arc<Template>>` without bumping shared Arc refcount.
            let during_rc = with_ref_summary_arc(&hot2, 3, 0, |_, _, dr, dc| {
                assert_eq!((dr, dc), (2, 0));
                // Also verify nested re-entrant call does not trigger RefCell BorrowMutError!
                with_plan_arc(&hot1, 2, 0, |_, _, inner_dr, inner_dc, kind| {
                    assert_eq!((inner_dr, inner_dc), (1, 0));
                    assert_eq!(kind, ScalarKind::SameSheet);
                })
                .unwrap();
                Arc::strong_count(&tpl)
            })
            .unwrap();
            assert_eq!(
                during_rc, base_rc,
                "TLS hit must not bump shared Arc<Template> refcount during callback"
            );

            // Stream 1,500 one-shot unique-literal VLOOKUPs through this thread; scan-resistant
            // admission must keep the hot template pinned in `RECENT` with zero Arc refcount bump.
            for i in 0..1_500u32 {
                let f: Arc<str> = Arc::from(format!(
                    "=IF(Sheet1!A{}>0,VLOOKUP({},Sheet1!$A$1:$C$5000,3,FALSE),0)",
                    i + 1,
                    i + 90_000
                ));
                with_plan_arc(&f, i, 0, |summary, _, _, _, kind| {
                    assert_eq!(kind, ScalarKind::None);
                    assert!(matches!(summary, TemplateRefSummary::Simple { .. }));
                })
                .unwrap();
            }

            let post_stream_rc = with_eval_arc(&hot2, 3, 0, |_, _, _, kind| {
                assert_eq!(kind, ScalarKind::SameSheet);
                Arc::strong_count(&tpl)
            })
            .unwrap();
            assert_eq!(
                post_stream_rc, base_rc,
                "hot template must survive streaming unique-literal formulas in TLS RECENT"
            );

            // Shared Arc<str> (`strong_count > 1`) uses PTR_CACHE cleanly and releases after drop.
            let shared_a: Arc<str> = Arc::from("=IF(B1>0,B1+2,0)");
            let shared_b = Arc::clone(&shared_a);
            with_eval_arc(&shared_a, 1, 1, |_, _, _, kind| {
                assert_eq!(kind, ScalarKind::SameSheet);
            })
            .unwrap();
            with_eval_arc(&shared_b, 1, 1, |_, _, _, kind| {
                assert_eq!(kind, ScalarKind::SameSheet);
            })
            .unwrap();
            drop(shared_a);
            drop(shared_b);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn partial_shard_eviction_preserves_tls_pinned_templates() {
        let mut cache = Cache::default();
        let pinned_key: Box<[u8]> = b"pinned-hot-template".to_vec().into_boxed_slice();
        let pinned_tpl = Arc::new(Template::from_node(Arc::new(parse("A1+1").unwrap()), 0, 1));
        // Hold an extra strong ref simulating a worker thread's TLS `RECENT` entry.
        let _tls_pin = Arc::clone(&pinned_tpl);
        cache.relative.insert(pinned_key.clone(), pinned_tpl);

        let dummy_node = Arc::new(parse("B1+1").unwrap());
        for i in 0..PER_SHARD {
            let k: Box<[u8]> = format!("cold-{i}").into_bytes().into_boxed_slice();
            let t = Arc::new(Template::from_node(Arc::clone(&dummy_node), i as u32, 0));
            cache.relative.insert(k, t);
        }
        assert!(cache.relative.len() >= PER_SHARD);
        evict_relative_if_full(&mut cache);
        assert!(
            cache.relative.len() <= PER_SHARD / 2 + 1,
            "partial eviction should bring shard down near PER_SHARD/2, got {}",
            cache.relative.len()
        );
        assert!(
            cache.relative.contains_key(pinned_key.as_ref()),
            "TLS-pinned hot template must survive bounded partial eviction"
        );
    }

    /// F17: `clear_tls()` releases all thread-local compilation caches (including `Weak<str>`
    /// slots in `PTR_CACHE` / `SHARED_TPL_CACHE`, `RECENT`, `EVAL_HANDOFF`, and `SHIFTED`),
    /// and global cache trim/clear reclaims cold shards without dropping active templates.
    #[test]
    fn clear_tls_and_global_cache_cleanup_release_weak_refs_and_cold_shards() {
        std::thread::spawn(|| {
            let shared_a: Arc<str> = Arc::from("=IF(C1>0,C1+9182,0)");
            let _shared_b = Arc::clone(&shared_a);
            with_eval_arc(&shared_a, 1, 2, |_, _, _, _| ()).unwrap();
            assert!(
                Arc::weak_count(&shared_a) > 0,
                "PTR_CACHE must hold a Weak<str> before clear_tls"
            );

            // Populate SHARED_TPL_CACHE via FormulaRef::Shared.
            let shared_tpl = Arc::new(
                crate::refs::SharedFormulaTemplate::compile("SUM(A1:A5)"),
            );
            let master = Arc::clone(shared_tpl.master_arc());
            let fref = crate::store::FormulaRef::Shared {
                template: &shared_tpl,
                dr: 2,
                dc: 0,
            };
            with_shifted_ref(fref, 2, 0, |_, _, _| ()).unwrap();
            assert!(
                Arc::weak_count(&master) > 0,
                "SHARED_TPL_CACHE must hold a Weak<str> before clear_tls"
            );

            // Populate SHIFTED via `with_node` at a shifted coordinate.
            with_node("A1+9182", 1, 0, |_| ()).unwrap();
            with_node("A2+9182", 2, 0, |_| ()).unwrap();
            assert!(SHIFTED.with_borrow(|s| !s.is_empty()));

            // Populate RECENT via two sightings of a relative template.
            let rel1: Arc<str> = Arc::from("=D1+9182");
            let rel2: Arc<str> = Arc::from("=D2+9182");
            with_eval_arc(&rel1, 1, 3, |_, _, _, _| ()).unwrap();
            with_eval_arc(&rel2, 2, 3, |_, _, _, _| ()).unwrap();

            clear_tls();

            assert_eq!(Arc::weak_count(&shared_a), 0, "PTR_CACHE weak ref must be released");
            assert_eq!(Arc::weak_count(&master), 0, "SHARED_TPL_CACHE weak ref must be released");
            assert!(SHIFTED.with_borrow(|s| s.is_empty()), "SHIFTED must be empty");
            assert!(EVAL_HANDOFF.with_borrow(|s| s.is_none()), "EVAL_HANDOFF must be empty");
            let recent_non_empty = RECENT.with_borrow(|r| {
                r.buckets
                    .iter()
                    .flat_map(|b| b.ways.iter())
                    .filter(|w| w.tpl.is_some())
                    .count()
            });
            assert_eq!(recent_non_empty, 0, "RECENT must be empty after clear_tls");
        })
        .join()
        .unwrap();

        // Verify shard trim keeps pinned templates while reclaiming cold entries, and clear empties all.
        let mut shard = Cache::default();
        let node = Arc::new(parse("A1+1").unwrap());
        let pinned_tpl = Arc::new(Template::from_node(Arc::clone(&node), 0, 0));
        let _pin = Arc::clone(&pinned_tpl);
        shard.relative.insert(b"pinned".to_vec().into_boxed_slice(), pinned_tpl);
        for i in 0..120usize {
            let k: Box<[u8]> = format!("cold-rel-{i}").into_bytes().into_boxed_slice();
            shard
                .relative
                .insert(k, Arc::new(Template::from_node(Arc::clone(&node), i as u32, 0)));
            shard.exact.insert(
                Arc::from(format!("exact-{i}")),
                ExactEntry::Err(ErrKind::Value),
            );
        }
        trim_cache_shard_cold(&mut shard, 32, 64);
        assert!(shard.exact.len() <= 32);
        assert!(shard.relative.len() <= 64);
        assert!(shard.relative.contains_key(b"pinned".as_slice()));
        clear_cache_shard(&mut shard);
        assert!(shard.exact.is_empty());
        assert!(shard.relative.is_empty());
    }
}
