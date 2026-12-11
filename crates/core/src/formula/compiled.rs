//! Bounded syntax-only caches. Syntax never captures a workbook, evaluation state or a date system.
use super::fxhash::{FxHashMap, fx_hash_one};
use super::{ErrKind, FValue, Node, RefExpr, bin_scalar, parse, parse_a1, parse_normalized};
use std::{
    cell::RefCell,
    sync::{Arc, LazyLock, RwLock, Weak},
};

type Parsed = Result<Arc<Node>, ErrKind>;
const MAX_SOURCE: usize = 2048;
const SHARDS: usize = 64;
const PER_SHARD: usize = 2048;
/// 32 buckets × 2-way associative = 64 TLS relative template slots (O(1) lookup, zero Vec shifts,
/// no thrashing on wide 15–40 formula-column sheets).
const TLS_BUCKETS: usize = 32;
const TLS_PTR_SLOTS: usize = 256;

#[derive(Clone)]
struct ExactEntry {
    parsed: Parsed,
    scalar: bool,
    cross_scalar: bool,
    ref_summary: TemplateRefSummary,
}

impl ExactEntry {
    fn from_parsed(parsed: Parsed) -> Self {
        match &parsed {
            Ok(node) => Self {
                scalar: projectable(node, false),
                cross_scalar: projectable(node, true),
                ref_summary: summarize_template_refs(node),
                parsed,
            },
            Err(_) => Self {
                parsed,
                scalar: false,
                cross_scalar: false,
                ref_summary: TemplateRefSummary::Complex,
            },
        }
    }
}

#[derive(Default)]
struct Cache {
    exact: FxHashMap<Arc<str>, ExactEntry>,
    relative: FxHashMap<Vec<u8>, Arc<Template>>,
}

static CACHE: LazyLock<[RwLock<Cache>; SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| RwLock::new(Cache::default())));

