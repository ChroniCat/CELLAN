//! 依赖图：记录每条公式引用了哪些区域，用于编辑后的增量重算。
//!
//! 关键设计：
//! 1. 单格引用进入按列有序点表 `points_by_col`，二分查找 `O(log N)`，零行桶哈希探测；
//! 2. 多格区域通过 `AreaId` 全局去重（10 万条公式引用同一 `$A$1:$CV$100000` 仅存 1 份列区间）；
//! 3. 宽区域（列跨度 `c2 - c1 >= 16`，即 ≥17 列，如 `A2:GR2` 或整行引用 `5:5`）对称按行分桶 `wide_by_row`，避免每列展开造成内存爆炸；
//! 3b. `shift >= 6` 的区间桶采用 1-bit Centered Interval Tree 分桶（按 `first` 升序 / `last` 降序双索引），实现精确 `O(log N + K)` 输出敏感查询；
//! 4. `FormulaRefs` 内联存储 0~2 个紧凑 `CompactRect`（20B），消除每条普通公式的独立 `Vec` 堆分配；
//! 5. 所有大型索引容器采用 `Arc` Base + 小增量 Overlay 的 CoW 结构，`Deps::clone()` 为 `O(1)`，
//!    后台持有 `Arc<Deps>` 快照期间 `Arc::make_mut(&mut deps).update_cell(...)` 仅修改单条补丁（`< 0.15 ms`）；
//! 6. 动态数组活跃溢出区与 `#SPILL!` 阻塞监视矩形直接编入依赖图，局部唤醒锚点，消除整簿全量回退。

use super::func_id::FuncId;
use super::fxhash::{FxBuildHasher, FxHashMap, FxHashSet};
use super::{Node, RefExpr};
use std::collections::HashSet;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

pub type CellKey = (usize, u32, u32);

mod snapshot_reads;
pub use snapshot_reads::SnapshotReads;

/// Work needed to bring imported formula caches up to date.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenRecalc {
    Reuse,
    Dirty(Vec<CellKey>),
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub sheet: usize,
    pub r1: i64,
    pub c1: i64,
    pub r2: i64,
    pub c2: i64,
}

impl Rect {
    pub fn contains(&self, key: CellKey) -> bool {
        key.0 == self.sheet
            && key.1 as i64 >= self.r1
            && key.1 as i64 <= self.r2
            && key.2 as i64 >= self.c1
            && key.2 as i64 <= self.c2
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CompactRect {
    pub sheet: u32,
    pub r1: u32,
    pub c1: u32,
    pub r2: u32,
    pub c2: u32,
}

impl CompactRect {
    #[inline]
    fn from_rect(r: Rect) -> Option<Self> {
        if r.r1 > u32::MAX as i64 || r.c1 > u32::MAX as i64 {
            return None;
        }
        let sheet = u32::try_from(r.sheet).ok()?;
        let r1 = r.r1.max(0) as u32;
        let c1 = r.c1.max(0) as u32;
        let r2 = r.r2.max(0).min(u32::MAX as i64) as u32;
        let c2 = r.c2.max(0).min(u32::MAX as i64) as u32;
        (r1 <= r2 && c1 <= c2).then_some(Self {
            sheet,
            r1,
            c1,
            r2,
            c2,
        })
    }

    #[inline]
    pub fn to_rect(self) -> Rect {
        Rect {
            sheet: self.sheet as usize,
            r1: self.r1 as i64,
            c1: self.c1 as i64,
            r2: self.r2 as i64,
            c2: self.c2 as i64,
        }
    }

    #[inline]
    fn is_point(self) -> bool {
        self.r1 == self.r2 && self.c1 == self.c2
    }
}

/// Inline storage for 0..=2 compact rectangles to avoid 1 heap Vec allocation per formula.
#[derive(Clone, Debug, Default)]
pub enum FormulaRefs {
    #[default]
    Empty,
    One(CompactRect),
    Two([CompactRect; 2]),
    Many(Box<[CompactRect]>),
}

impl FormulaRefs {
    fn from_compact(v: Vec<CompactRect>) -> Self {
        match v.len() {
            0 => Self::Empty,
            1 => Self::One(v[0]),
            2 => Self::Two([v[0], v[1]]),
            _ => Self::Many(v.into_boxed_slice()),
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[CompactRect] {
        match self {
            Self::Empty => &[],
            Self::One(r) => std::slice::from_ref(r),
            Self::Two(pair) => pair.as_slice(),
            Self::Many(b) => b,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = Rect> + '_ {
        self.as_slice().iter().copied().map(CompactRect::to_rect)
    }
}

// ============================================================================
// O(1) CoW Base + Small Overlay Containers
// ============================================================================

#[derive(Clone)]
struct CowMap<K, V> {
    base: Arc<FxHashMap<K, V>>,
    overlay: Arc<FxHashMap<K, Option<V>>>,
    len: usize,
}

impl<K, V> Default for CowMap<K, V> {
    fn default() -> Self {
        Self {
            base: Arc::new(FxHashMap::default()),
            overlay: Arc::new(FxHashMap::default()),
            len: 0,
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> CowMap<K, V> {
    fn with_capacity(cap: usize) -> Self {
        Self {
            base: Arc::new(FxHashMap::with_capacity_and_hasher(cap, FxBuildHasher)),
            overlay: Arc::new(FxHashMap::default()),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn get(&self, key: &K) -> Option<&V> {
        if !self.overlay.is_empty()
            && let Some(entry) = self.overlay.get(key)
        {
            return entry.as_ref();
        }
        self.base.get(key)
    }

    #[inline]
    fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    fn maybe_flush(&mut self) {
        let ov_len = self.overlay.len();
        if ov_len == 0 {
            return;
        }
        let unshared = Arc::strong_count(&self.base) == 1;
        if ov_len >= 2048 || (unshared && ov_len >= 256) {
            let base = Arc::make_mut(&mut self.base);
            let ov = std::mem::take(Arc::make_mut(&mut self.overlay));
            for (k, v_opt) in ov {
                match v_opt {
                    Some(v) => {
                        base.insert(k, v);
                    }
                    None => {
                        base.remove(&k);
                    }
                }
            }
            self.len = base.len();
        }
    }

    fn insert(&mut self, key: K, val: V) -> Option<V> {
        if self.overlay.is_empty() && Arc::strong_count(&self.base) == 1 {
            let base = Arc::get_mut(&mut self.base).unwrap();
            let old = base.insert(key, val);
            if old.is_none() {
                self.len += 1;
            }
            return old;
        }
        let old = {
            let ov = Arc::make_mut(&mut self.overlay);
            if let Some(slot) = ov.get_mut(&key) {
                let prev = slot.replace(val);
                if prev.is_none() {
                    self.len += 1;
                }
                prev
            } else {
                let prev = self.base.get(&key).cloned();
                if prev.is_none() {
                    self.len += 1;
                }
                ov.insert(key, Some(val));
                prev
            }
        };
        self.maybe_flush();
        old
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        if self.overlay.is_empty() && Arc::strong_count(&self.base) == 1 {
            let base = Arc::get_mut(&mut self.base).unwrap();
            let old = base.remove(key);
            if old.is_some() {
                self.len -= 1;
            }
            return old;
        }
        // Fast bail-out if absent from both overlay and base (avoids cloning overlay)
        if !self.overlay.contains_key(key) && !self.base.contains_key(key) {
            return None;
        }
        let old = {
            let ov = Arc::make_mut(&mut self.overlay);
            if let Some(slot) = ov.get_mut(key) {
                let prev = slot.take();
                if prev.is_some() {
                    self.len -= 1;
                }
                prev
            } else {
                let prev = self.base.get(key).cloned();
                if prev.is_some() {
                    ov.insert(key.clone(), None);
                    self.len -= 1;
                }
                prev
            }
        };
        self.maybe_flush();
        old
    }

    /// Mutate an existing entry or insert a default value, copying ONLY that single entry
    /// into `overlay` when `base` is shared with another snapshot.
    fn get_or_default_mut(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        if self.overlay.is_empty() && Arc::strong_count(&self.base) == 1 {
            let base = Arc::get_mut(&mut self.base).unwrap();
            let mut inserted = false;
            let entry = base.entry(key).or_insert_with(|| {
                inserted = true;
                V::default()
            });
            if inserted {
                self.len += 1;
            }
            return entry;
        }
        let ov = Arc::make_mut(&mut self.overlay);
        let slot = ov.entry(key.clone()).or_insert_with(|| {
            match self.base.get(&key) {
                Some(v) => Some(v.clone()),
                None => {
                    self.len += 1;
                    Some(V::default())
                }
            }
        });
        if slot.is_none() {
            self.len += 1;
            *slot = Some(V::default());
        }
        slot.as_mut().unwrap()
    }

    fn flush_into_base(&mut self) {
        if self.overlay.is_empty() {
            return;
        }
        let base = Arc::make_mut(&mut self.base);
        let ov = std::mem::take(Arc::make_mut(&mut self.overlay));
        for (k, v_opt) in ov {
            match v_opt {
                Some(v) => {
                    base.insert(k, v);
                }
                None => {
                    base.remove(&k);
                }
            }
        }
        self.len = base.len();
    }

    fn base_mut_flushed(&mut self) -> &mut FxHashMap<K, V> {
        self.flush_into_base();
        Arc::make_mut(&mut self.base)
    }

    fn keys(&self) -> impl Iterator<Item = &K> + '_ {
        let base_keys = self
            .base
            .keys()
            .filter(|k| self.overlay.is_empty() || !self.overlay.contains_key(*k));
        let ov_keys = self
            .overlay
            .iter()
            .filter_map(|(k, v)| v.is_some().then_some(k));
        base_keys.chain(ov_keys)
    }

    fn iter(&self) -> impl Iterator<Item = (&K, &V)> + '_ {
        let base_it = self
            .base
            .iter()
            .filter(|(k, _)| self.overlay.is_empty() || !self.overlay.contains_key(*k));
        let ov_it = self
            .overlay
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|val| (k, val)));
        base_it.chain(ov_it)
    }
}

#[derive(Clone)]
struct CowSet<K> {
    inner: CowMap<K, ()>,
}

impl<K> Default for CowSet<K> {
    fn default() -> Self {
        Self {
            inner: CowMap::default(),
        }
    }
}

impl<K: Eq + Hash + Clone> CowSet<K> {
    #[inline]
    fn len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[inline]
    fn contains(&self, key: &K) -> bool {
        self.inner.contains_key(key)
    }

    #[inline]
    fn insert(&mut self, key: K) -> bool {
        self.inner.insert(key, ()).is_none()
    }

    #[inline]
    fn remove(&mut self, key: &K) -> bool {
        self.inner.remove(key).is_some()
    }

    #[inline]
    fn iter(&self) -> impl Iterator<Item = &K> + '_ {
        self.inner.keys()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CompactCellKey {
    sheet: u32,
    row: u32,
    col: u32,
}

impl CompactCellKey {
    #[inline]
    fn from_key(k: CellKey) -> Self {
        Self {
            sheet: k.0 as u32,
            row: k.1,
            col: k.2,
        }
    }

    #[inline]
    fn to_key(self) -> CellKey {
        (self.sheet as usize, self.row, self.col)
    }
}

/// Zero-copy borrowed slice view of a formula cell's dependency rectangles.
#[derive(Clone, Copy, Debug)]
pub struct FormulaRefsView<'a>(&'a [CompactRect]);

impl<'a> FormulaRefsView<'a> {
    #[inline]
    pub fn as_slice(&self) -> &'a [CompactRect] {
        self.0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = Rect> + 'a {
        self.0.iter().copied().map(CompactRect::to_rect)
    }
}

/// Public CoW wrapper for `Deps::refs` backed by a flat CSR base (sharing `base_keys`
/// with `SlotTable::base` for zero HashMap overhead) plus a small CoW overlay for edits.
#[derive(Clone, Default)]
pub struct RefMap {
    base_keys: Arc<Vec<CompactCellKey>>,
    base_len: usize,
    base_offsets: Arc<Vec<u32>>,
    base_rects: Arc<Vec<CompactRect>>,
    overlay: Arc<FxHashMap<CellKey, Option<FormulaRefs>>>,
    len: usize,
}

impl RefMap {
    fn from_csr(
        base_keys: Arc<Vec<CompactCellKey>>,
        base_len: usize,
        base_offsets: Vec<u32>,
        base_rects: Vec<CompactRect>,
    ) -> Self {
        Self {
            base_keys,
            base_len,
            base_offsets: Arc::new(base_offsets),
            base_rects: Arc::new(base_rects),
            overlay: Arc::new(FxHashMap::default()),
            len: base_len,
        }
    }

    #[inline]
    fn find_base_idx(&self, key: CellKey) -> Option<usize> {
        if self.base_len == 0 {
            return None;
        }
        let ck = CompactCellKey::from_key(key);
        self.base_keys[..self.base_len].binary_search(&ck).ok()
    }

    #[inline]
    pub fn get(&self, key: &CellKey) -> Option<FormulaRefsView<'_>> {
        if !self.overlay.is_empty()
            && let Some(entry) = self.overlay.get(key)
        {
            return entry.as_ref().map(|r| FormulaRefsView(r.as_slice()));
        }
        let idx = self.find_base_idx(*key)?;
        let s = self.base_offsets[idx] as usize;
        let e = self.base_offsets[idx + 1] as usize;
        Some(FormulaRefsView(&self.base_rects[s..e]))
    }

    #[inline]
    pub fn contains_key(&self, key: &CellKey) -> bool {
        self.get(key).is_some()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn keys(&self) -> impl Iterator<Item = CellKey> + '_ {
        let base_keys = (0..self.base_len)
            .map(|i| self.base_keys[i].to_key())
            .filter(|k| self.overlay.is_empty() || !self.overlay.contains_key(k));
        let ov_keys = self
            .overlay
            .iter()
            .filter_map(|(&k, v)| v.is_some().then_some(k));
        base_keys.chain(ov_keys)
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (CellKey, FormulaRefsView<'_>)> + '_ {
        let base_it = (0..self.base_len).filter_map(|i| {
            let k = self.base_keys[i].to_key();
            if !self.overlay.is_empty() && self.overlay.contains_key(&k) {
                return None;
            }
            let s = self.base_offsets[i] as usize;
            let e = self.base_offsets[i + 1] as usize;
            Some((k, FormulaRefsView(&self.base_rects[s..e])))
        });
        let ov_it = self
            .overlay
            .iter()
            .filter_map(|(&k, v)| v.as_ref().map(|r| (k, FormulaRefsView(r.as_slice()))));
        base_it.chain(ov_it)
    }

    fn insert(&mut self, key: CellKey, val: FormulaRefs) {
        let existed = self.contains_key(&key);
        if !existed {
            self.len += 1;
        }
        Arc::make_mut(&mut self.overlay).insert(key, Some(val));
    }

    fn remove_len(&mut self, key: &CellKey) -> Option<usize> {
        if !self.overlay.is_empty()
            && let Some(entry) = self.overlay.get(key)
        {
            let old_len = entry.as_ref().map(FormulaRefs::len)?;
            let in_base = self.find_base_idx(*key).is_some();
            let ov = Arc::make_mut(&mut self.overlay);
            if in_base {
                ov.insert(*key, None);
            } else {
                ov.remove(key);
            }
            self.len -= 1;
            return Some(old_len);
        }
        let idx = self.find_base_idx(*key)?;
        let old_len = (self.base_offsets[idx + 1] - self.base_offsets[idx]) as usize;
        Arc::make_mut(&mut self.overlay).insert(*key, None);
        self.len -= 1;
        Some(old_len)
    }

    /// Merge the CSR base and CoW `overlay` into a fresh flat CSR base and clear `overlay`.
    /// Leaves any cloned snapshot sharing the previous `Arc`s untouched.
    pub fn compact_into_csr(&mut self) {
        if self.overlay.is_empty() {
            return;
        }
        let mut ov_live: Vec<(CompactCellKey, &[CompactRect])> =
            Vec::with_capacity(self.overlay.len());
        for (&k, v) in self.overlay.iter() {
            if let Some(frefs) = v {
                ov_live.push((CompactCellKey::from_key(k), frefs.as_slice()));
            }
        }
        ov_live.sort_unstable_by_key(|&(ck, _)| ck);

        let est_keys = self.len;
        let mut new_keys: Vec<CompactCellKey> = Vec::with_capacity(est_keys);
        let mut new_offsets: Vec<u32> = Vec::with_capacity(est_keys.saturating_add(1));
        let mut new_rects: Vec<CompactRect> =
            Vec::with_capacity(self.base_rects.len().max(est_keys));

        let mut bi = 0usize;
        let mut oi = 0usize;
        let mut push_one = |ck: CompactCellKey, slice: &[CompactRect]| {
            new_keys.push(ck);
            new_offsets.push(u32::try_from(new_rects.len()).expect("more than 2^32 dep rects"));
            new_rects.extend_from_slice(slice);
        };
        loop {
            while bi < self.base_len {
                let k = self.base_keys[bi].to_key();
                if self.overlay.contains_key(&k) {
                    bi += 1;
                    continue;
                }
                break;
            }
            let base_cand = (bi < self.base_len).then(|| {
                let ck = self.base_keys[bi];
                let s = self.base_offsets[bi] as usize;
                let e = self.base_offsets[bi + 1] as usize;
                (ck, &self.base_rects[s..e])
            });
            let ov_cand = ov_live.get(oi).copied();
            match (base_cand, ov_cand) {
                (Some(b), Some(o)) => {
                    if b.0 < o.0 {
                        push_one(b.0, b.1);
                        bi += 1;
                    } else {
                        push_one(o.0, o.1);
                        oi += 1;
                    }
                }
                (Some(b), None) => {
                    push_one(b.0, b.1);
                    bi += 1;
                }
                (None, Some(o)) => {
                    push_one(o.0, o.1);
                    oi += 1;
                }
                (None, None) => break,
            }
        }
        if !new_keys.is_empty() {
            new_offsets.push(u32::try_from(new_rects.len()).expect("more than 2^32 dep rects"));
        }
        new_keys.shrink_to_fit();
        new_offsets.shrink_to_fit();
        new_rects.shrink_to_fit();
        let new_len = new_keys.len();
        debug_assert_eq!(new_len, self.len);
        self.base_keys = Arc::new(new_keys);
        self.base_len = new_len;
        self.base_offsets = Arc::new(new_offsets);
        self.base_rects = Arc::new(new_rects);
        self.overlay = Arc::new(FxHashMap::default());
        self.len = new_len;
    }

    #[cfg(test)]
    fn overlay_len(&self) -> usize {
        self.overlay.len()
    }
}

#[derive(Clone, Default)]
struct SlotTable {
    base: Arc<Vec<CompactCellKey>>,
    /// Prefix `base[..base_formula_len]` is strictly sorted by `CompactCellKey` (formula slots from `build_index`),
    /// enabling O(log N) base `formula_id` lookup with 0 extra HashMap memory.
    base_formula_len: usize,
    dead_base: Arc<FxHashSet<u32>>,
    extra: Arc<Vec<Option<CompactCellKey>>>,
}

impl SlotTable {
    fn from_sorted_base(base: Arc<Vec<CompactCellKey>>) -> Self {
        let base_formula_len = base.len();
        Self {
            base,
            base_formula_len,
            dead_base: Arc::new(FxHashSet::default()),
            extra: Arc::new(Vec::new()),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.base.len() + self.extra.len()
    }

    #[inline]
    fn get(&self, id: u32) -> Option<CellKey> {
        let idx = id as usize;
        if idx < self.base.len() {
            if !self.dead_base.is_empty() && self.dead_base.contains(&id) {
                None
            } else {
                Some(self.base[idx].to_key())
            }
        } else {
            self.extra
                .get(idx - self.base.len())
                .copied()
                .flatten()
                .map(CompactCellKey::to_key)
        }
    }

    #[inline]
    fn find_base_formula_id(&self, key: CellKey) -> Option<u32> {
        if self.base_formula_len == 0 {
            return None;
        }
        let ck = CompactCellKey::from_key(key);
        let idx = self.base[..self.base_formula_len].binary_search(&ck).ok()?;
        let id = idx as u32;
        if !self.dead_base.is_empty() && self.dead_base.contains(&id) {
            None
        } else {
            Some(id)
        }
    }

    #[inline]
    fn is_live(&self, id: u32) -> bool {
        self.get(id).is_some()
    }

    fn alloc(&mut self, key: CellKey) -> u32 {
        let ck = CompactCellKey::from_key(key);
        if self.extra.is_empty() && Arc::strong_count(&self.base) == 1 {
            let base = Arc::get_mut(&mut self.base).unwrap();
            let id = u32::try_from(base.len()).expect("more than 2^32 indexed formulas");
            base.push(ck);
            return id;
        }
        let extra = Arc::make_mut(&mut self.extra);
        let id =
            u32::try_from(self.base.len() + extra.len()).expect("more than 2^32 indexed formulas");
        extra.push(Some(ck));
        id
    }

    fn tombstone(&mut self, id: u32) -> bool {
        let idx = id as usize;
        if idx < self.base.len() {
            Arc::make_mut(&mut self.dead_base).insert(id)
        } else if let Some(slot) = Arc::make_mut(&mut self.extra).get_mut(idx - self.base.len()) {
            slot.take().is_some()
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct CowVec<T> {
    base: Arc<Vec<T>>,
    overlay: Arc<FxHashMap<usize, T>>,
    extra: Arc<Vec<T>>,
}

impl<T> Default for CowVec<T> {
    fn default() -> Self {
        Self {
            base: Arc::new(Vec::new()),
            overlay: Arc::new(FxHashMap::default()),
            extra: Arc::new(Vec::new()),
        }
    }
}

impl<T: Clone> CowVec<T> {
    #[inline]
    fn len(&self) -> usize {
        self.base.len() + self.extra.len()
    }

    #[inline]
    fn get(&self, idx: usize) -> Option<&T> {
        if idx < self.base.len() {
            if !self.overlay.is_empty()
                && let Some(v) = self.overlay.get(&idx)
            {
                return Some(v);
            }
            Some(&self.base[idx])
        } else {
            self.extra.get(idx - self.base.len())
        }
    }

    fn push(&mut self, val: T) -> usize {
        if self.extra.is_empty() && Arc::strong_count(&self.base) == 1 {
            let base = Arc::get_mut(&mut self.base).unwrap();
            let id = base.len();
            base.push(val);
            return id;
        }
        let extra = Arc::make_mut(&mut self.extra);
        let id = self.base.len() + extra.len();
        extra.push(val);
        id
    }

    fn get_mut(&mut self, idx: usize) -> &mut T {
        if idx < self.base.len() {
            if self.overlay.is_empty() && Arc::strong_count(&self.base) == 1 {
                return &mut Arc::get_mut(&mut self.base).unwrap()[idx];
            }
            let base = &self.base;
            Arc::make_mut(&mut self.overlay)
                .entry(idx)
                .or_insert_with(|| base[idx].clone())
        } else {
            &mut Arc::make_mut(&mut self.extra)[idx - self.base.len()]
        }
    }

    fn flush_into_base(&mut self) {
        if self.overlay.is_empty() && self.extra.is_empty() {
            return;
        }
        let base = Arc::make_mut(&mut self.base);
        let ov = std::mem::take(Arc::make_mut(&mut self.overlay));
        for (i, v) in ov {
            base[i] = v;
        }
        let extra = std::mem::take(Arc::make_mut(&mut self.extra));
        base.extend(extra);
    }

    fn as_mut_slice_flushed(&mut self) -> &mut [T] {
        self.flush_into_base();
        Arc::make_mut(&mut self.base).as_mut_slice()
    }

    fn base_vec_mut_flushed(&mut self) -> &mut Vec<T> {
        self.flush_into_base();
        Arc::make_mut(&mut self.base)
    }
}

// ============================================================================
// Area & Point Indexes
// ============================================================================

/// Multi-cell rectangles with `c2 - c1 >= WIDE_COL_SPAN_THRESHOLD` (i.e. >= 17 columns) are
/// indexed once by row bucket in `wide_by_row` instead of expanding per column into `by_col`,
/// preventing O(rows * cols) memory explosion on wide row-wise formulas such as `=SUM(A2:GR2)`.
const WIDE_COL_SPAN_THRESHOLD: u32 = 16;

/// Small ranges whose endpoints lie inside one 32-row aligned block share `shift = 5`.
/// Any range crossing a 32-row boundary uses exact 1-bit shift `shift = 32 - (first ^ last).leading_zeros()`
/// (`6..=32`), guaranteeing Edelsbrunner's centered interval invariant `first < mid <= last` for
/// `mid = bucket_mid(shift, bin)`.
const LEAF_ROW_SHIFT: u32 = 5;

/// Minimum entries in a `shift >= 6` bucket before building dual sorted centered arrays.
const CENTERED_BUCKET_THRESHOLD: usize = 32;

#[inline]
fn bucket(row: u32, shift: u32) -> u32 {
    row.checked_shr(shift).unwrap_or(0)
}

#[inline]
fn row_bucket(first: u32, last: u32) -> (u32, u32) {
    debug_assert!(first <= last);
    let bits = u32::BITS - (first ^ last).leading_zeros();
    let shift = bits.max(LEAF_ROW_SHIFT);
    (shift, bucket(first, shift))
}

#[inline]
fn shift_mask_bit(shift: u32) -> u32 {
    debug_assert!((LEAF_ROW_SHIFT..=32).contains(&shift));
    1u32 << (shift - LEAF_ROW_SHIFT)
}

#[inline]
fn bucket_mid(shift: u32, bin: u32) -> u32 {
    debug_assert!((6..=32).contains(&shift));
    let prefix = if shift == 32 { 0 } else { bin << shift };
    prefix | (1u32 << (shift - 1))
}

#[derive(Clone, Copy)]
struct AreaInterval {
    area_id: u32,
    first: u32,
    last: u32,
}

#[derive(Clone, Default)]
struct CenteredAreaIndex {
    /// Sorted ascending by `(first, area_id)`. All intervals strictly cross `mid`.
    by_first: Vec<(u32, u32)>,
    /// Sorted descending by `last` (tie-break `area_id` ascending).
    by_last_desc: Vec<(u32, u32)>,
}

#[derive(Clone, Default)]
struct AreaBucket {
    centered: Option<Arc<CenteredAreaIndex>>,
    unsorted: Arc<Vec<AreaInterval>>,
}

impl AreaBucket {
    #[inline]
    fn len(&self) -> usize {
        self.centered.as_ref().map_or(0, |c| c.by_first.len()) + self.unsorted.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn push_bulk(&mut self, entry: AreaInterval) {
        Arc::make_mut(&mut self.unsorted).push(entry);
    }

    #[inline]
    fn push_unsorted(&mut self, entry: AreaInterval, can_center: bool) {
        Arc::make_mut(&mut self.unsorted).push(entry);
        if can_center {
            let base_len = self.centered.as_ref().map_or(0, |c| c.by_first.len());
            let limit = (base_len / 16).clamp(CENTERED_BUCKET_THRESHOLD, 1_024);
            if self.unsorted.len() >= limit {
                self.seal();
            }
        }
    }

    /// Seal `unsorted` into the dual-sorted centered index (only valid for `shift >= 6` buckets).
    fn seal(&mut self) {
        if self.unsorted.is_empty() {
            return;
        }
        if self.centered.is_none() && self.unsorted.len() < CENTERED_BUCKET_THRESHOLD {
            return;
        }
        let unsorted = std::mem::take(Arc::make_mut(&mut self.unsorted));
        let mut new_first: Vec<(u32, u32)> =
            unsorted.iter().map(|e| (e.first, e.area_id)).collect();
        if !new_first.is_sorted() {
            new_first.sort_unstable();
        }
        let mut new_last: Vec<(u32, u32)> = unsorted.iter().map(|e| (e.last, e.area_id)).collect();
        if !new_last.is_sorted_by(|a, b| a.0 > b.0 || (a.0 == b.0 && a.1 <= b.1)) {
            new_last.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }
        let Some(old) = &self.centered else {
            new_first.shrink_to_fit();
            new_last.shrink_to_fit();
            self.centered = Some(Arc::new(CenteredAreaIndex {
                by_first: new_first,
                by_last_desc: new_last,
            }));
            return;
        };
        let mut merged_first = Vec::with_capacity(old.by_first.len() + new_first.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.by_first.len() && j < new_first.len() {
            if old.by_first[i] <= new_first[j] {
                merged_first.push(old.by_first[i]);
                i += 1;
            } else {
                merged_first.push(new_first[j]);
                j += 1;
            }
        }
        merged_first.extend_from_slice(&old.by_first[i..]);
        merged_first.extend_from_slice(&new_first[j..]);

        let mut merged_last = Vec::with_capacity(old.by_last_desc.len() + new_last.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.by_last_desc.len() && j < new_last.len() {
            let ord = new_last[j]
                .0
                .cmp(&old.by_last_desc[i].0)
                .then_with(|| old.by_last_desc[i].1.cmp(&new_last[j].1));
            if ord != std::cmp::Ordering::Greater {
                merged_last.push(old.by_last_desc[i]);
                i += 1;
            } else {
                merged_last.push(new_last[j]);
                j += 1;
            }
        }
        merged_last.extend_from_slice(&old.by_last_desc[i..]);
        merged_last.extend_from_slice(&new_last[j..]);

        self.centered = Some(Arc::new(CenteredAreaIndex {
            by_first: merged_first,
            by_last_desc: merged_last,
        }));
    }

    fn retain_live(&mut self, dead_areas: &FxHashSet<u32>) {
        if let Some(c_arc) = &mut self.centered
            && c_arc
                .by_first
                .iter()
                .any(|&(_, id)| dead_areas.contains(&id))
        {
            let c = Arc::make_mut(c_arc);
            c.by_first.retain(|&(_, id)| !dead_areas.contains(&id));
            c.by_last_desc.retain(|&(_, id)| !dead_areas.contains(&id));
            if c.by_first.is_empty() {
                self.centered = None;
            }
        }
        if self.unsorted.iter().any(|e| dead_areas.contains(&e.area_id)) {
            Arc::make_mut(&mut self.unsorted).retain(|e| !dead_areas.contains(&e.area_id));
        }
    }

    fn query_rows(
        &self,
        shift: u32,
        bin: u32,
        rows: &[CellKey],
        triggered: &mut FxHashSet<u32>,
        mut on_hit: impl FnMut(u32) -> bool,
    ) -> bool {
        if let Some(c) = &self.centered {
            let mid = bucket_mid(shift, bin);
            let split = rows.partition_point(|k| k.1 < mid);
            if split > 0 {
                let max_left = rows[split - 1].1;
                for &(first, area_id) in &c.by_first {
                    if first > max_left {
                        break;
                    }
                    if triggered.insert(area_id) && !on_hit(area_id) {
                        return false;
                    }
                }
            }
            if split < rows.len() {
                let min_right = rows[split].1;
                for &(last, area_id) in &c.by_last_desc {
                    if last < min_right {
                        break;
                    }
                    if triggered.insert(area_id) && !on_hit(area_id) {
                        return false;
                    }
                }
            }
        }
        if !self.unsorted.is_empty() {
            for entry in self.unsorted.iter() {
                if triggered.contains(&entry.area_id) {
                    continue;
                }
                let p = rows.partition_point(|k| k.1 < entry.first);
                if p < rows.len() && rows[p].1 <= entry.last {
                    triggered.insert(entry.area_id);
                    if !on_hit(entry.area_id) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
struct WideInterval {
    area_id: u32,
    r1: u32,
    r2: u32,
    c1: u32,
    c2: u32,
}

#[derive(Clone, Copy)]
struct WideFirstEntry {
    r1: u32,
    c1: u32,
    c2: u32,
    area_id: u32,
}

#[derive(Clone, Copy)]
struct WideLastEntry {
    r2: u32,
    c1: u32,
    c2: u32,
    area_id: u32,
}

#[derive(Clone, Default)]
struct CenteredWideIndex {
    by_first: Vec<WideFirstEntry>,
    by_last_desc: Vec<WideLastEntry>,
}

#[derive(Clone)]
struct WideBucket {
    min_c1: u32,
    max_c2: u32,
    centered: Option<Arc<CenteredWideIndex>>,
    unsorted: Arc<Vec<WideInterval>>,
}

impl Default for WideBucket {
    fn default() -> Self {
        Self {
            min_c1: u32::MAX,
            max_c2: 0,
            centered: None,
            unsorted: Arc::new(Vec::new()),
        }
    }
}

impl WideBucket {
    #[inline]
    fn len(&self) -> usize {
        self.centered.as_ref().map_or(0, |c| c.by_first.len()) + self.unsorted.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn push_bulk(&mut self, entry: WideInterval) {
        self.min_c1 = self.min_c1.min(entry.c1);
        self.max_c2 = self.max_c2.max(entry.c2);
        Arc::make_mut(&mut self.unsorted).push(entry);
    }

    #[inline]
    fn push_unsorted(&mut self, entry: WideInterval, can_center: bool) {
        self.min_c1 = self.min_c1.min(entry.c1);
        self.max_c2 = self.max_c2.max(entry.c2);
        Arc::make_mut(&mut self.unsorted).push(entry);
        if can_center {
            let base_len = self.centered.as_ref().map_or(0, |c| c.by_first.len());
            let limit = (base_len / 16).clamp(CENTERED_BUCKET_THRESHOLD, 1_024);
            if self.unsorted.len() >= limit {
                self.seal();
            }
        }
    }

    fn seal(&mut self) {
        if self.unsorted.is_empty() {
            return;
        }
        if self.centered.is_none() && self.unsorted.len() < CENTERED_BUCKET_THRESHOLD {
            return;
        }
        let unsorted = std::mem::take(Arc::make_mut(&mut self.unsorted));
        let mut new_first: Vec<WideFirstEntry> = unsorted
            .iter()
            .map(|e| WideFirstEntry {
                r1: e.r1,
                c1: e.c1,
                c2: e.c2,
                area_id: e.area_id,
            })
            .collect();
        if !new_first.is_sorted_by_key(|e| (e.r1, e.area_id)) {
            new_first.sort_unstable_by_key(|e| (e.r1, e.area_id));
        }
        let mut new_last: Vec<WideLastEntry> = unsorted
            .iter()
            .map(|e| WideLastEntry {
                r2: e.r2,
                c1: e.c1,
                c2: e.c2,
                area_id: e.area_id,
            })
            .collect();
        if !new_last.is_sorted_by(|a, b| a.r2 > b.r2 || (a.r2 == b.r2 && a.area_id <= b.area_id)) {
            new_last
                .sort_unstable_by(|a, b| b.r2.cmp(&a.r2).then_with(|| a.area_id.cmp(&b.area_id)));
        }
        let Some(old) = &self.centered else {
            new_first.shrink_to_fit();
            new_last.shrink_to_fit();
            self.centered = Some(Arc::new(CenteredWideIndex {
                by_first: new_first,
                by_last_desc: new_last,
            }));
            return;
        };
        let mut merged_first = Vec::with_capacity(old.by_first.len() + new_first.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.by_first.len() && j < new_first.len() {
            let a = old.by_first[i];
            let b = new_first[j];
            if (a.r1, a.area_id) <= (b.r1, b.area_id) {
                merged_first.push(a);
                i += 1;
            } else {
                merged_first.push(b);
                j += 1;
            }
        }
        merged_first.extend_from_slice(&old.by_first[i..]);
        merged_first.extend_from_slice(&new_first[j..]);

        let mut merged_last = Vec::with_capacity(old.by_last_desc.len() + new_last.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.by_last_desc.len() && j < new_last.len() {
            let a = old.by_last_desc[i];
            let b = new_last[j];
            let ord = b
                .r2
                .cmp(&a.r2)
                .then_with(|| a.area_id.cmp(&b.area_id));
            if ord != std::cmp::Ordering::Greater {
                merged_last.push(a);
                i += 1;
            } else {
                merged_last.push(b);
                j += 1;
            }
        }
        merged_last.extend_from_slice(&old.by_last_desc[i..]);
        merged_last.extend_from_slice(&new_last[j..]);

        self.centered = Some(Arc::new(CenteredWideIndex {
            by_first: merged_first,
            by_last_desc: merged_last,
        }));
    }

    fn retain_live(&mut self, dead_areas: &FxHashSet<u32>) {
        let mut changed = false;
        if let Some(c_arc) = &mut self.centered
            && c_arc
                .by_first
                .iter()
                .any(|e| dead_areas.contains(&e.area_id))
        {
            changed = true;
            let c = Arc::make_mut(c_arc);
            c.by_first.retain(|e| !dead_areas.contains(&e.area_id));
            c.by_last_desc.retain(|e| !dead_areas.contains(&e.area_id));
            if c.by_first.is_empty() {
                self.centered = None;
            }
        }
        if self.unsorted.iter().any(|e| dead_areas.contains(&e.area_id)) {
            changed = true;
            Arc::make_mut(&mut self.unsorted).retain(|e| !dead_areas.contains(&e.area_id));
        }
        if changed {
            let mut min_c1 = u32::MAX;
            let mut max_c2 = 0u32;
            if let Some(c) = &self.centered {
                for e in &c.by_first {
                    min_c1 = min_c1.min(e.c1);
                    max_c2 = max_c2.max(e.c2);
                }
            }
            for e in self.unsorted.iter() {
                min_c1 = min_c1.min(e.c1);
                max_c2 = max_c2.max(e.c2);
            }
            self.min_c1 = min_c1;
            self.max_c2 = max_c2;
        }
    }

    fn query_rows(
        &self,
        shift: u32,
        bin: u32,
        col: u32,
        rows: &[CellKey],
        triggered: &mut FxHashSet<u32>,
        mut on_hit: impl FnMut(u32) -> bool,
    ) -> bool {
        if col < self.min_c1 || col > self.max_c2 {
            return true;
        }
        if let Some(c) = &self.centered {
            let mid = bucket_mid(shift, bin);
            let split = rows.partition_point(|k| k.1 < mid);
            if split > 0 {
                let max_left = rows[split - 1].1;
                for e in &c.by_first {
                    if e.r1 > max_left {
                        break;
                    }
                    if col >= e.c1
                        && col <= e.c2
                        && triggered.insert(e.area_id)
                        && !on_hit(e.area_id)
                    {
                        return false;
                    }
                }
            }
            if split < rows.len() {
                let min_right = rows[split].1;
                for e in &c.by_last_desc {
                    if e.r2 < min_right {
                        break;
                    }
                    if col >= e.c1
                        && col <= e.c2
                        && triggered.insert(e.area_id)
                        && !on_hit(e.area_id)
                    {
                        return false;
                    }
                }
            }
        }
        if !self.unsorted.is_empty() {
            for entry in self.unsorted.iter() {
                if col < entry.c1 || col > entry.c2 || triggered.contains(&entry.area_id) {
                    continue;
                }
                let p = rows.partition_point(|k| k.1 < entry.r1);
                if p < rows.len() && rows[p].1 <= entry.r2 {
                    triggered.insert(entry.area_id);
                    if !on_hit(entry.area_id) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

#[derive(Clone, Default)]
struct SharedArea {
    rect: CompactRect,
    subscribers: Arc<Vec<u32>>,
    extra_subscribers: Arc<Vec<u32>>,
}

impl SharedArea {
    fn new(rect: CompactRect, first_sub: u32) -> Self {
        Self {
            rect,
            subscribers: Arc::new(vec![first_sub]),
            extra_subscribers: Arc::new(Vec::new()),
        }
    }

    fn dead(empty_subs: &Arc<Vec<u32>>) -> Self {
        Self {
            rect: CompactRect::default(),
            subscribers: Arc::clone(empty_subs),
            extra_subscribers: Arc::clone(empty_subs),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.subscribers.is_empty() && self.extra_subscribers.is_empty()
    }

    fn push_subscriber(&mut self, formula_id: u32) {
        if self.extra_subscribers.is_empty() && Arc::strong_count(&self.subscribers) == 1 {
            Arc::get_mut(&mut self.subscribers)
                .unwrap()
                .push(formula_id);
            return;
        }
        let extra = Arc::make_mut(&mut self.extra_subscribers);
        extra.push(formula_id);
        if extra.len() >= 256
            || (extra.len() >= 32 && Arc::strong_count(&self.subscribers) == 1)
        {
            let subs = Arc::make_mut(&mut self.subscribers);
            subs.extend_from_slice(extra);
            extra.clear();
        }
    }

    #[inline]
    fn visit_subscribers(&self, emit: &mut impl FnMut(u32) -> bool) -> bool {
        for &sub in self.subscribers.iter() {
            if !emit(sub) {
                return false;
            }
        }
        for &sub in self.extra_subscribers.iter() {
            if !emit(sub) {
                return false;
            }
        }
        true
    }

    fn retain_live_and_remap(&mut self, remap: &[u32]) {
        if !self.extra_subscribers.is_empty() {
            let extra = std::mem::take(Arc::make_mut(&mut self.extra_subscribers));
            Arc::make_mut(&mut self.subscribers).extend(extra);
        }
        let subs = Arc::make_mut(&mut self.subscribers);
        subs.retain_mut(|id| {
            let mapped = remap.get(*id as usize).copied().unwrap_or(u32::MAX);
            if mapped == u32::MAX {
                false
            } else {
                *id = mapped;
                true
            }
        });
        if subs.capacity() > subs.len().saturating_mul(2).max(16) {
            subs.shrink_to_fit();
        }
    }
}

#[derive(Clone, Default)]
struct PointColumn {
    sorted: Arc<Vec<(u32, u32)>>,
    unsorted: Arc<Vec<(u32, u32)>>,
}

impl PointColumn {
    #[inline]
    fn push_bulk(&mut self, row: u32, formula_id: u32) {
        Arc::make_mut(&mut self.unsorted).push((row, formula_id));
    }

    #[inline]
    fn push_unsorted(&mut self, row: u32, formula_id: u32) {
        let unsorted = Arc::make_mut(&mut self.unsorted);
        unsorted.push((row, formula_id));
        // Amortized sealing: the unsorted tail grows with the sorted run (bounded so point
        // queries stay cheap), so N single-cell inserts into one hot column (e.g. 50k
        // `VLOOKUP(A2, ...)` cells all reading column A) cost O(N log N) in total instead of
        // re-sorting and reallocating the whole column every 64 inserts (O(N^2 / 64)).
        let limit = (self.sorted.len() / 16).clamp(64, 1_024);
        if unsorted.len() >= limit {
            self.seal();
        }
    }

    fn seal(&mut self) {
        if self.unsorted.is_empty() {
            return;
        }
        let mut unsorted = std::mem::take(Arc::make_mut(&mut self.unsorted));
        if !unsorted.is_sorted_by_key(|&(r, id)| (r, id)) {
            unsorted.sort_unstable_by_key(|&(row, id)| (row, id));
        }
        unsorted.dedup();
        if self.sorted.is_empty() {
            if unsorted.capacity() > unsorted.len().saturating_mul(2) {
                unsorted.shrink_to_fit();
            }
            self.sorted = Arc::new(unsorted);
            return;
        }
        // Linear merge of two sorted runs: O(N + U) and never deep-clones a sorted run that is
        // still shared with a background snapshot before discarding it.
        let old: &[(u32, u32)] = &self.sorted;
        let mut merged = Vec::with_capacity(old.len() + unsorted.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.len() && j < unsorted.len() {
            match old[i].cmp(&unsorted[j]) {
                std::cmp::Ordering::Less => {
                    merged.push(old[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    merged.push(unsorted[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    merged.push(old[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        merged.extend_from_slice(&old[i..]);
        merged.extend_from_slice(&unsorted[j..]);
        self.sorted = Arc::new(merged);
    }

    fn query_sorted_rows_with_cursor(
        &self,
        rows: &[CellKey],
        cursor: &mut usize,
        mut emit: impl FnMut(u32) -> bool,
    ) -> bool {
        if !self.sorted.is_empty() {
            let sorted = self.sorted.as_slice();
            let mut lo = if *cursor < sorted.len()
                && rows.first().is_some_and(|first| sorted[*cursor].0 <= first.1)
            {
                *cursor
            } else {
                0
            };
            for &(_, r, _) in rows {
                if lo < sorted.len() && sorted[lo].0 < r {
                    // Fast sequential / galloping step for linear column chains (`chain 1M`):
                    // avoids 20-step binary searches when consecutive waves advance by 1 row!
                    let probe = (lo + 4).min(sorted.len() - 1);
                    if sorted[probe].0 >= r {
                        while lo < sorted.len() && sorted[lo].0 < r {
                            lo += 1;
                        }
                    } else {
                        lo += sorted[lo..].partition_point(|&(pr, _)| pr < r);
                    }
                }
                let mut k = lo;
                while k < sorted.len() && sorted[k].0 == r {
                    if !emit(sorted[k].1) {
                        return false;
                    }
                    k += 1;
                }
                lo = k;
            }
            *cursor = lo;
        }
        if !self.unsorted.is_empty() {
            for &(pr, id) in self.unsorted.iter() {
                if rows.binary_search_by_key(&pr, |k| k.1).is_ok() && !emit(id) {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DynamicWatch {
    Empty,
    One(CompactRect),
    Many(Vec<CompactRect>),
}

impl DynamicWatch {
    pub(crate) fn push(&mut self, cr: CompactRect) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(cr);
                true
            }
            Self::One(existing) => {
                if *existing != cr {
                    *self = Self::Many(vec![*existing, cr]);
                    true
                } else {
                    false
                }
            }
            Self::Many(list) => {
                if !list.contains(&cr) {
                    list.push(cr);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn as_slice(&self) -> &[CompactRect] {
        match self {
            Self::Empty => &[],
            Self::One(r) => std::slice::from_ref(r),
            Self::Many(v) => v.as_slice(),
        }
    }
}

/// Lightweight per-recalc recorder for resolved `OFFSET`/`INDIRECT` target rects during full
/// recalculation so `Deps::build_after_recalc*` inherits warm `dynamic_watches` immediately.
#[derive(Default)]
pub(crate) struct DynamicWatchRecorder {
    by_cell: std::cell::RefCell<FxHashMap<CellKey, DynamicWatch>>,
}

impl DynamicWatchRecorder {
    pub(crate) fn clear(&self) {
        self.by_cell.borrow_mut().clear();
    }

    pub(crate) fn clear_cell(&self, key: CellKey) {
        self.by_cell.borrow_mut().remove(&key);
    }

    pub(crate) fn record(
        &self,
        key: CellKey,
        sheet: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        c2: i64,
    ) {
        let Some(cr) = CompactRect::from_rect(Rect {
            sheet,
            r1: r1.min(r2).max(0),
            c1: c1.min(c2).max(0),
            r2: r1.max(r2).max(0),
            c2: c1.max(c2).max(0),
        }) else {
            return;
        };
        let mut map = self.by_cell.borrow_mut();
        match map.get_mut(&key) {
            Some(existing) => {
                existing.push(cr);
            }
            None => {
                map.insert(key, DynamicWatch::One(cr));
            }
        }
    }

    pub(crate) fn into_inner(self) -> FxHashMap<CellKey, DynamicWatch> {
        self.by_cell.into_inner()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DynamicWatchTarget<'a> {
    Deps(&'a Deps),
    Recorder(&'a DynamicWatchRecorder),
}

impl DynamicWatchTarget<'_> {
    #[inline]
    pub(crate) fn clear_dynamic_watch(&self, key: CellKey) {
        match self {
            Self::Deps(d) => d.clear_dynamic_watch(key),
            Self::Recorder(r) => r.clear_cell(key),
        }
    }

    #[inline]
    pub(crate) fn mark_dynamic_evaluated(&self, key: CellKey) {
        if let Self::Deps(d) = self {
            d.mark_dynamic_evaluated(key);
        }
    }

    #[inline]
    pub(crate) fn record_dynamic_watch(
        &self,
        key: CellKey,
        sheet: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        c2: i64,
    ) {
        match self {
            Self::Deps(d) => d.record_dynamic_watch(key, sheet, r1, c1, r2, c2),
            Self::Recorder(r) => r.record(key, sheet, r1, c1, r2, c2),
        }
    }
}

const RECT_WATCHERS_SMALL_LIMIT: usize = 8;

/// Small-inline + O(1) hash-set subscriber collection per watched `CompactRect`,
/// avoiding heap allocations when `M = 1` and eliminating Theta(N^2) `Vec::position`
/// scans when thousands of dynamic formulas share one watched rectangle.
#[derive(Clone, Debug)]
enum RectWatchers {
    One(CellKey),
    Small(Vec<CellKey>),
    Large(Box<FxHashSet<CellKey>>),
}

impl RectWatchers {
    fn push(&mut self, key: CellKey) {
        match self {
            Self::One(existing) => {
                if *existing != key {
                    let first = *existing;
                    *self = Self::Small(vec![first, key]);
                }
            }
            Self::Small(list) => {
                if list.contains(&key) {
                    return;
                }
                if list.len() < RECT_WATCHERS_SMALL_LIMIT {
                    list.push(key);
                } else {
                    let mut set = FxHashSet::with_capacity_and_hasher(
                        list.len() + 8,
                        FxBuildHasher,
                    );
                    set.extend(list.iter().copied());
                    set.insert(key);
                    *self = Self::Large(Box::new(set));
                }
            }
            Self::Large(set) => {
                set.insert(key);
            }
        }
    }

    /// Remove `key` in O(1) amortized time. Returns `true` if no watchers remain.
    fn remove(&mut self, key: CellKey) -> bool {
        match self {
            Self::One(existing) => *existing == key,
            Self::Small(list) => {
                if let Some(pos) = list.iter().position(|&k| k == key) {
                    list.swap_remove(pos);
                }
                if list.len() == 1 {
                    *self = Self::One(list[0]);
                    false
                } else {
                    list.is_empty()
                }
            }
            Self::Large(set) => {
                set.remove(&key);
                if set.is_empty() {
                    return true;
                }
                if set.capacity() > 256 && set.len() <= 4 {
                    let v: Vec<CellKey> = set.iter().copied().collect();
                    *self = if v.len() == 1 {
                        Self::One(v[0])
                    } else {
                        Self::Small(v)
                    };
                }
                false
            }
        }
    }

    #[inline]
    fn visit_all(&self, visit: &mut impl FnMut(CellKey) -> bool) -> bool {
        match self {
            Self::One(k) => visit(*k),
            Self::Small(v) => v.iter().copied().all(visit),
            Self::Large(s) => s.iter().copied().all(visit),
        }
    }
}

#[cfg(test)]
static DYN_WATCH_RECT_CHECKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Spatially indexed inverted table for resolved `OFFSET`/`INDIRECT` target rects:
/// - Single-cell targets are looked up in O(1) directly in `by_rect` (`point_rect_count > 0`).
/// - Narrow multi-cell rects (`c2 - c1 < WIDE_COL_SPAN_THRESHOLD`) are indexed by `(sheet, col, shift, bin)`.
/// - Wide multi-cell rects (`c2 - c1 >= WIDE_COL_SPAN_THRESHOLD`) are indexed by `(sheet, shift, bin)`.
#[derive(Clone, Debug, Default)]
struct DynamicWatchIndex {
    by_cell: FxHashMap<CellKey, DynamicWatch>,
    by_rect: FxHashMap<CompactRect, RectWatchers>,
    point_rect_count: usize,
    narrow_col_shifts: FxHashMap<(u32, u32), u32>,
    narrow_by_col: FxHashMap<(u32, u32, u32, u32), Vec<CompactRect>>,
    wide_sheet_shifts: FxHashMap<u32, u32>,
    wide_by_row: FxHashMap<(u32, u32, u32), Vec<CompactRect>>,
}

impl DynamicWatchIndex {
    fn insert_spatial(&mut self, cr: CompactRect) {
        if cr.is_point() {
            self.point_rect_count += 1;
            return;
        }
        let (shift, bin) = row_bucket(cr.r1, cr.r2);
        let bit = shift_mask_bit(shift);
        if cr.c2 - cr.c1 < WIDE_COL_SPAN_THRESHOLD {
            for col in cr.c1..=cr.c2 {
                *self.narrow_col_shifts.entry((cr.sheet, col)).or_insert(0) |= bit;
                self.narrow_by_col
                    .entry((cr.sheet, col, shift, bin))
                    .or_default()
                    .push(cr);
            }
        } else {
            *self.wide_sheet_shifts.entry(cr.sheet).or_insert(0) |= bit;
            self.wide_by_row
                .entry((cr.sheet, shift, bin))
                .or_default()
                .push(cr);
        }
    }

    fn remove_spatial(&mut self, cr: CompactRect) {
        if self.by_rect.is_empty() {
            self.point_rect_count = 0;
            self.narrow_col_shifts.clear();
            self.narrow_by_col.clear();
            self.wide_sheet_shifts.clear();
            self.wide_by_row.clear();
            return;
        }
        if cr.is_point() {
            self.point_rect_count = self.point_rect_count.saturating_sub(1);
            return;
        }
        let (shift, bin) = row_bucket(cr.r1, cr.r2);
        if cr.c2 - cr.c1 < WIDE_COL_SPAN_THRESHOLD {
            for col in cr.c1..=cr.c2 {
                let key = (cr.sheet, col, shift, bin);
                if let Some(list) = self.narrow_by_col.get_mut(&key) {
                    if let Some(pos) = list.iter().position(|&x| x == cr) {
                        list.swap_remove(pos);
                    }
                    if list.is_empty() {
                        self.narrow_by_col.remove(&key);
                    }
                }
            }
        } else {
            let key = (cr.sheet, shift, bin);
            if let Some(list) = self.wide_by_row.get_mut(&key) {
                if let Some(pos) = list.iter().position(|&x| x == cr) {
                    list.swap_remove(pos);
                }
                if list.is_empty() {
                    self.wide_by_row.remove(&key);
                }
            }
        }
    }

    fn remove(&mut self, key: CellKey) {
        if let Some(old) = self.by_cell.remove(&key) {
            for &cr in old.as_slice() {
                if let Some(watchers) = self.by_rect.get_mut(&cr)
                    && watchers.remove(key)
                {
                    self.by_rect.remove(&cr);
                    self.remove_spatial(cr);
                }
            }
        }
    }

    fn mark_evaluated(&mut self, key: CellKey) {
        self.by_cell.entry(key).or_insert(DynamicWatch::Empty);
    }

    fn record(&mut self, key: CellKey, cr: CompactRect) {
        let added = match self.by_cell.get_mut(&key) {
            Some(existing) => existing.push(cr),
            None => {
                self.by_cell.insert(key, DynamicWatch::One(cr));
                true
            }
        };
        if added {
            match self.by_rect.entry(cr) {
                std::collections::hash_map::Entry::Occupied(mut o) => o.get_mut().push(key),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(RectWatchers::One(key));
                    self.insert_spatial(cr);
                }
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct Deps {
    /// 公式单元格 → 引用区域。CSR 扁平基线（共享 `slots.base` 键表）+ 增量 Overlay。
    pub refs: RefMap,
    /// Post-build formula_id overrides/tombstones (empty after `build_index`; base IDs resolve in O(log N) via `slots.base`).
    formula_ids: CowMap<CellKey, Option<u32>>,
    slots: SlotTable,
    tombstones: usize,
    /// 单格引用列索引：(sheet, col) → 按行有序的 (row, formula_id)
    points_by_col: CowMap<(u32, u32), PointColumn>,
    /// 多格区域共享池：相同矩形仅在列桶/行桶登记一次
    area_map: CowMap<CompactRect, u32>,
    areas: CowVec<SharedArea>,
    /// Free `AreaId` slots reclaimed during compaction for O(1) reuse in `register_area`.
    free_areas: Arc<Vec<u32>>,
    /// 拥有多格区间的 `(sheet, col)` 活跃 `shift` 位图（bit `shift - 5`），跳过无区间列与空闲 shift
    range_col_shifts: CowMap<(u32, u32), u32>,
    /// (表, 列, 行桶位数, 桶号) → AreaBucket（`shift >= 6` 大桶内置双排序 Centered Interval Tree）
    by_col: CowMap<(u32, u32, u32, u32), AreaBucket>,
    /// 拥有宽区域（`c2 - c1 >= 16`）的表活跃 `shift` 位图（bit `shift - 5`），普通表直接跳过
    wide_sheet_shifts: CowMap<u32, u32>,
    /// 宽区域按行分桶索引：(表, 行桶位数, 桶号) → WideBucket
    wide_by_row: CowMap<(u32, u32, u32), WideBucket>,
    /// 动态数组活跃溢出区与 `#SPILL!` 阻塞监视区：anchor -> (watch_formula_id, watch_rect)
    spill_watches: CowMap<CellKey, (u32, CompactRect)>,
    untracked_spill_errors: CowSet<CellKey>,
    has_spill_op_refs: bool,
    volatile: CowSet<CellKey>,
    today_only_cells: CowSet<CellKey>,
    volatile_refs: CowSet<CellKey>,
    visibility: CowSet<CellKey>,
    style_readers: CowSet<CellKey>,
    runtime_refs: CowSet<CellKey>,
    structural_sensitive: CowSet<CellKey>,
    indirect_definitions: CowSet<CellKey>,
    /// Last resolved target rectangle(s) of `OFFSET`/`INDIRECT` cells so edits & spill hops
    /// prune unrelated dynamic formulas in O(unique rects) instead of re-evaluating all dynamic cells.
    dynamic_watches: Arc<std::sync::RwLock<DynamicWatchIndex>>,
    computed_baseline: bool,
    any_empty_cached_formula: bool,
    /// Whole calendar-day serial on which every `TODAY()`-only formula (`today_only_cells`) is
    /// known to hold a result computed that same day (`0` = unknown). While it matches the
    /// current day, unrelated edits skip compound aging formulas such as `=TODAY()-B2`.
    today_eval_day: i64,
    pub rect_count: usize,
}

impl Deps {
    #[inline]
    fn get_formula_id(&self, key: CellKey) -> Option<u32> {
        if !self.formula_ids.is_empty()
            && let Some(&ov) = self.formula_ids.get(&key)
        {
            return ov;
        }
        self.slots.find_base_formula_id(key)
    }

    pub fn empty() -> Self {
        Deps::default()
    }

    /// Static graphs can be shared with a calculation worker. Dynamic formulas
    /// also write watches through a shared reference, including their first evaluation.
    pub fn has_dynamic_references(&self) -> bool {
        !self.volatile_refs.is_empty() || !self.runtime_refs.is_empty()
    }

    /// Clone this dependency graph with an isolated `dynamic_watches` table (`OFFSET`/`INDIRECT`)
    /// so speculative/trial evaluations (e.g. Goal Seek) never pollute the live workbook's watches.
    pub fn fork_isolated(&self) -> Self {
        let mut cloned = self.clone();
        let watch_copy = self
            .dynamic_watches
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        cloned.dynamic_watches = Arc::new(std::sync::RwLock::new(watch_copy));
        cloned
    }

    /// Refresh only the spill watch rectangle for `key` after a local recalculation changes its
    /// materialized `spill_shapes` or `#SPILL!` status.
    pub fn refresh_spill_watch(&mut self, wb: &crate::Workbook, key: CellKey) {
        self.untracked_spill_errors.remove(&key);
        if let Some((old_watch_id, _)) = self.spill_watches.remove(&key)
            && self.slots.tombstone(old_watch_id)
        {
            self.tombstones += 1;
        }
        if let Some(cell) = wb.sheets.get(key.0).and_then(|s| s.get(key.1, key.2))
            && cell.formula.is_some()
        {
            let is_spill_err = super::is_cached_spill_error(&cell.value);
            self.index_cell_spill(wb, key, is_spill_err);
        }
        // Local spill refresh bypasses the formula-edit overlay maintenance.
        if self.tombstones >= 4_096 {
            self.maybe_compact_tombstones();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
            && self.volatile.is_empty()
            && self.volatile_refs.is_empty()
            && self.runtime_refs.is_empty()
            && self.spill_watches.is_empty()
            && self.untracked_spill_errors.is_empty()
            && self.visibility.is_empty()
            && self.style_readers.is_empty()
    }

    pub fn requires_full_recalc(&self) -> bool {
        !self.computed_baseline && self.has_uncertain_anchors()
    }

    /// Calendar day of `wb`'s clock, as a whole date serial.
    #[inline]
    fn current_day(wb: &crate::Workbook) -> i64 {
        Self::today_clock_serial(wb).floor() as i64
    }

    /// Current clock as a date serial in `wb`'s date system. Capture it before dispatching a
    /// recalculation and pass it to [`Self::note_today_evaluated`] once the result is adopted.
    pub fn today_clock_serial(wb: &crate::Workbook) -> f64 {
        super::functions::now_serial_uncached_in(wb.date_system)
    }

    /// `true` when the next edit closure must re-evaluate the `TODAY()`-only formulas because
    /// they are not yet known to hold results computed on the current calendar day.
    pub fn today_refresh_due(&self, wb: &crate::Workbook) -> bool {
        !self.today_only_cells.is_empty() && self.today_eval_day != Self::current_day(wb)
    }

    /// Certify that every `TODAY()`-only formula now holds a result computed on the calendar day
    /// of `serial`. Call only after a recalculation whose dirty set was collected while
    /// [`Self::today_refresh_due`] was `true` has been fully adopted by the workbook that owns
    /// this graph. Passing the clock serial captured before dispatch is always safe.
    pub fn note_today_evaluated(&mut self, serial: f64) {
        if serial.is_finite() && serial >= 1.0 {
            self.today_eval_day = serial.floor() as i64;
        }
    }

    #[inline]
    fn today_certified(&self, today_serial: f64) -> bool {
        self.today_eval_day != 0 && self.today_eval_day as f64 == today_serial
    }

    pub(super) fn has_uncertain_anchors(&self) -> bool {
        !self.runtime_refs.is_empty() || !self.untracked_spill_errors.is_empty()
    }

    pub(super) fn conservatively_tracks_spill(&self, key: CellKey) -> bool {
        self.untracked_spill_errors.contains(&key)
    }

    fn possible_obstructions(&self, edits: &[CellKey]) -> Vec<CellKey> {
        if self.untracked_spill_errors.is_empty() {
            return Vec::new();
        }
        // Spill tails extend down and right. The per-sheet maxima can include
        // additional anchors but never drop a possible owner of an edited cell.
        let mut extent = std::collections::HashMap::<usize, (u32, u32)>::new();
        for &(sheet, row, col) in edits {
            let edge = extent.entry(sheet).or_default();
            edge.0 = edge.0.max(row);
            edge.1 = edge.1.max(col);
        }
        self.untracked_spill_errors
            .iter()
            .copied()
            .filter(|&(s, r, c)| {
                extent
                    .get(&s)
                    .is_some_and(|&(er, ec)| er >= r && ec >= c && (er, ec) != (r, c))
            })
            .collect()
    }

    #[inline]
    pub fn tracks_spill(&self, key: CellKey) -> bool {
        self.spill_watches.contains_key(&key)
    }

    pub(super) fn covers_spill(&self, key: CellKey, rows: u32, cols: u32) -> bool {
        rows == 1 && cols == 1
            || self.spill_watches.get(&key).is_some_and(|(_, rect)| {
                rect.r2 >= key.1.saturating_add(rows - 1)
                    && u32::from(rect.c2) >= key.2.saturating_add(cols - 1)
            })
    }

    pub(super) fn spill_watch_contains(&self, key: CellKey, r: u32, c: u32) -> bool {
        self.spill_watches
            .get(&key)
            .is_some_and(|(_, rect)| r <= rect.r2 && c <= u32::from(rect.c2))
    }

    #[inline]
    pub(crate) fn has_spill_op_refs(&self) -> bool {
        self.has_spill_op_refs
    }

    /// Batch fast path equivalent to no cell satisfying `cell_needs_update`.
    /// An empty graph can still own structural subscriptions or be behind a formula edit.
    pub fn no_cell_updates_possible(&self, wb: &crate::Workbook) -> bool {
        self.is_empty()
            && self.structural_sensitive.is_empty()
            && wb.sheets.iter().all(|s| !s.has_formulas())
    }

    /// A value-to-value edit can share the existing immutable graph with a worker.
    pub fn cell_needs_update(&self, wb: &crate::Workbook, key: CellKey) -> bool {
        self.refs.contains_key(&key)
            || self.structural_sensitive.contains(&key)
            || self.spill_watches.contains_key(&key)
            || self.untracked_spill_errors.contains(&key)
            || self.runtime_refs.contains(&key)
            || self.volatile.contains(&key)
            || self.volatile_refs.contains(&key)
            || self.visibility.contains(&key)
            || self.style_readers.contains(&key)
            || wb
                .sheets
                .get(key.0)
                .and_then(|s| s.get_view(key.1, key.2))
                .is_some_and(|c| c.has_formula())
    }

    pub(crate) fn dynamic_cells(&self) -> impl Iterator<Item = CellKey> + '_ {
        self.runtime_refs
            .iter()
            .chain(self.volatile_refs.iter())
            .copied()
    }

    pub(crate) fn clear_dynamic_watch(&self, key: CellKey) {
        if self.volatile_refs.contains(&key) || self.runtime_refs.contains(&key) {
            if let Ok(mut guard) = self.dynamic_watches.write() {
                guard.remove(key);
            }
        }
    }

    pub(crate) fn mark_dynamic_evaluated(&self, key: CellKey) {
        if self.volatile_refs.contains(&key) || self.runtime_refs.contains(&key) {
            if let Ok(rg) = self.dynamic_watches.read()
                && rg.by_cell.contains_key(&key)
            {
                return;
            }
            if let Ok(mut wg) = self.dynamic_watches.write() {
                wg.mark_evaluated(key);
            }
        }
    }

    pub(crate) fn record_dynamic_watch(
        &self,
        key: CellKey,
        sheet: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        c2: i64,
    ) {
        if !(self.volatile_refs.contains(&key) || self.runtime_refs.contains(&key)) {
            return;
        }
        let Some(cr) = CompactRect::from_rect(Rect {
            sheet,
            r1: r1.min(r2).max(0),
            c1: c1.min(c2).max(0),
            r2: r1.max(r2).max(0),
            c2: c1.max(c2).max(0),
        }) else {
            return;
        };
        if let Ok(rg) = self.dynamic_watches.read()
            && let Some(existing) = rg.by_cell.get(&key)
            && existing.as_slice().contains(&cr)
        {
            return;
        }
        if let Ok(mut wg) = self.dynamic_watches.write() {
            wg.record(key, cr);
        }
    }

    /// Filter `dynamic_cells()` against `sorted_targets` using the spatially indexed
    /// `DynamicWatchIndex` (`points` in O(1), narrow `(sheet, col, shift, bin)`, wide `(sheet, shift, bin)`).
    pub(crate) fn dynamic_cells_touching(&self, sorted_targets: &[CellKey]) -> Vec<CellKey> {
        let mut out = Vec::new();
        self.visit_dynamic_cells_touching(sorted_targets, false, |key| {
            out.push(key);
            true
        });
        if out.len() > 1 {
            out.sort_unstable();
            out.dedup();
        }
        out
    }

    /// The bounded UI path already deduplicates in its dirty set. Stop as soon as
    /// it overflows, even if a single watched range has thousands of subscribers.
    /// A busy writer also defers to the worker, which acquires a normal read lock.
    fn visit_dynamic_cells_touching(
        &self,
        sorted_targets: &[CellKey],
        nonblocking: bool,
        visit: impl FnMut(CellKey) -> bool,
    ) -> bool {
        if sorted_targets.is_empty()
            || (self.volatile_refs.is_empty() && self.runtime_refs.is_empty())
        {
            return true;
        }
        let mut col_sorted = sorted_targets.to_vec();
        if col_sorted.len() > 1 {
            col_sorted.sort_unstable_by_key(|&(s, r, c)| (s, c, r));
            col_sorted.dedup();
        }
        let mut triggered = FxHashSet::default();
        let mut emitted_fallback = false;
        self.visit_dynamic_cells_touching_col_sorted(
            &col_sorted,
            nonblocking,
            &mut triggered,
            &mut emitted_fallback,
            visit,
        )
    }

    /// Spatial dynamic watch query over a BFS wave already sorted by `(sheet, col, row)`.
    /// Tracks `triggered_rects` and `emitted_fallback` across BFS waves so each watched rect,
    /// `runtime_refs`, and unevaluated dynamic cell is visited at most once per closure.
    fn visit_dynamic_cells_touching_col_sorted(
        &self,
        col_sorted_targets: &[CellKey],
        nonblocking: bool,
        triggered_rects: &mut FxHashSet<CompactRect>,
        emitted_fallback: &mut bool,
        mut visit: impl FnMut(CellKey) -> bool,
    ) -> bool {
        if col_sorted_targets.is_empty()
            || (self.volatile_refs.is_empty() && self.runtime_refs.is_empty())
        {
            return true;
        }
        let watches = if nonblocking {
            let Ok(guard) = self.dynamic_watches.try_read() else { return false };
            guard
        } else {
            let Ok(guard) = self.dynamic_watches.read() else {
                return self.dynamic_cells().all(visit);
            };
            guard
        };
        if !*emitted_fallback {
            *emitted_fallback = true;
            // Deep/cyclic names can read beyond the finite watch index.
            if !self.runtime_refs.iter().copied().all(&mut visit) {
                return false;
            }
            // Only scan individual dynamic cells if some have never been evaluated yet.
            let total_dyn = self.volatile_refs.len() + self.runtime_refs.len();
            if watches.by_cell.len() < total_dyn {
                for key in self.dynamic_cells() {
                    if !watches.by_cell.contains_key(&key) && !visit(key) {
                        return false;
                    }
                }
            }
        }
        if watches.by_rect.is_empty() {
            return true;
        }
        let has_points = watches.point_rect_count > 0;
        for column in col_sorted_targets.chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
            let (sheet, _, col) = column[0];
            let Ok(sheet_u32) = u32::try_from(sheet) else {
                continue;
            };
            // 1) Point watches: O(1) lookup per target cell.
            if has_points {
                for &(_, r, _) in column {
                    let cr = CompactRect {
                        sheet: sheet_u32,
                        r1: r,
                        c1: col,
                        r2: r,
                        c2: col,
                    };
                    if let Some(cells) = watches.by_rect.get(&cr) {
                        #[cfg(test)]
                        DYN_WATCH_RECT_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if triggered_rects.insert(cr) && !cells.visit_all(&mut visit) {
                            return false;
                        }
                    }
                }
            }
            // 2) Narrow multi-cell watches indexed by (sheet, col, shift, bin).
            if let Some(&mask) = watches.narrow_col_shifts.get(&(sheet_u32, col)) {
                let mut m = mask;
                while m != 0 {
                    let bit = m.trailing_zeros();
                    m &= m - 1;
                    let shift = bit + LEAF_ROW_SHIFT;
                    for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift)) {
                        let bin = bucket(rows[0].1, shift);
                        if let Some(rects) = watches.narrow_by_col.get(&(sheet_u32, col, shift, bin))
                        {
                            for &cr in rects {
                                if triggered_rects.contains(&cr) {
                                    continue;
                                }
                                #[cfg(test)]
                                DYN_WATCH_RECT_CHECKS
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let p = rows.partition_point(|k| k.1 < cr.r1);
                                if p < rows.len() && rows[p].1 <= cr.r2 {
                                    triggered_rects.insert(cr);
                                    if let Some(cells) = watches.by_rect.get(&cr)
                                        && !cells.visit_all(&mut visit)
                                    {
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            // 3) Wide multi-cell watches indexed by (sheet, shift, bin).
            if let Some(&mask) = watches.wide_sheet_shifts.get(&sheet_u32) {
                let mut m = mask;
                while m != 0 {
                    let bit = m.trailing_zeros();
                    m &= m - 1;
                    let shift = bit + LEAF_ROW_SHIFT;
                    for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift)) {
                        let bin = bucket(rows[0].1, shift);
                        if let Some(rects) = watches.wide_by_row.get(&(sheet_u32, shift, bin)) {
                            for &cr in rects {
                                if col < cr.c1 || col > cr.c2 || triggered_rects.contains(&cr) {
                                    continue;
                                }
                                #[cfg(test)]
                                DYN_WATCH_RECT_CHECKS
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let p = rows.partition_point(|k| k.1 < cr.r1);
                                if p < rows.len() && rows[p].1 <= cr.r2 {
                                    triggered_rects.insert(cr);
                                    if let Some(cells) = watches.by_rect.get(&cr)
                                        && !cells.visit_all(&mut visit)
                                    {
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    }

    /// Fast bounded lookup of direct static dependents referencing any cell in `(sheet, r1..=r2, c1..=c2)`.
    /// Stops immediately once `max_local` same-sheet and `max_cross` cross-sheet dependents are found.
    pub fn direct_dependents_of_rect(
        &self,
        sheet: usize,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        max_local: usize,
        max_cross: usize,
    ) -> (Vec<(u32, u32)>, Vec<(usize, u32, u32)>) {
        let mut local: Vec<(u32, u32)> = Vec::new();
        let mut cross: Vec<(usize, u32, u32)> = Vec::new();
        let Ok(sheet_u32) = u32::try_from(sheet) else {
            return (local, cross);
        };
        if r1 > r2 || c1 > c2 || (max_local == 0 && max_cross == 0) {
            return (local, cross);
        }
        let mut seen_ids: FxHashSet<u32> = FxHashSet::default();
        let mut triggered_areas: FxHashSet<u32> = FxHashSet::default();
        let mut emit_id = |id: u32| -> bool {
            if local.len() >= max_local && cross.len() >= max_cross {
                return false;
            }
            if !seen_ids.insert(id) {
                return true;
            }
            let Some((tsi, tr, tc)) = self.slots.get(id) else {
                return true;
            };
            // Exclude synthetic spill-watch registrations so results match static `refs_of` dependents.
            if self
                .spill_watches
                .get(&(tsi, tr, tc))
                .is_some_and(|&(wid, _)| wid == id)
            {
                return true;
            }
            if tsi == sheet {
                if local.len() < max_local {
                    local.push((tr, tc));
                }
            } else if cross.len() < max_cross {
                cross.push((tsi, tr, tc));
            }
            local.len() < max_local || cross.len() < max_cross
        };

        let visit_area_bucket = |bucket_ref: &AreaBucket,
                                     shift: u32,
                                     bin: u32,
                                     triggered: &mut FxHashSet<u32>,
                                     emit: &mut dyn FnMut(u32) -> bool|
         -> bool {
            if let Some(c) = &bucket_ref.centered {
                let mid = bucket_mid(shift, bin);
                if r2 < mid {
                    for &(first, area_id) in &c.by_first {
                        if first > r2 {
                            break;
                        }
                        if triggered.insert(area_id)
                            && let Some(area) = self.areas.get(area_id as usize)
                            && !area.visit_subscribers(&mut |id| emit(id))
                        {
                            return false;
                        }
                    }
                } else if r1 >= mid {
                    for &(last, area_id) in &c.by_last_desc {
                        if last < r1 {
                            break;
                        }
                        if triggered.insert(area_id)
                            && let Some(area) = self.areas.get(area_id as usize)
                            && !area.visit_subscribers(&mut |id| emit(id))
                        {
                            return false;
                        }
                    }
                } else {
                    for &(_, area_id) in &c.by_first {
                        if triggered.insert(area_id)
                            && let Some(area) = self.areas.get(area_id as usize)
                            && !area.visit_subscribers(&mut |id| emit(id))
                        {
                            return false;
                        }
                    }
                }
            }
            for entry in bucket_ref.unsorted.iter() {
                if entry.first <= r2 && entry.last >= r1 && triggered.insert(entry.area_id) {
                    if let Some(area) = self.areas.get(entry.area_id as usize)
                        && !area.visit_subscribers(&mut |id| emit(id))
                    {
                        return false;
                    }
                }
            }
            true
        };

        let mut cols: Vec<u32> = Vec::new();
        if c2 - c1 <= 256 {
            for col in c1..=c2 {
                let sc = (sheet_u32, col);
                if self.points_by_col.contains_key(&sc) || self.range_col_shifts.contains_key(&sc) {
                    cols.push(col);
                }
            }
        } else {
            let mut seen_cols: FxHashSet<u32> = FxHashSet::default();
            for &(s, col) in self
                .points_by_col
                .base
                .keys()
                .chain(self.points_by_col.overlay.keys())
                .chain(self.range_col_shifts.base.keys())
                .chain(self.range_col_shifts.overlay.keys())
            {
                if s == sheet_u32 && col >= c1 && col <= c2 && seen_cols.insert(col) {
                    cols.push(col);
                }
            }
            cols.sort_unstable();
        }

        let mut done = false;
        'cols: for &col in &cols {
            let sc = (sheet_u32, col);
            if let Some(points) = self.points_by_col.get(&sc) {
                let sorted = points.sorted.as_slice();
                let mut i = sorted.partition_point(|&(r, _)| r < r1);
                while i < sorted.len() && sorted[i].0 <= r2 {
                    if !emit_id(sorted[i].1) {
                        done = true;
                        break 'cols;
                    }
                    i += 1;
                }
                for &(r, id) in points.unsorted.iter() {
                    if r >= r1 && r <= r2 && !emit_id(id) {
                        done = true;
                        break 'cols;
                    }
                }
            }
            if let Some(&mask) = self.range_col_shifts.get(&sc) {
                let mut m = mask;
                while m != 0 {
                    let bit = m.trailing_zeros();
                    m &= m - 1;
                    let shift = bit + LEAF_ROW_SHIFT;
                    let b1 = bucket(r1, shift);
                    let b2 = bucket(r2, shift);
                    if b2 - b1 <= 256 {
                        for bin in b1..=b2 {
                            if let Some(entries) = self.by_col.get(&(sheet_u32, col, shift, bin))
                                && !visit_area_bucket(
                                    entries,
                                    shift,
                                    bin,
                                    &mut triggered_areas,
                                    &mut emit_id,
                                )
                            {
                                done = true;
                                break 'cols;
                            }
                        }
                    } else {
                        for &(s, c, sh, bin) in self
                            .by_col
                            .base
                            .keys()
                            .chain(self.by_col.overlay.keys())
                        {
                            if s == sheet_u32
                                && c == col
                                && sh == shift
                                && bin >= b1
                                && bin <= b2
                                && let Some(entries) = self.by_col.get(&(s, c, sh, bin))
                                && !visit_area_bucket(
                                    entries,
                                    shift,
                                    bin,
                                    &mut triggered_areas,
                                    &mut emit_id,
                                )
                            {
                                done = true;
                                break 'cols;
                            }
                        }
                    }
                }
            }
        }

        if !done
            && let Some(&mask) = self.wide_sheet_shifts.get(&sheet_u32)
        {
            let visit_wide = |wbucket: &WideBucket,
                                  shift: u32,
                                  bin: u32,
                                  triggered: &mut FxHashSet<u32>,
                                  emit: &mut dyn FnMut(u32) -> bool|
             -> bool {
                if wbucket.max_c2 < c1 || wbucket.min_c1 > c2 {
                    return true;
                }
                if let Some(c) = &wbucket.centered {
                    let mid = bucket_mid(shift, bin);
                    if r2 < mid {
                        for e in &c.by_first {
                            if e.r1 > r2 {
                                break;
                            }
                            if e.c1 <= c2
                                && e.c2 >= c1
                                && triggered.insert(e.area_id)
                                && let Some(area) = self.areas.get(e.area_id as usize)
                                && !area.visit_subscribers(&mut |id| emit(id))
                            {
                                return false;
                            }
                        }
                    } else if r1 >= mid {
                        for e in &c.by_last_desc {
                            if e.r2 < r1 {
                                break;
                            }
                            if e.c1 <= c2
                                && e.c2 >= c1
                                && triggered.insert(e.area_id)
                                && let Some(area) = self.areas.get(e.area_id as usize)
                                && !area.visit_subscribers(&mut |id| emit(id))
                            {
                                return false;
                            }
                        }
                    } else {
                        for e in &c.by_first {
                            if e.c1 <= c2
                                && e.c2 >= c1
                                && triggered.insert(e.area_id)
                                && let Some(area) = self.areas.get(e.area_id as usize)
                                && !area.visit_subscribers(&mut |id| emit(id))
                            {
                                return false;
                            }
                        }
                    }
                }
                for e in wbucket.unsorted.iter() {
                    if e.r1 <= r2
                        && e.r2 >= r1
                        && e.c1 <= c2
                        && e.c2 >= c1
                        && triggered.insert(e.area_id)
                        && let Some(area) = self.areas.get(e.area_id as usize)
                        && !area.visit_subscribers(&mut |id| emit(id))
                    {
                        return false;
                    }
                }
                true
            };
            let mut m = mask;
            'wide: while m != 0 {
                let bit = m.trailing_zeros();
                m &= m - 1;
                let shift = bit + LEAF_ROW_SHIFT;
                let b1 = bucket(r1, shift);
                let b2 = bucket(r2, shift);
                if b2 - b1 <= 256 {
                    for bin in b1..=b2 {
                        if let Some(entries) = self.wide_by_row.get(&(sheet_u32, shift, bin))
                            && !visit_wide(
                                entries,
                                shift,
                                bin,
                                &mut triggered_areas,
                                &mut emit_id,
                            )
                        {
                            break 'wide;
                        }
                    }
                } else {
                    for &(s, sh, bin) in self
                        .wide_by_row
                        .base
                        .keys()
                        .chain(self.wide_by_row.overlay.keys())
                    {
                        if s == sheet_u32
                            && sh == shift
                            && bin >= b1
                            && bin <= b2
                            && let Some(entries) = self.wide_by_row.get(&(s, sh, bin))
                            && !visit_wide(
                                entries,
                                shift,
                                bin,
                                &mut triggered_areas,
                                &mut emit_id,
                            )
                        {
                            break 'wide;
                        }
                    }
                }
            }
        }

        local.sort_unstable();
        cross.sort_unstable();
        (local, cross)
    }

    /// Include the readers themselves. CELL without its reference can read
    /// its own style, and a name can redirect the read to a different sheet.
    pub fn style_reader_seeds(&self, limit: usize) -> Option<Vec<CellKey>> {
        if self.style_readers.len() > limit {
            return None;
        }
        Some(self.style_readers.iter().copied().collect())
    }

    /// Merge changes can obstruct a currently materialized array or release
    /// a blocked one. The projection includes both cases. Never expand a
    /// whole rectangle or perform an unbounded cross product.
    pub fn merge_overlaps_spill(
        &self,
        rects: impl IntoIterator<Item = (usize, (u32, u32, u32, u32))>,
    ) -> bool {
        if self.spill_watches.is_empty() && self.untracked_spill_errors.is_empty() {
            return false;
        }
        let mut left = 4096usize;
        for (sheet, (r1, c1, r2, c2)) in rects {
            for (&(si, r, c), &(_, watch)) in self.spill_watches.iter() {
                if left == 0
                    || (si == sheet
                        && r <= r2
                        && c <= c2
                        && watch.r2 >= r1
                        && u32::from(watch.c2) >= c1)
                {
                    return true;
                }
                left -= 1;
            }
            for &(si, r, c) in self.untracked_spill_errors.iter() {
                if left == 0 || (si == sheet && r <= r2 && c <= c2) {
                    return true;
                }
                left -= 1;
            }
        }
        false
    }

    /// Recalculate visibility-aware formulas that could read the filtered sheet, plus
    /// volatile formulas. Unresolved references require the full calculation path.
    pub fn visibility_seeds(&self, sheet: usize) -> Option<Vec<CellKey>> {
        if self.has_uncertain_anchors() {
            return None;
        }
        let mut seeds: HashSet<CellKey> = self
            .volatile
            .iter()
            .chain(self.volatile_refs.iter())
            .copied()
            .collect();
        seeds.extend(self.visibility.iter().copied().filter(|key| {
            self.refs
                .get(key)
                .is_some_and(|refs| refs.as_slice().iter().any(|r| r.sheet as usize == sheet))
        }));
        Some(seeds.into_iter().collect())
    }
}

#[inline]
fn sheet_index_with(
    wb: &crate::Workbook,
    sheet_ix: Option<&super::SheetNameIndex>,
    name: Option<&str>,
    cur: usize,
) -> usize {
    match name {
        Some(n) => {
            if let Some(ix) = sheet_ix {
                ix.find(n).unwrap_or(cur)
            } else {
                wb.sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(n))
                    .unwrap_or(cur)
            }
        }
        None => cur,
    }
}

fn sheet_index(wb: &crate::Workbook, name: Option<&str>, cur: usize) -> usize {
    sheet_index_with(wb, None, name, cur)
}

/// 三维引用 `Sheet1:Sheet3` 的 sheet 下标；端点缺失时返回空，让依赖图
/// 保守地不把错误引用挂到别的表上。
fn sheet_span(wb: &crate::Workbook, a: &str, b: &str) -> Vec<usize> {
    let Some(ia) = wb
        .sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(a))
    else {
        return vec![];
    };
    let Some(ib) = wb
        .sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(b))
    else {
        return vec![];
    };
    let (lo, hi) = if ia <= ib { (ia, ib) } else { (ib, ia) };
    (lo..=hi).collect()
}

#[inline]
fn resolve_row(r: &RefExpr, dr: i64) -> i64 {
    if r.row_abs { r.row } else { r.row + dr }
}

#[inline]
fn resolve_col(r: &RefExpr, dc: i64) -> i64 {
    if r.col_abs { r.col } else { r.col + dc }
}

/// The amount rectangle starts at the third argument and spans the first argument.
/// Return endpoint deltas, including the effect of moving mixed references.
pub(super) fn sumif_range_span_shifted(criteria: &Node, dr: i64, dc: i64) -> Option<(i64, i64)> {
    match criteria {
        Node::Range(a, b) => Some((
            (resolve_row(a, dr) - resolve_row(b, dr)).abs(),
            (resolve_col(a, dc) - resolve_col(b, dc)).abs(),
        )),
        Node::Ref(_) => Some((0, 0)),
        _ => None,
    }
}

/// Compute shifted SUMIF 3rd-argument amount rectangle directly without mutating/cloning AST nodes.
fn sumif_amount_rect_shifted(
    wb: &crate::Workbook,
    si: usize,
    args: &[Node],
    dr: i64,
    dc: i64,
) -> Option<Rect> {
    let [criteria, _, amounts] = args else {
        return None;
    };
    let (height, width) = sumif_range_span_shifted(criteria, dr, dc)?;
    let (start_ref, start_r, start_c) = match amounts {
        Node::Ref(a) => (a, resolve_row(a, dr), resolve_col(a, dc)),
        Node::Range(a, b) => (
            a,
            resolve_row(a, dr).min(resolve_row(b, dr)),
            resolve_col(a, dc).min(resolve_col(b, dc)),
        ),
        _ => return None,
    };
    if start_ref.book.is_some() || start_ref.sheet2.is_some() {
        return None;
    }
    let sheet = sheet_index(wb, start_ref.sheet.as_deref(), si);
    let r1 = start_r.max(0);
    let c1 = start_c.max(0);
    let r2 = (start_r + height).clamp(r1, 1_048_575);
    let c2 = (start_c + width).clamp(c1, 16_383);
    Some(Rect {
        sheet,
        r1,
        c1,
        r2,
        c2,
    })
}

fn literal_i64(node: &Node) -> Option<i64> {
    match node {
        Node::Number(n) if n.is_finite() => Some(n.trunc() as i64),
        Node::Unary(true, inner) => literal_i64(inner).map(|v| -v),
        Node::Unary(false, inner) => literal_i64(inner),
        _ => None,
    }
}

/// Statically resolve `OFFSET(ref, row_off, col_off, [height], [width])` when all arguments
/// are compile-time literals and the base reference is a single-sheet `Ref`/`Range`.
fn static_offset_rect(
    wb: &crate::Workbook,
    si: usize,
    args: &[Node],
    dr: i64,
    dc: i64,
) -> Option<Rect> {
    if !(3..=5).contains(&args.len()) {
        return None;
    }
    let (base_ref, br1, bc1, br2, bc2) = match &args[0] {
        Node::Ref(a) => {
            let r = resolve_row(a, dr);
            let c = resolve_col(a, dc);
            (a, r, c, r, c)
        }
        Node::Range(a, b) => {
            if a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some() {
                return None;
            }
            let r1 = resolve_row(a, dr);
            let c1 = resolve_col(a, dc);
            let r2 = resolve_row(b, dr);
            let c2 = resolve_col(b, dc);
            (a, r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))
        }
        _ => return None,
    };
    if base_ref.book.is_some() || base_ref.sheet2.is_some() {
        return None;
    }
    let row_off = literal_i64(&args[1])?;
    let col_off = literal_i64(&args[2])?;
    let base_h = br2 - br1 + 1;
    let base_w = bc2 - bc1 + 1;
    let h = match args.get(3) {
        None | Some(Node::Empty) => base_h,
        Some(n) => literal_i64(n)?,
    };
    let w = match args.get(4) {
        None | Some(Node::Empty) => base_w,
        Some(n) => literal_i64(n)?,
    };
    if h == 0 || w == 0 {
        return None;
    }
    let nr1 = br1.checked_add(row_off)?;
    let nc1 = bc1.checked_add(col_off)?;
    let (r1, r2) = if h > 0 {
        (nr1, nr1.checked_add(h - 1)?)
    } else {
        (nr1.checked_add(h + 1)?, nr1)
    };
    let (c1, c2) = if w > 0 {
        (nc1, nc1.checked_add(w - 1)?)
    } else {
        (nc1.checked_add(w + 1)?, nc1)
    };
    if r1 < 0 || c1 < 0 || r2 > 1_048_575 || c2 > 16_383 {
        return None;
    }
    let sheet = sheet_index(wb, base_ref.sheet.as_deref(), si);
    Some(Rect { sheet, r1, c1, r2, c2 })
}

#[derive(Default)]
struct Dependencies {
    rects: Vec<Rect>,
    unparsed: bool,
    recheck_on_open: bool,
    binding_shadows_name: bool,
    volatile: bool,
    nondet_volatile: bool,
    has_today: bool,
    has_other_volatile: bool,
    volatile_ref: bool,
    visibility: bool,
    reads_style: bool,
    runtime: bool,
    spill_op: bool,
    structural_sensitive: bool,
    indirect_definition: bool,
}

/// Additional information requested on demand from the existing dependency
/// walker. Only named/indirect observations need this pass.
enum BindingProbe<'a> {
    Collect(&'a mut Vec<(usize, std::ops::Range<usize>)>),
    Reads(&'a [usize]),
    Metadata(MetadataUse, &'a mut bool),
}

struct Walker<'a> {
    binding_probe: Option<BindingProbe<'a>>,
    wb: &'a crate::Workbook,
    sheet_index: Option<&'a super::SheetNameIndex>,
    name_index: Option<&'a super::NameIndex>,
    has_tables: bool,
    row: u32,
    col: u32,
    bound: Vec<String>,
    names: Vec<(usize, usize)>,
    name_expansions: usize,
    /// Register only the key/result lines of `VLOOKUP`/`HLOOKUP` tables with a literal index
    /// (dependency graph and scheduling). Reference listings for the UI keep whole tables.
    narrow_lookups: bool,
    result: Dependencies,
}

impl Walker<'_> {
    fn push_lookup_narrowing(
        &mut self,
        narrow: &super::compiled::LookupNarrowing<'_>,
        si: usize,
        dr: i64,
        dc: i64,
    ) {
        let (a, b) = (narrow.a, narrow.b);
        let sheet =
            sheet_index_with(self.wb, self.sheet_index, a.sheet.as_deref().or(b.sheet.as_deref()), si);
        let (ar, br) = (resolve_row(a, dr), resolve_row(b, dr));
        let (ac, bc) = (resolve_col(a, dc), resolve_col(b, dc));
        let lines = if narrow.offset == 0 { 1 } else { 2 };
        for line in 0..lines {
            let shift = if line == 0 { 0 } else { narrow.offset };
            let rect = if narrow.vertical {
                let c = (ac + shift).max(0);
                Rect {
                    sheet,
                    r1: ar.min(br).max(0),
                    c1: c,
                    r2: ar.max(br).max(0),
                    c2: c,
                }
            } else {
                let r = (ar + shift).max(0);
                Rect {
                    sheet,
                    r1: r,
                    c1: ac.min(bc).max(0),
                    r2: r,
                    c2: ac.max(bc).max(0),
                }
            };
            self.result.rects.push(rect);
        }
    }
    fn formula_ref(&mut self, si: usize, formula: crate::store::FormulaRef<'_>) {
        if self.has_tables && formula.has_bracket() {
            let f_cow = formula.as_cow();
            let raw = f_cow.strip_prefix('=').unwrap_or(f_cow.as_ref());
            if let Some(expanded) =
                crate::table::expand_structured_at(self.wb, si, Some(self.row), Some(self.col), raw)
            {
                self.result.indirect_definition = true;
                self.result.structural_sensitive = true;
                let parsed = super::compiled::with_shifted(&expanded, self.row, self.col, |node, dr, dc| {
                    self.walk(node, si, dr, dc)
                });
                self.result.unparsed |= parsed.is_err();
                return;
            }
        }
        let parsed = super::compiled::with_shifted_ref(formula, self.row, self.col, |node, dr, dc| {
            self.walk(node, si, dr, dc)
        });
        self.result.unparsed |= parsed.is_err();
    }

    #[allow(dead_code)]
    fn formula_arc(&mut self, si: usize, formula: &Arc<str>) {
        if self.has_tables {
            let raw = formula.strip_prefix('=').unwrap_or(formula);
            if let Some(expanded) =
                crate::table::expand_structured_at(self.wb, si, Some(self.row), Some(self.col), raw)
            {
                self.result.indirect_definition = true;
                self.result.structural_sensitive = true;
                let parsed = super::compiled::with_shifted(&expanded, self.row, self.col, |node, dr, dc| {
                    self.walk(node, si, dr, dc)
                });
                self.result.unparsed |= parsed.is_err();
                return;
            }
        }
        let parsed = super::compiled::with_shifted_arc(formula, self.row, self.col, |node, dr, dc| {
            self.walk(node, si, dr, dc)
        });
        self.result.unparsed |= parsed.is_err();
    }

    fn formula(&mut self, si: usize, formula: &str) {
        let body = super::definition_source(self.wb, self.has_tables, si, (self.row, self.col), formula, (0, 0));
        let expanded = matches!(body, std::borrow::Cow::Owned(_));
        self.result.indirect_definition |= expanded;
        self.result.structural_sensitive |= expanded;
        let body = body.as_ref();
        let parsed = super::compiled::with_shifted(body, self.row, self.col, |node, dr, dc| {
            self.walk(node, si, dr, dc)
        });
        self.result.unparsed |= parsed.is_err();
    }

    #[inline]
    fn resolve_name(&mut self, name: &str, si: usize, scoped: bool) -> Option<usize> {
        let scope = self.names.last().map_or(super::NameScope::Cell, |&(_, index)| {
            super::NameScope::Definition(self.wb.names[index].1)
        });
        let (index, shadowed) = scope.resolve_with_shadow(self.wb, self.name_index, name, si, scoped);
        self.result.recheck_on_open |= shadowed;
        if !scoped && self.names.is_empty() && index.is_some()
            && let Some(BindingProbe::Reads(ids)) = &self.binding_probe
            && let Some(id) = self.spelling_id(name)
            && ids.binary_search(&id).is_ok()
        {
            self.result.recheck_on_open = true;
        }
        index
    }

    fn spelling_id(&self, name: &str) -> Option<usize> {
        match self.name_index {
            Some(index) => index.entries(name)?.first().map(|e| e.1),
            None => self.wb.names.iter().position(|(n, _, _)| name.eq_ignore_ascii_case(n)),
        }
    }

    fn binding_mark(&self) -> (usize, usize) {
        let start = match &self.binding_probe {
            Some(BindingProbe::Collect(values)) => values.len(),
            _ => 0,
        };
        (self.bound.len(), start)
    }

    fn close_bindings(&mut self, (base, first): (usize, usize)) {
        self.bound.truncate(base);
        if let Some(BindingProbe::Collect(values)) = &mut self.binding_probe {
            for (_, range) in &mut values[first..] {
                // Nested scopes may already have ended.
                range.end = range.end.min(self.result.rects.len());
            }
        }
    }

    fn bind_local(&mut self, name: &str) {
        // An input on another sheet may have a local definition invisible
        // to this caller. Check the serialized spelling as well as the local
        // parameter's root, but keep the original token for lexical lookup.
        if !self.wb.names.is_empty()
            && (!self.result.binding_shadows_name || self.binding_probe.is_some())
        {
            use crate::lambda_optional::unprefix;
            let required = unprefix(name, "_xlop.").unwrap_or(name);
            let plain = unprefix(required, "_xlpm.").unwrap_or(required);
            for candidate in std::iter::once(name).chain((plain != name).then_some(plain)) {
                if let Some(id) = self.spelling_id(candidate) {
                    self.result.binding_shadows_name = true;
                    if let Some(BindingProbe::Collect(ids)) = &mut self.binding_probe {
                        // Only references evaluated after this particular binding
                        // begins can inherit its value. LET initializers run first.
                        ids.push((id, self.result.rects.len()..usize::MAX));
                    }
                }
            }
        }
        self.bound.push(name.to_owned());
    }

    fn name(&mut self, si: usize, name: &str, scoped: bool) {
        let Some(index) = self.resolve_name(name, si, scoped) else {
            // Resolve bare tables (PIU-4) and live print/filter names using
            // the evaluator's fallback, so the same rectangle is tracked.
            if let Some((t_si, (r1, c1, r2, c2))) =
                super::sheet_name_range(self.wb, si, name, scoped, self.has_tables)
            {
                self.result.indirect_definition = true;
                self.result.structural_sensitive = true;
                self.result.rects.push(Rect {
                    sheet: t_si,
                    r1: i64::from(r1),
                    c1: i64::from(c1),
                    r2: i64::from(r2),
                    c2: i64::from(c2),
                });
                return;
            }
            // Undefined name (e.g. `=UndefinedName+1`): treat as dynamic/volatile_ref so it
            // recalculates with edits without degrading the entire workbook to full recalc.
            self.result.volatile_ref = true;
            return;
        };
        self.definition(si, index);
    }

    fn definition(&mut self, si: usize, index: usize) {
        let wb = self.wb;
        // Cyclic/name-expanding definitions cannot supply a finite static index.
        if self.name_expansions >= 512
            || self.names.len() >= 32
            || self.names.contains(&(si, index))
        {
            self.result.runtime = true;
            if let Some(BindingProbe::Metadata(_, observed)) = &mut self.binding_probe {
                **observed = true;
            }
            return;
        }
        self.result.indirect_definition = true;
        self.name_expansions += 1;
        self.names.push((si, index));
        // Defined names are lexically scoped to the workbook/sheet and must not be shadowed by
        // caller LET/LAMBDA local variables (DA-10).
        let saved_bound = std::mem::take(&mut self.bound);
        self.formula(si, &wb.names[index].2);
        self.bound = saved_bound;
        self.names.pop();
    }

    fn walk_eta_reducer(&mut self, node: &Node, si: usize, dr: i64, dc: i64, group_mode: bool) {
        if group_mode
            && let Node::Func(f, sub_args) = node
            && matches!(f.as_str(), "HSTACK" | "VSTACK")
        {
            for sub in sub_args {
                self.walk_eta_reducer(sub, si, dr, dc, true);
            }
            return;
        }
        if let Node::Name(raw) = node {
            // Explicit built-ins and lexical parameters cannot refer to a
            // workbook definition. LET has already visited the bound value.
            if raw.starts_with("_XLETA.") || raw.starts_with("_XLPM.") {
                return;
            }
            if super::callback_builtin(raw, group_mode).is_some() {
                if !self.bound.iter().rev().any(|v| v.eq_ignore_ascii_case(raw))
                    && let Some(index) = self.resolve_name(raw, si, false)
                {
                    self.definition(si, index);
                }
                return;
            }
        }
        self.walk(node, si, dr, dc);
    }

    fn walk(&mut self, node: &Node, si: usize, dr: i64, dc: i64) {
        if node.is_nested() {
            super::grow_stack(|| self.walk_node(node, si, dr, dc));
        } else {
            self.walk_node(node, si, dr, dc);
        }
    }

    fn walk_node(&mut self, node: &Node, si: usize, dr: i64, dc: i64) {
        let wb = self.wb;
        // Only position/layout/visibility-observing functions or dynamic indirections
        // can change result when all referenced cell/range inputs remain identical.
        self.result.structural_sensitive |= match node {
            Node::Func(name, _) => {
                let id = name.id();
                id.is_position_or_layout()
                    || (!id.is_known_builtin() && !super::functions::listed_builtin(name.as_str()))
            }
            Node::Ref(r) => r.book.is_some() || r.sheet2.is_some(),
            Node::Range(a, b) => {
                a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some()
            }
            Node::Implicit(_)
            | Node::Spill(_)
            | Node::Name(_)
            | Node::ScopedName { .. }
            | Node::DynRange(..)
            | Node::Intersect(..)
            | Node::Union(_) => true,
            _ => false,
        };
        match node {
            Node::Ref(re) | Node::Spill(re) => {
                let r = resolve_row(re, dr).max(0);
                let c = resolve_col(re, dc).max(0);
                if matches!(node, Node::Spill(_)) {
                    self.result.spill_op = true;
                    let idx = sheet_index_with(wb, self.sheet_index, re.sheet.as_deref(), si);
                    let anchor = crate::CellRef::new(r as u32, c as u32);
                    if re.book.is_some() || re.sheet2.is_some() {
                        // External / 3D spill ref always evaluates to #REF!
                        return;
                    } else if let Some(&(rows, cols)) =
                        wb.sheets.get(idx).and_then(|s| s.spill_shapes.get(&anchor))
                    {
                        if rows > 0 && cols > 0 {
                            self.result.rects.push(Rect {
                                sheet: idx,
                                r1: r,
                                c1: c,
                                r2: r + i64::from(rows) - 1,
                                c2: c + i64::from(cols) - 1,
                            });
                            return;
                        }
                        // Blocked `(0, 0)` anchor: fall through to register anchor point dep;
                        // the anchor itself has a `spill_watch` (or `untracked_spill_errors`).
                    } else {
                        let uncalculated_formula_anchor = wb
                            .sheets
                            .get(idx)
                            .and_then(|s| s.get(anchor.row, anchor.col))
                            .is_some_and(|cell| {
                                cell.formula.is_some() && cell.value == crate::Value::Empty
                            });
                        if uncalculated_formula_anchor {
                            // Anchor formula has never been evaluated yet so its spill shape is unknown.
                            self.result.runtime = true;
                        } else {
                            // Anchor currently has no spill shape (scalar / empty): track as dynamic
                            // cell + anchor point dep instead of forcing whole-workbook full recalc.
                            self.result.volatile_ref = true;
                        }
                    }
                }
                if re.book.is_some() {
                    return;
                }
                if let (Some(a), Some(b)) = (re.sheet.as_deref(), re.sheet2.as_deref()) {
                    for sheet in sheet_span(wb, a, b) {
                        self.result.rects.push(Rect {
                            sheet,
                            r1: r,
                            c1: c,
                            r2: r,
                            c2: c,
                        });
                    }
                } else {
                    let sheet = sheet_index_with(wb, self.sheet_index, re.sheet.as_deref(), si);
                    self.result.rects.push(Rect {
                        sheet,
                        r1: r,
                        c1: c,
                        r2: r,
                        c2: c,
                    });
                }
            }
            Node::Range(a, b) => {
                if a.book.is_some() || b.book.is_some() {
                    return;
                }
                let ar = resolve_row(a, dr);
                let br = resolve_row(b, dr);
                let ac = resolve_col(a, dc);
                let bc = resolve_col(b, dc);
                let r1 = ar.min(br).max(0);
                let c1 = ac.min(bc).max(0);
                let r2 = ar.max(br).max(0);
                let c2 = ac.max(bc).max(0);
                if let (Some(x), Some(y)) = (a.sheet.as_deref(), a.sheet2.as_deref()) {
                    for sheet in sheet_span(wb, x, y) {
                        self.result.rects.push(Rect {
                            sheet,
                            r1,
                            c1,
                            r2,
                            c2,
                        });
                    }
                } else if let (Some(x), Some(y)) = (b.sheet.as_deref(), b.sheet2.as_deref()) {
                    for sheet in sheet_span(wb, x, y) {
                        self.result.rects.push(Rect {
                            sheet,
                            r1,
                            c1,
                            r2,
                            c2,
                        });
                    }
                } else {
                    let sheet = sheet_index_with(wb, self.sheet_index, a.sheet.as_deref().or(b.sheet.as_deref()), si);
                    self.result.rects.push(Rect {
                        sheet,
                        r1,
                        c1,
                        r2,
                        c2,
                    });
                }
            }
            Node::DynRange(a, b) => {
                self.result.volatile_ref = true;
                self.walk(a, si, dr, dc);
                self.walk(b, si, dr, dc);
            }
            Node::Intersect(a, b) => {
                let static_rect = |n: &Node| -> Option<Rect> {
                    match n {
                        Node::Ref(re) if re.book.is_none() && re.sheet2.is_none() => {
                            let r = resolve_row(re, dr).max(0);
                            let c = resolve_col(re, dc).max(0);
                            let sheet = sheet_index_with(wb, self.sheet_index, re.sheet.as_deref(), si);
                            Some(Rect { sheet, r1: r, c1: c, r2: r, c2: c })
                        }
                        Node::Range(ra, rb)
                            if ra.book.is_none()
                                && rb.book.is_none()
                                && ra.sheet2.is_none()
                                && rb.sheet2.is_none() =>
                        {
                            let ar = resolve_row(ra, dr);
                            let br = resolve_row(rb, dr);
                            let ac = resolve_col(ra, dc);
                            let bc = resolve_col(rb, dc);
                            let sheet = sheet_index_with(
                                wb,
                                self.sheet_index,
                                ra.sheet.as_deref().or(rb.sheet.as_deref()),
                                si,
                            );
                            Some(Rect {
                                sheet,
                                r1: ar.min(br).max(0),
                                c1: ac.min(bc).max(0),
                                r2: ar.max(br).max(0),
                                c2: ac.max(bc).max(0),
                            })
                        }
                        _ => None,
                    }
                };
                if let (Some(ra), Some(rb)) = (static_rect(a), static_rect(b)) {
                    if ra.sheet == rb.sheet {
                        let r1 = ra.r1.max(rb.r1);
                        let c1 = ra.c1.max(rb.c1);
                        let r2 = ra.r2.min(rb.r2);
                        let c2 = ra.c2.min(rb.c2);
                        if r1 <= r2 && c1 <= c2 {
                            self.result.rects.push(Rect {
                                sheet: ra.sheet,
                                r1,
                                c1,
                                r2,
                                c2,
                            });
                        }
                    }
                } else {
                    self.result.volatile_ref = true;
                    self.walk(a, si, dr, dc);
                    self.walk(b, si, dr, dc);
                }
            }
            Node::Union(items) => {
                for item in items {
                    self.walk(item, si, dr, dc);
                }
            }
            Node::Name(n) => {
                if !self.bound.iter().rev().any(|v| v.eq_ignore_ascii_case(n)) {
                    self.name(si, n, false);
                }
            }
            Node::ScopedName {
                book: None,
                sheet: Some(sheet),
                name,
            } => {
                if let Some(target) = wb
                    .sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(sheet))
                {
                    self.name(target, name, true);
                }
            }
            Node::Func(name, args) if name.id() == FuncId::Let && args.len() >= 3 => {
                let mark = self.binding_mark();
                for pair in args[..args.len() - 1].chunks_exact(2) {
                    if let Node::Name(n) = &pair[0] {
                        self.walk(&pair[1], si, dr, dc);
                        self.bind_local(n);
                    }
                }
                self.walk(args.last().unwrap(), si, dr, dc);
                self.close_bindings(mark);
            }
            Node::Func(name, args) if name.id() == FuncId::Lambda && !args.is_empty() => {
                let mark = self.binding_mark();
                for p in &args[..args.len() - 1] {
                    if let Node::Name(n) = p {
                        self.bind_local(n);
                    }
                }
                self.walk(args.last().unwrap(), si, dr, dc);
                self.close_bindings(mark);
            }
            Node::Func(name, args)
                if name.id() == FuncId::InternalCall
                    && matches!(args.first(), Some(Node::ScopedName { book: None, .. })) =>
            {
                let caller = std::mem::take(&mut self.bound);
                self.walk(&args[0], si, dr, dc);
                self.bound = caller;
                for arg in &args[1..] {
                    self.walk(arg, si, dr, dc);
                }
            }
            Node::Func(name, args) => {
                let id = name.id();
                if let Some(BindingProbe::Metadata(usage, observed)) = &mut self.binding_probe {
                    **observed |= match usage {
                        MetadataUse::Pivot => {
                            id == FuncId::Indirect || name.as_str() == "GETPIVOTDATA"
                        }
                        MetadataUse::FormulaText => name.as_str() == "FORMULATEXT",
                    };
                }
                // A literal INDIRECT can traverse another definition before
                // reaching a shadowed name. Keep the dynamic watch as well.
                if id == FuncId::Indirect && !self.names.is_empty() {
                    if let Some(Node::Text(raw)) = args.first() {
                        if let Some(target) = self.resolve_name(raw.trim(), si, false) {
                            self.definition(si, target);
                        }
                    } else if let Some(&(_, owner)) = self.names.last()
                        && wb.names[owner].1.is_none()
                    {
                        // The computed text is unknown until calculation. Only a
                        // caller with local definitions can change the lookup.
                        self.result.recheck_on_open |= self.name_index.map_or_else(
                            || wb.names.iter().any(|(_, scope, _)| *scope == Some(si)),
                            |index| index.local_owners.contains(&si),
                        );
                    }
                }
                self.result.recheck_on_open |= match (id, args.first(), args.get(1)) {
                    (FuncId::Info, ..) => true,
                    (FuncId::Cell, Some(Node::Text(kind)), Some(reference))
                        if !matches!(reference, Node::Empty) =>
                    {
                        kind.eq_ignore_ascii_case("filename") || kind.eq_ignore_ascii_case("width")
                    }
                    (FuncId::Cell, ..) => true,
                    _ => false,
                };
                if !wb.names.is_empty()
                    && !id.is_known_builtin()
                    && !super::functions::listed_builtin(name.as_str())
                    && !self.bound.iter().any(|local| local.eq_ignore_ascii_case(name.as_str()))
                    && let Some(index) = self.resolve_name(name.as_str(), si, false)
                {
                    let caller = std::mem::take(&mut self.bound);
                    self.definition(si, index);
                    self.bound = caller;
                }
                if id == FuncId::Offset {
                    self.result.structural_sensitive = true;
                    if let Some(rect) = static_offset_rect(wb, si, args, dr, dc) {
                        self.result.rects.push(rect);
                    } else {
                        self.result.volatile_ref = true;
                    }
                } else {
                    // 条件公式由数据库函数逐行平移求值。只有执行时才能识别公式列，
                    // 随条件格重写而更新的范围由动态监听维护，普通条件仅保留静态依赖。
                    self.result.volatile_ref |= id.is_volatile_ref()
                        || (id == FuncId::Other
                            && args.len() == 3
                            && super::extra::is_database_function(name.as_str()));
                }
                self.result.visibility |= id.is_visibility();
                self.result.reads_style |= super::compiled::reads_cell_style(id, args.first());
                if id.is_volatile() {
                    self.result.volatile = true;
                    if id.is_nondeterministic_volatile() {
                        self.result.nondet_volatile = true;
                    }
                    if id == FuncId::Today {
                        self.result.has_today = true;
                    } else {
                        self.result.has_other_volatile = true;
                    }
                }
                let sumif_rect = if matches!(id, FuncId::SumIf | FuncId::AverageIf) {
                    sumif_amount_rect_shifted(wb, si, args, dr, dc)
                } else {
                    None
                };
                if matches!(id, FuncId::SumIf | FuncId::AverageIf) && args.len() == 3 && sumif_rect.is_none() {
                    // Named and computed anchors need the expanded target recorded at evaluation.
                    self.result.volatile_ref = true;
                }
                let group_reducer_arg = match name.as_str() {
                    "GROUPBY" => Some(2usize),
                    "PIVOTBY" => Some(3usize),
                    _ => None,
                };
                let lambda_helper_eta = args.len() >= 2
                    && matches!(
                        id,
                        FuncId::ByRow
                            | FuncId::ByCol
                            | FuncId::Map
                            | FuncId::Reduce
                            | FuncId::Scan
                            | FuncId::MakeArray
                    );
                let narrow = if self.narrow_lookups {
                    if self.bound.is_empty() {
                        super::compiled::lookup_narrowing_at(id, args, self.row, self.col, dr, dc)
                    } else if matches!(args.get(2), Some(Node::Number(_))) {
                        super::compiled::lookup_narrowing(id, args)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if narrow.as_ref().is_some_and(|n| n.uses_pos_fn) {
                    self.result.structural_sensitive = true;
                }
                for (i, a) in args.iter().enumerate() {
                    if i == 1
                        && let Some(narrow) = &narrow
                    {
                        self.push_lookup_narrowing(narrow, si, dr, dc);
                    } else if i == 2 && narrow.is_some() {
                        // Statically folded index (`Number`, `+/-`, `COLUMN`/`COLUMNS`/`ROW`/`ROWS`)
                        // has no cell-value dependencies; structural sensitivity is already recorded above.
                    } else if i == 2
                        && let Some(rect) = sumif_rect
                    {
                        self.result.rects.push(rect);
                    } else if group_reducer_arg == Some(i) {
                        self.walk_eta_reducer(a, si, dr, dc, true);
                    } else if lambda_helper_eta && i + 1 == args.len() {
                        self.walk_eta_reducer(a, si, dr, dc, false);
                    } else {
                        self.walk(a, si, dr, dc);
                    }
                }
            }
            Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => self.walk(x, si, dr, dc),
            Node::Binary(_, l, r) => {
                self.walk(l, si, dr, dc);
                self.walk(r, si, dr, dc);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum MetadataUse {
    Pivot,
    FormulaText,
}

/// Shared by the validation snapshot and private preview. Resolves definitions
/// through the regular NameScope / LET / LAMBDA walk with its original limits.
pub struct FormulaSnapshotReads<'a> {
    wb: &'a crate::Workbook,
    sheets: Option<super::SheetNameIndex>,
    names: Option<super::NameIndex>,
    tables: bool,
}

impl<'a> FormulaSnapshotReads<'a> {
    pub fn new(wb: &'a crate::Workbook) -> Self {
        Self {
            wb,
            sheets: super::SheetNameIndex::build_if_needed(wb),
            names: super::NameIndex::build_if_needed(wb),
            tables: wb.sheets.iter().any(|sh| !sh.tables.is_empty()),
        }
    }

    fn observes(&self, key: CellKey, formula: &str, usage: MetadataUse) -> bool {
        let mut seen = false;
        let mut walker = Walker {
            binding_probe: Some(BindingProbe::Metadata(usage, &mut seen)),
            wb: self.wb,
            sheet_index: self.sheets.as_ref(),
            name_index: self.names.as_ref(),
            has_tables: self.tables,
            row: key.1,
            col: key.2,
            bound: Vec::new(),
            names: Vec::new(),
            name_expansions: 0,
            narrow_lookups: false,
            result: Dependencies::default(),
        };
        walker.formula(key.0, formula);
        let uncertain = walker.result.unparsed || walker.result.runtime;
        drop(walker);
        seen || uncertain
    }

    pub fn may_use_pivot_data(&self, sheet: usize, formula: &str) -> bool {
        self.observes((sheet, 0, 0), formula, MetadataUse::Pivot)
    }

    pub(crate) fn reads_formula_text(&self, key: CellKey, formula: &str) -> bool {
        self.observes(key, formula, MetadataUse::FormulaText)
    }
}

pub fn refs_of(wb: &crate::Workbook, si: usize, formula: &str) -> Vec<Rect> {
    dependencies(wb, (si, 0, 0), formula).rects
}

/// Resolve all static dependency rectangles of `formula` evaluated at `(si, row, col)`.
/// Unlike [`refs_of`], preserves row/col context for structured table references (`[@Col]`)
/// and relative defined names.
pub fn refs_of_at(
    wb: &crate::Workbook,
    si: usize,
    row: u32,
    col: u32,
    formula: &str,
) -> Vec<Rect> {
    dependencies(wb, (si, row, col), formula).rects
}

pub(super) fn parallel_inputs(wb: &crate::Workbook, key: CellKey, src: &str) -> Option<Vec<Rect>> {
    let info = dependencies(wb, key, src);
    (!info.runtime && !info.nondet_volatile && !info.volatile_ref).then_some(info.rects)
}

pub(super) fn parallel_inputs_arc(
    wb: &crate::Workbook,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: &Arc<str>,
) -> Option<Vec<Rect>> {
    let info = dependencies_arc_with(wb, None, name_index, has_tables, key, formula);
    (!info.runtime && !info.nondet_volatile && !info.volatile_ref).then_some(info.rects)
}

pub(super) fn visit_parallel_inputs_ref(
    wb: &crate::Workbook,
    sheet_ix: Option<&super::SheetNameIndex>,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: crate::store::FormulaRef<'_>,
    mut visit: impl FnMut(Rect),
) -> bool {
    if !has_tables || !formula.has_bracket() {
        let fast = super::compiled::with_ref_summary_ref(
            formula,
            key.1,
            key.2,
            |summary, _node, dr, dc| match summary {
                super::compiled::TemplateRefSummary::Simple { flags, spans } => {
                    if (flags & super::compiled::TEMPLATE_FLAG_NONDET_VOLATILE) != 0 {
                        return Some(false);
                    }
                    for span in spans.iter() {
                        let (r1, c1, r2, c2) = span.resolve(dr, dc);
                        let sheet = sheet_index_with(wb, sheet_ix, span.sheet.as_deref(), key.0);
                        visit(Rect {
                            sheet,
                            r1,
                            c1,
                            r2,
                            c2,
                        });
                    }
                    Some(true)
                }
                super::compiled::TemplateRefSummary::Complex => None,
            },
        );
        match fast {
            Ok(Some(ok)) => return ok,
            Err(_) => return true,
            Ok(None) => {}
        }
    }
    let info = dependencies_ref_with(wb, sheet_ix, name_index, has_tables, key, formula);
    if info.runtime || info.nondet_volatile || info.volatile_ref {
        return false;
    }
    for r in info.rects {
        visit(r);
    }
    true
}

#[allow(dead_code)]
pub(super) fn visit_parallel_inputs_arc(
    wb: &crate::Workbook,
    sheet_ix: Option<&super::SheetNameIndex>,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: &Arc<str>,
    mut visit: impl FnMut(Rect),
) -> bool {
    if !has_tables || !formula.as_bytes().contains(&b'[') {
        let fast = super::compiled::with_ref_summary_arc(
            formula,
            key.1,
            key.2,
            |summary, _node, dr, dc| match summary {
                super::compiled::TemplateRefSummary::Simple { flags, spans } => {
                    if (flags & super::compiled::TEMPLATE_FLAG_NONDET_VOLATILE) != 0 {
                        return Some(false);
                    }
                    for span in spans.iter() {
                        let (r1, c1, r2, c2) = span.resolve(dr, dc);
                        let sheet = sheet_index_with(wb, sheet_ix, span.sheet.as_deref(), key.0);
                        visit(Rect {
                            sheet,
                            r1,
                            c1,
                            r2,
                            c2,
                        });
                    }
                    Some(true)
                }
                super::compiled::TemplateRefSummary::Complex => None,
            },
        );
        match fast {
            Ok(Some(ok)) => return ok,
            Err(_) => return true,
            Ok(None) => {}
        }
    }
    let info = dependencies_arc_with(wb, sheet_ix, name_index, has_tables, key, formula);
    if info.runtime || info.nondet_volatile || info.volatile_ref {
        return false;
    }
    for r in info.rects {
        visit(r);
    }
    true
}

#[inline]
fn rect_hits_sorted_targets(
    sheet: usize,
    r1: i64,
    c1: i64,
    r2: i64,
    c2: i64,
    bboxes: &[Option<(i64, i64, i64, i64)>],
    sorted_targets: &[CellKey],
) -> bool {
    let Some(&(br1, bc1, br2, bc2)) = bboxes.get(sheet).and_then(|b| b.as_ref()) else {
        return false;
    };
    if r2 < br1 || r1 > br2 || c2 < bc1 || c1 > bc2 {
        return false;
    }
    let lo_r = r1.max(0) as u32;
    let hi_r = r2.max(0) as u32;
    let lo_c = c1.max(0) as u32;
    let hi_c = c2.max(0) as u32;
    let idx = sorted_targets.partition_point(|&(s, r, c)| (s, r, c) < (sheet, lo_r, lo_c));
    for &(s, r, c) in &sorted_targets[idx..] {
        if s != sheet || r > hi_r {
            break;
        }
        if c >= lo_c && c <= hi_c {
            return true;
        }
    }
    false
}

/// Fast zero-allocation pre-check for Pass-0 spill convergence: returns `false` if no formula
/// in `formulas` is dynamic (`INDIRECT`/`OFFSET`/runtime) or directly references any cell in
/// `sorted_targets`, allowing `recalc_selected` to skip a full 1M-formula `Deps::build_filtered`.
pub(super) fn any_formula_depends_on_sorted(
    wb: &crate::Workbook,
    selected: Option<&[bool]>,
    formulas: &[CellKey],
    sorted_targets: &[CellKey],
) -> bool {
    if formulas.is_empty() {
        return false;
    }
    if wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(i, _)| selected.is_none_or(|s| s[*i]))
        .any(|(_, sh)| sh.spill_shapes.values().any(|&shape| shape == (0, 0)))
    {
        return true;
    }
    let mut bboxes: Vec<Option<(i64, i64, i64, i64)>> = vec![None; wb.sheets.len()];
    for &(si, r, c) in sorted_targets {
        if let Some(slot) = bboxes.get_mut(si) {
            let (ri, ci) = (i64::from(r), i64::from(c));
            *slot = Some(match *slot {
                Some((r1, c1, r2, c2)) => (r1.min(ri), c1.min(ci), r2.max(ri), c2.max(ci)),
                None => (ri, ci, ri, ci),
            });
        }
    }
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let sheet_ix = super::SheetNameIndex::build_if_needed(wb);
    let sheet_ix_ref = sheet_ix.as_ref();
    let name_index = super::NameIndex::build_if_needed(wb);
    let check_one = |&(si, row, col): &CellKey| -> bool {
        let Some(f_ref) = wb
            .sheets
            .get(si)
            .and_then(|s| s.formula_ref_of(row, col))
        else {
            return false;
        };
        if !has_tables || !f_ref.has_bracket() {
            let fast = super::compiled::with_ref_summary_ref(
                f_ref,
                row,
                col,
                |summary, _node, dr, dc| match summary {
                    super::compiled::TemplateRefSummary::Simple { spans, .. } => {
                        for span in spans.iter() {
                            let target_si =
                                sheet_index_with(wb, sheet_ix_ref, span.sheet.as_deref(), si);
                            if bboxes.get(target_si).is_none_or(Option::is_none) {
                                continue;
                            }
                            let (r1, c1, r2, c2) = span.resolve(dr, dc);
                            if rect_hits_sorted_targets(
                                target_si,
                                r1,
                                c1,
                                r2,
                                c2,
                                &bboxes,
                                sorted_targets,
                            ) {
                                return Some(true);
                            }
                        }
                        Some(false)
                    }
                    super::compiled::TemplateRefSummary::Complex => None,
                },
            );
            match fast {
                Ok(Some(hit)) => return hit,
                Err(_) => return false,
                Ok(None) => {}
            }
        }
        let info = dependencies_ref_with(wb, sheet_ix_ref, name_index.as_ref(), has_tables, (si, row, col), f_ref);
        info.runtime
            || info.volatile_ref
            || info.rects.iter().any(|r| {
                rect_hits_sorted_targets(r.sheet, r.r1, r.c1, r.r2, r.c2, &bboxes, sorted_targets)
            })
    };

    const CHUNK: usize = 1024;
    if formulas.len() < CHUNK * 2 {
        return formulas.iter().any(check_one);
    }
    let workers = super::pool::max_workers()
        .min(formulas.len().div_ceil(CHUNK))
        .clamp(1, 16);
    if workers < 2 {
        return formulas.iter().any(check_one);
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let hit = AtomicBool::new(false);
    let next_chunk = AtomicUsize::new(0);
    let total_chunks = formulas.len().div_ceil(CHUNK);
    super::pool::run_parallel(workers, |_| {
        while !hit.load(Ordering::Relaxed) {
            let ci = next_chunk.fetch_add(1, Ordering::Relaxed);
            if ci >= total_chunks {
                break;
            }
            let start = ci * CHUNK;
            let end = (start + CHUNK).min(formulas.len());
            if formulas[start..end].iter().any(&check_one) {
                hit.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    hit.load(Ordering::Relaxed)
}

/// Returns `true` if any formula on `src_si` references `target_si` (or has dynamic/runtime refs
/// that may resolve to `target_si`). Used by single-sheet recalculation in manual mode to keep
/// downstream sheets pending after `target_si` mutates cells or spill tails.
pub(super) fn sheet_depends_on_sheet(
    wb: &crate::Workbook,
    src_si: usize,
    target_si: usize,
) -> bool {
    let Some(sh) = wb.sheets.get(src_si) else {
        return false;
    };
    if !sh.has_formulas() {
        return false;
    }
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let sheet_ix = super::SheetNameIndex::build_if_needed(wb);
    let sheet_ix_ref = sheet_ix.as_ref();
    let name_index = super::NameIndex::build_if_needed(wb);
    for (cell_ref, view) in sh.formula_cells() {
        let Some(f_ref) = view.formula_ref() else {
            continue;
        };
        if !has_tables || !f_ref.has_bracket() {
            let fast = super::compiled::with_ref_summary_ref(
                f_ref,
                cell_ref.row,
                cell_ref.col,
                |summary, _node, _dr, _dc| match summary {
                    super::compiled::TemplateRefSummary::Simple { spans, .. } => {
                        for span in spans.iter() {
                            let resolved_si =
                                sheet_index_with(wb, sheet_ix_ref, span.sheet.as_deref(), src_si);
                            if resolved_si == target_si {
                                return Some(true);
                            }
                        }
                        Some(false)
                    }
                    super::compiled::TemplateRefSummary::Complex => None,
                },
            );
            match fast {
                Ok(Some(true)) => return true,
                Ok(Some(false)) | Err(_) => continue,
                Ok(None) => {}
            }
        }
        let info = dependencies_ref_with(
            wb,
            sheet_ix_ref,
            name_index.as_ref(),
            has_tables,
            (src_si, cell_ref.row, cell_ref.col),
            f_ref,
        );
        if info.runtime
            || info.volatile_ref
            || info.rects.iter().any(|r| r.sheet == target_si)
        {
            return true;
        }
    }
    false
}

fn dependencies(wb: &crate::Workbook, key: CellKey, formula: &str) -> Dependencies {
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let mut walker = Walker {
        binding_probe: None,
        wb,
        sheet_index: None,
        name_index: None,
        has_tables,
        row: key.1,
        col: key.2,
        bound: Vec::new(),
        names: Vec::new(),
        name_expansions: 0,
        narrow_lookups: false,
        result: Dependencies::default(),
    };
    walker.formula(key.0, formula);
    walker.result
}

fn dependencies_ref(
    wb: &crate::Workbook,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: crate::store::FormulaRef<'_>,
) -> Dependencies {
    dependencies_ref_with(wb, None, name_index, has_tables, key, formula)
}

fn dependencies_ref_with(
    wb: &crate::Workbook,
    sheet_index: Option<&super::SheetNameIndex>,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: crate::store::FormulaRef<'_>,
) -> Dependencies {
    probe_ref(wb, sheet_index, name_index, has_tables, key, formula, None)
}

fn probe_ref(
    wb: &crate::Workbook,
    sheet_index: Option<&super::SheetNameIndex>,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: crate::store::FormulaRef<'_>,
    binding_probe: Option<BindingProbe<'_>>,
) -> Dependencies {
    let mut walker = Walker {
        binding_probe,
        wb,
        sheet_index,
        name_index,
        has_tables,
        row: key.1,
        col: key.2,
        bound: Vec::new(),
        names: Vec::new(),
        name_expansions: 0,
        narrow_lookups: true,
        result: Dependencies::default(),
    };
    walker.formula_ref(key.0, formula);
    walker.result
}

#[allow(dead_code)]
fn dependencies_arc(
    wb: &crate::Workbook,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: &Arc<str>,
) -> Dependencies {
    dependencies_arc_with(wb, None, name_index, has_tables, key, formula)
}

fn dependencies_arc_with(
    wb: &crate::Workbook,
    sheet_index: Option<&super::SheetNameIndex>,
    name_index: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: &Arc<str>,
) -> Dependencies {
    let mut walker = Walker {
        binding_probe: None,
        wb,
        sheet_index,
        name_index,
        has_tables,
        row: key.1,
        col: key.2,
        bound: Vec::new(),
        names: Vec::new(),
        name_expansions: 0,
        narrow_lookups: true,
        result: Dependencies::default(),
    };
    walker.formula_arc(key.0, formula);
    walker.result
}

const DEP_FLAG_UNPARSED: u16 = 1 << 0;
const DEP_FLAG_RECHECK_ON_OPEN: u16 = 1 << 1;
const DEP_FLAG_VOLATILE: u16 = 1 << 2;
const DEP_FLAG_HAS_TODAY: u16 = 1 << 3;
const DEP_FLAG_HAS_OTHER_VOLATILE: u16 = 1 << 4;
const DEP_FLAG_VOLATILE_REF: u16 = 1 << 5;
const DEP_FLAG_VISIBILITY: u16 = 1 << 6;
const DEP_FLAG_RUNTIME: u16 = 1 << 7;
const DEP_FLAG_SPILL_OP: u16 = 1 << 8;
const DEP_FLAG_CACHED_SPILL_ERR: u16 = 1 << 9;
const DEP_FLAG_STRUCTURAL_SENSITIVE: u16 = 1 << 10;
const DEP_FLAG_INDIRECT_DEF: u16 = 1 << 11;
const DEP_FLAG_SHADOWED_BINDING: u16 = 1 << 12;
const DEP_FLAG_READS_STYLE: u16 = 1 << 13;
const OPEN_CLOSURE_CHECK_LIMIT: usize = 65_536;

#[derive(Default)]
struct LoadedCacheCheck {
    dirty: Vec<CellKey>,
    unparsed: bool,
    bindings: Vec<CellKey>,
}

struct BuiltEntry {
    key: CompactCellKey,
    rect_start: u32,
    rect_len: u32,
    flags: u16,
}

fn extract_flat_deps(
    wb: &crate::Workbook,
    sheet_ix: Option<&super::SheetNameIndex>,
    name_ix: Option<&super::NameIndex>,
    has_tables: bool,
    key: CellKey,
    formula: crate::store::FormulaRef<'_>,
    is_spill_err: bool,
    rects_out: &mut Vec<CompactRect>,
) -> BuiltEntry {
    let rect_start = rects_out.len() as u32;
    let mut flags = if is_spill_err {
        DEP_FLAG_CACHED_SPILL_ERR
    } else {
        0
    };
    let fast_done = if !has_tables || !formula.has_bracket() {
        let fast = super::compiled::with_ref_summary_ref(
            formula,
            key.1,
            key.2,
            |summary, _node, dr, dc| match summary {
                super::compiled::TemplateRefSummary::Simple {
                    flags: tf,
                    spans,
                } => {
                    if (tf & super::compiled::TEMPLATE_FLAG_VOLATILE) != 0 {
                        flags |= DEP_FLAG_VOLATILE;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_HAS_TODAY) != 0 {
                        flags |= DEP_FLAG_HAS_TODAY;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_HAS_OTHER_VOLATILE) != 0 {
                        flags |= DEP_FLAG_HAS_OTHER_VOLATILE;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_READS_STYLE) != 0 {
                        flags |= DEP_FLAG_READS_STYLE;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_VISIBILITY) != 0 {
                        flags |= DEP_FLAG_VISIBILITY;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_READS_ENV) != 0 {
                        flags |= DEP_FLAG_RECHECK_ON_OPEN;
                    }
                    if (tf & super::compiled::TEMPLATE_FLAG_STRUCTURAL_SENSITIVE) != 0 {
                        flags |= DEP_FLAG_STRUCTURAL_SENSITIVE;
                    }
                    for span in spans.iter() {
                        let (r1, c1, r2, c2) = span.resolve(dr, dc);
                        let sheet = sheet_index_with(wb, sheet_ix, span.sheet.as_deref(), key.0);
                        if let Some(cr) = CompactRect::from_rect(Rect {
                            sheet,
                            r1,
                            c1,
                            r2,
                            c2,
                        }) {
                            rects_out.push(cr);
                        }
                    }
                    true
                }
                super::compiled::TemplateRefSummary::Complex => false,
            },
        );
        match fast {
            Ok(true) => true,
            Err(_) => {
                flags |= DEP_FLAG_UNPARSED;
                true
            }
            Ok(false) => false,
        }
    } else {
        false
    };
    if !fast_done {
        let info = dependencies_ref_with(wb, sheet_ix, name_ix, has_tables, key, formula);
        if info.unparsed {
            flags |= DEP_FLAG_UNPARSED;
        }
        if info.recheck_on_open {
            flags |= DEP_FLAG_RECHECK_ON_OPEN;
        }
        if info.binding_shadows_name && !info.rects.is_empty() {
            flags |= DEP_FLAG_SHADOWED_BINDING;
        }
        if info.volatile {
            flags |= DEP_FLAG_VOLATILE;
        }
        if info.has_today {
            flags |= DEP_FLAG_HAS_TODAY;
        }
        if info.has_other_volatile {
            flags |= DEP_FLAG_HAS_OTHER_VOLATILE;
        }
        if info.volatile_ref {
            flags |= DEP_FLAG_VOLATILE_REF;
        }
        if info.reads_style {
            flags |= DEP_FLAG_READS_STYLE;
        }
        if info.visibility {
            flags |= DEP_FLAG_VISIBILITY;
        }
        if info.runtime {
            flags |= DEP_FLAG_RUNTIME;
        }
        if info.spill_op {
            flags |= DEP_FLAG_SPILL_OP;
        }
        if info.structural_sensitive {
            flags |= DEP_FLAG_STRUCTURAL_SENSITIVE;
        }
        if info.indirect_definition {
            flags |= DEP_FLAG_INDIRECT_DEF;
        }
        for r in info.rects {
            if let Some(cr) = CompactRect::from_rect(r) {
                rects_out.push(cr);
            }
        }
    }
    let rect_len = (rects_out.len() as u32) - rect_start;
    BuiltEntry {
        key: CompactCellKey::from_key(key),
        rect_start,
        rect_len,
        flags,
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn is_structural_stable(
    cell_value_empty: bool,
    old_was_structural_sensitive: bool,
    new_flags: u16,
    old_compact: &[CompactRect],
    new_compact: &[CompactRect],
    sheet: usize,
    shift: &crate::refs::Shift,
    op: &crate::structural::Structural,
) -> bool {
    !cell_value_empty
        && !old_was_structural_sensitive
        && (new_flags & (DEP_FLAG_STRUCTURAL_SENSITIVE | DEP_FLAG_RUNTIME | DEP_FLAG_VOLATILE_REF))
            == 0
        && new_compact.len() == old_compact.len()
        && old_compact.iter().zip(new_compact).all(|(r, n)| {
            if r.is_point() {
                let relocated = if r.sheet as usize == sheet {
                    crate::sync::shift_structural_coord(r.r1, r.c1, op)
                        .map(|(row, col)| (r.sheet, row, col))
                } else {
                    Some((r.sheet, r.r1, r.c1))
                };
                n.is_point()
                    && relocated
                        .is_some_and(|(s, row, col)| s == n.sheet && row == n.r1 && col == n.c1)
            } else {
                *r == *n
                    && ((r.sheet as usize != sheet)
                        || (match shift.axis {
                            crate::refs::Axis::Row => r.r2,
                            crate::refs::Axis::Col => r.c2,
                        }) < shift.at)
            }
        })
}

impl Deps {
    pub fn build(wb: &crate::Workbook) -> Deps {
        Self::build_filtered(wb, None)
    }

    pub(crate) fn build_filtered(wb: &crate::Workbook, selected: Option<&[bool]>) -> Deps {
        Self::build_index(wb, selected, None)
    }

    /// [`Self::build`] that polls `cancel` between extraction chunks and returns `None` as soon
    /// as it is set, so a superseded background rebuild releases its workbook snapshot promptly.
    pub fn build_cancellable(
        wb: &crate::Workbook,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<Deps> {
        Self::build_index_cancellable(wb, None, None, Some(cancel))
    }

    /// Cancellable [`Self::build_after_recalc`]: use only immediately after a completed
    /// whole-workbook calculation of `wb`.
    pub fn build_after_recalc_cancellable(
        wb: &crate::Workbook,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<Self> {
        let mut graph = Self::build_cancellable(wb, cancel)?;
        graph.mark_computed_baseline(wb);
        Some(graph)
    }

    fn build_index(
        wb: &crate::Workbook,
        selected: Option<&[bool]>,
        inspect: Option<&mut LoadedCacheCheck>,
    ) -> Deps {
        Self::build_index_cancellable(wb, selected, inspect, None)
            .expect("an uncancellable dependency build always completes")
    }

    fn build_index_cancellable(
        wb: &crate::Workbook,
        selected: Option<&[bool]>,
        mut inspect: Option<&mut LoadedCacheCheck>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Deps> {
        let is_cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        let mut jobs: Vec<(CellKey, crate::store::FormulaRef<'_>, bool)> = Vec::new();
        let mut any_empty_cached = false;
        for (si, sheet) in wb.sheets.iter().enumerate() {
            if selected.is_some_and(|mask| !mask.get(si).copied().unwrap_or(false)) {
                continue;
            }
            if is_cancelled() {
                return None;
            }
            for (cell_ref, view) in sheet.formula_cells() {
                if let Some(f) = view.formula_ref() {
                    let val = view.value();
                    any_empty_cached |= val.as_ref().is_empty();
                    let is_spill_err = super::is_cached_spill_error(val.as_ref());
                    jobs.push(((si, cell_ref.row, cell_ref.col), f, is_spill_err));
                }
            }
        }
        if !jobs.is_sorted_by_key(|j| j.0) {
            jobs.sort_unstable_by_key(|j| j.0);
        }
        let mut deps = Deps {
            any_empty_cached_formula: any_empty_cached,
            ..Default::default()
        };
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index = super::SheetNameIndex::build_if_needed(wb);
        let sheet_ix_ref = sheet_index.as_ref();
        let name_index = super::NameIndex::build_if_needed(wb);
        let name_ix_ref = name_index.as_ref();
        let mut blocked_spills: Vec<CellKey> = Vec::new();
        let mut base_keys: Vec<CompactCellKey> = Vec::with_capacity(jobs.len());
        let mut base_offsets: Vec<u32> = Vec::with_capacity(jobs.len() + 1);
        let mut base_rects: Vec<CompactRect> = Vec::with_capacity(jobs.len().saturating_mul(2));

        let mut merge_entry = |deps: &mut Deps,
                               entry: BuiltEntry,
                               chunk_rects: &[CompactRect]| {
            let key = entry.key.to_key();
            let f = entry.flags;
            if let Some(check) = &mut inspect {
                check.unparsed |= f & DEP_FLAG_UNPARSED != 0;
                if f & DEP_FLAG_RECHECK_ON_OPEN != 0 {
                    check.dirty.push(key);
                }
                if f & DEP_FLAG_SHADOWED_BINDING != 0 {
                    check.bindings.push(key);
                }
            }
            if (f & DEP_FLAG_CACHED_SPILL_ERR) != 0 {
                blocked_spills.push(key);
            }
            if (f & DEP_FLAG_INDIRECT_DEF) != 0 {
                deps.indirect_definitions.insert(key);
            }
            if (f & DEP_FLAG_STRUCTURAL_SENSITIVE) != 0 {
                deps.structural_sensitive.insert(key);
            }
            if (f & DEP_FLAG_READS_STYLE) != 0 {
                deps.style_readers.insert(key);
            }
            if (f & DEP_FLAG_VISIBILITY) != 0 {
                deps.visibility.insert(key);
            }
            if (f & DEP_FLAG_SPILL_OP) != 0 {
                deps.has_spill_op_refs = true;
            }
            if (f & DEP_FLAG_RUNTIME) != 0 {
                deps.runtime_refs.insert(key);
            }
            if (f & DEP_FLAG_VOLATILE_REF) != 0 {
                deps.volatile_refs.insert(key);
            }
            if (f & DEP_FLAG_VOLATILE) != 0 {
                deps.volatile.insert(key);
                if (f & DEP_FLAG_HAS_TODAY) != 0
                    && (f & DEP_FLAG_HAS_OTHER_VOLATILE) == 0
                    && (f & DEP_FLAG_VOLATILE_REF) == 0
                {
                    deps.today_only_cells.insert(key);
                }
            }
            if entry.rect_len == 0 {
                return;
            }
            let id = u32::try_from(base_keys.len()).expect("more than 2^32 indexed formulas");
            base_keys.push(entry.key);
            base_offsets.push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
            let rs = entry.rect_start as usize;
            let re = rs + entry.rect_len as usize;
            let slice = &chunk_rects[rs..re];
            base_rects.extend_from_slice(slice);
            for &r in slice {
                if r.is_point() {
                    deps.points_by_col
                        .get_or_default_mut((r.sheet, r.c1))
                        .push_bulk(r.r1, id);
                } else {
                    deps.register_area_bulk(r, id);
                }
            }
            deps.rect_count += slice.len();
        };

        let workers = if jobs.len() >= 2_048 {
            super::pool::max_workers()
                .min(jobs.len().div_ceil(512))
                .min(16)
        } else {
            1
        };
        if workers <= 1 {
            let mut rects_scratch = Vec::with_capacity(16);
            for (n, &(key, f, is_spill_err)) in jobs.iter().enumerate() {
                if n & 1_023 == 1_023 && is_cancelled() {
                    return None;
                }
                rects_scratch.clear();
                let entry = extract_flat_deps(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    key,
                    f,
                    is_spill_err,
                    &mut rects_scratch,
                );
                merge_entry(&mut deps, entry, &rects_scratch);
            }
        } else {
            use std::sync::atomic::{AtomicUsize, Ordering};
            const CHUNK: usize = 512;
            const WAVE_CHUNKS: usize = 64; // 32k formulas/wave -> <3 MB temp RAM instead of 270 MB!
            let total_chunks = jobs.len().div_ceil(CHUNK);
            let jobs_slice = jobs.as_slice();
            let mut wave_start = 0usize;
            while wave_start < total_chunks {
                let wave_end = (wave_start + WAVE_CHUNKS).min(total_chunks);
                let wave_len = wave_end - wave_start;
                let next_local = AtomicUsize::new(0);
                let outputs: Vec<Mutex<(Vec<BuiltEntry>, Vec<CompactRect>)>> = (0..wave_len)
                    .map(|_| Mutex::new((Vec::new(), Vec::new())))
                    .collect();
                super::pool::run_parallel(workers.min(wave_len), |_| {
                    loop {
                        let li = next_local.fetch_add(1, Ordering::Relaxed);
                        if li >= wave_len || is_cancelled() {
                            break;
                        }
                        let ci = wave_start + li;
                        let start = ci * CHUNK;
                        let end = (start + CHUNK).min(jobs_slice.len());
                        let mut entries = Vec::with_capacity(end - start);
                        let mut rects = Vec::with_capacity((end - start).saturating_mul(2));
                        for &(key, f, is_spill_err) in &jobs_slice[start..end] {
                            entries.push(extract_flat_deps(
                                wb,
                                sheet_ix_ref,
                                name_ix_ref,
                                has_tables,
                                key,
                                f,
                                is_spill_err,
                                &mut rects,
                            ));
                        }
                        *outputs[li].lock().unwrap() = (entries, rects);
                    }
                });
                if is_cancelled() {
                    return None;
                }
                for chunk_mutex in outputs {
                    let (entries, rects) = chunk_mutex.into_inner().unwrap();
                    for entry in entries {
                        merge_entry(&mut deps, entry, &rects);
                    }
                }
                wave_start = wave_end;
            }
        }
        if !base_keys.is_empty() {
            base_offsets.push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
        }
        base_keys.shrink_to_fit();
        base_offsets.shrink_to_fit();
        base_rects.shrink_to_fit();
        let base_len = base_keys.len();
        let base_keys_arc = Arc::new(base_keys);
        deps.slots = SlotTable::from_sorted_base(base_keys_arc.clone());
        deps.refs = RefMap::from_csr(base_keys_arc, base_len, base_offsets, base_rects);
        for area in deps.areas.as_mut_slice_flushed() {
            Arc::make_mut(&mut area.subscribers).shrink_to_fit();
        }
        if is_cancelled() {
            return None;
        }
        deps.index_workbook_spills(wb, selected, &blocked_spills);
        deps.seal_indexes();
        if let Some(check) = inspect && !check.unparsed && !check.bindings.is_empty() {
            deps.recheck_bound_inputs(wb, sheet_ix_ref, name_ix_ref, has_tables, &jobs, check);
        }
        Some(deps)
    }

    /// Incrementally refresh spill watches for specific anchor keys without rebuilding the full graph.
    pub(crate) fn refresh_spills(
        &mut self,
        wb: &crate::Workbook,
        keys: impl IntoIterator<Item = CellKey>,
    ) {
        for key in keys {
            let is_spill_err = wb
                .sheets
                .get(key.0)
                .and_then(|s| s.get(key.1, key.2))
                .is_some_and(|c| super::is_cached_spill_error(&c.value));
            self.index_cell_spill(wb, key, is_spill_err);
        }
    }

    /// Use only immediately after a completed whole-workbook calculation.
    /// A graph built from a fast-opened OOXML file does not validate its <v> caches.
    pub fn build_after_recalc(wb: &crate::Workbook) -> Self {
        let mut graph = Self::build(wb);
        graph.mark_computed_baseline(wb);
        graph
    }

    /// Certify a cached structural baseline when no formula needs updating.
    pub fn build_with_cached_baseline(wb: &crate::Workbook, trust_cached_values: bool) -> Self {
        if trust_cached_values {
            Self::build_for_cached_open(wb, Vec::new()).0
        } else {
            Self::build(wb)
        }
    }

    /// Inspect a workbook whose producer declares calculation complete apart from `dirty`
    /// and whose caller has verified the external inputs, if any.
    /// A parse failure can hide a volatile input or a reader of a changed cell.
    pub fn build_for_cached_open(wb: &crate::Workbook, dirty: Vec<CellKey>) -> (Self, OpenRecalc) {
        if wb.load_incomplete {
            return (Self::build(wb), OpenRecalc::Full);
        }
        Self::plan_loaded_formula_cache(wb, dirty)
    }

    /// The loader has verified the formula data. A retained BIFF8 package can meet
    /// this condition even when its objects still require restricted in-place saving.
    pub fn plan_loaded_formula_cache(wb: &crate::Workbook, dirty: Vec<CellKey>) -> (Self, OpenRecalc) {
        let mut check = LoadedCacheCheck { dirty, ..Default::default() };
        let mut graph = Self::build_index(wb, None, Some(&mut check));
        let checked_day = (!graph.today_only_cells.is_empty()).then(|| Self::current_day(wb));
        let plan = if check.unparsed {
            OpenRecalc::Full
        } else {
            graph.plan_cached_open(wb, check.dirty, checked_day)
        };
        graph.computed_baseline = plan == OpenRecalc::Reuse;
        if graph.computed_baseline {
            graph.today_eval_day = checked_day.unwrap_or_default();
        }
        (graph, plan)
    }

    /// Older evaluators could cache a referenced formula under its caller's
    /// LET/LAMBDA bindings. Use the sorted build jobs because a formula
    /// reading a constant definition has no entry in the dependency map.
    fn recheck_bound_inputs(
        &self,
        wb: &crate::Workbook,
        sheets: Option<&super::SheetNameIndex>,
        names: Option<&super::NameIndex>,
        has_tables: bool,
        jobs: &[(CellKey, crate::store::FormulaRef<'_>, bool)],
        check: &mut LoadedCacheCheck,
    ) {
        if self.indirect_definitions.is_empty() {
            return;
        }
        let mut pending = Vec::new();
        let mut ids = FxHashSet::default();
        let mut local = Vec::new();
        for &key in &check.bindings {
            let Ok(i) = jobs.binary_search_by_key(&key, |job| job.0) else { continue };
            local.clear();
            let info = probe_ref(wb, sheets, names, has_tables, key, jobs[i].1,
                Some(BindingProbe::Collect(&mut local)));
            for (id, range) in local.drain(..).filter(|(_, range)| !range.is_empty()) {
                ids.insert(id);
                let room = (OPEN_CLOSURE_CHECK_LIMIT + 1).saturating_sub(pending.len());
                pending.extend(info.rects[range].iter().take(room).filter_map(|&r| {
                    CompactRect::from_rect(r).map(|r| (id, r))
                }));
            }
        }
        if pending.is_empty() {
            return;
        }
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort_unstable();
        let reads = |i: usize, wanted: &[usize]| {
            let (key, formula, _) = jobs[i];
            self.indirect_definitions.contains(&key)
                && probe_ref(wb, sheets, names, has_tables, key, formula,
                    Some(BindingProbe::Reads(wanted))).recheck_on_open
        };
        let mut scans = OPEN_CLOSURE_CHECK_LIMIT;
        let mut visits = OPEN_CLOSURE_CHECK_LIMIT;
        let mut columns = None;
        let mut seen = FxHashSet::default();
        while pending.len() + seen.len() <= OPEN_CLOSURE_CHECK_LIMIT {
            let Some((id, r)) = pending.pop() else { return };
            if !seen.insert((id, r)) {
                continue;
            }
            let mut visit = |i: usize| {
                let Some(left) = visits.checked_sub(1) else { return false };
                visits = left;
                if reads(i, &[id]) {
                    check.dirty.push(jobs[i].0);
                }
                if let Some(next) = self.refs.get(&jobs[i].0) {
                    if pending.len() + seen.len() + next.as_slice().len() > OPEN_CLOSURE_CHECK_LIMIT {
                        return false;
                    }
                    pending.extend(next.as_slice().iter().map(|&r| (id, r)));
                }
                true
            };
            let si = r.sheet as usize;
            let lo = jobs.partition_point(|j| j.0 < (si, r.r1, r.c1));
            let hi = jobs.partition_point(|j| j.0 <= (si, r.r2, r.c2));
            if let Some(left) = scans.checked_sub(hi - lo) {
                scans = left;
                if !(lo..hi).filter(|&i| (r.c1..=r.c2).contains(&jobs[i].0.2)).all(visit) {
                    break;
                }
            } else {
                // Row order includes unrelated columns. Build a temporary column
                // index only when repeated or whole-column spans exhaust the scan
                // budget. Each column is already sorted by row in the job list.
                let index = columns.get_or_insert_with(|| {
                    let mut index = std::collections::BTreeMap::<(usize, u32), Vec<usize>>::new();
                    for (i, &((sheet, _, col), _, _)) in jobs.iter().enumerate() {
                        index.entry((sheet, col)).or_default().push(i);
                    }
                    index
                });
                if !index.range((si, r.c1)..=(si, r.c2)).all(|(_, entries)| {
                    let first = entries.partition_point(|&n| jobs[n].0.1 < r.r1);
                    let last = entries.partition_point(|&n| jobs[n].0.1 <= r.r2);
                    entries[first..last].iter().copied().all(&mut visit)
                }) {
                    break;
                }
            }
        }
        // Only names known to collide can have inherited an obsolete binding.
        check.dirty.extend((0..jobs.len()).filter(|&n| reads(n, &ids)).map(|n| jobs[n].0));
    }

    /// The package supplies the calculation declaration and any cells marked calculate-always.
    /// The graph supplies the remaining inputs that can change between calculation sessions.
    fn plan_cached_open(
        &self,
        wb: &crate::Workbook,
        mut dirty: Vec<CellKey>,
        checked_day: Option<i64>,
    ) -> OpenRecalc {
        if wb.calc_pending || wb.calc_manual
            || self.has_uncertain_anchors()
            || self.any_empty_cached_formula
        {
            return OpenRecalc::Full;
        }
        let today = checked_day.map(|day| (wb, day as f64));
        // Preserve the bounded cached-result check for compound TODAY expressions.
        // In a large set, enqueue their roots and let the dependency evaluator share work.
        let check_today_results = dirty.is_empty() && self.volatile.len() == self.today_only_cells.len()
            && self.today_only_cells.len() <= 256;
        for key in self.volatile.iter().copied() {
            if self.is_unchanged_today(today, key) {
                continue;
            }
            let (si, row, col) = key;
            if check_today_results
                && super::from_fvalue(&super::eval_cell(wb, si, row, col)) == wb.sheets[si].value(row, col)
            {
                continue;
            }
            dirty.push(key);
        }
        if dirty.is_empty() {
            return OpenRecalc::Reuse;
        }
        dirty.sort_unstable();
        dirty.dedup();
        if self.dirty_touches_full_open_hazard(wb, &dirty) {
            return OpenRecalc::Full;
        }
        OpenRecalc::Dirty(dirty)
    }

    /// Check whether `dirty` (or its bounded static transitive closure) requires the
    /// whole-workbook evaluator on open: iteration, precision-as-displayed, data tables,
    /// legacy multi-cell CSE / ownerless spills, or an intersection with `volatile_refs`,
    /// dynamic array anchors/footprints, spilled cells, or blocked `#SPILL!` quadrants.
    fn dirty_touches_full_open_hazard(
        &self,
        wb: &crate::Workbook,
        dirty: &[CellKey],
    ) -> bool {
        if wb.calc_iterate
            || wb.precision_as_displayed
            || super::has_registered_data_tables(wb)
        {
            return true;
        }
        let mut any_array_or_spill = false;
        for sh in &wb.sheets {
            if sh.removed_spill_requires_recalc.any()
                || (sh.spill_shapes.is_empty() && !sh.spilled.is_empty())
            {
                return true;
            }
            if !sh.arrays.is_empty()
                || !sh.spill_shapes.is_empty()
                || !sh.spilled.is_empty()
                || !sh.declared_dynamic_formulas.is_empty()
            {
                any_array_or_spill = true;
            }
            for &(anchor, (r1, c1, r2, c2)) in &sh.arrays {
                let single_scalar = (anchor.row, anchor.col) == (r1, c1)
                    && (r1, c1) == (r2, c2)
                    && !sh.spill_shapes.contains_key(&anchor)
                    && sh.formula_of(r1, c1).is_some();
                if single_scalar {
                    continue;
                }
                if (anchor.row, anchor.col) != (r1, c1)
                    || r2 < r1
                    || c2 < c1
                    || sh.spill_shapes.get(&anchor) != Some(&(r2 - r1 + 1, c2 - c1 + 1))
                {
                    return true;
                }
            }
        }
        if self.volatile_refs.is_empty() && !any_array_or_spill {
            return false;
        }
        // If `#` spill-operator edges coexist with unresolved dynamic references on open,
        // a dynamic formula could change a spill shape without refreshing `#` graph edges.
        if self.has_spill_op_refs && !self.volatile_refs.is_empty() {
            return true;
        }

        let check_affected_against_spills = |affected: &HashSet<CellKey>| -> bool {
            if !any_array_or_spill {
                return false;
            }
            let mut per_sheet: Vec<Vec<(u32, u32)>> = vec![Vec::new(); wb.sheets.len()];
            let mut bboxes: Vec<Option<(u32, u32, u32, u32)>> = vec![None; wb.sheets.len()];
            for &(si, r, c) in affected {
                let Some(sh) = wb.sheets.get(si) else {
                    continue;
                };
                let cref = crate::CellRef::new(r, c);
                if sh.spill_shapes.contains_key(&cref)
                    || sh.spilled.contains(&cref)
                    || sh.declared_dynamic_formulas.contains(&cref)
                {
                    return true;
                }
                per_sheet[si].push((r, c));
                bboxes[si] = Some(match bboxes[si] {
                    Some((r1, c1, r2, c2)) => (r1.min(r), c1.min(c), r2.max(r), c2.max(c)),
                    None => (r, c, r, c),
                });
            }
            for (si, sh) in wb.sheets.iter().enumerate() {
                let Some((br1, bc1, br2, bc2)) = bboxes[si] else {
                    continue;
                };
                let cells = &per_sheet[si];
                for &(anchor, (ar1, ac1, ar2, ac2)) in &sh.arrays {
                    if affected.contains(&(si, anchor.row, anchor.col)) {
                        return true;
                    }
                    if ar1 <= br2
                        && ar2 >= br1
                        && ac1 <= bc2
                        && ac2 >= bc1
                        && cells
                            .iter()
                            .any(|&(r, c)| r >= ar1 && r <= ar2 && c >= ac1 && c <= ac2)
                    {
                        return true;
                    }
                }
                for (&anchor, &(rows, cols)) in &sh.spill_shapes {
                    if rows == 0 || cols == 0 {
                        // Blocked `#SPILL!`: any dirty/affected cell down-right of the anchor
                        // could block or unblock the spill footprint.
                        if br2 >= anchor.row
                            && bc2 >= anchor.col
                            && cells.iter().any(|&(r, c)| r >= anchor.row && c >= anchor.col)
                        {
                            return true;
                        }
                        continue;
                    }
                    let sr2 = anchor.row.saturating_add(rows.saturating_sub(1));
                    let sc2 = anchor.col.saturating_add(cols.saturating_sub(1));
                    if anchor.row <= br2
                        && sr2 >= br1
                        && anchor.col <= bc2
                        && sc2 >= bc1
                        && cells.iter().any(|&(r, c)| {
                            r >= anchor.row && r <= sr2 && c >= anchor.col && c <= sc2
                        })
                    {
                        return true;
                    }
                }
            }
            false
        };

        let Some(mut affected) = self.collect_with_today(
            dirty,
            false,
            OPEN_CLOSURE_CHECK_LIMIT,
            None,
            None,
            false,
            None,
        ) else {
            return true;
        };
        for &k in dirty {
            affected.insert(k);
        }
        if !self.volatile_refs.is_empty()
            && affected.iter().any(|k| self.volatile_refs.contains(k))
        {
            return true;
        }
        if check_affected_against_spills(&affected) {
            return true;
        }
        // On open `dynamic_watches` is empty so `recalc_dirty` also evaluates `volatile_refs`
        // and their downstream; fall back to `Full` if any of those touch arrays/spills.
        if !self.volatile_refs.is_empty() && any_array_or_spill {
            if self.volatile_refs.len() > OPEN_CLOSURE_CHECK_LIMIT {
                return true;
            }
            let vrefs: Vec<CellKey> = self.volatile_refs.iter().copied().collect();
            let Some(mut v_affected) = self.collect_with_today(
                &vrefs,
                false,
                OPEN_CLOSURE_CHECK_LIMIT,
                None,
                None,
                false,
                None,
            ) else {
                return true;
            };
            for &k in &vrefs {
                v_affected.insert(k);
            }
            if check_affected_against_spills(&v_affected) {
                return true;
            }
        }
        false
    }

    pub fn mark_computed_baseline(&mut self, wb: &crate::Workbook) {
        self.computed_baseline = !wb.calc_manual && !wb.calc_pending;
        if self.computed_baseline {
            let snapshot = if self.today_only_cells.is_empty() && self.volatile_refs.is_empty() {
                None
            } else {
                wb.sheets
                    .first()
                    .and_then(|s| s.shared_lookup.recalc_snapshot(wb))
            };
            // Missing provenance deliberately leaves the first edit uncertified.
            self.today_eval_day = snapshot.as_ref().map_or(0, |(_, day)| *day);
            if !self.volatile_refs.is_empty()
                && let Some((recorded, _)) = snapshot
                && let Ok(mut wg) = self.dynamic_watches.write()
            {
                for &key in self.volatile_refs.iter() {
                    if let Some(watch) = recorded.get(&key) {
                        let rects = watch.as_slice();
                        if rects.is_empty() {
                            wg.mark_evaluated(key);
                        } else {
                            for &cr in rects {
                                wg.record(key, cr);
                            }
                        }
                    } else {
                        wg.mark_evaluated(key);
                    }
                }
            }
        }
    }

    fn seal_indexes(&mut self) {
        self.seal_points();
        self.seal_area_buckets();
    }

    fn seal_area_buckets(&mut self) {
        let by_col = self.by_col.base_mut_flushed();
        let col_work: usize = by_col
            .iter()
            .filter(|((_, _, shift, _), b)| {
                *shift >= 6
                    && !b.unsorted.is_empty()
                    && (b.centered.is_some() || b.unsorted.len() >= CENTERED_BUCKET_THRESHOLD)
            })
            .map(|(_, b)| b.unsorted.len())
            .sum();
        if col_work > 0 {
            if col_work < 4_096 {
                for (&(_, _, shift, _), bucket) in by_col.iter_mut() {
                    if shift >= 6 {
                        bucket.seal();
                    }
                }
            } else {
                let mut to_seal: Vec<((u32, u32, u32, u32), AreaBucket)> = Vec::new();
                for (&k, bucket) in by_col.iter_mut() {
                    if k.2 >= 6
                        && !bucket.unsorted.is_empty()
                        && (bucket.centered.is_some()
                            || bucket.unsorted.len() >= CENTERED_BUCKET_THRESHOLD)
                    {
                        to_seal.push((k, std::mem::take(bucket)));
                    }
                }
                let workers = super::pool::max_workers().min(to_seal.len()).min(16);
                if workers <= 1 {
                    for (_, b) in &mut to_seal {
                        b.seal();
                    }
                } else {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let boxed: Vec<Mutex<Option<AreaBucket>>> = to_seal
                        .iter_mut()
                        .map(|(_, b)| Mutex::new(Some(std::mem::take(b))))
                        .collect();
                    super::pool::run_parallel(workers, |_| {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if i >= boxed.len() {
                                break;
                            }
                            let mut b = boxed[i].lock().unwrap().take().unwrap();
                            b.seal();
                            *boxed[i].lock().unwrap() = Some(b);
                        }
                    });
                    for ((_, dst), m) in to_seal.iter_mut().zip(boxed) {
                        *dst = m.into_inner().unwrap().unwrap();
                    }
                }
                for (k, b) in to_seal {
                    by_col.insert(k, b);
                }
            }
        }

        let wide = self.wide_by_row.base_mut_flushed();
        let wide_work: usize = wide
            .iter()
            .filter(|((_, shift, _), b)| {
                *shift >= 6
                    && !b.unsorted.is_empty()
                    && (b.centered.is_some() || b.unsorted.len() >= CENTERED_BUCKET_THRESHOLD)
            })
            .map(|(_, b)| b.unsorted.len())
            .sum();
        if wide_work > 0 {
            if wide_work < 4_096 {
                for (&(_, shift, _), bucket) in wide.iter_mut() {
                    if shift >= 6 {
                        bucket.seal();
                    }
                }
            } else {
                let mut to_seal: Vec<((u32, u32, u32), WideBucket)> = Vec::new();
                for (&k, bucket) in wide.iter_mut() {
                    if k.1 >= 6
                        && !bucket.unsorted.is_empty()
                        && (bucket.centered.is_some()
                            || bucket.unsorted.len() >= CENTERED_BUCKET_THRESHOLD)
                    {
                        to_seal.push((k, std::mem::take(bucket)));
                    }
                }
                let workers = super::pool::max_workers().min(to_seal.len()).min(16);
                if workers <= 1 {
                    for (_, b) in &mut to_seal {
                        b.seal();
                    }
                } else {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let boxed: Vec<Mutex<Option<WideBucket>>> = to_seal
                        .iter_mut()
                        .map(|(_, b)| Mutex::new(Some(std::mem::take(b))))
                        .collect();
                    super::pool::run_parallel(workers, |_| {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if i >= boxed.len() {
                                break;
                            }
                            let mut b = boxed[i].lock().unwrap().take().unwrap();
                            b.seal();
                            *boxed[i].lock().unwrap() = Some(b);
                        }
                    });
                    for ((_, dst), m) in to_seal.iter_mut().zip(boxed) {
                        *dst = m.into_inner().unwrap().unwrap();
                    }
                }
                for (k, b) in to_seal {
                    wide.insert(k, b);
                }
            }
        }
    }

    fn seal_points(&mut self) {
        let base = self.points_by_col.base_mut_flushed();
        let total_unsorted: usize = base.values().map(|c| c.unsorted.len()).sum();
        if total_unsorted < 4_096 || base.len() < 2 {
            for col in base.values_mut() {
                col.seal();
            }
            return;
        }
        let mut to_seal: Vec<((u32, u32), PointColumn)> = Vec::new();
        for (&k, col) in base.iter_mut() {
            if !col.unsorted.is_empty() {
                to_seal.push((k, std::mem::take(col)));
            }
        }
        let workers = super::pool::max_workers().min(to_seal.len()).min(16);
        if workers <= 1 {
            for (_, col) in &mut to_seal {
                col.seal();
            }
        } else {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let boxed: Vec<Mutex<Option<PointColumn>>> = to_seal
                .iter_mut()
                .map(|(_, c)| Mutex::new(Some(std::mem::take(c))))
                .collect();
            super::pool::run_parallel(workers, |_| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= boxed.len() {
                        break;
                    }
                    let mut col = boxed[i].lock().unwrap().take().unwrap();
                    col.seal();
                    *boxed[i].lock().unwrap() = Some(col);
                }
            });
            for ((_, dst), m) in to_seal.iter_mut().zip(boxed) {
                *dst = m.into_inner().unwrap().unwrap();
            }
        }
        for (k, col) in to_seal {
            base.insert(k, col);
        }
    }

    #[inline]
    fn alloc_slot(&mut self, key: CellKey) -> u32 {
        self.slots.alloc(key)
    }

    #[inline]
    fn alloc_area_slot(&mut self, rect: CompactRect, formula_id: u32) -> u32 {
        if !self.free_areas.is_empty()
            && let Some(area_id) = Arc::make_mut(&mut self.free_areas).pop()
        {
            *self.areas.get_mut(area_id as usize) = SharedArea::new(rect, formula_id);
            area_id
        } else {
            let area_id = u32::try_from(self.areas.len()).expect("more than 2^32 shared areas");
            self.areas.push(SharedArea::new(rect, formula_id));
            area_id
        }
    }

    #[inline]
    fn note_range_col_shift(&mut self, sheet: u32, col: u32, mask_bit: u32) {
        if self
            .range_col_shifts
            .get(&(sheet, col))
            .copied()
            .unwrap_or(0)
            & mask_bit
            == 0
        {
            *self.range_col_shifts.get_or_default_mut((sheet, col)) |= mask_bit;
        }
    }

    #[inline]
    fn note_wide_sheet_shift(&mut self, sheet: u32, mask_bit: u32) {
        if self.wide_sheet_shifts.get(&sheet).copied().unwrap_or(0) & mask_bit == 0 {
            *self.wide_sheet_shifts.get_or_default_mut(sheet) |= mask_bit;
        }
    }

    fn register_area_bulk(&mut self, rect: CompactRect, formula_id: u32) {
        if let Some(&area_id) = self.area_map.get(&rect) {
            self.areas
                .get_mut(area_id as usize)
                .push_subscriber(formula_id);
            return;
        }
        let area_id = self.alloc_area_slot(rect, formula_id);
        self.area_map.insert(rect, area_id);
        let (shift, bin) = row_bucket(rect.r1, rect.r2);
        let mask_bit = shift_mask_bit(shift);
        if rect.c2 - rect.c1 >= WIDE_COL_SPAN_THRESHOLD {
            self.note_wide_sheet_shift(rect.sheet, mask_bit);
            self.wide_by_row
                .get_or_default_mut((rect.sheet, shift, bin))
                .push_bulk(WideInterval {
                    area_id,
                    r1: rect.r1,
                    r2: rect.r2,
                    c1: rect.c1,
                    c2: rect.c2,
                });
        } else {
            for c in rect.c1..=rect.c2 {
                self.note_range_col_shift(rect.sheet, c, mask_bit);
                self.by_col
                    .get_or_default_mut((rect.sheet, c, shift, bin))
                    .push_bulk(AreaInterval {
                        area_id,
                        first: rect.r1,
                        last: rect.r2,
                    });
            }
        }
    }

    fn register_area_incremental(&mut self, rect: CompactRect, formula_id: u32) {
        if let Some(&area_id) = self.area_map.get(&rect) {
            self.areas
                .get_mut(area_id as usize)
                .push_subscriber(formula_id);
            return;
        }
        let area_id = self.alloc_area_slot(rect, formula_id);
        self.area_map.insert(rect, area_id);
        let (shift, bin) = row_bucket(rect.r1, rect.r2);
        let mask_bit = shift_mask_bit(shift);
        let can_center = shift >= 6;
        if rect.c2 - rect.c1 >= WIDE_COL_SPAN_THRESHOLD {
            self.note_wide_sheet_shift(rect.sheet, mask_bit);
            self.wide_by_row
                .get_or_default_mut((rect.sheet, shift, bin))
                .push_unsorted(
                    WideInterval {
                        area_id,
                        r1: rect.r1,
                        r2: rect.r2,
                        c1: rect.c1,
                        c2: rect.c2,
                    },
                    can_center,
                );
        } else {
            for c in rect.c1..=rect.c2 {
                self.note_range_col_shift(rect.sheet, c, mask_bit);
                self.by_col
                    .get_or_default_mut((rect.sheet, c, shift, bin))
                    .push_unsorted(
                        AreaInterval {
                            area_id,
                            first: rect.r1,
                            last: rect.r2,
                        },
                        can_center,
                    );
            }
        }
    }

    fn register_area_batch(
        &mut self,
        rect: CompactRect,
        formula_id: u32,
        touched_col_buckets: &mut FxHashSet<(u32, u32, u32, u32)>,
        touched_wide_buckets: &mut FxHashSet<(u32, u32, u32)>,
    ) {
        if let Some(&area_id) = self.area_map.get(&rect) {
            self.areas
                .get_mut(area_id as usize)
                .push_subscriber(formula_id);
            return;
        }
        let area_id = self.alloc_area_slot(rect, formula_id);
        self.area_map.insert(rect, area_id);
        let (shift, bin) = row_bucket(rect.r1, rect.r2);
        let mask_bit = shift_mask_bit(shift);
        if rect.c2 - rect.c1 >= WIDE_COL_SPAN_THRESHOLD {
            self.note_wide_sheet_shift(rect.sheet, mask_bit);
            self.wide_by_row
                .get_or_default_mut((rect.sheet, shift, bin))
                .push_bulk(WideInterval {
                    area_id,
                    r1: rect.r1,
                    r2: rect.r2,
                    c1: rect.c1,
                    c2: rect.c2,
                });
            if shift >= 6 {
                touched_wide_buckets.insert((rect.sheet, shift, bin));
            }
        } else {
            for c in rect.c1..=rect.c2 {
                self.note_range_col_shift(rect.sheet, c, mask_bit);
                self.by_col
                    .get_or_default_mut((rect.sheet, c, shift, bin))
                    .push_bulk(AreaInterval {
                        area_id,
                        first: rect.r1,
                        last: rect.r2,
                    });
                if shift >= 6 {
                    touched_col_buckets.insert((rect.sheet, c, shift, bin));
                }
            }
        }
    }

    fn insert_spill_watch(&mut self, key: CellKey, rect: CompactRect) {
        if let Some((old_id, _)) = self.spill_watches.remove(&key)
            && self.slots.tombstone(old_id)
        {
            self.tombstones += 1;
        }
        let watch_id = self.alloc_slot(key);
        self.register_area_incremental(rect, watch_id);
        self.spill_watches.insert(key, (watch_id, rect));
    }

    fn index_cell_spill(&mut self, wb: &crate::Workbook, key: CellKey, is_spill_err: bool) {
        self.untracked_spill_errors.remove(&key);
        if let Some((old_id, _)) = self.spill_watches.remove(&key)
            && self.slots.tombstone(old_id)
        {
            self.tombstones += 1;
        }
        let anchor = crate::CellRef::new(key.1, key.2);
        if let Some(&(rows, cols)) = wb
            .sheets
            .get(key.0)
            .and_then(|s| s.spill_shapes.get(&anchor))
            && (rows > 1 || cols > 1)
        {
            if let Some(cr) = CompactRect::from_rect(Rect {
                sheet: key.0,
                r1: i64::from(key.1),
                c1: i64::from(key.2),
                r2: (i64::from(key.1) + i64::from(rows) - 1).min(1_048_575),
                c2: (i64::from(key.2) + i64::from(cols) - 1).min(16_383),
            }) {
                self.insert_spill_watch(key, cr);
            }
            return;
        }
        if !is_spill_err {
            return;
        }
        match super::probe_blocked_spill_shape(wb, key) {
            super::SpillProbe::Footprint(rows, cols) => {
                if let Some(cr) = CompactRect::from_rect(Rect {
                    sheet: key.0,
                    r1: i64::from(key.1),
                    c1: i64::from(key.2),
                    r2: (i64::from(key.1) + i64::from(rows) - 1).min(1_048_575),
                    c2: (i64::from(key.2) + i64::from(cols) - 1).min(16_383),
                }) {
                    self.insert_spill_watch(key, cr);
                }
            }
            super::SpillProbe::NotSpillAnchor => {}
            super::SpillProbe::Unresolved => {
                self.untracked_spill_errors.insert(key);
            }
        }
    }

    fn index_workbook_spills(
        &mut self,
        wb: &crate::Workbook,
        selected: Option<&[bool]>,
        blocked_spills: &[CellKey],
    ) {
        for (si, sheet) in wb.sheets.iter().enumerate() {
            if selected.is_some_and(|mask| !mask.get(si).copied().unwrap_or(false)) {
                continue;
            }
            for (&anchor, &(rows, cols)) in &sheet.spill_shapes {
                if rows > 1 || cols > 1 {
                    let key = (si, anchor.row, anchor.col);
                    if let Some(cr) = CompactRect::from_rect(Rect {
                        sheet: si,
                        r1: i64::from(anchor.row),
                        c1: i64::from(anchor.col),
                        r2: (i64::from(anchor.row) + i64::from(rows) - 1).min(1_048_575),
                        c2: (i64::from(anchor.col) + i64::from(cols) - 1).min(16_383),
                    }) {
                        self.insert_spill_watch(key, cr);
                    }
                }
            }
        }
        for &key in blocked_spills {
            self.index_cell_spill(wb, key, true);
        }
    }

    fn maybe_compact_tombstones(&mut self) {
        let dead_trigger = self.tombstones >= 4_096 && self.tombstones * 2 >= self.slots.len();
        let fid_trigger = self.formula_ids.len() >= 16_384
            && (self.formula_ids.len() * 4 >= self.refs.len() || self.formula_ids.len() >= 65_536);
        if !dead_trigger && !fid_trigger {
            return;
        }
        self.compact_slots_refs_and_areas();
    }

    /// Compact `RefMap.overlay` into a flat CSR base when incremental edits/pastes accumulate
    /// enough overlay entries to inflate memory.
    fn maybe_compact_refs_overlay(&mut self) {
        self.maybe_compact_tombstones();
        let ov = self.refs.overlay.len();
        if ov >= 4_096 && (ov * 4 >= self.refs.len() || ov >= 16_384) {
            self.refs.compact_into_csr();
        }
    }

    /// Full in-place compaction: rebuilds sorted CSR `refs` + `slots` (clearing `refs.overlay`,
    /// `formula_ids`, `slots.dead_base`, `slots.extra`), remaps live formula/watch IDs across
    /// `points_by_col`, `areas`, and `spill_watches`, drops dead area intervals, trims trailing
    /// dead `areas` slots, and rebuilds `free_areas` for O(1) slot reuse.
    fn compact_slots_refs_and_areas(&mut self) {
        let old_slot_count = self.slots.len();
        let mut remap = vec![u32::MAX; old_slot_count];

        let est_keys = self.refs.len();
        let mut new_keys: Vec<CompactCellKey> =
            Vec::with_capacity(est_keys.saturating_add(self.spill_watches.len()));
        let mut new_offsets: Vec<u32> = Vec::with_capacity(est_keys.saturating_add(1));
        let mut new_rects: Vec<CompactRect> =
            Vec::with_capacity(self.rect_count.max(est_keys));

        // Stream live formula refs in strictly ascending `CompactCellKey` order.
        let mut ov_live: Vec<(CompactCellKey, &[CompactRect])> = Vec::new();
        if !self.refs.overlay.is_empty() {
            ov_live.reserve(self.refs.overlay.len());
            for (&k, v) in self.refs.overlay.iter() {
                if let Some(frefs) = v {
                    ov_live.push((CompactCellKey::from_key(k), frefs.as_slice()));
                }
            }
            ov_live.sort_unstable_by_key(|&(ck, _)| ck);
        }
        let has_ov = !self.refs.overlay.is_empty();
        let mut bi = 0usize;
        let mut oi = 0usize;
        let mut push_formula = |ck: CompactCellKey, slice: &[CompactRect]| {
            let new_id = u32::try_from(new_keys.len()).expect("more than 2^32 indexed formulas");
            if let Some(old_id) = self.get_formula_id(ck.to_key())
                && (old_id as usize) < remap.len()
            {
                remap[old_id as usize] = new_id;
            }
            new_keys.push(ck);
            new_offsets.push(u32::try_from(new_rects.len()).expect("more than 2^32 dep rects"));
            new_rects.extend_from_slice(slice);
        };
        loop {
            while bi < self.refs.base_len {
                let k = self.refs.base_keys[bi].to_key();
                if has_ov && self.refs.overlay.contains_key(&k) {
                    bi += 1;
                    continue;
                }
                break;
            }
            let base_cand = (bi < self.refs.base_len).then(|| {
                let ck = self.refs.base_keys[bi];
                let s = self.refs.base_offsets[bi] as usize;
                let e = self.refs.base_offsets[bi + 1] as usize;
                (ck, &self.refs.base_rects[s..e])
            });
            let ov_cand = ov_live.get(oi).copied();
            match (base_cand, ov_cand) {
                (Some(b), Some(o)) => {
                    if b.0 < o.0 {
                        push_formula(b.0, b.1);
                        bi += 1;
                    } else {
                        push_formula(o.0, o.1);
                        oi += 1;
                    }
                }
                (Some(b), None) => {
                    push_formula(b.0, b.1);
                    bi += 1;
                }
                (None, Some(o)) => {
                    push_formula(o.0, o.1);
                    oi += 1;
                }
                (None, None) => break,
            }
        }
        let new_base_formula_len = new_keys.len();
        if new_base_formula_len > 0 {
            new_offsets.push(u32::try_from(new_rects.len()).expect("more than 2^32 dep rects"));
        }

        // Preserve and remap live spill watch slots right after `new_base_formula_len`.
        let watches = self.spill_watches.base_mut_flushed();
        for (&anchor, (wid, _)) in watches.iter_mut() {
            let old_wid = *wid;
            if self.slots.is_live(old_wid) && (old_wid as usize) < remap.len() {
                let new_wid =
                    u32::try_from(new_keys.len()).expect("more than 2^32 indexed formulas");
                new_keys.push(CompactCellKey::from_key(anchor));
                remap[old_wid as usize] = new_wid;
                *wid = new_wid;
            }
        }

        // Remap and purge dead entries in `points_by_col`.
        let points_base = self.points_by_col.base_mut_flushed();
        for col in points_base.values_mut() {
            let sorted = Arc::make_mut(&mut col.sorted);
            sorted.retain_mut(|&mut (_, ref mut id)| {
                let mapped = remap.get(*id as usize).copied().unwrap_or(u32::MAX);
                if mapped == u32::MAX {
                    false
                } else {
                    *id = mapped;
                    true
                }
            });
            if !sorted.is_sorted_by_key(|&(r, id)| (r, id)) {
                sorted.sort_unstable_by_key(|&(r, id)| (r, id));
                sorted.dedup();
            }
            let unsorted = Arc::make_mut(&mut col.unsorted);
            unsorted.retain_mut(|&mut (_, ref mut id)| {
                let mapped = remap.get(*id as usize).copied().unwrap_or(u32::MAX);
                if mapped == u32::MAX {
                    false
                } else {
                    *id = mapped;
                    true
                }
            });
        }
        points_base.retain(|_, col| !col.sorted.is_empty() || !col.unsorted.is_empty());
        self.points_by_col.len = points_base.len();

        // Remap subscribers in `areas`, release buffers of dead slots, drop dead intervals,
        // truncate trailing dead slots, and rebuild `free_areas` for interior reuse.
        let mut newly_dead: FxHashSet<u32> = FxHashSet::default();
        let empty_subs: Arc<Vec<u32>> = Arc::new(Vec::new());
        let areas_vec = self.areas.base_vec_mut_flushed();
        for (area_id, area) in areas_vec.iter_mut().enumerate() {
            if area.is_empty() {
                continue;
            }
            area.retain_live_and_remap(&remap);
            if area.is_empty() {
                *area = SharedArea::dead(&empty_subs);
                newly_dead.insert(area_id as u32);
            }
        }
        if !newly_dead.is_empty() {
            let by_col = self.by_col.base_mut_flushed();
            for bucket in by_col.values_mut() {
                bucket.retain_live(&newly_dead);
            }
            by_col.retain(|_, bucket| !bucket.is_empty());
            let new_by_col_len = by_col.len();
            let col_shifts = self.range_col_shifts.base_mut_flushed();
            col_shifts.clear();
            for &(sheet, col, shift, _) in by_col.keys() {
                *col_shifts.entry((sheet, col)).or_default() |= shift_mask_bit(shift);
            }
            let new_col_shifts_len = col_shifts.len();
            self.by_col.len = new_by_col_len;
            self.range_col_shifts.len = new_col_shifts_len;

            let wide = self.wide_by_row.base_mut_flushed();
            for bucket in wide.values_mut() {
                bucket.retain_live(&newly_dead);
            }
            wide.retain(|_, bucket| !bucket.is_empty());
            let new_wide_len = wide.len();
            let wide_shifts = self.wide_sheet_shifts.base_mut_flushed();
            wide_shifts.clear();
            for &(sheet, shift, _) in wide.keys() {
                *wide_shifts.entry(sheet).or_default() |= shift_mask_bit(shift);
            }
            let new_wide_shifts_len = wide_shifts.len();
            self.wide_by_row.len = new_wide_len;
            self.wide_sheet_shifts.len = new_wide_shifts_len;

            let area_map = self.area_map.base_mut_flushed();
            area_map.retain(|_, id| !newly_dead.contains(id));
            let new_area_map_len = area_map.len();
            self.area_map.len = new_area_map_len;
        }
        while areas_vec.last().is_some_and(SharedArea::is_empty) {
            areas_vec.pop();
        }
        if areas_vec.capacity() > areas_vec.len().saturating_mul(2).max(64) {
            areas_vec.shrink_to_fit();
        }
        let mut free = Vec::new();
        for (area_id, area) in areas_vec.iter().enumerate().rev() {
            if area.is_empty() {
                free.push(area_id as u32);
            }
        }
        self.free_areas = Arc::new(free);

        new_keys.shrink_to_fit();
        new_offsets.shrink_to_fit();
        new_rects.shrink_to_fit();
        let new_keys_arc = Arc::new(new_keys);
        self.slots = SlotTable {
            base: new_keys_arc.clone(),
            base_formula_len: new_base_formula_len,
            dead_base: Arc::new(FxHashSet::default()),
            extra: Arc::new(Vec::new()),
        };
        self.refs = RefMap::from_csr(new_keys_arc, new_base_formula_len, new_offsets, new_rects);
        self.formula_ids = CowMap::default();
        self.tombstones = 0;
    }

    fn remove_formula_key(&mut self, key: CellKey) {
        if let Some(old_len) = self.refs.remove_len(&key) {
            self.rect_count -= old_len;
        }
        if let Some(old_id) = self.get_formula_id(key) {
            if self.slots.tombstone(old_id) {
                self.tombstones += 1;
            }
            if self.slots.find_base_formula_id(key).is_some() {
                self.formula_ids.insert(key, None);
            } else {
                self.formula_ids.remove(&key);
            }
        }
        self.indirect_definitions.remove(&key);
        self.structural_sensitive.remove(&key);
        let was_dynamic = self.runtime_refs.remove(&key) | self.volatile_refs.remove(&key);
        self.visibility.remove(&key);
        self.style_readers.remove(&key);
        self.volatile.remove(&key);
        self.today_only_cells.remove(&key);
        self.untracked_spill_errors.remove(&key);
        if was_dynamic && let Ok(mut wg) = self.dynamic_watches.write() {
            wg.remove(key);
        }
        if let Some((old_watch_id, _)) = self.spill_watches.remove(&key)
            && self.slots.tombstone(old_watch_id)
        {
            self.tombstones += 1;
        }
    }

    /// Remove every registration of `key`; `watches` is the already write-locked dynamic watch
    /// index so batch updates take the lock once instead of once per cell.
    fn remove_formula_key_with(&mut self, key: CellKey, watches: Option<&mut DynamicWatchIndex>) {
        if let Some(old_len) = self.refs.remove_len(&key) {
            self.rect_count -= old_len;
        }
        if let Some(old_id) = self.get_formula_id(key) {
            if self.slots.tombstone(old_id) {
                self.tombstones += 1;
            }
            if self.slots.find_base_formula_id(key).is_some() {
                self.formula_ids.insert(key, None);
            } else {
                self.formula_ids.remove(&key);
            }
        }
        self.indirect_definitions.remove(&key);
        self.structural_sensitive.remove(&key);
        let was_dynamic = self.runtime_refs.remove(&key) | self.volatile_refs.remove(&key);
        self.visibility.remove(&key);
        self.style_readers.remove(&key);
        self.volatile.remove(&key);
        self.today_only_cells.remove(&key);
        self.untracked_spill_errors.remove(&key);
        if was_dynamic && let Some(wg) = watches {
            wg.remove(key);
        }
        if let Some((old_watch_id, _)) = self.spill_watches.remove(&key)
            && self.slots.tombstone(old_watch_id)
        {
            self.tombstones += 1;
        }
    }

    fn apply_built_flags(&mut self, key: CellKey, flags: u16) {
        if (flags & DEP_FLAG_INDIRECT_DEF) != 0 {
            self.indirect_definitions.insert(key);
        }
        if (flags & DEP_FLAG_STRUCTURAL_SENSITIVE) != 0 {
            self.structural_sensitive.insert(key);
        }
        if (flags & DEP_FLAG_READS_STYLE) != 0 {
            self.style_readers.insert(key);
        }
        if (flags & DEP_FLAG_VISIBILITY) != 0 {
            self.visibility.insert(key);
        }
        if (flags & DEP_FLAG_SPILL_OP) != 0 {
            self.has_spill_op_refs = true;
        }
        if (flags & DEP_FLAG_RUNTIME) != 0 {
            self.runtime_refs.insert(key);
        }
        if (flags & DEP_FLAG_VOLATILE_REF) != 0 {
            self.volatile_refs.insert(key);
        }
        if (flags & DEP_FLAG_VOLATILE) != 0 {
            self.volatile.insert(key);
            if (flags & DEP_FLAG_HAS_TODAY) != 0
                && (flags & DEP_FLAG_HAS_OTHER_VOLATILE) == 0
                && (flags & DEP_FLAG_VOLATILE_REF) == 0
            {
                self.today_only_cells.insert(key);
            }
        }
    }

    fn insert_built_incremental(&mut self, entry: BuiltEntry, rects: &[CompactRect]) {
        let key = entry.key.to_key();
        self.apply_built_flags(key, entry.flags);
        if entry.rect_len == 0 {
            return;
        }
        let rs = entry.rect_start as usize;
        let re = rs + entry.rect_len as usize;
        let slice = &rects[rs..re];
        let id = self.alloc_slot(key);
        self.formula_ids.insert(key, Some(id));
        for &r in slice {
            if r.is_point() {
                self.points_by_col
                    .get_or_default_mut((r.sheet, r.c1))
                    .push_unsorted(r.r1, id);
            } else {
                self.register_area_incremental(r, id);
            }
        }
        self.rect_count += slice.len();
        self.refs
            .insert(key, FormulaRefs::from_compact(slice.to_vec()));
    }

    pub fn update_cell(&mut self, wb: &crate::Workbook, key: CellKey) {
        self.remove_formula_key(key);
        self.maybe_compact_tombstones();

        let Some(sheet) = wb.sheets.get(key.0) else {
            return;
        };
        let Some(f) = sheet.formula_ref_of(key.1, key.2) else {
            return;
        };
        let is_spill_err = super::is_cached_spill_error(sheet.value_ref(key.1, key.2).as_ref());
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let mut rects = Vec::with_capacity(4);
        let entry = extract_flat_deps(wb, None, None, has_tables, key, f, is_spill_err, &mut rects);
        // Amortized point-column sealing (`push_unsorted`) keeps single-cell CoW updates O(1)
        // even when a background snapshot shares a 200k-entry column.
        self.insert_built_incremental(entry, &rects);
        if is_spill_err || !sheet.spill_shapes.is_empty() {
            self.index_cell_spill(wb, key, is_spill_err);
        }
        self.maybe_compact_refs_overlay();
    }

    /// Re-index every cell in `keys` after an edit, paste or fill. Equivalent to calling
    /// [`Self::update_cell`] for each key (volatile, dynamic-watch and spill tracking included),
    /// but resolves sheet/name indexes once, takes the dynamic-watch lock once, extracts
    /// formulas through the cached template summaries (in parallel for large batches) and
    /// re-sorts each touched point column once instead of every 64 inserts.
    pub fn update_cells_batch(&mut self, wb: &crate::Workbook, keys: &[CellKey]) {
        match keys {
            [] => {}
            &[key] => self.update_cell(wb, key),
            _ => self.update_cells_impl(wb, keys),
        }
    }

    fn update_cells_impl(&mut self, wb: &crate::Workbook, keys: &[CellKey]) {
        let owned;
        let keys: &[CellKey] = if !keys.is_sorted_by(|a, b| a < b) {
            let mut v = keys.to_vec();
            v.sort_unstable();
            v.dedup();
            owned = v;
            &owned
        } else {
            keys
        };

        // Phase A: drop all stale registrations before inserting anything.
        if !self.volatile_refs.is_empty() || !self.runtime_refs.is_empty() {
            let watches = Arc::clone(&self.dynamic_watches);
            let mut guard = watches.write().ok();
            for &key in keys {
                self.remove_formula_key_with(key, guard.as_deref_mut());
            }
        } else {
            for &key in keys {
                self.remove_formula_key_with(key, None);
            }
        }
        self.maybe_compact_tombstones();

        // Phase B: extract dependencies of the cells that now hold formulas.
        let mut jobs: Vec<(CellKey, crate::store::FormulaRef<'_>, bool)> = Vec::new();
        for &key in keys {
            let Some(sheet) = wb.sheets.get(key.0) else {
                continue;
            };
            if let Some(f) = sheet.formula_ref_of(key.1, key.2) {
                let is_spill_err =
                    super::is_cached_spill_error(sheet.value_ref(key.1, key.2).as_ref());
                jobs.push((key, f, is_spill_err));
            }
        }
        if jobs.is_empty() {
            self.maybe_compact_refs_overlay();
            return;
        }
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index = super::SheetNameIndex::build_if_needed(wb);
        let sheet_ix_ref = sheet_index.as_ref();
        let name_index = super::NameIndex::build_if_needed(wb);
        let name_ix_ref = name_index.as_ref();

        const CHUNK: usize = 512;
        let workers = if jobs.len() >= 2_048 {
            super::pool::max_workers().min(jobs.len().div_ceil(CHUNK)).min(16)
        } else {
            1
        };
        let mut touched: FxHashSet<(u32, u32)> = FxHashSet::default();
        let mut touched_col_buckets: FxHashSet<(u32, u32, u32, u32)> = FxHashSet::default();
        let mut touched_wide_buckets: FxHashSet<(u32, u32, u32)> = FxHashSet::default();
        if workers <= 1 {
            let mut rects = Vec::with_capacity(16);
            for &(key, f, is_spill_err) in &jobs {
                rects.clear();
                let entry = extract_flat_deps(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    key,
                    f,
                    is_spill_err,
                    &mut rects,
                );
                self.insert_built_batch(
                    entry,
                    &rects,
                    &mut touched,
                    &mut touched_col_buckets,
                    &mut touched_wide_buckets,
                );
            }
        } else {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let total_chunks = jobs.len().div_ceil(CHUNK);
            let next = AtomicUsize::new(0);
            let outputs: Vec<Mutex<(Vec<BuiltEntry>, Vec<CompactRect>)>> = (0..total_chunks)
                .map(|_| Mutex::new((Vec::new(), Vec::new())))
                .collect();
            let jobs_slice = jobs.as_slice();
            super::pool::run_parallel(workers.min(total_chunks), |_| {
                loop {
                    let ci = next.fetch_add(1, Ordering::Relaxed);
                    if ci >= total_chunks {
                        break;
                    }
                    let start = ci * CHUNK;
                    let end = (start + CHUNK).min(jobs_slice.len());
                    let mut entries = Vec::with_capacity(end - start);
                    let mut rects = Vec::with_capacity((end - start).saturating_mul(2));
                    for &(key, f, is_spill_err) in &jobs_slice[start..end] {
                        entries.push(extract_flat_deps(
                            wb,
                            sheet_ix_ref,
                            name_ix_ref,
                            has_tables,
                            key,
                            f,
                            is_spill_err,
                            &mut rects,
                        ));
                    }
                    *outputs[ci].lock().unwrap() = (entries, rects);
                }
            });
            for chunk in outputs {
                let (entries, rects) = chunk.into_inner().unwrap();
                for entry in entries {
                    self.insert_built_batch(
                        entry,
                        &rects,
                        &mut touched,
                        &mut touched_col_buckets,
                        &mut touched_wide_buckets,
                    );
                }
            }
        }
        for col in touched {
            self.points_by_col.get_or_default_mut(col).seal();
        }
        for bk in touched_col_buckets {
            self.by_col.get_or_default_mut(bk).seal();
        }
        for bk in touched_wide_buckets {
            self.wide_by_row.get_or_default_mut(bk).seal();
        }
        for &(key, _, is_spill_err) in &jobs {
            if is_spill_err || !wb.sheets[key.0].spill_shapes.is_empty() {
                self.index_cell_spill(wb, key, is_spill_err);
            }
        }
        self.maybe_compact_refs_overlay();
    }

    /// [`Self::insert_built_incremental`] for batch updates: appends point and centered area
    /// references without per-insert sealing and records touched buckets for one final seal.
    fn insert_built_batch(
        &mut self,
        entry: BuiltEntry,
        rects: &[CompactRect],
        touched: &mut FxHashSet<(u32, u32)>,
        touched_col_buckets: &mut FxHashSet<(u32, u32, u32, u32)>,
        touched_wide_buckets: &mut FxHashSet<(u32, u32, u32)>,
    ) {
        let key = entry.key.to_key();
        self.apply_built_flags(key, entry.flags);
        if entry.rect_len == 0 {
            return;
        }
        let rs = entry.rect_start as usize;
        let re = rs + entry.rect_len as usize;
        let slice = &rects[rs..re];
        let id = self.alloc_slot(key);
        self.formula_ids.insert(key, Some(id));
        for &r in slice {
            if r.is_point() {
                self.points_by_col
                    .get_or_default_mut((r.sheet, r.c1))
                    .push_bulk(r.r1, id);
                touched.insert((r.sheet, r.c1));
            } else {
                self.register_area_batch(r, id, touched_col_buckets, touched_wide_buckets);
            }
        }
        self.rect_count += slice.len();
        self.refs
            .insert(key, FormulaRefs::from_compact(slice.to_vec()));
    }

    /// Supports incremental structural recalculation even when `wb.names`, `sheet.tables`,
    /// dynamic array spills, or legacy CSE arrays on unrelated sheets exist.
    pub fn supports_structural(&self, wb: &crate::Workbook) -> bool {
        self.computed_baseline
            && !self.has_uncertain_anchors()
            && !wb.precision_as_displayed
            && !wb.calc_iterate
    }

    fn touches_legacy_cse_arrays(
        wb: &crate::Workbook,
        sheet: usize,
        affected: &FxHashSet<CellKey>,
    ) -> bool {
        if wb.sheets.iter().all(|s| s.arrays.is_empty()) {
            return false;
        }
        if wb.sheets.get(sheet).is_some_and(|s| !s.arrays.is_empty()) {
            return true;
        }
        affected
            .iter()
            .any(|&(si, _, _)| wb.sheets.get(si).is_some_and(|s| !s.arrays.is_empty()))
    }

    pub fn can_reuse_calculated_sheets(&self, wb: &crate::Workbook) -> bool {
        self.computed_baseline && !wb.precision_as_displayed && !wb.calc_iterate && !wb.calc_manual && !wb.calc_pending
    }

    fn structural_sheets(&self, edited: usize, count: usize) -> Vec<bool> {
        let mut readers = vec![HashSet::new(); count];
        for (formula, refs) in self.refs.iter() {
            for r in refs.as_slice() {
                let target = r.sheet as usize;
                if formula.0 != target && target < count {
                    readers[target].insert(formula.0);
                }
            }
        }
        let mut pending = vec![edited];
        pending.extend(
            self.indirect_definitions
                .iter()
                .chain(self.volatile.iter())
                .chain(self.volatile_refs.iter())
                .chain(self.runtime_refs.iter())
                .chain(self.untracked_spill_errors.iter())
                .chain(self.spill_watches.keys())
                .map(|k| k.0),
        );
        let mut selected = vec![false; count];
        while let Some(si) = pending.pop() {
            if si < count && !selected[si] {
                selected[si] = true;
                pending.extend(&readers[si]);
            }
        }
        selected
    }

    pub fn recalc_structural_sheets(
        &self,
        wb: &mut crate::Workbook,
        edited: usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<Self> {
        if !self.can_reuse_calculated_sheets(wb) {
            return None;
        }
        let selected = self.structural_sheets(edited, wb.sheets.len());
        // structural_sheets includes volatile readers. Use a conservative
        // dispatch day; graph reconstruction itself may cross midnight.
        let started_day = Self::current_day(wb);
        if !super::recalc_selected(wb, Some(&selected), Some(cancel), None, None) {
            return None;
        }
        let is_cancelled = || cancel.load(std::sync::atomic::Ordering::Relaxed);
        let mut jobs: Vec<(CellKey, crate::store::FormulaRef<'_>, bool)> = Vec::new();
        for (si, sheet) in wb.sheets.iter().enumerate().filter(|(si, _)| selected[*si]) {
            if is_cancelled() {
                return None;
            }
            for (k, view) in sheet.formula_cells() {
                if let Some(f) = view.formula_ref() {
                    let val = view.value();
                    let is_spill_err = super::is_cached_spill_error(val.as_ref());
                    jobs.push(((si, k.row, k.col), f, is_spill_err));
                }
            }
        }
        if !jobs.is_sorted_by_key(|j| j.0) {
            jobs.sort_unstable_by_key(|j| j.0);
        }
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index = super::SheetNameIndex::build_if_needed(wb);
        let sheet_ix_ref = sheet_index.as_ref();
        let name_index = super::NameIndex::build_if_needed(wb);
        let name_ix_ref = name_index.as_ref();

        let mut selected_entries: Vec<BuiltEntry> = Vec::with_capacity(jobs.len());
        let mut selected_rects: Vec<CompactRect> = Vec::with_capacity(jobs.len().saturating_mul(2));
        let workers = if jobs.len() >= 2_048 {
            super::pool::max_workers()
                .min(jobs.len().div_ceil(512))
                .min(16)
        } else {
            1
        };
        if workers <= 1 {
            for (n, &(key, f, is_spill_err)) in jobs.iter().enumerate() {
                if n & 1_023 == 1_023 && is_cancelled() {
                    return None;
                }
                selected_entries.push(extract_flat_deps(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    key,
                    f,
                    is_spill_err,
                    &mut selected_rects,
                ));
            }
        } else {
            use std::sync::atomic::{AtomicUsize, Ordering};
            const CHUNK: usize = 512;
            let total_chunks = jobs.len().div_ceil(CHUNK);
            let next_chunk = AtomicUsize::new(0);
            let outputs: Vec<Mutex<(Vec<BuiltEntry>, Vec<CompactRect>)>> = (0..total_chunks)
                .map(|_| Mutex::new((Vec::new(), Vec::new())))
                .collect();
            let jobs_slice = jobs.as_slice();
            super::pool::run_parallel(workers.min(total_chunks), |_| {
                loop {
                    if is_cancelled() {
                        break;
                    }
                    let ci = next_chunk.fetch_add(1, Ordering::Relaxed);
                    if ci >= total_chunks {
                        break;
                    }
                    let start = ci * CHUNK;
                    let end = (start + CHUNK).min(jobs_slice.len());
                    let mut entries = Vec::with_capacity(end - start);
                    let mut rects = Vec::with_capacity((end - start).saturating_mul(2));
                    for &(key, f, is_spill_err) in &jobs_slice[start..end] {
                        entries.push(extract_flat_deps(
                            wb,
                            sheet_ix_ref,
                            name_ix_ref,
                            has_tables,
                            key,
                            f,
                            is_spill_err,
                            &mut rects,
                        ));
                    }
                    *outputs[ci].lock().unwrap() = (entries, rects);
                }
            });
            if is_cancelled() {
                return None;
            }
            for chunk_mutex in outputs {
                let (entries, rects) = chunk_mutex.into_inner().unwrap();
                let rect_base = selected_rects.len() as u32;
                selected_rects.extend_from_slice(&rects);
                for mut e in entries {
                    e.rect_start += rect_base;
                    selected_entries.push(e);
                }
            }
        }
        drop(jobs);

        let mut next = Self {
            computed_baseline: true,
            has_spill_op_refs: self.has_spill_op_refs,
            today_eval_day: started_day,
            ..Default::default()
        };
        let keep_sheet = |k: CellKey| !selected.get(k.0).copied().unwrap_or(true);
        for &k in self.volatile.iter() {
            if keep_sheet(k) {
                next.volatile.insert(k);
            }
        }
        for &k in self.today_only_cells.iter() {
            if keep_sheet(k) {
                next.today_only_cells.insert(k);
            }
        }
        for &k in self.volatile_refs.iter() {
            if keep_sheet(k) {
                next.volatile_refs.insert(k);
            }
        }
        for &k in self.runtime_refs.iter() {
            if keep_sheet(k) {
                next.runtime_refs.insert(k);
            }
        }
        for &k in self.structural_sensitive.iter() {
            if keep_sheet(k) {
                next.structural_sensitive.insert(k);
            }
        }
        for &k in self.visibility.iter() {
            if keep_sheet(k) {
                next.visibility.insert(k);
            }
        }
        for &k in self.style_readers.iter() {
            if keep_sheet(k) {
                next.style_readers.insert(k);
            }
        }
        for &k in self.indirect_definitions.iter() {
            if keep_sheet(k) {
                next.indirect_definitions.insert(k);
            }
        }

        let est_keys = self.refs.len().max(selected_entries.len());
        let mut base_keys: Vec<CompactCellKey> = Vec::with_capacity(est_keys);
        let mut base_offsets: Vec<u32> = Vec::with_capacity(est_keys.saturating_add(1));
        let mut base_rects: Vec<CompactRect> = Vec::with_capacity(self.rect_count);
        let mut blocked_spills: Vec<CellKey> = Vec::new();

        let mut emit_csr = |deps: &mut Deps, ck: CompactCellKey, slice: &[CompactRect]| {
            if slice.is_empty() {
                return;
            }
            let id = u32::try_from(base_keys.len()).expect("more than 2^32 indexed formulas");
            base_keys.push(ck);
            base_offsets.push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
            base_rects.extend_from_slice(slice);
            for &r in slice {
                if r.is_point() {
                    deps.points_by_col
                        .get_or_default_mut((r.sheet, r.c1))
                        .push_bulk(r.r1, id);
                } else {
                    deps.register_area_bulk(r, id);
                }
            }
            deps.rect_count += slice.len();
        };

        // Stream A: sorted untouched entries from `self.refs` on `!selected` sheets.
        let mut ov_live: Vec<(CompactCellKey, &[CompactRect])> = Vec::new();
        if !self.refs.overlay.is_empty() {
            for (&k, v) in self.refs.overlay.iter() {
                if let Some(frefs) = v
                    && !frefs.is_empty()
                    && keep_sheet(k)
                {
                    ov_live.push((CompactCellKey::from_key(k), frefs.as_slice()));
                }
            }
            ov_live.sort_unstable_by_key(|&(ck, _)| ck);
        }
        let has_ov = !self.refs.overlay.is_empty();
        let mut a_base_i = 0usize;
        let mut a_ov_i = 0usize;
        let next_stream_a = |a_base_i: &mut usize,
                             a_ov_i: &mut usize|
         -> Option<(CompactCellKey, &[CompactRect])> {
            while *a_base_i < self.refs.base_len {
                let ck = self.refs.base_keys[*a_base_i];
                let k = ck.to_key();
                if !keep_sheet(k) || (has_ov && self.refs.overlay.contains_key(&k)) {
                    *a_base_i += 1;
                    continue;
                }
                break;
            }
            let base_cand = (*a_base_i < self.refs.base_len).then(|| {
                let ck = self.refs.base_keys[*a_base_i];
                let s = self.refs.base_offsets[*a_base_i] as usize;
                let e = self.refs.base_offsets[*a_base_i + 1] as usize;
                (ck, &self.refs.base_rects[s..e])
            });
            let ov_cand = ov_live.get(*a_ov_i).copied();
            match (base_cand, ov_cand) {
                (Some(b), Some(o)) => {
                    if b.0 <= o.0 {
                        *a_base_i += 1;
                        Some(b)
                    } else {
                        *a_ov_i += 1;
                        Some(o)
                    }
                }
                (Some(b), None) => {
                    *a_base_i += 1;
                    Some(b)
                }
                (None, Some(o)) => {
                    *a_ov_i += 1;
                    Some(o)
                }
                (None, None) => None,
            }
        };

        // Stream B: newly extracted entries on `selected` sheets (already sorted by key).
        let mut cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
        let mut b_i = 0usize;
        let advance_b =
            |next: &mut Deps,
             blocked_spills: &mut Vec<CellKey>,
             b_i: &mut usize|
             -> Option<(CompactCellKey, &[CompactRect])> {
                while *b_i < selected_entries.len() {
                    let entry = &selected_entries[*b_i];
                    *b_i += 1;
                    let key = entry.key.to_key();
                    if (entry.flags & DEP_FLAG_CACHED_SPILL_ERR) != 0 {
                        blocked_spills.push(key);
                    }
                    next.apply_built_flags(key, entry.flags);
                    if entry.rect_len > 0 {
                        let rs = entry.rect_start as usize;
                        let re = rs + entry.rect_len as usize;
                        return Some((entry.key, &selected_rects[rs..re]));
                    }
                }
                None
            };
        let mut cur_b = advance_b(&mut next, &mut blocked_spills, &mut b_i);

        loop {
            match (cur_a, cur_b) {
                (Some((ak, aslice)), Some((bk, bslice))) => {
                    if ak < bk {
                        emit_csr(&mut next, ak, aslice);
                        cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
                    } else {
                        emit_csr(&mut next, bk, bslice);
                        cur_b = advance_b(&mut next, &mut blocked_spills, &mut b_i);
                    }
                }
                (Some((ak, aslice)), None) => {
                    emit_csr(&mut next, ak, aslice);
                    cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
                }
                (None, Some((bk, bslice))) => {
                    emit_csr(&mut next, bk, bslice);
                    cur_b = advance_b(&mut next, &mut blocked_spills, &mut b_i);
                }
                (None, None) => break,
            }
        }

        if !base_keys.is_empty() {
            base_offsets
                .push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
        }
        base_keys.shrink_to_fit();
        base_offsets.shrink_to_fit();
        base_rects.shrink_to_fit();
        let base_len = base_keys.len();
        let base_keys_arc = Arc::new(base_keys);
        next.slots = SlotTable::from_sorted_base(base_keys_arc.clone());
        next.refs = RefMap::from_csr(base_keys_arc, base_len, base_offsets, base_rects);
        for area in next.areas.as_mut_slice_flushed() {
            Arc::make_mut(&mut area.subscribers).shrink_to_fit();
        }
        next.index_workbook_spills(wb, None, &blocked_spills);
        next.seal_indexes();
        Some(next)
    }

    /// Collect all existing formula keys (`old`) in `self` that are potentially affected by
    /// `(sheet, op)` using the reverse point/area indexes and sorted CSR keys, avoiding an
    /// $O(N_{\text{all formulas}})$ scan across unrelated sheets.
    /// Returns `None` if `limit` is exceeded.
    fn collect_structural_affected_old(
        &self,
        wb: &crate::Workbook,
        sheet: usize,
        op: &crate::structural::Structural,
        limit: Option<usize>,
    ) -> Option<FxHashSet<CellKey>> {
        let shift = op.reference_shift();
        let sheet_u32 = u32::try_from(sheet).ok()?;
        let sheet_has_tables = wb.sheets.get(sheet).is_some_and(|s| !s.tables.is_empty());
        let mut affected: FxHashSet<CellKey> = FxHashSet::default();
        let push = |affected: &mut FxHashSet<CellKey>, key: CellKey| -> bool {
            affected.insert(key);
            limit.is_none_or(|lim| affected.len() <= lim)
        };
        let moves = |k: CellKey| -> bool {
            k.0 == sheet
                && crate::sync::shift_structural_coord(k.1, k.2, op) != Some((k.1, k.2))
        };

        // 1. Dynamic / volatile-ref formulas (INDIRECT, dynamic OFFSET, undefined names, etc.)
        for &k in self.volatile_refs.iter() {
            if !push(&mut affected, k) {
                return None;
            }
        }

        // 2. Structural-sensitive formulas on the edited sheet, referencing the edited sheet
        //    (e.g. FORMULATEXT(EditedSheet!A1)), using tables on the edited sheet, or without
        //    static rects. Formulas on other sheets with no reference to `sheet` are unaffected.
        for &k in self.structural_sensitive.iter() {
            let relevant = k.0 == sheet
                || (sheet_has_tables && self.indirect_definitions.contains(&k))
                || self.refs.get(&k).is_none_or(|refs| {
                    refs.as_slice()
                        .iter()
                        .any(|r| r.sheet == sheet_u32)
                });
            if relevant && !push(&mut affected, k) {
                return None;
            }
        }

        // 3. Formulas located on `sheet` whose own coordinate moves or is deleted.
        let base_keys = &self.refs.base_keys[..self.refs.base_len];
        if !base_keys.is_empty() {
            let lo = match shift.axis {
                crate::refs::Axis::Row => {
                    base_keys.partition_point(|ck| (ck.sheet, ck.row) < (sheet_u32, shift.at))
                }
                crate::refs::Axis::Col => base_keys.partition_point(|ck| ck.sheet < sheet_u32),
            };
            let hi = base_keys.partition_point(|ck| ck.sheet <= sheet_u32);
            let has_ov = !self.refs.overlay.is_empty();
            for &ck in &base_keys[lo..hi] {
                if shift.axis == crate::refs::Axis::Col && ck.col < shift.at {
                    continue;
                }
                let k = ck.to_key();
                if has_ov && self.refs.overlay.get(&k).is_some_and(Option::is_none) {
                    continue;
                }
                if moves(k) && !push(&mut affected, k) {
                    return None;
                }
            }
        }
        if !self.refs.overlay.is_empty() {
            for (&k, v) in self.refs.overlay.iter() {
                if v.is_some() && moves(k) && !push(&mut affected, k) {
                    return None;
                }
            }
        }
        for &k in self
            .volatile
            .iter()
            .chain(self.visibility.iter())
            .chain(self.style_readers.iter())
            .chain(self.indirect_definitions.iter())
        {
            if moves(k) && !push(&mut affected, k) {
                return None;
            }
        }

        // 4. Reverse point-reference index on `sheet` at coord >= shift.at.
        for (&(s, c), col) in self.points_by_col.iter() {
            if s != sheet_u32 {
                continue;
            }
            match shift.axis {
                crate::refs::Axis::Col => {
                    if c < shift.at {
                        continue;
                    }
                    for &(_, id) in col.sorted.iter().chain(col.unsorted.iter()) {
                        if let Some(k) = self.slots.get(id)
                            && !push(&mut affected, k)
                        {
                            return None;
                        }
                    }
                }
                crate::refs::Axis::Row => {
                    let start = col.sorted.partition_point(|&(r, _)| r < shift.at);
                    for &(_, id) in &col.sorted[start..] {
                        if let Some(k) = self.slots.get(id)
                            && !push(&mut affected, k)
                        {
                            return None;
                        }
                    }
                    for &(r, id) in col.unsorted.iter() {
                        if r >= shift.at
                            && let Some(k) = self.slots.get(id)
                            && !push(&mut affected, k)
                        {
                            return None;
                        }
                    }
                }
            }
        }

        // 5. Reverse shared-area index on `sheet` where rect end >= shift.at.
        let has_watches = !self.spill_watches.is_empty();
        for i in 0..self.areas.len() {
            let Some(area) = self.areas.get(i) else {
                continue;
            };
            if area.is_empty() || area.rect.sheet != sheet_u32 {
                continue;
            }
            let end = match shift.axis {
                crate::refs::Axis::Row => area.rect.r2,
                crate::refs::Axis::Col => area.rect.c2,
            };
            if end < shift.at {
                continue;
            }
            let ok = area.visit_subscribers(&mut |id| {
                if let Some(k) = self.slots.get(id)
                    && (!has_watches || self.get_formula_id(k) == Some(id))
                    && !push(&mut affected, k)
                {
                    return false;
                }
                true
            });
            if !ok {
                return None;
            }
        }

        Some(affected)
    }

    /// Incrementally synchronize `spill_watches` against `wb` without tombstoning unchanged watches.
    fn sync_spill_watches_incremental(&mut self, wb: &crate::Workbook) {
        let mut stale = Vec::new();
        for &anchor in self.spill_watches.keys() {
            let keep = wb.sheets.get(anchor.0).is_some_and(|sh| {
                let cref = crate::CellRef::new(anchor.1, anchor.2);
                sh.spill_shapes
                    .get(&cref)
                    .is_some_and(|&(h, w)| h > 1 || w > 1 || h == 0 || w == 0)
                    || sh
                        .get(anchor.1, anchor.2)
                        .is_some_and(|c| c.formula.is_some() && super::is_cached_spill_error(&c.value))
            });
            if !keep {
                stale.push(anchor);
            }
        }
        for key in stale {
            if let Some((old_id, _)) = self.spill_watches.remove(&key)
                && self.slots.tombstone(old_id)
            {
                self.tombstones += 1;
            }
            self.untracked_spill_errors.remove(&key);
        }
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (&anchor, &(h, w)) in &sh.spill_shapes {
                let key = (si, anchor.row, anchor.col);
                if h > 1 || w > 1 {
                    let expected = CompactRect::from_rect(Rect {
                        sheet: si,
                        r1: i64::from(anchor.row),
                        c1: i64::from(anchor.col),
                        r2: (i64::from(anchor.row) + i64::from(h) - 1).min(1_048_575),
                        c2: (i64::from(anchor.col) + i64::from(w) - 1).min(16_383),
                    });
                    if self.spill_watches.get(&key).map(|(_, r)| *r) != expected {
                        self.index_cell_spill(wb, key, false);
                    }
                } else if h == 0 || w == 0 {
                    self.index_cell_spill(wb, key, true);
                }
            }
        }
    }

    /// Reindex a broad edit on the worker. A cached scalar remains valid when
    /// every point reference still denotes the very same cell and every multi-cell
    /// range lies on an unedited sheet or strictly before `shift.at`.
    pub fn recalc_structural(
        &self,
        wb: &mut crate::Workbook,
        sheet: usize,
        op: &crate::structural::Structural,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<Self> {
        if !self.supports_structural(wb)
            || wb.sheets.get(sheet).is_some_and(|s| !s.arrays.is_empty())
        {
            return None;
        }
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let shift = op.reference_shift();
        let relocate = |(si, r, c): CellKey| {
            if si == sheet {
                crate::sync::shift_structural_coord(r, c, op).map(|(r, c)| (si, r, c))
            } else {
                Some((si, r, c))
            }
        };

        let affected_old = self.collect_structural_affected_old(wb, sheet, op, None)?;
        if Self::touches_legacy_cse_arrays(wb, sheet, &affected_old) {
            return None;
        }

        // Newly filled Table calculated-column formulas on `sheet` (InsertRows only).
        let mut table_new_keys: Vec<CellKey> = Vec::new();
        if let crate::structural::Structural::InsertRows { at, n } = *op
            && n > 0
            && let Some(sh) = wb.sheets.get(sheet)
            && !sh.tables.is_empty()
            && sh.has_formulas()
        {
            let r_end = at.saturating_add(n - 1);
            for t in &sh.tables {
                let (_, c1, _, c2) = t.range;
                for (cref, cell) in sh.iter_rect((at, c1, r_end, c2)) {
                    if cell.formula.is_some() {
                        table_new_keys.push((sheet, cref.row, cref.col));
                    }
                }
            }
            if table_new_keys.len() > 1 {
                table_new_keys.sort_unstable();
                table_new_keys.dedup();
            }
        }

        // Spill shapes and spill watches touching `shift` on `sheet`.
        let mut spill_seeds: Vec<CellKey> = Vec::new();
        let mut stale_watch_anchors: Vec<CellKey> = Vec::new();
        if let Some(sh) = wb.sheets.get(sheet) {
            for (&anchor, &(h, w)) in &sh.spill_shapes {
                let touches_shift = h == 0
                    || w == 0
                    || match shift.axis {
                        crate::refs::Axis::Row => {
                            anchor.row.saturating_add(h.saturating_sub(1)) >= shift.at
                        }
                        crate::refs::Axis::Col => {
                            anchor.col.saturating_add(w.saturating_sub(1)) >= shift.at
                        }
                    };
                if touches_shift {
                    spill_seeds.push((sheet, anchor.row, anchor.col));
                }
            }
        }
        for (&old_anchor, &(_, watch_rect)) in self.spill_watches.iter() {
            if watch_rect.sheet as usize == sheet {
                let end = match shift.axis {
                    crate::refs::Axis::Row => watch_rect.r2,
                    crate::refs::Axis::Col => watch_rect.c2,
                };
                if end >= shift.at {
                    stale_watch_anchors.push(old_anchor);
                    if let Some(new_anchor) = relocate(old_anchor) {
                        spill_seeds.push(new_anchor);
                    }
                }
            }
        }

        // Regime 1: Zero formulas, table fills, or spills affected -> O(1) clone!
        if affected_old.is_empty()
            && table_new_keys.is_empty()
            && spill_seeds.is_empty()
            && stale_watch_anchors.is_empty()
        {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            return Some(self.clone());
        }

        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index = super::SheetNameIndex::build_if_needed(wb);
        let sheet_ix_ref = sheet_index.as_ref();
        let name_index = super::NameIndex::build_if_needed(wb);
        let name_ix_ref = name_index.as_ref();

        // Regime 2: Localized incremental CoW update on a small affected subset.
        if affected_old.len() <= 2_048 && affected_old.len().saturating_mul(4) <= self.slots.len()
        {
            let mut next = self.fork_isolated();
            next.computed_baseline = true;
            // Phase A: remove all affected old keys BEFORE inserting relocated keys so shifted
            // coordinates never collide with each other.
            for &old in &affected_old {
                next.remove_formula_key(old);
            }
            for &old_anchor in &stale_watch_anchors {
                if let Some((old_wid, _)) = next.spill_watches.remove(&old_anchor)
                    && next.slots.tombstone(old_wid)
                {
                    next.tombstones += 1;
                }
            }
            // Phase B: re-extract and insert relocated surviving formulas + new table formulas.
            let mut seeds = spill_seeds;
            let mut visited_new: FxHashSet<CellKey> = FxHashSet::default();
            let mut rects_scratch: Vec<CompactRect> = Vec::with_capacity(16);
            for &old in &affected_old {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return None;
                }
                let Some(key) = relocate(old) else {
                    continue;
                };
                visited_new.insert(key);
                let sh = &wb.sheets[key.0];
                let formula = sh.formula_ref_of(key.1, key.2)?;
                let val = sh.value_ref(key.1, key.2);
                let is_spill_err = super::is_cached_spill_error(val.as_ref());
                rects_scratch.clear();
                let entry = extract_flat_deps(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    key,
                    formula,
                    is_spill_err,
                    &mut rects_scratch,
                );
                let old_compact = self.refs.get(&old).map(|r| r.as_slice()).unwrap_or(&[]);
                let stable = is_structural_stable(
                    val.as_ref().is_empty(),
                    self.structural_sensitive.contains(&old),
                    entry.flags,
                    old_compact,
                    &rects_scratch,
                    sheet,
                    &shift,
                    op,
                );
                if !stable {
                    seeds.push(key);
                }
                next.insert_built_incremental(entry, &rects_scratch);
            }
            for &key in &table_new_keys {
                if !visited_new.insert(key) {
                    continue;
                }
                let sh = &wb.sheets[key.0];
                if let Some(formula) = sh.formula_ref_of(key.1, key.2) {
                    let val = sh.value_ref(key.1, key.2);
                    let is_spill_err = super::is_cached_spill_error(val.as_ref());
                    rects_scratch.clear();
                    let entry = extract_flat_deps(
                        wb,
                        sheet_ix_ref,
                        name_ix_ref,
                        has_tables,
                        key,
                        formula,
                        is_spill_err,
                        &mut rects_scratch,
                    );
                    seeds.push(key);
                    next.insert_built_incremental(entry, &rects_scratch);
                }
            }
            next.sync_spill_watches_incremental(wb);
            next.maybe_compact_refs_overlay();
            if !super::recalc_dirty_cancelable(wb, &next, &seeds, cancel) {
                return None;
            }
            next.sync_spill_watches_incremental(wb);
            if !next.supports_structural(wb) {
                return Some(Self::build_after_recalc(wb));
            }
            return Some(next);
        }

        // Regime 3: Broad shift -> parallel flat-CSR rebuild copying untouched rects verbatim
        // without re-parsing untouched formulas.
        struct StructuralJob<'a> {
            old: Option<CellKey>,
            new_key: CellKey,
            formula: crate::store::FormulaRef<'a>,
            val_empty: bool,
            is_spill_err: bool,
            old_struct_sens: bool,
        }

        let mut jobs: Vec<StructuralJob<'_>> =
            Vec::with_capacity(affected_old.len() + table_new_keys.len());
        let mut visited_new: FxHashSet<CellKey> = FxHashSet::default();
        for &old in &affected_old {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let Some(new_key) = relocate(old) else {
                continue;
            };
            visited_new.insert(new_key);
            let sh = &wb.sheets[new_key.0];
            let formula = sh.formula_ref_of(new_key.1, new_key.2)?;
            let val = sh.value_ref(new_key.1, new_key.2);
            jobs.push(StructuralJob {
                old: Some(old),
                new_key,
                formula,
                val_empty: val.as_ref().is_empty(),
                is_spill_err: super::is_cached_spill_error(val.as_ref()),
                old_struct_sens: self.structural_sensitive.contains(&old),
            });
        }
        for &key in &table_new_keys {
            if !visited_new.insert(key) {
                continue;
            }
            let sh = &wb.sheets[key.0];
            if let Some(formula) = sh.formula_ref_of(key.1, key.2) {
                let val = sh.value_ref(key.1, key.2);
                jobs.push(StructuralJob {
                    old: None,
                    new_key: key,
                    formula,
                    val_empty: val.as_ref().is_empty(),
                    is_spill_err: super::is_cached_spill_error(val.as_ref()),
                    old_struct_sens: true,
                });
            }
        }
        jobs.sort_unstable_by_key(|j| j.new_key);

        let mut seeds = spill_seeds;
        let mut affected_entries: Vec<BuiltEntry> = Vec::with_capacity(jobs.len());
        let mut affected_rects: Vec<CompactRect> = Vec::with_capacity(jobs.len().saturating_mul(2));

        let workers = if jobs.len() >= 1_024 {
            super::pool::max_workers()
                .min(jobs.len().div_ceil(512))
                .min(16)
        } else {
            1
        };
        if workers <= 1 {
            for job in &jobs {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return None;
                }
                let entry = extract_flat_deps(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    job.new_key,
                    job.formula,
                    job.is_spill_err,
                    &mut affected_rects,
                );
                let stable = if let Some(old) = job.old {
                    let rs = entry.rect_start as usize;
                    let re = rs + entry.rect_len as usize;
                    let old_compact = self.refs.get(&old).map(|r| r.as_slice()).unwrap_or(&[]);
                    is_structural_stable(
                        job.val_empty,
                        job.old_struct_sens,
                        entry.flags,
                        old_compact,
                        &affected_rects[rs..re],
                        sheet,
                        &shift,
                        op,
                    )
                } else {
                    false
                };
                if !stable {
                    seeds.push(job.new_key);
                }
                affected_entries.push(entry);
            }
        } else {
            use std::sync::atomic::{AtomicUsize, Ordering};
            const CHUNK: usize = 512;
            let total_chunks = jobs.len().div_ceil(CHUNK);
            let next_chunk = AtomicUsize::new(0);
            let outputs: Vec<Mutex<(Vec<BuiltEntry>, Vec<CompactRect>, Vec<CellKey>)>> = (0
                ..total_chunks)
                .map(|_| Mutex::new((Vec::new(), Vec::new(), Vec::new())))
                .collect();
            let jobs_slice = jobs.as_slice();
            super::pool::run_parallel(workers.min(total_chunks), |_| {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let ci = next_chunk.fetch_add(1, Ordering::Relaxed);
                    if ci >= total_chunks {
                        break;
                    }
                    let start = ci * CHUNK;
                    let end = (start + CHUNK).min(jobs_slice.len());
                    let mut entries = Vec::with_capacity(end - start);
                    let mut rects = Vec::with_capacity((end - start).saturating_mul(2));
                    let mut local_seeds = Vec::new();
                    for job in &jobs_slice[start..end] {
                        let entry = extract_flat_deps(
                            wb,
                            sheet_ix_ref,
                            name_ix_ref,
                            has_tables,
                            job.new_key,
                            job.formula,
                            job.is_spill_err,
                            &mut rects,
                        );
                        let stable = if let Some(old) = job.old {
                            let rs = entry.rect_start as usize;
                            let re = rs + entry.rect_len as usize;
                            let old_compact =
                                self.refs.get(&old).map(|r| r.as_slice()).unwrap_or(&[]);
                            is_structural_stable(
                                job.val_empty,
                                job.old_struct_sens,
                                entry.flags,
                                old_compact,
                                &rects[rs..re],
                                sheet,
                                &shift,
                                op,
                            )
                        } else {
                            false
                        };
                        if !stable {
                            local_seeds.push(job.new_key);
                        }
                        entries.push(entry);
                    }
                    *outputs[ci].lock().unwrap() = (entries, rects, local_seeds);
                }
            });
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            for chunk_mutex in outputs {
                let (entries, rects, local_seeds) = chunk_mutex.into_inner().unwrap();
                let rect_base = affected_rects.len() as u32;
                affected_rects.extend_from_slice(&rects);
                seeds.extend(local_seeds);
                for mut e in entries {
                    e.rect_start += rect_base;
                    affected_entries.push(e);
                }
            }
        }
        drop(jobs);

        // Assemble the new flat CSR graph by merging untouched surviving entries (Stream A) with
        // newly extracted affected entries (Stream B) in strictly sorted CompactCellKey order.
        let mut next = Self {
            computed_baseline: true,
            has_spill_op_refs: self.has_spill_op_refs,
            ..Default::default()
        };
        for &k in self.volatile.iter() {
            if !affected_old.contains(&k) {
                next.volatile.insert(k);
            }
        }
        for &k in self.today_only_cells.iter() {
            if !affected_old.contains(&k) {
                next.today_only_cells.insert(k);
            }
        }
        for &k in self.structural_sensitive.iter() {
            if !affected_old.contains(&k) {
                next.structural_sensitive.insert(k);
            }
        }
        for &k in self.visibility.iter() {
            if !affected_old.contains(&k) {
                next.visibility.insert(k);
            }
        }
        for &k in self.style_readers.iter() {
            if !affected_old.contains(&k) {
                next.style_readers.insert(k);
            }
        }
        for &k in self.indirect_definitions.iter() {
            if !affected_old.contains(&k) {
                next.indirect_definitions.insert(k);
            }
        }

        let est_keys = self.refs.len().saturating_add(table_new_keys.len());
        let mut base_keys: Vec<CompactCellKey> = Vec::with_capacity(est_keys);
        let mut base_offsets: Vec<u32> = Vec::with_capacity(est_keys + 1);
        let mut base_rects: Vec<CompactRect> = Vec::with_capacity(self.rect_count);

        let mut emit_csr = |deps: &mut Deps, ck: CompactCellKey, slice: &[CompactRect]| {
            if slice.is_empty() {
                return;
            }
            let id = u32::try_from(base_keys.len()).expect("more than 2^32 indexed formulas");
            base_keys.push(ck);
            base_offsets.push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
            base_rects.extend_from_slice(slice);
            for &r in slice {
                if r.is_point() {
                    deps.points_by_col
                        .get_or_default_mut((r.sheet, r.c1))
                        .push_bulk(r.r1, id);
                } else {
                    deps.register_area_bulk(r, id);
                }
            }
            deps.rect_count += slice.len();
        };

        // Stream A: sorted untouched entries from `self.refs` (CSR base merged with small overlay).
        let mut ov_live: Vec<(CompactCellKey, &[CompactRect])> = Vec::new();
        if !self.refs.overlay.is_empty() {
            for (&k, v) in self.refs.overlay.iter() {
                if let Some(frefs) = v
                    && !frefs.is_empty()
                    && !affected_old.contains(&k)
                {
                    ov_live.push((CompactCellKey::from_key(k), frefs.as_slice()));
                }
            }
            ov_live.sort_unstable_by_key(|&(ck, _)| ck);
        }
        let has_ov = !self.refs.overlay.is_empty();
        let mut a_base_i = 0usize;
        let mut a_ov_i = 0usize;
        let next_stream_a = |a_base_i: &mut usize, a_ov_i: &mut usize| -> Option<(CompactCellKey, &[CompactRect])> {
            while *a_base_i < self.refs.base_len {
                let ck = self.refs.base_keys[*a_base_i];
                let k = ck.to_key();
                if (has_ov && self.refs.overlay.contains_key(&k)) || affected_old.contains(&k) {
                    *a_base_i += 1;
                    continue;
                }
                break;
            }
            let base_cand = (*a_base_i < self.refs.base_len).then(|| {
                let ck = self.refs.base_keys[*a_base_i];
                let s = self.refs.base_offsets[*a_base_i] as usize;
                let e = self.refs.base_offsets[*a_base_i + 1] as usize;
                (ck, &self.refs.base_rects[s..e])
            });
            let ov_cand = ov_live.get(*a_ov_i).copied();
            match (base_cand, ov_cand) {
                (Some(b), Some(o)) => {
                    if b.0 <= o.0 {
                        *a_base_i += 1;
                        Some(b)
                    } else {
                        *a_ov_i += 1;
                        Some(o)
                    }
                }
                (Some(b), None) => {
                    *a_base_i += 1;
                    Some(b)
                }
                (None, Some(o)) => {
                    *a_ov_i += 1;
                    Some(o)
                }
                (None, None) => None,
            }
        };

        let mut cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
        let mut b_i = 0usize;
        let advance_b =
            |next: &mut Deps, b_i: &mut usize| -> Option<(CompactCellKey, &[CompactRect])> {
                while *b_i < affected_entries.len() {
                    let entry = &affected_entries[*b_i];
                    *b_i += 1;
                    next.apply_built_flags(entry.key.to_key(), entry.flags);
                    if entry.rect_len > 0 {
                        let rs = entry.rect_start as usize;
                        let re = rs + entry.rect_len as usize;
                        return Some((entry.key, &affected_rects[rs..re]));
                    }
                }
                None
            };
        let mut cur_b = advance_b(&mut next, &mut b_i);

        loop {
            match (cur_a, cur_b) {
                (Some((ak, aslice)), Some((bk, bslice))) => {
                    if ak < bk {
                        emit_csr(&mut next, ak, aslice);
                        cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
                    } else {
                        emit_csr(&mut next, bk, bslice);
                        cur_b = advance_b(&mut next, &mut b_i);
                    }
                }
                (Some((ak, aslice)), None) => {
                    emit_csr(&mut next, ak, aslice);
                    cur_a = next_stream_a(&mut a_base_i, &mut a_ov_i);
                }
                (None, Some((bk, bslice))) => {
                    emit_csr(&mut next, bk, bslice);
                    cur_b = advance_b(&mut next, &mut b_i);
                }
                (None, None) => break,
            }
        }

        if !base_keys.is_empty() {
            base_offsets
                .push(u32::try_from(base_rects.len()).expect("more than 2^32 dep rects"));
        }
        base_keys.shrink_to_fit();
        base_offsets.shrink_to_fit();
        base_rects.shrink_to_fit();
        let base_len = base_keys.len();
        let base_keys_arc = Arc::new(base_keys);
        next.slots = SlotTable::from_sorted_base(base_keys_arc.clone());
        next.refs = RefMap::from_csr(base_keys_arc, base_len, base_offsets, base_rects);
        for area in next.areas.as_mut_slice_flushed() {
            Arc::make_mut(&mut area.subscribers).shrink_to_fit();
        }

        let mut blocked_spills = Vec::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (&anchor, &(h, w)) in &sh.spill_shapes {
                if h == 0 || w == 0 {
                    blocked_spills.push((si, anchor.row, anchor.col));
                }
            }
        }
        next.index_workbook_spills(wb, None, &blocked_spills);
        next.seal_indexes();
        if !super::recalc_dirty_cancelable(wb, &next, &seeds, cancel) {
            return None;
        }
        let mut post_blocked = Vec::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (&anchor, &(h, w)) in &sh.spill_shapes {
                if h == 0 || w == 0 {
                    post_blocked.push((si, anchor.row, anchor.col));
                }
            }
        }
        next.index_workbook_spills(wb, None, &post_blocked);
        if !next.supports_structural(wb) {
            return Some(Self::build_after_recalc(wb));
        }
        Some(next)
    }

    /// Identify old and new formula slots to reindex after an ordinary row/column
    /// edit. Large changes are left to the caller's background rebuild.
    pub fn structural_updates(
        &self,
        wb: &crate::Workbook,
        sheet: usize,
        op: &crate::structural::Structural,
        limit: usize,
    ) -> Option<Vec<CellKey>> {
        if !self.supports_structural(wb)
            || wb.sheets.get(sheet).is_some_and(|s| !s.arrays.is_empty())
        {
            return None;
        }
        let shift = op.reference_shift();
        let affected_old = self.collect_structural_affected_old(wb, sheet, op, Some(limit))?;
        if Self::touches_legacy_cse_arrays(wb, sheet, &affected_old) {
            return None;
        }
        let mut slots = HashSet::with_capacity(affected_old.len().saturating_mul(2));
        for key in affected_old {
            let (si, row, col) = key;
            let moved = if si == sheet {
                crate::sync::shift_structural_coord(row, col, op).map(|(r, c)| (si, r, c))
            } else {
                Some(key)
            };
            slots.insert(key);
            slots.extend(moved);
            if slots.len() > limit {
                return None;
            }
        }
        // Include newly filled calculated-column rows if inserting rows into a Table.
        if let crate::structural::Structural::InsertRows { at, n } = *op
            && n > 0
            && let Some(sh) = wb.sheets.get(sheet)
            && !sh.tables.is_empty()
        {
            for t in &sh.tables {
                let (r1, c1, r2, c2) = t.range;
                let data_start = if t.header_row { r1 + 1 } else { r1 };
                let data_end = if t.totals_row {
                    r2.saturating_sub(1)
                } else {
                    r2
                };
                let max_insert = if t.totals_row { r2 } else { r2 + 1 };
                if at <= r1 || at > max_insert || data_start > data_end {
                    continue;
                }
                let source = if at > data_start { at - 1 } else { data_start };
                if source < data_start || source > data_end {
                    continue;
                }
                for col in c1..=c2 {
                    if sh
                        .get(source, col)
                        .is_some_and(|cell| cell.formula.is_some())
                    {
                        for k in 0..n {
                            slots.insert((sheet, at + k, col));
                            if slots.len() > limit {
                                return None;
                            }
                        }
                    }
                }
            }
        }
        // Include dynamic array spill anchors & blocked spill watches whose footprint
        // touches or crosses the structural edit boundary (mirrors `recalc_structural`).
        if let Some(sh) = wb.sheets.get(sheet) {
            for (&anchor, &(h, w)) in &sh.spill_shapes {
                let touches_shift = h == 0
                    || w == 0
                    || match shift.axis {
                        crate::refs::Axis::Row => {
                            anchor.row.saturating_add(h.saturating_sub(1)) >= shift.at
                        }
                        crate::refs::Axis::Col => {
                            anchor.col.saturating_add(w.saturating_sub(1)) >= shift.at
                        }
                    };
                if touches_shift {
                    let old_key = (sheet, anchor.row, anchor.col);
                    slots.insert(old_key);
                    if let Some((nr, nc)) =
                        crate::sync::shift_structural_coord(anchor.row, anchor.col, op)
                    {
                        slots.insert((sheet, nr, nc));
                    }
                    if slots.len() > limit {
                        return None;
                    }
                }
            }
        }
        for (&old_anchor, &(_, watch_rect)) in self.spill_watches.iter() {
            if watch_rect.sheet as usize == sheet {
                let end = match shift.axis {
                    crate::refs::Axis::Row => watch_rect.r2,
                    crate::refs::Axis::Col => watch_rect.c2,
                };
                if end >= shift.at {
                    slots.insert(old_anchor);
                    if old_anchor.0 == sheet {
                        if let Some((nr, nc)) =
                            crate::sync::shift_structural_coord(old_anchor.1, old_anchor.2, op)
                        {
                            slots.insert((sheet, nr, nc));
                        }
                    }
                    if slots.len() > limit {
                        return None;
                    }
                }
            }
        }
        Some(slots.into_iter().collect())
    }

    pub fn closure(&self, seeds: &[CellKey]) -> HashSet<CellKey> {
        self.collect(seeds, false, usize::MAX, None, None, false).unwrap()
    }

    /// The preceding full pass recorded real dynamic targets. Index them
    /// once for the TABLE phase. Subsequent waves only refresh their subset.
    pub(super) fn install_table_watches(
        &self,
        recorder: &DynamicWatchRecorder,
        subset: Option<&HashSet<CellKey>>,
    ) {
        if self.volatile_refs.is_empty() {
            return;
        }
        let map = recorder.by_cell.borrow();
        let Ok(mut guard) = self.dynamic_watches.write() else {
            return;
        };
        let mut install = |key| {
            guard.remove(key);
            if let Some(watch) = map.get(&key) {
                for &rect in watch.as_slice() {
                    guard.record(key, rect);
                }
                guard.mark_evaluated(key);
            } // no observation: preserve conservative dispatch until evaluated
        };
        match subset {
            None => self.volatile_refs.iter().copied().for_each(install),
            Some(keys) if keys.len() <= self.volatile_refs.len() => {
                for &key in keys {
                    if self.volatile_refs.contains(&key) {
                        install(key);
                    }
                }
            }
            Some(keys) => {
                for &key in self.volatile_refs.iter() {
                    if keys.contains(&key) {
                        install(key);
                    }
                }
            }
        }
    }

    /// Forward dependency closure that also follows resolved dynamic (`OFFSET`/`INDIRECT`) watches.
    pub(super) fn closure_with_dynamic(&self, seeds: &[CellKey]) -> HashSet<CellKey> {
        self.table_reader_closure(seeds, None).unwrap()
    }

    pub(super) fn table_reader_closure(
        &self,
        seeds: &[CellKey],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<HashSet<CellKey>> {
        self.collect(seeds, false, usize::MAX, cancel, None, true)
    }

    pub(super) fn closure_excluding_watches(
        &self,
        seeds: &[CellKey],
        anchors: &HashSet<CellKey>,
    ) -> HashSet<CellKey> {
        self.closure_after_spills(seeds, anchors, None).unwrap()
    }

    pub(super) fn closure_after_spills(
        &self,
        seeds: &[CellKey],
        anchors: &HashSet<CellKey>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<HashSet<CellKey>> {
        let excluded: FxHashSet<u32> = anchors
            .iter()
            .filter_map(|k| self.spill_watches.get(k).map(|(wid, _)| *wid))
            .collect();
        let ex_opt = (!excluded.is_empty()).then_some(&excluded);
        let blocked: Vec<_> = self
            .possible_obstructions(seeds)
            .into_iter()
            .filter(|k| !anchors.contains(k))
            .collect();
        let mut sources = seeds.to_vec();
        sources.extend(blocked.iter().copied());
        let mut downstream = self.collect(&sources, false, usize::MAX, cancel, ex_opt, true)?;
        downstream.extend(blocked);
        Some(downstream)
    }

    pub fn edit_closure(&self, seeds: &[CellKey]) -> HashSet<CellKey> {
        self.collect(seeds, true, usize::MAX, None, None, true).unwrap()
    }

    /// Collect all formula cells whose direct point reference, shared area subscription,
    /// or dynamic watch may intersect `(si, r1..=r2, c1..=c2)`.
    pub(super) fn rect_subscribers(
        &self,
        si: usize,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        out: &mut Vec<CellKey>,
    ) {
        let Ok(sheet_u32) = u32::try_from(si) else {
            return;
        };
        for col in c1..=c2 {
            if let Some(points) = self.points_by_col.get(&(sheet_u32, col)) {
                let lo = points.sorted.partition_point(|&(row, _)| row < r1);
                for &(row, fid) in &points.sorted[lo..] {
                    if row > r2 {
                        break;
                    }
                    if let Some(k) = self.slots.get(fid) {
                        out.push(k);
                    }
                }
                for &(row, fid) in points.unsorted.iter() {
                    if row >= r1
                        && row <= r2
                        && let Some(k) = self.slots.get(fid)
                    {
                        out.push(k);
                    }
                }
            }
        }
        for i in 0..self.areas.len() {
            let Some(area) = self.areas.get(i) else {
                continue;
            };
            if area.is_empty() || area.rect.sheet != sheet_u32 {
                continue;
            }
            if area.rect.r1 <= r2
                && r1 <= area.rect.r2
                && area.rect.c1 <= c2
                && c1 <= area.rect.c2
            {
                for &fid in area.subscribers.iter().chain(area.extra_subscribers.iter()) {
                    if let Some(k) = self.slots.get(fid) {
                        out.push(k);
                    }
                }
            }
        }
        if !self.volatile_refs.is_empty() || !self.runtime_refs.is_empty() {
            out.extend(self.dynamic_cells());
        }
    }

    pub fn edit_closure_limited(
        &self,
        seeds: &[CellKey],
        limit: usize,
    ) -> Option<HashSet<CellKey>> {
        self.collect_with_today(seeds, true, limit, None, None, true, None)
    }

    pub(crate) fn edit_closure_limited_for_wb(
        &self,
        wb: &crate::Workbook,
        seeds: &[CellKey],
        limit: usize,
    ) -> Option<HashSet<CellKey>> {
        let today = if !self.today_only_cells.is_empty() {
            Some((
                wb,
                super::functions::now_serial_uncached_in(wb.date_system).floor(),
            ))
        } else {
            None
        };
        self.collect_with_today(seeds, true, limit, None, None, true, today)
    }

    #[allow(dead_code)]
    pub(super) fn edit_closure_cancelable(
        &self,
        seeds: &[CellKey],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<HashSet<CellKey>> {
        self.collect(seeds, true, usize::MAX, cancel, None, true)
    }

    pub(super) fn edit_closure_vec_cancelable(
        &self,
        seeds: &[CellKey],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Vec<CellKey>> {
        if self.slots.len() >= 512 {
            self.collect_vec_unbounded(seeds, true, cancel)
        } else {
            let set = self.collect(seeds, true, usize::MAX, cancel, None, true)?;
            Some(set.into_iter().collect())
        }
    }

    /// `true` when every volatile formula is `TODAY()`-only and certified for the current day,
    /// letting edit closures skip the O(|volatile|) membership scan entirely.
    #[inline]
    fn all_volatile_today_certified(&self, today: Option<(&crate::Workbook, f64)>) -> bool {
        today.is_some_and(|(_, serial)| self.today_certified(serial))
            && self.volatile.len() == self.today_only_cells.len()
    }

    /// Returns `true` when `key` is a pure `=TODAY()` cell whose cached value already equals
    /// today's date serial, so unrelated edits on the same calendar day don't cascade 100k+
    /// downstream aging formulas unnecessarily.
    #[inline]
    fn is_unchanged_today(
        &self,
        wb: Option<(&crate::Workbook, f64)>,
        key: CellKey,
    ) -> bool {
        let Some((wb, today_serial)) = wb else {
            return false;
        };
        if !self.today_only_cells.contains(&key) {
            return false;
        }
        // Every TODAY()-only formula was already evaluated on this calendar day: compound aging
        // expressions (`=TODAY()-B2`, `=IF(A2<TODAY(),...)`) only change when an input changes,
        // and edited inputs reach them through ordinary dependency edges.
        if self.today_certified(today_serial) {
            return true;
        }
        let Some(cell) = wb.sheets.get(key.0).and_then(|s| s.get(key.1, key.2)) else {
            return false;
        };
        if cell.value != crate::Value::Number(today_serial) {
            return false;
        }
        cell.formula.as_deref().is_some_and(|f| {
            f.trim()
                .trim_start_matches('=')
                .trim()
                .eq_ignore_ascii_case("TODAY()")
        })
    }

    pub(crate) fn edit_closure_vec_for_wb(
        &self,
        wb: &crate::Workbook,
        seeds: &[CellKey],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Vec<CellKey>> {
        let today = if !self.today_only_cells.is_empty() {
            Some((wb, super::functions::now_serial_uncached_in(wb.date_system).floor()))
        } else {
            None
        };
        self.collect_vec_unbounded_inner(seeds, true, today, cancel)
    }

    /// High-throughput unbounded BFS using a compact L2-resident `[u64]` slot bitset (`125 KB` for 1M
    /// formulas instead of a 32 MB SipHash `HashSet<CellKey>`) and a cached per-column cursor.
    fn collect_vec_unbounded(
        &self,
        seeds: &[CellKey],
        edit: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Vec<CellKey>> {
        self.collect_vec_unbounded_inner(seeds, edit, None, cancel)
    }

    fn collect_vec_unbounded_inner(
        &self,
        seeds: &[CellKey],
        edit: bool,
        skip_today: Option<(&crate::Workbook, f64)>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Vec<CellKey>> {
        let mut seen_bits = vec![0u64; self.slots.len().div_ceil(64)];
        let mut dirty_vec: Vec<CellKey> = Vec::new();
        let mut frontier: Vec<CellKey> = seeds.to_vec();
        if edit && !seeds.is_empty() {
            let skip_all_volatile = self.all_volatile_today_certified(skip_today);
            let volatile = (!skip_all_volatile)
                .then(|| self.volatile.iter().copied())
                .into_iter()
                .flatten();
            for vkey in volatile.chain(self.possible_obstructions(seeds)) {
                if self.is_unchanged_today(skip_today, vkey) {
                    continue;
                }
                if let Some(vid) = self.get_formula_id(vkey) {
                    let idx = vid as usize;
                    if idx < self.slots.len() {
                        seen_bits[idx >> 6] |= 1u64 << (idx & 63);
                    }
                }
                dirty_vec.push(vkey);
                frontier.push(vkey);
            }
        }
        let mut triggered_areas: FxHashSet<u32> = FxHashSet::default();
        let mut triggered_dyn_rects: FxHashSet<CompactRect> = FxHashSet::default();
        let mut emitted_dyn_fallback = false;
        let has_dyn = edit && !seeds.is_empty() && (!self.volatile_refs.is_empty() || !self.runtime_refs.is_empty());
        let mut seen_dyn: FxHashSet<CellKey> = FxHashSet::default();
        let mut next = Vec::new();
        let mut cached_sc: Option<(u32, u32)> = None;
        let mut cached_points: Option<&PointColumn> = None;
        let mut point_cursor = 0usize;
        let mut wave_idx = 0usize;

        while !frontier.is_empty() {
            if wave_idx & 255 == 0
                && cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            {
                return None;
            }
            wave_idx += 1;
            if frontier.len() > 1 {
                frontier.sort_unstable_by_key(|&(s, r, c)| (s, c, r));
                frontier.dedup();
            }
            if has_dyn {
                let _ = self.visit_dynamic_cells_touching_col_sorted(
                    &frontier,
                    false,
                    &mut triggered_dyn_rects,
                    &mut emitted_dyn_fallback,
                    |dkey| {
                        if let Some(id) = self.get_formula_id(dkey) {
                            let idx = id as usize;
                            let word = idx >> 6;
                            let bit = 1u64 << (idx & 63);
                            if word < seen_bits.len() {
                                if (seen_bits[word] & bit) != 0 {
                                    return true;
                                }
                                seen_bits[word] |= bit;
                            }
                            dirty_vec.push(dkey);
                            next.push(dkey);
                        } else if seen_dyn.insert(dkey) {
                            dirty_vec.push(dkey);
                            next.push(dkey);
                        }
                        true
                    },
                );
            }
            let mut add = |id: u32| -> bool {
                let idx = id as usize;
                let word = idx >> 6;
                let bit = 1u64 << (idx & 63);
                if word < seen_bits.len() {
                    if (seen_bits[word] & bit) != 0 {
                        return true;
                    }
                    seen_bits[word] |= bit;
                }
                if let Some(key) = self.slots.get(id) {
                    dirty_vec.push(key);
                    next.push(key);
                }
                true
            };
            for column in frontier.chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
                let (sheet, _, col) = column[0];
                let Ok(sheet_u32) = u32::try_from(sheet) else {
                    continue;
                };
                let sc = (sheet_u32, col);
                if cached_sc != Some(sc) {
                    cached_sc = Some(sc);
                    cached_points = self.points_by_col.get(&sc);
                    point_cursor = 0;
                }
                if let Some(points) = cached_points {
                    let _ = points.query_sorted_rows_with_cursor(column, &mut point_cursor, &mut add);
                }
                if let Some(&mask) = self.range_col_shifts.get(&sc) {
                    let mut m = mask;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        m &= m - 1;
                        let shift = bit + LEAF_ROW_SHIFT;
                        for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift))
                        {
                            let bin = bucket(rows[0].1, shift);
                            if let Some(entries) = self.by_col.get(&(sheet_u32, col, shift, bin)) {
                                let _ = entries.query_rows(
                                    shift,
                                    bin,
                                    rows,
                                    &mut triggered_areas,
                                    |area_id| {
                                        if let Some(area) = self.areas.get(area_id as usize) {
                                            let _ = area.visit_subscribers(&mut add);
                                        }
                                        true
                                    },
                                );
                            }
                        }
                    }
                }
                if let Some(&mask) = self.wide_sheet_shifts.get(&sheet_u32) {
                    let mut m = mask;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        m &= m - 1;
                        let shift = bit + LEAF_ROW_SHIFT;
                        for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift))
                        {
                            let bin = bucket(rows[0].1, shift);
                            if let Some(entries) = self.wide_by_row.get(&(sheet_u32, shift, bin)) {
                                let _ = entries.query_rows(
                                    shift,
                                    bin,
                                    col,
                                    rows,
                                    &mut triggered_areas,
                                    |area_id| {
                                        if let Some(area) = self.areas.get(area_id as usize) {
                                            let _ = area.visit_subscribers(&mut add);
                                        }
                                        true
                                    },
                                );
                            }
                        }
                    }
                }
            }
            frontier.clear();
            std::mem::swap(&mut frontier, &mut next);
        }
        Some(dirty_vec)
    }

    fn collect(
        &self,
        seeds: &[CellKey],
        edit: bool,
        limit: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        skip_first_wave_ids: Option<&FxHashSet<u32>>,
        propagate_dynamic: bool,
    ) -> Option<HashSet<CellKey>> {
        self.collect_with_today(
            seeds,
            edit,
            limit,
            cancel,
            skip_first_wave_ids,
            propagate_dynamic,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_with_today(
        &self,
        seeds: &[CellKey],
        edit: bool,
        limit: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        skip_first_wave_ids: Option<&FxHashSet<u32>>,
        propagate_dynamic: bool,
        skip_today: Option<(&crate::Workbook, f64)>,
    ) -> Option<HashSet<CellKey>> {
        let mut dirty = HashSet::new();
        let mut frontier: Vec<CellKey> = seeds.to_vec();
        if edit && !seeds.is_empty() {
            if skip_today.is_none() {
                if self.volatile.len() > limit {
                    return None;
                }
                dirty.extend(self.volatile.iter().copied());
            } else if !self.all_volatile_today_certified(skip_today) {
                for vkey in self.volatile.iter().copied() {
                    if self.is_unchanged_today(skip_today, vkey) {
                        continue;
                    }
                    dirty.insert(vkey);
                    if dirty.len() > limit {
                        return None;
                    }
                }
            }
            dirty.extend(self.possible_obstructions(seeds));
            if dirty.len() > limit {
                return None;
            }
            frontier.extend(dirty.iter().copied());
        }
        let mut triggered_areas: FxHashSet<u32> = FxHashSet::default();
        let mut triggered_dyn_rects: FxHashSet<CompactRect> = FxHashSet::default();
        let mut emitted_dyn_fallback = false;
        let has_dyn = propagate_dynamic && !seeds.is_empty() && (!self.volatile_refs.is_empty() || !self.runtime_refs.is_empty());
        let mut next = Vec::new();
        let mut first_wave = true;
        let mut cached_sc: Option<(u32, u32)> = None;
        let mut cached_points: Option<&PointColumn> = None;
        let mut point_cursor = 0usize;
        while !frontier.is_empty() {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                return None;
            }
            if frontier.len() > 1 {
                frontier.sort_unstable_by_key(|&(s, r, c)| (s, c, r));
                frontier.dedup();
            }
            if has_dyn {
                if !self.visit_dynamic_cells_touching_col_sorted(
                    &frontier,
                    limit != usize::MAX,
                    &mut triggered_dyn_rects,
                    &mut emitted_dyn_fallback,
                    |dkey| {
                        if dirty.insert(dkey) {
                            next.push(dkey);
                        }
                        dirty.len() <= limit
                    },
                ) {
                    return None;
                }
            }
            let skip_now = if first_wave {
                skip_first_wave_ids
            } else {
                None
            };
            let mut add = |id: u32| -> bool {
                if skip_now.is_some_and(|ex| ex.contains(&id)) {
                    return true;
                }
                let Some(key) = self.slots.get(id) else {
                    return true;
                };
                if dirty.insert(key) {
                    next.push(key);
                }
                dirty.len() <= limit
            };
            for column in frontier.chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
                let (sheet, _, col) = column[0];
                let Ok(sheet_u32) = u32::try_from(sheet) else {
                    continue;
                };
                let sc = (sheet_u32, col);
                if cached_sc != Some(sc) {
                    cached_sc = Some(sc);
                    cached_points = self.points_by_col.get(&sc);
                    point_cursor = 0;
                }

                // 1. O(log N) / O(1) cursor-assisted sorted point lookup on (sheet, col)
                if let Some(points) = cached_points
                    && !points.query_sorted_rows_with_cursor(column, &mut point_cursor, &mut add)
                {
                    return None;
                }

                // 2. Deduplicated multi-cell range intervals (visits only active shifts on column)
                if let Some(&mask) = self.range_col_shifts.get(&(sheet_u32, col)) {
                    let mut m = mask;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        m &= m - 1;
                        let shift = bit + LEAF_ROW_SHIFT;
                        for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift))
                        {
                            let bin = bucket(rows[0].1, shift);
                            if let Some(entries) = self.by_col.get(&(sheet_u32, col, shift, bin))
                                && !entries.query_rows(
                                    shift,
                                    bin,
                                    rows,
                                    &mut triggered_areas,
                                    |area_id| {
                                        self.areas
                                            .get(area_id as usize)
                                            .is_none_or(|area| area.visit_subscribers(&mut add))
                                    },
                                )
                            {
                                return None;
                            }
                        }
                    }
                }

                // 3. Wide ranges (c2 - c1 >= WIDE_COL_SPAN_THRESHOLD) indexed symmetrically by row bucket
                if let Some(&mask) = self.wide_sheet_shifts.get(&sheet_u32) {
                    let mut m = mask;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        m &= m - 1;
                        let shift = bit + LEAF_ROW_SHIFT;
                        for rows in column.chunk_by(|a, b| bucket(a.1, shift) == bucket(b.1, shift))
                        {
                            let bin = bucket(rows[0].1, shift);
                            if let Some(entries) = self.wide_by_row.get(&(sheet_u32, shift, bin))
                                && !entries.query_rows(
                                    shift,
                                    bin,
                                    col,
                                    rows,
                                    &mut triggered_areas,
                                    |area_id| {
                                        self.areas
                                            .get(area_id as usize)
                                            .is_none_or(|area| area.visit_subscribers(&mut add))
                                    },
                                )
                            {
                                return None;
                            }
                        }
                    }
                }
            }
            frontier.clear();
            std::mem::swap(&mut frontier, &mut next);
            first_wave = false;
        }
        Some(dirty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Sheet, Value, Workbook, formula};

    fn formula(wb: &mut Workbook, si: usize, row: u32, col: u32, text: &str) {
        wb.sheets[si].set(
            row,
            col,
            Cell {
                value: Value::Number(0.0),
                formula: Some(text.into()),
            },
        );
    }

    #[test]
    fn empty_dependency_fast_path_requires_no_formulas_or_remaining_watches() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Remote"));
        let mut deps = Deps::empty();
        let key = (1, 100_000, 5);
        assert!(deps.no_cell_updates_possible(&wb));
        deps.structural_sensitive.insert(key);
        assert!(deps.is_empty());
        assert!(deps.cell_needs_update(&wb, key));
        assert!(!deps.no_cell_updates_possible(&wb));
        deps.structural_sensitive.remove(&key);
        deps.visibility.insert(key);
        assert!(!deps.no_cell_updates_possible(&wb));
        deps.visibility.remove(&key);
        assert!(deps.no_cell_updates_possible(&wb));
        formula(&mut wb, key.0, key.1, key.2, "=1");
        assert!(!deps.no_cell_updates_possible(&wb));
        assert!(deps.cell_needs_update(&wb, key));
        wb.sheets[key.0].set(key.1, key.2, Cell { value: Value::Number(1.0), formula: None });
        assert!(deps.no_cell_updates_possible(&wb));
    }

    #[test]
    fn bounded_dynamic_dependencies_stop_before_materializing_all_subscribers() {
        let mut deps = Deps::empty();
        let n = 8_192usize;
        for row in 0..n as u32 {
            let key = (0, row, 5);
            deps.volatile_refs.insert(key);
            deps.record_dynamic_watch(key, 0, 0, 0, 0, 0);
        }
        let edit = [(0, 0, 0)];
        let mut visited = 0;
        assert!(!deps.visit_dynamic_cells_touching(&edit, true, |_| {
            visited += 1;
            visited <= 96
        }));
        assert_eq!(visited, 97);
        assert!(deps.edit_closure_limited(&edit, 96).is_none());
        assert!(deps.edit_closure_limited(&[(0, 1, 0)], 96).unwrap().is_empty());

        // A second matching watch on an existing subscriber must not consume a new slot.
        deps.record_dynamic_watch((0, 2, 5), 0, 0, 0, 1, 0);
        let complete = deps.edit_closure(&edit);
        assert_eq!(complete.len(), n);
        assert!(deps.edit_closure_limited(&edit, n - 1).is_none());
        assert_eq!(deps.edit_closure_limited(&edit, n).unwrap(), complete);
        assert_eq!(deps.edit_closure_limited(&edit, n + 1).unwrap(), complete);
        assert_eq!(deps.dynamic_cells_touching(&edit).len(), n);
    }

    #[test]
    fn bounded_dynamic_dependencies_defer_while_watches_are_busy() {
        let mut deps = Deps::empty();
        let key = (0, 7, 3);
        deps.volatile_refs.insert(key);
        deps.record_dynamic_watch(key, 0, 0, 0, 0, 0);
        let edit = [(0, 0, 0)];
        let guard = deps.dynamic_watches.write().unwrap();
        assert!(deps.edit_closure_limited(&edit, 96).is_none());
        drop(guard);
        assert_eq!(deps.edit_closure_limited(&edit, 96).unwrap(), HashSet::from([key]));
        assert_eq!(deps.edit_closure(&edit), HashSet::from([key]));
    }

    #[test]
    fn edit_seeds_include_volatile_cells_and_their_dependents() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 0, "=TODAY()");
        formula(&mut wb, 0, 0, 1, "=A1+1");
        formula(&mut wb, 0, 0, 2, "=7");
        let d = Deps::build(&wb);
        assert!(!d.requires_full_recalc());
        let seed = [(0, 5, 0)];
        assert!(d.closure(&seed).is_empty());
        assert_eq!(d.edit_closure(&seed), HashSet::from([(0, 0, 0), (0, 0, 1)]));
        assert_eq!(formula::recalc_dirty(&mut wb, &d, &seed), 2);
        let Value::Number(today) = wb.sheets[0].value(0, 0) else {
            panic!("expected Excel date")
        };
        assert!(today > 1.0);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(today + 1.0));
    }

    #[test]
    fn names_follow_sheet_scope_and_let_sequential_binding() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Report"));
        wb.names.extend([
            ("Rate".to_owned(), None, "Sheet1!A1".to_owned()),
            ("Rate".to_owned(), Some(1), "Report!B1".to_owned()),
            ("Alias".to_owned(), None, "Rate".to_owned()),
        ]);
        formula(&mut wb, 1, 0, 2, "=LET(rate,Alias,f,LAMBDA(x,x+rate),f(3))");
        formula(&mut wb, 0, 0, 2, "=Alias");
        formula(&mut wb, 0, 0, 3, "=Report!Rate");
        let d = Deps::build(&wb);
        assert!(!d.requires_full_recalc());
        assert_eq!(
            d.closure(&[(1, 0, 1)]),
            HashSet::from([(0, 0, 3)])
        );
        // Alias belongs to the workbook. Explicit Report!Rate stays local.
        assert_eq!(d.closure(&[(0, 0, 0)]), HashSet::from([(0, 0, 2), (1, 0, 2)]));
        formula(&mut wb, 0, 0, 4, "=LET(place,\"A1\",INDIRECT(place))");
        let d = Deps::build(&wb);
        assert!(!d.requires_full_recalc());
        assert!(d.edit_closure(&[(1, 9, 9)]).contains(&(0, 0, 4)));
        wb.names
            .push(("LeftAlias".to_owned(), None, "RightAlias".to_owned()));
        wb.names
            .push(("RightAlias".to_owned(), None, "LeftAlias".to_owned()));
        let d = dependencies(&wb, (0, 0, 0), "=LeftAlias");
        assert!(d.runtime);
    }

    #[test]
    fn undefined_name_and_parse_error_do_not_degrade_to_full_recalc() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 1, "=A1+1");
        formula(&mut wb, 0, 0, 2, "=UndefinedName+1");
        formula(&mut wb, 0, 0, 3, "=C1*2");
        formula(&mut wb, 0, 0, 4, "=SUM(1,"); // syntax error
        let d = Deps::build(&wb);
        assert!(!d.requires_full_recalc());
        let closure = d.edit_closure(&[(0, 0, 0)]);
        assert!(closure.contains(&(0, 0, 1)));
        assert!(closure.contains(&(0, 0, 2)));
        assert!(closure.contains(&(0, 0, 3)));
        assert!(!closure.contains(&(0, 0, 4)));
    }

    #[test]
    fn open_rechecks_environment_inputs_and_falls_back_for_unparsed_readers() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 0, r#"=INFO("system")"#);
        formula(&mut wb, 0, 0, 1, r#"=CELL("filename",D1)"#);
        formula(&mut wb, 0, 0, 2, r#"=CELL("row",D1)"#);
        let (_, plan) = Deps::build_for_cached_open(&wb, vec![]);
        assert_eq!(plan, OpenRecalc::Dirty(vec![(0, 0, 0), (0, 0, 1)]));
        formula(&mut wb, 0, 0, 3, "=SUM(A1,");
        assert_eq!(Deps::build_for_cached_open(&wb, vec![(0, 0, 0)]).1, OpenRecalc::Full);
    }

    #[test]
    fn open_cached_plan_reuses_cache_for_curly_quote_identifiers_instead_of_full_recalc() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("K1".into()), formula: None });
        wb.sheet_mut(0).set(0, 5, Cell { value: Value::Number(200.0), formula: None });
        wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Number(20.0),
                formula: Some(
                    "=IF(SUMIF(A:A,A1,F:F)=0,\u{201D}\u{201D},IF(SUMIF(A:A,A1,F:F)<400,20,40))"
                        .into(),
                ),
            },
        );
        let (_, plan) = Deps::plan_loaded_formula_cache(&wb, vec![]);
        assert_eq!(plan, OpenRecalc::Reuse);
    }

    #[test]
    fn cow_make_mut_update_preserves_shared_snapshot() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 1, "=A1+1");
        formula(&mut wb, 0, 1, 1, "=A2+1");
        let mut deps = Arc::new(Deps::build(&wb));
        let snap = Arc::clone(&deps);
        formula(&mut wb, 0, 0, 1, "=A3+5");
        Arc::make_mut(&mut deps).update_cell(&wb, (0, 0, 1));
        assert_eq!(snap.closure(&[(0, 0, 0)]), HashSet::from([(0, 0, 1)]));
        assert!(snap.closure(&[(0, 2, 0)]).is_empty());
        assert!(deps.closure(&[(0, 0, 0)]).is_empty());
        assert_eq!(deps.closure(&[(0, 2, 0)]), HashSet::from([(0, 0, 1)]));
        assert_eq!(deps.closure(&[(0, 1, 0)]), HashSet::from([(0, 1, 1)]));
    }

    #[test]
    fn index_updates_shared_buckets_wide_ranges_and_duplicate_refs() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 0, "=SUM(B31:B34,B33,B33,AA1:XFD90)");
        formula(&mut wb, 0, 1, 0, "=B33");
        let mut d = Deps::build(&wb);
        assert_eq!(d.closure(&[(0, 32, 1)]).len(), 2);
        assert!(d.closure(&[(0, 33, 1)]).contains(&(0, 0, 0)));
        assert_eq!(d.closure(&[(0, 34, 1)]).len(), 0);
        assert_eq!(d.closure(&[(0, 42, 999)]).len(), 1);
        formula(&mut wb, 0, 0, 0, "=SUM(C1:C2)");
        d.update_cell(&wb, (0, 0, 0));
        assert_eq!(d.closure(&[(0, 32, 1)]), HashSet::from([(0, 1, 0)]));
        assert!(d.closure(&[(0, 42, 999)]).is_empty());
        assert_eq!(d.closure(&[(0, 1, 2)]), HashSet::from([(0, 0, 0)]));
        assert_eq!(d.rect_count, 2);
    }

    #[test]
    fn interactive_defers_large_static_closure_and_worker_honours_cancellation() {
        use formula::InteractiveRecalc::*;
        use std::sync::atomic::AtomicBool;
        let mut wb = Workbook::new_blank();
        for r in 1..1300 {
            formula(&mut wb, 0, r, 0, &format!("=A{}+1", r));
        }
        let d = Deps::build(&wb);
        let seeds = [(0, 0, 0)];
        assert!(d.edit_closure_limited(&seeds, 96).is_none());
        assert_eq!(
            formula::recalc_interactive_plan(&mut wb, &d, &seeds, true),
            BackgroundDirty
        );
        assert_eq!(
            formula::recalc_interactive_plan(&mut wb, &d, &seeds, false),
            BackgroundFull
        );
        assert!(!formula::recalc_dirty_cancelable(
            &mut wb,
            &d,
            &seeds,
            &AtomicBool::new(true)
        ));
        assert!(formula::recalc_dirty_cancelable(
            &mut wb,
            &d,
            &seeds,
            &AtomicBool::new(false)
        ));
        assert_eq!(wb.sheets[0].value(1299, 0), Value::Number(1299.0));
    }

    #[test]
    fn parallel_build_matches_cross_sheet_row_closure() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Report"));
        for r in 0..8192 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            );
            formula(&mut wb, 1, r, 0, &format!("=Sheet1!A{}", r + 1));
        }
        let d = Deps::build(&wb);
        assert_eq!(d.rect_count, 8192);
        assert_eq!(
            d.closure(&[(0, 999, 0), (0, 8191, 0)]),
            HashSet::from([(1, 999, 0), (1, 8191, 0)])
        );
    }

    #[test]
    #[ignore = "manual dependency-chain timing, run with --release --ignored --nocapture"]
    fn dependency_chain_timing() {
        for n in [10_000, 20_000] {
            let mut wb = Workbook::new_blank();
            for r in 1..=n {
                formula(&mut wb, 0, r, 0, &format!("=A{}+1", r));
            }
            let at = std::time::Instant::now();
            let d = Deps::build(&wb);
            let build = at.elapsed();
            let at = std::time::Instant::now();
            assert_eq!(d.closure(&[(0, 0, 0)]).len(), n as usize);
            eprintln!("{n} formulas: build {build:?}, closure {:?}", at.elapsed());
        }
    }
}

#[cfg(test)]
mod structural_tests {
    use super::*;
    use crate::{
        Cell, Sheet, Value, Workbook,
        structural::{Structural, apply_structural_wb},
        table::Table,
    };

    #[test]
    fn incremental_axis_edits_match_full_and_reindex_cross_sheet_readers() {
        for op in [
            Structural::InsertRows { at: 3, n: 1 },
            Structural::DeleteRows { at: 3, n: 1 },
            Structural::InsertCols { at: 3, n: 1 },
            Structural::DeleteCols { at: 3, n: 1 },
        ] {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Report"));
            wb.sheets[0].set(
                3,
                3,
                Cell {
                    value: Value::Number(7.0),
                    formula: None,
                },
            );
            for (si, r, c, f) in [
                (0, 0, 0, "=2+2"),
                (0, 4, 4, "=ROW()+COLUMN()"),
                (1, 0, 0, "=Sheet1!D4"),
                (1, 0, 1, "=A1+2"),
                (1, 0, 2, "=SUM(Sheet1!A1:E5)"),
                (1, 0, 3, "=SUM(A10:B10)"),
            ] {
                wb.sheets[si].set(
                    r,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(f.into()),
                    },
                );
            }
            crate::formula::recalc_all(&mut wb);
            assert!(
                Deps::build(&wb).structural_updates(&wb, 0, &op, 50).is_none(),
                "building edges alone cannot certify cached formula values"
            );
            let mut deps = Deps::build_after_recalc(&wb);
            let old = deps.clone();
            let keys = deps.structural_updates(&wb, 0, &op, 50).unwrap();
            assert!(keys.contains(&(1, 0, 0)));
            assert!(!keys.contains(&(1, 0, 3)));
            apply_structural_wb(&mut wb, 0, &op);
            for &k in &keys {
                deps.update_cell(&wb, k);
            }
            let mut background = wb.clone();
            let broad = old
                .recalc_structural(&mut background, 0, &op, &false.into())
                .unwrap();
            let mut full = wb.clone();
            crate::formula::recalc_all(&mut full);
            crate::formula::recalc_dirty(&mut wb, &deps, &keys);
            for (si, sheet) in full.sheets.iter().enumerate() {
                for (pos, cell) in sheet.iter() {
                    assert_eq!(
                        background.sheets[si].value(pos.row, pos.col),
                        cell.value,
                        "background {op:?} at {pos:?}"
                    );
                    assert_eq!(
                        wb.sheets[si].value(pos.row, pos.col),
                        cell.value,
                        "{op:?} at {pos:?}"
                    );
                }
            }
            let rebuilt = Deps::build(&wb);
            for r in 0..7 {
                for c in 0..7 {
                    assert_eq!(
                        deps.edit_closure(&[(0, r, c)]),
                        rebuilt.edit_closure(&[(0, r, c)])
                    );
                    assert_eq!(
                        broad.edit_closure(&[(0, r, c)]),
                        rebuilt.edit_closure(&[(0, r, c)])
                    );
                }
            }
        }
    }

    #[test]
    fn incremental_structural_supports_defined_names_and_tables() {
        for op in [
            Structural::InsertRows { at: 2, n: 1 },
            Structural::DeleteRows { at: 1, n: 1 },
        ] {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Report"));
            wb.sheets[0].set(1, 0, Cell { value: Value::Number(4.0), formula: None });
            wb.sheets[0].set(2, 0, Cell { value: Value::Number(7.0), formula: None });
            wb.sheets[0].set(1, 1, Cell { value: Value::Empty, formula: Some("=A2*10".into()) });
            wb.sheets[0].set(2, 1, Cell { value: Value::Empty, formula: Some("=A3*10".into()) });
            wb.sheets[0].tables.push(Table {
                name: "Data".into(),
                display: "Data".into(),
                range: (0, 0, 2, 1),
                columns: vec!["Amount".into(), "Scaled".into()],
                column_ids: vec![1, 2],
                header_row: true,
                ..Default::default()
            });
            wb.names
                .push(("AmountCells".into(), None, "Sheet1!$A$2:$A$3".into()));
            wb.sheets[1].set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SUM(AmountCells)+SUM(Data[Amount])+SUM(Data[Scaled])".into()),
                },
            );
            wb.sheets[1].set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A1*2".into()),
                },
            );
            crate::formula::recalc_all(&mut wb);
            let deps = Deps::build_after_recalc(&wb);
            assert!(deps.supports_structural(&wb));
            let mut inc = wb.clone();
            apply_structural_wb(&mut inc, 0, &op);
            let next_deps = deps
                .recalc_structural(&mut inc, 0, &op, &false.into())
                .expect("recalc_structural should handle names and tables");
            let mut full = wb.clone();
            apply_structural_wb(&mut full, 0, &op);
            crate::formula::recalc_all(&mut full);
            for (si, sh) in full.sheets.iter().enumerate() {
                for (pos, cell) in sh.iter() {
                    assert_eq!(
                        inc.sheets[si].value(pos.row, pos.col),
                        cell.value,
                        "{op:?} sheet {si} at {pos:?}"
                    );
                }
            }
            let rebuilt = Deps::build_after_recalc(&inc);
            for r in 0..5 {
                assert_eq!(
                    next_deps.edit_closure(&[(0, r, 0)]),
                    rebuilt.edit_closure(&[(0, r, 0)]),
                    "{op:?} closure at row {r}"
                );
            }
        }
    }
}

#[cfg(test)]
mod structural_lambda_tests {
    use super::*;
    use crate::{
        Sheet, Value, Workbook,
        formula::{self, FValue},
        structural::{Structural, apply_structural_wb},
    };

    #[test]
    fn scoped_axis_recalc_recovers_a_callable_from_another_sheets_cached_display_value() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Functions"));
        wb.sheets.push(Sheet::new("Transfer"));
        wb.sheets.push(Sheet::new("Summary"));
        for (si, r, c, src) in [
            (1, 0, 0, "=LAMBDA(n,n*3)"),
            (2, 0, 0, "=Functions!A1"),
            (0, 2, 3, "=MAP(A3:B3,Transfer!A1)"),
            (3, 0, 0, "=SUM(Sheet1!D3#)"),
        ] {
            formula::set_formula(wb.sheet_mut(si), r, c, src, FValue::Empty);
        }
        for (col, value) in [(0, 5.), (1, 7.)] {
            wb.sheet_mut(0).set(
                2,
                col,
                crate::Cell {
                    value: Value::Number(value),
                    formula: None,
                },
            );
        }
        formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(3).value(0, 0), Value::Number(36.));
        let graph = Deps::build_after_recalc(&wb);
        let op = Structural::InsertRows { at: 1, n: 1 };
        apply_structural_wb(&mut wb, 0, &op);
        let mut full = wb.clone();
        formula::recalc_all_force(&mut full);
        graph
            .recalc_structural_sheets(&mut wb, 0, &false.into())
            .unwrap();
        assert_eq!(wb.sheet(3).value(0, 0), full.sheet(3).value(0, 0));
        assert_eq!(wb.sheet(0).value(3, 4), Value::Number(21.));
    }

    #[test]
    fn dirty_levels_preserve_display_text_and_resolve_external_callable_chains() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Functions"));
        formula::set_formula(wb.sheet_mut(1), 0, 0, "=LAMBDA(n,n*3)", FValue::Empty);
        formula::set_formula(wb.sheet_mut(1), 1, 0, "=A1", FValue::Empty);
        formula::set_formula(wb.sheet_mut(1), 2, 0, "=7", FValue::Empty);
        let mut seeds = Vec::new();
        for r in 0..2050 {
            wb.sheet_mut(0).set(
                r,
                0,
                crate::Cell {
                    value: Value::Number(1.),
                    formula: None,
                },
            );
            let n = r + 1;
            formula::set_formula(
                wb.sheet_mut(0),
                r,
                1,
                &format!("=SUM(MAP(A{n}:A{n},Functions!$A$2))+LEN(Functions!$A$3)"),
                FValue::Empty,
            );
            seeds.push((0, r, 0));
        }
        formula::recalc_all_force(&mut wb);
        // A genuine text cache using the closure display marker cannot be replaced
        // by evaluating its formula (this cell is outside the edit closure).
        wb.sheet_mut(1)
            .set_formula_cache(2, 0, Value::Text("#CALC!".into()));
        let deps = Deps::build(&wb);
        for &(s, r, c) in &seeds {
            wb.sheet_mut(s).set(
                r,
                c,
                crate::Cell {
                    value: Value::Number(5.),
                    formula: None,
                },
            );
        }
        formula::recalc_dirty(&mut wb, &deps, &seeds);
        for r in [0, 130, 2049] {
            assert_eq!(wb.sheet(0).value(r, 1), Value::Number(21.));
        }
        assert_eq!(wb.sheet(1).value(2, 0), Value::Text("#CALC!".into()));

        // Imported display markers may be stale. Cyclic forwarded candidates
        // must terminate and keep their previous scalar cache.
        for (r, f) in [(0, "=A2"), (1, "=A1")] {
            formula::set_formula(wb.sheet_mut(1), r, 0, f, FValue::Text("#CALC!".into()));
        }
        formula::set_formula(wb.sheet_mut(0), 0, 3, "=LEN(Functions!A1)", FValue::Empty);
        let keys = HashSet::from([(0, 0, 3)]);
        let mut calc = formula::Calc::new(&wb);
        calc.scope = Some(&keys);
        assert_eq!(calc.cell_value(0, 0, 3), FValue::Number(6.));
    }

    #[test]
    fn structural_updates_recalcs_dynamic_spill_cut_by_row_insert_and_delete() {
        let mut wb = Workbook::new_blank();
        for r in 0..8u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                crate::Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        formula::set_formula(
            wb.sheet_mut(0),
            0,
            3,
            "=FILTER(A1:A8,A1:A8>0)",
            FValue::Empty,
        );
        formula::set_formula(wb.sheet_mut(0), 0, 4, "=SUM(D1:D12)", FValue::Empty);
        formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(7, 3), Value::Number(8.0));
        assert_eq!(wb.sheet(0).value(0, 4), Value::Number(36.0));

        // 在第 4 行（穿过 D1:D8 溢出区中间）插入一行，验证快速路径 structural_updates 不会漏掉溢出锚点 D1。
        let mut deps = Deps::build_after_recalc(&wb);
        let ins = Structural::InsertRows { at: 3, n: 1 };
        let seeds = deps
            .structural_updates(&wb, 0, &ins, 10_000)
            .expect("fast structural path");
        apply_structural_wb(&mut wb, 0, &ins);
        assert!(
            seeds.contains(&(0, 0, 3)),
            "被插入行切断的溢出锚点 D1 必须进入重算种子：{seeds:?}"
        );
        for &k in &seeds {
            deps.update_cell(&wb, k);
        }
        formula::recalc_dirty(&mut wb, &deps, &seeds);
        deps.refresh_spill_watch(&wb, (0, 0, 3));
        assert_eq!(wb.sheet(0).value(3, 3), Value::Number(4.0));
        assert_eq!(wb.sheet(0).value(7, 3), Value::Number(8.0));
        assert_eq!(wb.sheet(0).value(0, 4), Value::Number(36.0));

        // 再删除一行穿过溢出区：锚点仍需重算，溢出尾部不残留空洞。
        let del = Structural::DeleteRows { at: 2, n: 1 };
        let seeds2 = deps
            .structural_updates(&wb, 0, &del, 10_000)
            .expect("fast structural path on delete");
        apply_structural_wb(&mut wb, 0, &del);
        assert!(seeds2.contains(&(0, 0, 3)));
        for &k in &seeds2 {
            deps.update_cell(&wb, k);
        }
        formula::recalc_dirty(&mut wb, &deps, &seeds2);
        let mut full = wb.clone();
        formula::recalc_all_force(&mut full);
        for r in 0..10 {
            assert_eq!(
                wb.sheet(0).value(r, 3),
                full.sheet(0).value(r, 3),
                "删行后 D{} 应与整簿重算一致",
                r + 1
            );
        }
        assert_eq!(wb.sheet(0).value(0, 4), full.sheet(0).value(0, 4));
    }

    #[test]
    fn fork_isolated_keeps_live_dynamic_watches_untouched() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, crate::Cell { value: Value::Text("B1".into()), formula: None });
        wb.sheet_mut(0).set(0, 1, crate::Cell { value: Value::Number(10.0), formula: None });
        wb.sheet_mut(0).set(1, 1, crate::Cell { value: Value::Number(20.0), formula: None });
        formula::set_formula(wb.sheet_mut(0), 0, 2, "=INDIRECT(A1)", FValue::Empty);
        formula::recalc_all_force(&mut wb);
        let live_deps = Deps::build(&wb);
        // 首次求值登记 live dynamic_watches: C1 -> B1
        formula::recalc_dirty(&mut wb, &live_deps, &[(0, 0, 0)]);
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(10.0));

        // 在隔离副本上做试算，让 INDIRECT 临时指向 B2
        let isolated = live_deps.fork_isolated();
        let mut trial_wb = wb.clone();
        trial_wb.sheet_mut(0).set(0, 0, crate::Cell { value: Value::Text("B2".into()), formula: None });
        formula::recalc_dirty(&mut trial_wb, &isolated, &[(0, 0, 0)]);
        assert_eq!(trial_wb.sheet(0).value(0, 2), Value::Number(20.0));

        // 正式工作簿修改 B1=99，live_deps 必须仍追踪 B1 并正确更新 C1=99
        wb.sheet_mut(0).set(0, 1, crate::Cell { value: Value::Number(99.0), formula: None });
        formula::recalc_dirty(&mut wb, &live_deps, &[(0, 0, 1)]);
        assert_eq!(
            wb.sheet(0).value(0, 2),
            Value::Number(99.0),
            "隔离试算不得污染正式 Deps 的 INDIRECT 追踪表"
        );
    }

    #[test]
    fn eta_reduced_builtin_reducers_do_not_set_volatile_ref() {
        let mut wb = Workbook::new_blank();
        for (r, f) in [
            (0, "=GROUPBY(A1:A10,C1:C10,SUM,3,1)"),
            (1, "=GROUPBY(A1:A10,C1:C10,HSTACK(SUM,AVERAGE,COUNT,MODE.SNGL),3,0)"),
            (2, "=GROUPBY(A1:A10,C1:C10,VSTACK(SUM,PERCENTOF),3,0)"),
            (3, "=PIVOTBY(A1:A10,B1:B10,C1:C10,_xleta._xlfn.PERCENTOF,3,1,,1)"),
            (4, "=BYROW(A1:C10,SUM)"),
            (5, "=BYCOL(A1:C10,AVERAGE)"),
        ] {
            formula::set_formula(wb.sheet_mut(0), r, 5, f, FValue::Empty);
            let raw = f.strip_prefix('=').unwrap();
            assert!(
                parallel_inputs(&wb, (0, r, 5), raw).is_some(),
                "formula {f} should support parallel_inputs without volatile_ref"
            );
        }
        let deps = Deps::build(&wb);
        assert_eq!(deps.dynamic_cells().count(), 0);
    }
}

#[cfg(test)]
mod batch_and_lookup_tests {
    use super::*;
    use crate::{Cell, Sheet, Value, Workbook, formula};

    fn formula(wb: &mut Workbook, si: usize, row: u32, col: u32, text: &str) {
        wb.sheets[si].set(
            row,
            col,
            Cell {
                value: Value::Number(0.0),
                formula: Some(text.into()),
            },
        );
    }

    fn number(wb: &mut Workbook, si: usize, row: u32, col: u32, v: f64) {
        wb.sheets[si].set(
            row,
            col,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }

    fn sorted_closure(d: &Deps, seeds: &[CellKey]) -> Vec<CellKey> {
        let mut v: Vec<_> = d.edit_closure(seeds).into_iter().collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn update_cells_batch_matches_per_cell_updates_and_full_build() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Data"));
        for r in 0..200u32 {
            for c in 0..3u32 {
                number(&mut wb, 1, r, c, f64::from(r * 10 + c));
            }
        }
        for r in 0..50u32 {
            formula(&mut wb, 0, r, 1, &format!("=A{}*2", r + 1));
        }
        let base = Deps::build(&wb);
        let mut keys = Vec::new();
        // > 2048 keys exercises parallel extraction; one hot referenced column exercises sealing.
        for r in 0..3_000u32 {
            formula(&mut wb, 0, r, 3, &format!("=A{}+Data!A{}", r + 1, (r % 200) + 1));
            keys.push((0, r, 3));
        }
        for r in 0..40u32 {
            formula(&mut wb, 0, r, 4, &format!("=VLOOKUP(A{},Data!$A$1:$C$200,3,FALSE)", r + 1));
            keys.push((0, r, 4));
        }
        for r in 0..10u32 {
            wb.sheets[0].set(r, 1, Cell::default());
            keys.push((0, r, 1));
        }
        let mut per_cell = base.clone();
        for &k in &keys {
            per_cell.update_cell(&wb, k);
        }
        let mut batch = base.clone();
        keys.reverse();
        keys.push(keys[0]); // unsorted input with a duplicate
        batch.update_cells_batch(&wb, &keys);
        let fresh = Deps::build(&wb);
        for seeds in [
            vec![(0, 5, 0)],
            vec![(0, 20, 0)],
            vec![(1, 7, 0)],
            vec![(1, 7, 1)],
            vec![(1, 7, 2)],
            vec![(0, 2_999, 0)],
            vec![(0, 3, 0), (1, 150, 0)],
        ] {
            let expect = sorted_closure(&fresh, &seeds);
            assert_eq!(sorted_closure(&per_cell, &seeds), expect, "per-cell {seeds:?}");
            assert_eq!(sorted_closure(&batch, &seeds), expect, "batch {seeds:?}");
        }
        assert_eq!(batch.refs.len(), fresh.refs.len());
        assert_eq!(per_cell.refs.len(), fresh.refs.len());
    }

    #[test]
    fn hot_column_incremental_inserts_stay_sorted_and_queryable() {
        let mut wb = Workbook::new_blank();
        let mut deps = Deps::build(&wb);
        for r in 0..5_000u32 {
            formula(&mut wb, 0, r, 1, &format!("=A{}+$A$1", r + 1));
            deps.update_cell(&wb, (0, r, 1));
        }
        let col = deps.points_by_col.get(&(0, 0)).expect("column A is referenced");
        assert!(col.unsorted.len() < 1_024, "unsorted tail {}", col.unsorted.len());
        assert!(col.sorted.is_sorted());
        assert_eq!(deps.edit_closure(&[(0, 0, 0)]).len(), 5_000);
        assert_eq!(deps.edit_closure(&[(0, 4_321, 0)]), HashSet::from([(0, 4_321, 1)]));
    }

    #[test]
    fn vlookup_literal_index_tracks_only_key_and_result_columns() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Prices"));
        for r in 0..20u32 {
            for c in 0..6u32 {
                number(&mut wb, 1, r, c, f64::from(r * 10 + c));
            }
        }
        for r in 0..3u32 {
            number(&mut wb, 0, r, 0, f64::from(r * 10));
        }
        wb.names.push(("Key".to_owned(), None, "Sheet1!$A$1".to_owned()));
        formula(&mut wb, 0, 0, 1, "=VLOOKUP(A1,Prices!A:F,3,FALSE)");
        formula(&mut wb, 0, 1, 1, "=VLOOKUP(A2,Prices!$A$1:$F$20,1,FALSE)");
        formula(&mut wb, 0, 2, 1, "=VLOOKUP(A3,Prices!A:F,A1+2,FALSE)");
        formula(&mut wb, 0, 3, 1, "=VLOOKUP(Key,Prices!A:F,3,FALSE)");
        formula(&mut wb, 0, 0, 3, "=HLOOKUP(2,Prices!$A$1:$F$20,4,FALSE)");
        formula::recalc_all(&mut wb);
        let deps = Deps::build_after_recalc(&wb);
        let hit = |seed: CellKey| deps.edit_closure(&[seed]);
        // Whole-column table with literal index 3 reads columns A and C only.
        assert!(hit((1, 4, 0)).contains(&(0, 0, 1)));
        assert!(hit((1, 4, 2)).contains(&(0, 0, 1)));
        assert!(!hit((1, 4, 1)).contains(&(0, 0, 1)));
        assert!(!hit((1, 4, 5)).contains(&(0, 0, 1)));
        // Index 1 reads only the key column.
        assert!(hit((1, 4, 0)).contains(&(0, 1, 1)));
        assert!(!hit((1, 4, 2)).contains(&(0, 1, 1)));
        // A computed index keeps the whole table.
        assert!(hit((1, 4, 4)).contains(&(0, 2, 1)));
        // The generic walker (named key => complex template) narrows as well.
        assert!(hit((1, 4, 2)).contains(&(0, 3, 1)));
        assert!(!hit((1, 4, 4)).contains(&(0, 3, 1)));
        assert!(hit((0, 0, 0)).contains(&(0, 3, 1)));
        // HLOOKUP with literal index 4 reads rows 1 and 4.
        assert!(hit((1, 0, 3)).contains(&(0, 0, 3)));
        assert!(hit((1, 3, 3)).contains(&(0, 0, 3)));
        assert!(!hit((1, 2, 3)).contains(&(0, 0, 3)));
        // Reference listings for the UI still report the whole table.
        assert!(
            refs_of(&wb, 0, "=VLOOKUP(A1,Prices!A:F,3,FALSE)")
                .iter()
                .any(|r| r.c1 == 0 && r.c2 == 5)
        );
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(32.0));
        number(&mut wb, 1, 0, 2, 777.0);
        formula::recalc_dirty(&mut wb, &deps, &[(1, 0, 2)]);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(777.0));
        assert_eq!(wb.sheets[0].value(3, 1), Value::Number(777.0));
    }

    #[test]
    fn lookup_inside_its_own_table_is_not_a_self_reference() {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 1, 3, "=VLOOKUP(B2,B:Z,5,FALSE)");
        let f = wb.sheets[0].formula_arc_of(1, 3).unwrap().clone();
        let mut rects = Vec::new();
        assert!(visit_parallel_inputs_arc(&wb, None, None, false, (0, 1, 3), &f, |r| rects.push(r)));
        assert!(rects.iter().all(|r| !(r.c1 <= 3 && 3 <= r.c2)), "{rects:?}");
        assert!(rects.iter().any(|r| r.c1 == 1 && r.c2 == 1 && r.r2 > r.r1));
        assert!(rects.iter().any(|r| r.c1 == 5 && r.c2 == 5));
    }

    #[test]
    fn compound_today_formulas_skip_unrelated_edits_once_certified_for_the_day() {
        let mut wb = Workbook::new_blank();
        number(&mut wb, 0, 0, 1, 45_000.0);
        formula(&mut wb, 0, 0, 0, "=TODAY()-B1");
        formula(&mut wb, 0, 0, 2, "=A1*2");
        formula::recalc_all(&mut wb);
        let mut deps = Deps::build(&wb);
        let unrelated = [(0, 50, 50)];
        let now = Deps::today_clock_serial(&wb);
        assert!(deps.today_refresh_due(&wb));
        let before = deps.edit_closure_vec_for_wb(&wb, &unrelated, None).unwrap();
        assert!(before.contains(&(0, 0, 0)) && before.contains(&(0, 0, 2)), "{before:?}");
        deps.note_today_evaluated(now);
        assert!(!deps.today_refresh_due(&wb));
        let after = deps.edit_closure_vec_for_wb(&wb, &unrelated, None).unwrap();
        assert!(after.is_empty(), "{after:?}");
        assert!(deps.edit_closure_limited_for_wb(&wb, &unrelated, 96).unwrap().is_empty());
        let via_input = deps.edit_closure_vec_for_wb(&wb, &[(0, 0, 1)], None).unwrap();
        assert!(via_input.contains(&(0, 0, 0)) && via_input.contains(&(0, 0, 2)));
        // A certificate from an earlier day re-evaluates them.
        deps.note_today_evaluated(now - 1.0);
        let stale = deps.edit_closure_vec_for_wb(&wb, &unrelated, None).unwrap();
        assert!(stale.contains(&(0, 0, 0)), "{stale:?}");
        // Clock-agnostic volatile functions are never skipped.
        formula(&mut wb, 0, 1, 0, "=NOW()-B1");
        let mut mixed = Deps::build(&wb);
        mixed.note_today_evaluated(now);
        let dirty = mixed.edit_closure_vec_for_wb(&wb, &unrelated, None).unwrap();
        assert!(dirty.contains(&(0, 1, 0)) && !dirty.contains(&(0, 0, 0)), "{dirty:?}");

        // `build_after_recalc` certifies the current calendar day immediately (even during 00:00-00:59).
        let mut wb2 = Workbook::new_blank();
        number(&mut wb2, 0, 0, 1, 45_000.0);
        formula(&mut wb2, 0, 0, 0, "=TODAY()-B1");
        formula(&mut wb2, 0, 0, 2, "=A1*2");
        formula::recalc_all_force(&mut wb2);
        let after_recalc = Deps::build_after_recalc(&wb2);
        assert!(!after_recalc.today_refresh_due(&wb2));
        assert_eq!(formula::recalc_dirty(&mut wb2, &after_recalc, &unrelated), 0);
    }

    #[test]
    fn cancellable_builds_stop_on_request_and_match_full_builds() {
        let mut wb = Workbook::new_blank();
        for r in 0..3_000u32 {
            formula(&mut wb, 0, r, 1, &format!("=A{}+1", r + 1));
        }
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(Deps::build_cancellable(&wb, &cancelled).is_none());
        assert!(Deps::build_after_recalc_cancellable(&wb, &cancelled).is_none());
        let live = std::sync::atomic::AtomicBool::new(false);
        let built = Deps::build_after_recalc_cancellable(&wb, &live).unwrap();
        assert_eq!(built.refs.len(), Deps::build(&wb).refs.len());
        assert!(built.computed_baseline);
        assert_eq!(built.edit_closure(&[(0, 10, 0)]), HashSet::from([(0, 10, 1)]));
    }

    #[test]
    fn compaction_drops_intervals_of_fully_unsubscribed_areas() {
        let mut wb = Workbook::new_blank();
        for r in 0..9_000u32 {
            formula(&mut wb, 0, r, 2, &format!("=SUM(A{}:B{})", r + 1, r + 2));
        }
        let mut deps = Deps::build(&wb);
        let keys: Vec<CellKey> = (0..9_000u32).map(|r| (0, r, 2)).collect();
        for &(_, r, c) in &keys {
            wb.sheets[0].set(r, c, Cell::default());
        }
        deps.update_cells_batch(&wb, &keys);
        let live_intervals: usize = deps.by_col.iter().map(|(_, v)| v.len()).sum();
        assert_eq!(live_intervals, 0);
        assert!(deps.edit_closure(&[(0, 5, 0)]).is_empty());
        formula(&mut wb, 0, 5, 2, "=SUM(A6:B7)");
        deps.update_cell(&wb, (0, 5, 2));
        assert_eq!(deps.edit_closure(&[(0, 6, 1)]), HashSet::from([(0, 5, 2)]));
    }

    #[test]
    fn vlookup_static_column_and_columns_expressions_narrow_per_cell() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Prices"));
        for r in 0..20u32 {
            for c in 0..6u32 {
                number(&mut wb, 1, r, c, f64::from(r * 10 + c));
            }
        }
        number(&mut wb, 0, 0, 0, 20.0);
        // Dragged across cols B, C, D with relative COLUMN / COLUMNS / COLUMN()-based indices:
        // B1 (col 1): COLUMN(C1) = 3 -> Prices col C (idx 2)
        // C1 (col 2): COLUMN(D1) = 4 -> Prices col D (idx 3)
        // D1 (col 3): COLUMNS($A$1:E1) = 5 -> Prices col E (idx 4)
        // E1 (col 4): COLUMN()-2 = 3 -> Prices col C (idx 2)
        // F1 (col 5): COLUMN($D$1) = 4 (shift-invariant template) -> Prices col D (idx 3)
        formula(&mut wb, 0, 0, 1, "=VLOOKUP($A1,Prices!$A:$F,COLUMN(C1),FALSE)");
        formula(&mut wb, 0, 0, 2, "=VLOOKUP($A1,Prices!$A:$F,COLUMN(D1),FALSE)");
        formula(&mut wb, 0, 0, 3, "=VLOOKUP($A1,Prices!$A:$F,COLUMNS($A$1:E1),FALSE)");
        formula(&mut wb, 0, 0, 4, "=VLOOKUP($A1,Prices!$A:$F,COLUMN()-2,FALSE)");
        formula(&mut wb, 0, 0, 5, "=VLOOKUP($A1,Prices!$A:$F,COLUMN($D$1),FALSE)");
        // Multi-column array index COLUMN(B1:D1) must NOT narrow to a single column!
        formula(&mut wb, 0, 2, 1, "=VLOOKUP($A1,Prices!$A:$F,COLUMN(B1:D1),FALSE)");
        // HLOOKUP with ROW(A4) = 4 -> narrows to row 0 (key) and row 3 (result).
        formula(&mut wb, 0, 4, 1, "=HLOOKUP(2,Prices!$A$1:$F$20,ROW(A4),FALSE)");

        formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(22.0));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(23.0));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(24.0));
        assert_eq!(wb.sheets[0].value(0, 4), Value::Number(22.0));
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(23.0));
        assert_eq!(wb.sheets[0].value(4, 1), Value::Number(32.0));

        let deps = Deps::build_after_recalc(&wb);
        let hit = |seed: CellKey| deps.edit_closure(&[seed]);

        // Unrelated Prices col F (col 5) must NOT dirty any of B1..F1!
        let f_hits = hit((1, 5, 5));
        for c in 1..=5u32 {
            assert!(!f_hits.contains(&(0, 0, c)), "unrelated col F should not dirty col {c}");
        }
        // Multi-col spilling COLUMN(B1:D1) keeps conservative whole-table dep (including col F).
        assert!(f_hits.contains(&(0, 2, 1)));

        // Editing Prices col C (idx 2) dirties B1 & E1, NOT C1/D1/F1.
        let c_hits = hit((1, 5, 2));
        assert!(c_hits.contains(&(0, 0, 1)));
        assert!(c_hits.contains(&(0, 0, 4)));
        assert!(!c_hits.contains(&(0, 0, 2)));
        assert!(!c_hits.contains(&(0, 0, 3)));
        assert!(!c_hits.contains(&(0, 0, 5)));

        // Editing Prices col D (idx 3) dirties C1 & F1, NOT B1/D1/E1.
        let d_hits = hit((1, 5, 3));
        assert!(d_hits.contains(&(0, 0, 2)));
        assert!(d_hits.contains(&(0, 0, 5)));
        assert!(!d_hits.contains(&(0, 0, 1)));
        assert!(!d_hits.contains(&(0, 0, 3)));
        assert!(!d_hits.contains(&(0, 0, 4)));

        // Editing Prices col E (idx 4) dirties D1 only.
        let e_hits = hit((1, 5, 4));
        assert!(e_hits.contains(&(0, 0, 3)));
        assert!(!e_hits.contains(&(0, 0, 1)));
        assert!(!e_hits.contains(&(0, 0, 2)));

        // HLOOKUP row 3 (idx 3) is tracked, unrelated row 10 is NOT.
        assert!(hit((1, 3, 2)).contains(&(0, 4, 1)));
        assert!(!hit((1, 10, 2)).contains(&(0, 4, 1)));

        // Self-table VLOOKUP with COLUMN(E2) inside col C (idx 2) must NOT be a self-reference!
        let mut self_wb = Workbook::new_blank();
        for r in 0..10u32 {
            number(&mut self_wb, 0, r, 0, f64::from(r + 1));
            number(&mut self_wb, 0, r, 4, f64::from((r + 1) * 100));
            formula(&mut self_wb, 0, r, 2, &format!("=VLOOKUP(A{},$A:$F,COLUMN(E{}),FALSE)", r + 1, r + 1));
        }
        formula::recalc_all_force(&mut self_wb);
        assert_eq!(self_wb.sheets[0].value(4, 2), Value::Number(500.0));
        let self_deps = Deps::build_after_recalc(&self_wb);
        assert!(
            !self_deps.edit_closure(&[(0, 4, 2)]).contains(&(0, 4, 2)),
            "COLUMN(E5)-narrowed VLOOKUP inside table col C must not self-reference"
        );
    }

    #[test]
    fn wide_area_routing_avoids_column_explosion_and_preserves_exact_closure() {
        let mut wb = Workbook::new_blank();
        // 2,000 rows of 200-column horizontal SUM (A..GR, c1=0..c2=199 -> span 199 >= 16)
        // placed in col GS (col 200).
        let wide_rows = 2_000u32;
        for r in 0..wide_rows {
            let row1 = r + 1;
            formula(&mut wb, 0, r, 200, &format!("=SUM(A{row1}:GR{row1})"));
        }
        // 100 narrow multi-column rows (A..P, c1=0..c2=15 -> span 15 < 16) in col GT (col 201).
        for r in 0..100u32 {
            let row1 = r + 1;
            formula(&mut wb, 0, r, 201, &format!("=SUM(A{row1}:P{row1})"));
        }

        let mut deps = Deps::build(&wb);
        let wide_intervals: usize = deps.wide_by_row.iter().map(|(_, b)| b.len()).sum();
        let col_intervals: usize = deps.by_col.iter().map(|(_, b)| b.len()).sum();
        assert_eq!(
            wide_intervals, wide_rows as usize,
            "200-col rows must store O(rows) intervals in wide_by_row, not O(rows*cols)"
        );
        assert_eq!(
            col_intervals,
            100 * 16,
            "only <=16-col areas should expand per column into by_col"
        );
        assert!(
            !deps.range_col_shifts.contains_key(&(0, 50))
                && !deps.range_col_shifts.contains_key(&(0, 199)),
            "columns >= 16 must not be expanded into by_col"
        );

        // Exact dirty closures for both wide and narrow areas.
        assert_eq!(
            deps.edit_closure(&[(0, 500, 0)]),
            HashSet::from([(0, 500, 200)])
        );
        assert_eq!(
            deps.edit_closure(&[(0, 500, 199)]),
            HashSet::from([(0, 500, 200)])
        );
        assert!(deps.edit_closure(&[(0, 500, 201)]).is_empty());
        assert_eq!(
            deps.edit_closure(&[(0, 50, 10)]),
            HashSet::from([(0, 50, 200), (0, 50, 201)])
        );
        assert_eq!(
            deps.edit_closure(&[(0, 50, 16)]),
            HashSet::from([(0, 50, 200)])
        );
        assert_eq!(
            deps.edit_closure_vec_for_wb(&wb, &[(0, 1_500, 100)], None).unwrap(),
            vec![(0, 1_500, 200)]
        );

        // Incremental update & structural InsertRows keep wide_by_row exact.
        formula(&mut wb, 0, 500, 200, "=SUM(A501:GZ501)");
        deps.update_cell(&wb, (0, 500, 200));
        assert_eq!(
            deps.edit_closure(&[(0, 500, 207)]),
            HashSet::from([(0, 500, 200)])
        );
        formula::recalc_all(&mut wb);
        let baseline = Deps::build_after_recalc(&wb);
        let op = crate::structural::Structural::InsertRows { at: 10, n: 1 };
        crate::structural::apply_structural_wb(&mut wb, 0, &op);
        let after = baseline
            .recalc_structural(&mut wb, 0, &op, &false.into())
            .expect("recalc_structural with wide ranges");
        let rebuilt = Deps::build(&wb);
        for seed in [(0, 11, 100), (0, 501, 207), (0, 1_501, 150), (0, 5, 10)] {
            assert_eq!(
                after.edit_closure(&[seed]),
                rebuilt.edit_closure(&[seed]),
                "post-structural wide closure mismatch at {seed:?}"
            );
        }
    }

    #[test]
    fn centered_interval_tree_expanding_ranges_exact_and_sublinear() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("WideSheet"));
        let n = 50_000u32;
        for r in 1..=n {
            formula(&mut wb, 0, r, 1, &format!("=SUM($A$1:A{})", r + 1));
        }
        // Wide expanding ranges on sheet 1 exercise CenteredWideIndex + col-bbox rejection.
        let wn = 1_000u32;
        for r in 1..=wn {
            formula(&mut wb, 1, r, 200, &format!("=SUM($A$1:GR{})", r + 1));
        }

        let mut deps = Deps::build(&wb);
        // Verify large shift>=6 buckets are sealed into centered dual-sorted indices.
        let mut centered_buckets = 0usize;
        let mut unsealed_large = 0usize;
        for (&(_, _, shift, _), bucket) in deps.by_col.iter() {
            if shift >= 6 && bucket.len() >= CENTERED_BUCKET_THRESHOLD {
                if bucket.centered.is_some() && bucket.unsorted.is_empty() {
                    centered_buckets += 1;
                } else {
                    unsealed_large += 1;
                }
            }
        }
        assert!(centered_buckets >= 10, "expected 1-bit shifts 6..=16 sealed, got {centered_buckets}");
        assert_eq!(unsealed_large, 0, "all large shift>=6 buckets must be sealed after build");

        // Exact dirty closure queries across far-past-end, tail, head, and mid-straddling seeds.
        assert!(deps.edit_closure(&[(0, 999_999, 0)]).is_empty());
        assert_eq!(
            deps.edit_closure(&[(0, n, 0)]),
            HashSet::from([(0, n, 1)])
        );
        assert_eq!(
            deps.edit_closure(&[(0, n - 1, 0)]),
            HashSet::from([(0, n - 1, 1), (0, n, 1)])
        );
        let tail_limited = deps.edit_closure_limited(&[(0, n - 1, 0)], 10).unwrap();
        assert_eq!(tail_limited, HashSet::from([(0, n - 1, 1), (0, n, 1)]));
        let tail_vec: HashSet<CellKey> = deps
            .edit_closure_vec_for_wb(&wb, &[(0, n - 1, 0)], None)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(tail_vec, tail_limited);

        let hit_a10 = deps.edit_closure(&[(0, 9, 0)]);
        assert_eq!(hit_a10.len(), (n - 9 + 1) as usize);
        assert!(!hit_a10.contains(&(0, 8, 1)));
        assert!(hit_a10.contains(&(0, 9, 1)));
        assert!(hit_a10.contains(&(0, n, 1)));

        // Multi-row query straddling midpoints must match exact union.
        let straddle = deps.edit_closure(&[(0, 100, 0), (0, n - 1, 0)]);
        assert_eq!(straddle.len(), (n - 100 + 1) as usize);
        assert!(!straddle.contains(&(0, 99, 1)));
        assert!(straddle.contains(&(0, 100, 1)));
        assert!(straddle.contains(&(0, n, 1)));

        // Wide centered index + O(1) column-bbox rejection.
        assert_eq!(
            deps.edit_closure(&[(1, wn, 150)]),
            HashSet::from([(1, wn, 200)])
        );
        assert_eq!(
            deps.edit_closure(&[(1, wn - 1, 0)]),
            HashSet::from([(1, wn - 1, 200), (1, wn, 200)])
        );
        assert!(deps.edit_closure(&[(1, 10, 250)]).is_empty());
        assert!(deps.edit_closure(&[(1, 500_000, 50)]).is_empty());

        // Sub-linear timing guard: 500 queries at A1000000 and A50000 must stay fast
        // (would scan 25M+ intervals under the old unsorted ROW_SHIFTS design).
        let t0 = std::time::Instant::now();
        for _ in 0..500 {
            assert!(deps.edit_closure(&[(0, 999_999, 0)]).is_empty());
            assert_eq!(deps.edit_closure(&[(0, n - 1, 0)]).len(), 2);
        }
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "500 centered-tree queries took {:?}",
            t0.elapsed()
        );

        // Incremental updates on top of sealed centered buckets remain exact.
        for r in (n + 1)..=(n + 200) {
            formula(&mut wb, 0, r, 1, &format!("=SUM($A$1:A{})", r + 1));
            deps.update_cell(&wb, (0, r, 1));
        }
        assert_eq!(
            deps.edit_closure(&[(0, n + 199, 0)]),
            HashSet::from([(0, n + 199, 1), (0, n + 200, 1)])
        );
        assert!(deps.edit_closure(&[(0, n + 201, 0)]).is_empty());
    }

    #[test]
    fn dynamic_watch_shared_rect_batch_remove_and_recalc_is_linear() {
        // Part 1: 8,000 dynamic formulas sharing one watched rect -> O(N) batch remove.
        let mut wb = Workbook::new_blank();
        let n = 8_000u32;
        number(&mut wb, 0, 0, 0, 10.0);
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("A1".into()),
                formula: None,
            },
        );
        let mut keys = Vec::with_capacity(n as usize);
        for r in 1..=n {
            formula(&mut wb, 0, r, 2, "=INDIRECT($B$1)");
            keys.push((0, r, 2));
        }
        let mut deps = Deps::build(&wb);
        {
            let mut wg = deps.dynamic_watches.write().unwrap();
            let target = CompactRect {
                sheet: 0,
                r1: 0,
                c1: 0,
                r2: 0,
                c2: 0,
            };
            for &k in &keys {
                wg.record(k, target);
            }
            assert!(matches!(wg.by_rect.get(&target), Some(RectWatchers::Large(_))));
        }
        assert_eq!(deps.edit_closure(&[(0, 0, 0)]).len(), n as usize);
        assert!(deps.edit_closure(&[(0, 5, 5)]).is_empty());

        for &(_, r, c) in &keys {
            wb.sheets[0].set(r, c, Cell::default());
        }
        let t_rem = std::time::Instant::now();
        deps.update_cells_batch(&wb, &keys);
        assert!(
            t_rem.elapsed() < std::time::Duration::from_secs(2),
            "batch removing {n} shared dynamic watches took {:?}",
            t_rem.elapsed()
        );
        {
            let rg = deps.dynamic_watches.read().unwrap();
            assert!(rg.by_rect.is_empty());
            assert!(rg.by_cell.is_empty());
        }
        assert!(deps.edit_closure(&[(0, 0, 0)]).is_empty());

        // Part 2: End-to-end dirty recalc of 2,000 shared INDIRECT formulas.
        let mut wb2 = Workbook::new_blank();
        let m = 2_000u32;
        number(&mut wb2, 0, 0, 0, 10.0);
        wb2.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("A1".into()),
                formula: None,
            },
        );
        for r in 1..=m {
            formula(&mut wb2, 0, r, 2, "=INDIRECT($B$1)");
        }
        formula::recalc_all_force(&mut wb2);
        let deps2 = Deps::build_after_recalc(&wb2);
        // Populate shared dynamic watches via dirty recalc.
        let t_recalc = std::time::Instant::now();
        assert_eq!(formula::recalc_dirty(&mut wb2, &deps2, &[(0, 0, 1)]), m as usize);
        number(&mut wb2, 0, 0, 0, 42.0);
        assert_eq!(formula::recalc_dirty(&mut wb2, &deps2, &[(0, 0, 0)]), m as usize);
        number(&mut wb2, 0, 0, 0, 99.0);
        assert_eq!(formula::recalc_dirty(&mut wb2, &deps2, &[(0, 0, 0)]), m as usize);
        assert!(
            t_recalc.elapsed() < std::time::Duration::from_secs(5),
            "repeated dirty recalc of {m} shared dynamic formulas took {:?}",
            t_recalc.elapsed()
        );
        assert_eq!(wb2.sheets[0].value(1, 2), Value::Number(99.0));
        assert_eq!(wb2.sheets[0].value(m, 2), Value::Number(99.0));
        // Unrelated edit must prune all m formulas in O(1) unique rect check.
        assert_eq!(formula::recalc_dirty(&mut wb2, &deps2, &[(0, 0, 10)]), 0);
    }

    #[test]
    fn plan_cached_open_stays_dirty_when_disjoint_from_dynamic_arrays_and_falls_back_when_connected() {
        // 1. Disjoint TODAY() (cross-day stale & ca="1") + unrelated FILTER dynamic array -> OpenRecalc::Dirty
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, 0, "=TODAY()");
        formula(&mut wb, 0, 1, 0, "=A1+1");
        for r in 0..5u32 {
            number(&mut wb, 0, r, 2, f64::from(r + 1));
        }
        formula(&mut wb, 0, 0, 3, "=FILTER(C1:C5,C1:C5>2)");
        formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].spill_shapes.get(&crate::CellRef::new(0, 3)), Some(&(3, 1)));
        assert!(!wb.sheets[0].spilled.is_empty());
        let Value::Number(today_serial) = wb.sheets[0].value(0, 0) else {
            panic!("expected TODAY() number");
        };

        // Explicit ca="1" dirty seed on A1 -> Dirty, not Full.
        let (_, plan_ca) = Deps::build_for_cached_open(&wb, vec![(0, 0, 0)]);
        assert_eq!(plan_ca, OpenRecalc::Dirty(vec![(0, 0, 0)]));

        // Cross-day stale TODAY() cache -> Dirty, not Full, and dirty recalc updates A1/A2 cleanly.
        wb.sheets[0].set_formula_cache(0, 0, Value::Number(today_serial - 1.0));
        wb.sheets[0].set_formula_cache(1, 0, Value::Number(today_serial));
        let (deps_stale, plan_stale) = Deps::build_for_cached_open(&wb, vec![]);
        assert_eq!(plan_stale, OpenRecalc::Dirty(vec![(0, 0, 0)]));
        let recalced = formula::recalc_dirty(&mut wb, &deps_stale, &[(0, 0, 0)]);
        assert_eq!(recalced, 2, "only TODAY() and A2 should recalculate, not FILTER");
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(today_serial));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(today_serial + 1.0));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(2, 3), Value::Number(5.0));

        // 2. NOW() + unrelated FILTER -> Dirty, not Full.
        let mut wb_now = Workbook::new_blank();
        formula(&mut wb_now, 0, 0, 0, "=NOW()");
        formula(&mut wb_now, 0, 1, 0, "=A1+1");
        for r in 0..5u32 {
            number(&mut wb_now, 0, r, 2, f64::from(r + 1));
        }
        formula(&mut wb_now, 0, 0, 3, "=FILTER(C1:C5,C1:C5>2)");
        formula::recalc_all_force(&mut wb_now);
        let (_, plan_now) = Deps::build_for_cached_open(&wb_now, vec![]);
        assert_eq!(plan_now, OpenRecalc::Dirty(vec![(0, 0, 0)]));

        // 3. TODAY() feeding into FILTER -> must safely return OpenRecalc::Full.
        let mut wb_fed_filter = Workbook::new_blank();
        formula(&mut wb_fed_filter, 0, 0, 0, "=TODAY()");
        for r in 0..5u32 {
            number(&mut wb_fed_filter, 0, r, 2, today_serial - 2.0 + f64::from(r));
        }
        formula(&mut wb_fed_filter, 0, 0, 3, "=FILTER(C1:C5,C1:C5>=A1)");
        formula::recalc_all_force(&mut wb_fed_filter);
        wb_fed_filter.sheets[0].set_formula_cache(0, 0, Value::Number(today_serial - 1.0));
        let (_, plan_fed_filter) = Deps::build_for_cached_open(&wb_fed_filter, vec![]);
        assert_eq!(plan_fed_filter, OpenRecalc::Full);

        // 4. TODAY() feeding into dynamic OFFSET -> must safely return OpenRecalc::Full.
        let mut wb_fed_offset = Workbook::new_blank();
        formula(&mut wb_fed_offset, 0, 0, 0, "=TODAY()");
        number(&mut wb_fed_offset, 0, 0, 1, 0.0);
        formula(&mut wb_fed_offset, 0, 0, 2, "=OFFSET(A1,0,B1)");
        formula::recalc_all_force(&mut wb_fed_offset);
        wb_fed_offset.sheets[0].set_formula_cache(0, 0, Value::Number(today_serial - 1.0));
        let (_, plan_fed_offset) = Deps::build_for_cached_open(&wb_fed_offset, vec![]);
        assert_eq!(plan_fed_offset, OpenRecalc::Full);

        // 5. TODAY() reaching a cell inside a blocked #SPILL! quadrant -> OpenRecalc::Full.
        let mut wb_blocked = Workbook::new_blank();
        formula(&mut wb_blocked, 0, 0, 0, "=TODAY()");
        formula(&mut wb_blocked, 0, 1, 3, "=A1+1");
        formula(&mut wb_blocked, 0, 0, 3, "=SEQUENCE(3)");
        formula::recalc_all_force(&mut wb_blocked);
        assert_eq!(wb_blocked.sheets[0].spill_shapes.get(&crate::CellRef::new(0, 3)), Some(&(0, 0)));
        wb_blocked.sheets[0].set_formula_cache(0, 0, Value::Number(today_serial - 1.0));
        let (_, plan_blocked) = Deps::build_for_cached_open(&wb_blocked, vec![]);
        assert_eq!(plan_blocked, OpenRecalc::Full);

        // 6. Hidden INDIRECT("A1") reading stale TODAY() (no static edge): executing the returned
        //    plan must still recalculate E1 accurately to today's serial.
        let mut wb_ind = Workbook::new_blank();
        formula(&mut wb_ind, 0, 0, 0, "=TODAY()");
        formula(&mut wb_ind, 0, 0, 4, r#"=INDIRECT("A1")"#);
        formula::recalc_all_force(&mut wb_ind);
        wb_ind.sheets[0].set_formula_cache(0, 0, Value::Number(today_serial - 1.0));
        wb_ind.sheets[0].set_formula_cache(0, 4, Value::Number(today_serial - 1.0));
        let (deps_ind, plan_ind) = Deps::build_for_cached_open(&wb_ind, vec![]);
        match plan_ind {
            OpenRecalc::Dirty(seeds) => {
                formula::recalc_dirty(&mut wb_ind, &deps_ind, &seeds);
            }
            OpenRecalc::Full => {
                formula::recalc_all_force(&mut wb_ind);
            }
            OpenRecalc::Reuse => panic!("stale TODAY() must not reuse"),
        }
        assert_eq!(wb_ind.sheets[0].value(0, 0), Value::Number(today_serial));
        assert_eq!(wb_ind.sheets[0].value(0, 4), Value::Number(today_serial));
    }

    #[test]
    fn refmap_overlay_compaction_structural_sheets_csr_and_area_slot_recycling() {
        // 1. Automatic RefMap overlay compaction on large batch edits + CoW snapshot preservation.
        let mut wb = Workbook::new_blank();
        for r in 0..6_000u32 {
            formula(&mut wb, 0, r, 1, &format!("=A{}+1", r + 1));
        }
        let mut deps = Deps::build(&wb);
        assert_eq!(deps.refs.overlay_len(), 0);
        let snap = deps.clone();

        let batch_keys: Vec<CellKey> = (0..5_000u32).map(|r| (0, r, 1)).collect();
        for &(_, r, c) in &batch_keys {
            formula(&mut wb, 0, r, c, &format!("=C{}+2", r + 1));
        }
        deps.update_cells_batch(&wb, &batch_keys);
        assert_eq!(
            deps.refs.overlay_len(),
            0,
            "large batch update must compact RefMap.overlay back into flat CSR"
        );
        assert_eq!(deps.refs.len(), 6_000);
        // Verify CoW snapshot retained pre-compaction dependencies untouched.
        assert_eq!(snap.edit_closure(&[(0, 10, 0)]), HashSet::from([(0, 10, 1)]));
        assert!(snap.edit_closure(&[(0, 10, 2)]).is_empty());
        // Verify compacted graph matches a fresh build.
        let fresh = Deps::build(&wb);
        for seed in [(0, 10, 0), (0, 10, 2), (0, 5_500, 0), (0, 5_500, 2)] {
            assert_eq!(deps.edit_closure(&[seed]), fresh.edit_closure(&[seed]));
        }

        // 2. recalc_structural_sheets emits compact flat CSR (empty overlay & formula_ids).
        let mut wb_s = Workbook::new_blank();
        wb_s.sheets.push(Sheet::new("Untouched"));
        for r in 0..100u32 {
            number(&mut wb_s, 0, r, 0, f64::from(r + 1));
            formula(&mut wb_s, 0, r, 1, &format!("=A{}*2", r + 1));
            number(&mut wb_s, 1, r, 0, f64::from(r + 1));
            formula(&mut wb_s, 1, r, 1, &format!("=SUM($A$1:A{})", r + 1));
        }
        formula::recalc_all_force(&mut wb_s);
        let deps_s = Deps::build_after_recalc(&wb_s);
        let ins = crate::structural::Structural::InsertRows { at: 5, n: 1 };
        crate::structural::apply_structural_wb(&mut wb_s, 0, &ins);
        let after_s = deps_s
            .recalc_structural_sheets(&mut wb_s, 0, &false.into())
            .expect("recalc_structural_sheets must succeed");
        assert_eq!(
            after_s.refs.overlay_len(),
            0,
            "recalc_structural_sheets must produce flat CSR with empty overlay"
        );
        assert!(
            after_s.formula_ids.is_empty(),
            "recalc_structural_sheets must not leave formula_ids populated"
        );
        assert!(after_s.slots.extra.is_empty());
        let rebuilt_s = Deps::build(&wb_s);
        for seed in [(0, 6, 0), (0, 50, 0), (1, 99, 0), (1, 10, 0)] {
            assert_eq!(after_s.edit_closure(&[seed]), rebuilt_s.edit_closure(&[seed]));
        }

        // 3. Repeated delete/re-add cycles recycle self.areas slots without unbounded growth.
        let mut wb_a = Workbook::new_blank();
        let total = 10_000u32;
        for r in 0..total {
            formula(&mut wb_a, 0, r, 10, &format!("=SUM(A{}:B{})", r + 1, r + 2));
        }
        let mut deps_a = Deps::build(&wb_a);
        assert_eq!(deps_a.areas.len(), total as usize);

        // Delete 6,000 non-trailing rows (0..6_000, leaving 6_000..10_000 live) so interior
        // slots become free and trigger compaction.
        let del_keys: Vec<CellKey> = (0..6_000u32).map(|r| (0, r, 10)).collect();
        for (cycle, col_pair) in [("C", "D"), ("E", "F")].into_iter().enumerate() {
            for &(_, r, c) in &del_keys {
                wb_a.sheets[0].set(r, c, Cell::default());
            }
            deps_a.update_cells_batch(&wb_a, &del_keys);
            assert_eq!(
                deps_a.free_areas.len(),
                6_000,
                "cycle {cycle}: freed interior area slots should enter free_areas"
            );
            assert_eq!(deps_a.areas.len(), total as usize);
            assert_eq!(deps_a.refs.overlay_len(), 0);
            assert!(deps_a.formula_ids.is_empty());

            // Re-add 6,000 brand-new distinct area rects -> must recycle all 6,000 slots!
            for &(_, r, c) in &del_keys {
                formula(
                    &mut wb_a,
                    0,
                    r,
                    c,
                    &format!("=SUM({}{}:{}{})", col_pair.0, r + 1, col_pair.1, r + 2),
                );
            }
            deps_a.update_cells_batch(&wb_a, &del_keys);
            assert_eq!(
                deps_a.free_areas.len(),
                0,
                "cycle {cycle}: all recycled area slots should be reused"
            );
            assert_eq!(
                deps_a.areas.len(),
                total as usize,
                "cycle {cycle}: self.areas must not grow unboundedly across delete/re-add cycles"
            );
            let fresh_a = Deps::build(&wb_a);
            for seed in [(0, 100, 0), (0, 100, 2), (0, 100, 4), (0, 8_000, 0)] {
                assert_eq!(
                    deps_a.edit_closure(&[seed]),
                    fresh_a.edit_closure(&[seed]),
                    "cycle {cycle}: closure mismatch at {seed:?}"
                );
            }
        }

        // Deleting every remaining formula trims trailing dead slots down to 0.
        let all_keys: Vec<CellKey> = (0..total).map(|r| (0, r, 10)).collect();
        for &(_, r, c) in &all_keys {
            wb_a.sheets[0].set(r, c, Cell::default());
        }
        deps_a.update_cells_batch(&wb_a, &all_keys);
        assert_eq!(deps_a.areas.len(), 0);
        assert!(deps_a.free_areas.is_empty());
        assert!(deps_a.refs.is_empty());
        assert_eq!(deps_a.refs.overlay_len(), 0);
    }

    #[test]
    fn pf_track2_dynamic_watch_spatial_index_avoids_quadratic_scan_and_preserves_post_f9_watches() {
        use std::sync::atomic::Ordering;

        // Part A: Spatial index scaling — 2,000 distinct dynamic watches (point, narrow, wide)
        // plus a 300-step static chain on col Z. Without spatial indexing, 300 BFS waves * 2,000
        // watches = 600,000 rect checks; with spatial buckets, checks stay O(hits).
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 25, Cell { value: Value::Number(1.0), formula: None });
        for r in 1..300u32 {
            formula(&mut wb, 0, r, 25, &format!("=Z{}+1", r));
        }
        // 1,900 point watches on cols A..J, 80 narrow range watches on col K..M, 20 wide watches on rows 500..520
        for i in 0..1_900u32 {
            let col = i % 10;
            let row = i / 10;
            let col_ch = (b'A' + col as u8) as char;
            formula(&mut wb, 0, i, 20, &format!("=INDIRECT(\"{col_ch}{}\")", row + 1));
        }
        for i in 0..80u32 {
            formula(
                &mut wb,
                0,
                i,
                21,
                &format!("=SUM(INDIRECT(\"K{}:M{}\"))", i + 1, i + 4),
            );
        }
        for i in 0..20u32 {
            formula(
                &mut wb,
                0,
                i,
                22,
                &format!("=SUM(INDIRECT(\"A{}:AZ{}\"))", 500 + i, 500 + i),
            );
        }
        // One dynamic cell watching a cell on the static chain (`Z150`) to verify watch trigger works.
        formula(&mut wb, 0, 0, 23, "=INDIRECT(\"Z150\")+10");

        formula::recalc_all_force(&mut wb);
        let deps = Deps::build_after_recalc(&wb);

        let before = DYN_WATCH_RECT_CHECKS.load(Ordering::Relaxed);
        let closure = deps.edit_closure(&[(0, 0, 25)]);
        let checks = DYN_WATCH_RECT_CHECKS.load(Ordering::Relaxed).saturating_sub(before);
        assert!(closure.contains(&(0, 299, 25)), "static chain end must be in closure");
        assert!(closure.contains(&(0, 0, 23)), "INDIRECT(\"Z150\") must fire via spatial watch");
        assert!(
            !closure.contains(&(0, 0, 20)),
            "unrelated INDIRECT watch must not be pulled into closure"
        );
        assert!(
            checks < 10_000,
            "spatial DynamicWatchIndex must avoid O(W*U) scan: checks={checks} (expected << 600_000)"
        );

        // Narrow & wide watches still fire accurately when their watched regions change.
        assert!(deps.edit_closure(&[(0, 10, 11)]).contains(&(0, 10, 21)));
        assert!(deps.edit_closure(&[(0, 504, 30)]).contains(&(0, 5, 22)));

        // Part B: Post-F9 / full-recalc watch preservation — unrelated edit must NOT pull 400
        // INDIRECT cells into recalc, while editing their watched target DOES recalc all 400!
        let mut wb2 = Workbook::new_blank();
        wb2.sheet_mut(0).set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        wb2.sheet_mut(0).set(99, 25, Cell { value: Value::Number(1.0), formula: None });
        for r in 0..400u32 {
            formula(&mut wb2, 0, r, 1, "=INDIRECT(\"A1\")+5");
        }
        formula::recalc_all_force(&mut wb2);
        let deps2 = Deps::build_after_recalc(&wb2);
        assert_eq!(wb2.sheet(0).value(0, 1), Value::Number(12.0));

        // Unrelated edit at Z100 -> 0 formulas recalculated!
        wb2.sheet_mut(0).set(99, 25, Cell { value: Value::Number(2.0), formula: None });
        let n_unrelated = formula::recalc_dirty(&mut wb2, &deps2, &[(0, 99, 25)]);
        assert_eq!(
            n_unrelated, 0,
            "post-F9 unrelated edit must not pull dynamic INDIRECT cells into recalc"
        );

        // Editing watched cell A1 -> all 400 INDIRECT cells recalculate!
        wb2.sheet_mut(0).set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        let n_watched = formula::recalc_dirty(&mut wb2, &deps2, &[(0, 0, 0)]);
        assert_eq!(n_watched, 400);
        assert_eq!(wb2.sheet(0).value(0, 1), Value::Number(25.0));
        assert_eq!(wb2.sheet(0).value(399, 1), Value::Number(25.0));
    }
}

#[cfg(test)]
mod m5p2d_indices;