#[inline]
fn shard<T: std::hash::Hash + ?Sized>(key: &T) -> &'static RwLock<Cache> {
    &CACHE[(fx_hash_one(key) as usize) & (SHARDS - 1)]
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
    let Node::Number(index) = args[2] else {
        return None;
    };
    if !index.is_finite() || index.fract() != 0.0 || index < 1.0 {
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
    let extent = (last - first + 1) as f64;
    if index > extent {
        return None;
    }
    Some(LookupNarrowing {
        a,
        b,
        offset: index as i64 - 1,
        vertical,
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
                    for (i, a) in args.iter().enumerate() {
                        if i == 1 {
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

struct TlsBucket {
    ways: [Option<(u64, Box<[u8]>, Arc<Template>)>; 2],
}

impl Default for TlsBucket {
    fn default() -> Self {
        Self { ways: [None, None] }
    }
}

struct RecentTemplates {
    buckets: Box<[TlsBucket]>,
    scratch: Vec<u8>,
}

impl Default for RecentTemplates {
    fn default() -> Self {
        Self {
            buckets: (0..TLS_BUCKETS).map(|_| TlsBucket::default()).collect(),
            scratch: Vec::with_capacity(128),
        }
    }
}

impl RecentTemplates {
    #[inline]
    fn lookup_scratch(&mut self, hash: u64) -> Option<Arc<Template>> {
        let key = self.scratch.as_slice();
        let b = &mut self.buckets[(hash as usize) & (TLS_BUCKETS - 1)];
        if let Some((h0, k0, t0)) = &b.ways[0]
            && *h0 == hash
            && k0.as_ref() == key
        {
            return Some(t0.clone());
        }
        if let Some((h1, k1, t1)) = &b.ways[1]
            && *h1 == hash
            && k1.as_ref() == key
        {
            let tpl = t1.clone();
            b.ways.swap(0, 1);
            return Some(tpl);
        }
        None
    }

    #[inline]
    fn insert(&mut self, hash: u64, key: &[u8], tpl: Arc<Template>) {
        let b = &mut self.buckets[(hash as usize) & (TLS_BUCKETS - 1)];
        let entry = Some((hash, Box::<[u8]>::from(key), tpl));
        b.ways[1] = b.ways[0].take();
        b.ways[0] = entry;
    }
}

#[derive(Clone)]
enum CachedCompiled {
    Exact(Arc<Node>, bool, bool, TemplateRefSummary),
    Shifted {
        template: Arc<Template>,
        dr: i64,
        dc: i64,
    },
    Err(ErrKind),
}

struct PtrSlot {
    ptr: usize,
    weak: Weak<str>,
    entry: CachedCompiled,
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
    fn get(&self, formula: &Arc<str>) -> Option<CachedCompiled> {
        let ptr = Arc::as_ptr(formula) as *const u8 as usize;
        let slot = self.slots[Self::slot_idx(ptr)].as_ref()?;
        if slot.ptr == ptr && slot.weak.strong_count() > 0 {
            Some(slot.entry.clone())
        } else {
            None
        }
    }

    #[inline]
    fn put(&mut self, formula: &Arc<str>, entry: CachedCompiled) {
        let ptr = Arc::as_ptr(formula) as *const u8 as usize;
        self.slots[Self::slot_idx(ptr)] = Some(PtrSlot {
            ptr,
            weak: Arc::downgrade(formula),
            entry,
        });
    }
}

thread_local! {
    static RECENT: RefCell<RecentTemplates> = RefCell::new(RecentTemplates::default());
    static PTR_CACHE: RefCell<TlsPtrCache> = RefCell::new(TlsPtrCache::default());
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
            return Some(tpl);
        }
        let sh = &CACHE[(hash as usize) & (SHARDS - 1)];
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
                    .and_then(|e| e.parsed.as_ref().ok().cloned());
                let node = match exact_hit {
                    Some(n) => n,
                    None => parse_body(src).ok()?,
                };
                let value = Arc::new(Template::from_node(node, row, col));
                let mut cache = sh.write().unwrap();
                if let Some(existing) = cache.relative.get(recent.scratch.as_slice()) {
                    existing.clone()
                } else {
                    if cache.relative.len() >= PER_SHARD {
                        cache.relative.clear();
                    }
                    cache
                        .relative
                        .entry(recent.scratch.clone())
                        .or_insert(value)
                        .clone()
                }
            }
        };
        let key_ref = recent.scratch.as_slice();
        let b = &mut recent.buckets[(hash as usize) & (TLS_BUCKETS - 1)];
        let entry = Some((hash, Box::<[u8]>::from(key_ref), tpl.clone()));
        b.ways[1] = b.ways[0].take();
        b.ways[0] = entry;
        Some(tpl)
    })
}

/// Fast resolution returning either an exact `Arc<Node>` or a `(Template, dr, dc)` pair
/// without mutating or cloning the AST.
fn resolve_compiled(src: &str, row: u32, col: u32) -> CachedCompiled {
    if src.len() > MAX_SOURCE {
        return match parse_body(src) {
            Ok(node) => {
                let s = projectable(&node, false);
                let cs = projectable(&node, true);
                let summary = summarize_template_refs(&node);
                CachedCompiled::Exact(node, s, cs, summary)
            }
            Err(e) => CachedCompiled::Err(e),
        };
    }

    // 1. Lock-free 64-slot 2-way TLS relative cache -> global `rel_sh` BEFORE `exact_sh` (zero `Vec<u8>` clone on hit!)
    let rel_probe = RECENT.with_borrow_mut(|recent| {
        if relative_key_opts(src, row, col, true, true, &mut recent.scratch).is_none() {
            return None;
        }
        let hash = fx_hash_one(recent.scratch.as_slice());
        if let Some(tpl) = recent.lookup_scratch(hash) {
            let dr = i64::from(row) - i64::from(tpl.row);
            let dc = i64::from(col) - i64::from(tpl.col);
            if tpl.offset_valid(dr, dc) {
                return Some(Ok(CachedCompiled::Shifted {
                    template: tpl,
                    dr,
                    dc,
                }));
            }
            return None;
        }
        let rel_sh = &CACHE[(hash as usize) & (SHARDS - 1)];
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
                let key_ref = recent.scratch.as_slice();
                let b = &mut recent.buckets[(hash as usize) & (TLS_BUCKETS - 1)];
                let entry = Some((hash, Box::<[u8]>::from(key_ref), tpl.clone()));
                b.ways[1] = b.ways[0].take();
                b.ways[0] = entry;
                return Some(Ok(CachedCompiled::Shifted {
                    template: tpl,
                    dr,
                    dc,
                }));
            }
            return None;
        }
        Some(Err((hash, recent.scratch.clone())))
    });

    if let Some(Ok(hit)) = rel_probe {
        return hit;
    }

    // 2. Check global exact shard (precomputed scalar/cross_scalar/ref_summary — zero AST re-walk!)
    let exact_sh = shard(src);
    if let Some(entry) = exact_sh.read().unwrap().exact.get(src) {
        return match &entry.parsed {
            Ok(node) => CachedCompiled::Exact(
                node.clone(),
                entry.scalar,
                entry.cross_scalar,
                entry.ref_summary.clone(),
            ),
            Err(e) => CachedCompiled::Err(*e),
        };
    }

    // 3. Cold parse with valid relative key: populate BOTH relative template AND exact cache
    if let Some(Err((hash, rel_key))) = rel_probe {
        let rel_sh = &CACHE[(hash as usize) & (SHARDS - 1)];
        match parse_body(src) {
            Ok(node) => {
                let tpl = Arc::new(Template::from_node(node.clone(), row, col));
                {
                    let mut cache = rel_sh.write().unwrap();
                    if cache.relative.len() >= PER_SHARD {
                        cache.relative.clear();
                    }
                    cache
                        .relative
                        .entry(rel_key.clone())
                        .or_insert_with(|| tpl.clone());
                }
                {
                    let exact_entry = ExactEntry {
                        parsed: Ok(node),
                        scalar: tpl.scalar,
                        cross_scalar: tpl.cross_sheet_scalar,
                        ref_summary: tpl.ref_summary.clone(),
                    };
                    let mut cache = exact_sh.write().unwrap();
                    if cache.exact.len() >= PER_SHARD {
                        cache.exact.clear();
                    }
                    cache
                        .exact
                        .entry(Arc::from(src))
                        .or_insert(exact_entry);
                }
                RECENT.with_borrow_mut(|recent| {
                    recent.insert(hash, rel_key.as_slice(), tpl.clone());
                });
                return CachedCompiled::Shifted {
                    template: tpl,
                    dr: 0,
                    dc: 0,
                };
            }
            Err(e) => {
                let mut cache = exact_sh.write().unwrap();
                if cache.exact.len() >= PER_SHARD {
                    cache.exact.clear();
                }
                cache
                    .exact
                    .entry(Arc::from(src))
                    .or_insert_with(|| ExactEntry::from_parsed(Err(e)));
                return CachedCompiled::Err(e);
            }
        }
    }

    // 4. Non-relative formula: parse and cache in exact shard with precomputed metadata
    let parsed = parse_body(src);
    let entry = ExactEntry::from_parsed(parsed);
    let mut cache = exact_sh.write().unwrap();
    if cache.exact.len() >= PER_SHARD {
        cache.exact.clear();
    }
    let stored = cache.exact.entry(Arc::from(src)).or_insert(entry).clone();
    match stored.parsed {
        Ok(node) => CachedCompiled::Exact(node, stored.scalar, stored.cross_scalar, stored.ref_summary),
        Err(e) => CachedCompiled::Err(e),
    }
}

/// Resolve an `Arc<str>` formula (with or without leading `'='`) using the lock-free TLS
/// pointer cache first, falling back to `resolve_compiled`.
#[inline]
fn resolve_compiled_arc(formula: &Arc<str>, row: u32, col: u32) -> CachedCompiled {
    if Arc::strong_count(formula) > 1 {
        if let Some(hit) = PTR_CACHE.with_borrow(|c| c.get(formula)) {
            return hit;
        }
        let src = formula.strip_prefix('=').unwrap_or(formula);
        let compiled = resolve_compiled(src, row, col);
        PTR_CACHE.with_borrow_mut(|c| c.put(formula, compiled.clone()));
        return compiled;
    }
    let src = formula.strip_prefix('=').unwrap_or(formula);
    resolve_compiled(src, row, col)
}

/// Zero-relocate visitor passing `(&Node, dr, dc)` directly to the caller.
#[inline]
pub(crate) fn with_shifted<T>(
    src: &str,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    match resolve_compiled(src, row, col) {
        CachedCompiled::Exact(node, _, _, _) => Ok(visit(&node, 0, 0)),
        CachedCompiled::Shifted { template, dr, dc } => Ok(visit(&template.node, dr, dc)),
        CachedCompiled::Err(e) => Err(e),
    }
}

/// Zero-relocate visitor for `Arc<str>` formulas using lock-free pointer caching.
#[inline]
pub(crate) fn with_shifted_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    match resolve_compiled_arc(formula, row, col) {
        CachedCompiled::Exact(node, _, _, _) => Ok(visit(&node, 0, 0)),
        CachedCompiled::Shifted { template, dr, dc } => Ok(visit(&template.node, dr, dc)),
        CachedCompiled::Err(e) => Err(e),
    }
}

/// Fast dependency inspection using cached `&TemplateRefSummary` when available.
#[inline]
pub(crate) fn with_ref_summary_arc<T>(
    formula: &Arc<str>,
    row: u32,
    col: u32,
    visit: impl FnOnce(&TemplateRefSummary, &Node, i64, i64) -> T,
) -> Result<T, ErrKind> {
    match resolve_compiled_arc(formula, row, col) {
        CachedCompiled::Exact(node, _, _, summary) => Ok(visit(&summary, &node, 0, 0)),
        CachedCompiled::Shifted { template, dr, dc } => {
            Ok(visit(&template.ref_summary, &template.node, dr, dc))
        }
        CachedCompiled::Err(e) => Err(e),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
    let out = match &compiled {
        CachedCompiled::Exact(node, scalar, cross_scalar, _) => {
            let kind = if *scalar {
                ScalarKind::SameSheet
            } else if *cross_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            if kind == ScalarKind::None {
                None
            } else {
                visit(node, 0, 0, kind)
            }
        }
        CachedCompiled::Shifted { template, dr, dc } => {
            let kind = if template.scalar {
                ScalarKind::SameSheet
            } else if template.cross_sheet_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            if kind == ScalarKind::None {
                None
            } else {
                visit(&template.node, *dr, *dc, kind)
            }
        }
        CachedCompiled::Err(_) => None,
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
        if slot.as_ref().is_some_and(|s| s.ptr == ptr && s.weak.strong_count() > 0) {
            slot.take().map(|s| s.entry)
        } else {
            None
        }
    });
    match handoff.unwrap_or_else(|| resolve_compiled_arc(formula, row, col)) {
        CachedCompiled::Exact(node, scalar, cross_scalar, _) => {
            let kind = if scalar {
                ScalarKind::SameSheet
            } else if cross_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            Ok(visit(&node, 0, 0, kind))
        }
        CachedCompiled::Shifted { template, dr, dc } => {
            let kind = if template.scalar {
                ScalarKind::SameSheet
            } else if template.cross_sheet_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            Ok(visit(&template.node, dr, dc, kind))
        }
        CachedCompiled::Err(e) => Err(e),
    }
}

/// Single-lookup evaluation dispatch for `&str` (used after structured table expansion).
#[inline]
pub(super) fn with_eval_str<T>(
    src: &str,
    row: u32,
    col: u32,
    visit: impl FnOnce(&Node, i64, i64, ScalarKind) -> T,
) -> Result<T, ErrKind> {
    match resolve_compiled(src, row, col) {
        CachedCompiled::Exact(node, scalar, cross_scalar, _) => {
            let kind = if scalar {
                ScalarKind::SameSheet
            } else if cross_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            Ok(visit(&node, 0, 0, kind))
        }
        CachedCompiled::Shifted { template, dr, dc } => {
            let kind = if template.scalar {
                ScalarKind::SameSheet
            } else if template.cross_sheet_scalar {
                ScalarKind::CrossSheet
            } else {
                ScalarKind::None
            };
            Ok(visit(&template.node, dr, dc, kind))
        }
        CachedCompiled::Err(e) => Err(e),
    }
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
        return value.parsed.clone();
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
        return existing.parsed.clone();
    }
    if cache.exact.len() >= PER_SHARD {
        cache.exact.clear();
    }
    cache
        .exact
        .entry(Arc::from(src))
        .or_insert(entry)
        .parsed
        .clone()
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
            out.extend_from_slice(&(i - start).to_le_bytes());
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
            out.extend_from_slice(&(i - start).to_le_bytes());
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
            out.extend_from_slice(&(i - start).to_le_bytes());
            out.extend_from_slice(&bytes[start..i]);
            after_bang = true;
            after_3d_or_book_bang = true;
            was_ref = false;
            continue;
        }

        // 4. Whole-row reference `1:3` / `$1:$3` (before numeric literal scan!)
        if extended
            && !need_ref
            && (byte == b'$' || byte.is_ascii_digit())
            && let Some((end, r1, r2, a_abs, b_abs)) = crate::match_rows_bytes(bytes, i)
        {
            if r1 > 1_048_576 || r2 > 1_048_576 {
                return None;
            }
            let r1_0 = i64::from(r1) - 1;
            let r2_0 = i64::from(r2) - 1;
            out.push(2);
            out.push(u8::from(a_abs) | (u8::from(b_abs) << 1));
            out.extend_from_slice(
                &(if a_abs { r1_0 } else { r1_0 - i64::from(row) }).to_le_bytes(),
            );
            out.extend_from_slice(
                &(if b_abs { r2_0 } else { r2_0 - i64::from(row) }).to_le_bytes(),
            );
            // Whole-row expansion uses relative columns A..XFD, so pin template per column (dc == 0).
            out.extend_from_slice(&col.to_le_bytes());
            i = end;
            saw_ref = true;
            was_ref = false;
            after_bang = false;
            after_3d_or_book_bang = false;
            continue;
        }

        // 5. Whole-column reference `A:C` / `$A:$C`
        if extended
            && !need_ref
            && (byte == b'$' || byte.is_ascii_alphabetic())
            && let Some((end, first, second)) = crate::match_cols_bytes(src, i)
        {
            if !col_letters_valid(first) || !col_letters_valid(second) {
                return None;
            }
            out.push(1);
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
            out.extend_from_slice(&(i - start).to_le_bytes());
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
                out.extend_from_slice(&fn_name.len().to_le_bytes());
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
                out.push(0);
                out.push(u8::from(r.row_abs) | (u8::from(r.col_abs) << 1));
                out.extend_from_slice(
                    &(if r.row_abs {
                        r.row
                    } else {
                        r.row - i64::from(row)
                    })
                    .to_le_bytes(),
                );
                out.extend_from_slice(
                    &(if r.col_abs {
                        r.col
                    } else {
                        r.col - i64::from(col)
                    })
                    .to_le_bytes(),
                );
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
                out.extend_from_slice(&word.len().to_le_bytes());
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
        // Out-of-range, computed or mixed-anchor indexes keep the whole table.
        assert_eq!(spans("VLOOKUP(A2,B1:C9,3,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,B1:C9,1+1,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,$B1:C9,2,FALSE)", 1, 0)[1], (0, 1, 8, 2));
        assert_eq!(spans("VLOOKUP(A2,B1:C9,2.5,FALSE)", 1, 0)[1], (0, 1, 8, 2));
    }
}
