use super::fxhash::{FxBuildHasher, FxHashMap};
use super::{ErrKind, FValue, RangeKey, deps::CellKey};
use crate::store::{CellVersion, CellView, ColSlab, NumberSlab, PAGE_ROWS, row_range_mask};
use crate::{Cell, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LookupKey {
    Empty,
    Bool(bool),
    Number(u64),
    Text(Arc<str>),
    Error(u8),
}

#[inline]
pub(crate) fn canonical_number_bits(n: f64) -> u64 {
    if n == 0.0 { 0 } else { n.to_bits() }
}

impl LookupKey {
    #[inline]
    pub(crate) fn from_fvalue(v: &FValue) -> Self {
        match v {
            FValue::Empty => Self::Empty,
            FValue::Number(n) => Self::Number(canonical_number_bits(*n)),
            FValue::Bool(b) => Self::Bool(*b),
            FValue::Text(s) => Self::Text(lowercase_arc(s)),
            FValue::Error(e) => Self::Error(*e as u8),
            FValue::Array(a) => Self::from_fvalue(&a.get(0, 0)),
            FValue::Lambda(_) => Self::Text("#func!".into()),
        }
    }

    #[inline]
    pub(crate) fn from_value(v: &Value) -> Self {
        match v {
            Value::Empty => Self::Empty,
            Value::Number(n) => Self::Number(canonical_number_bits(*n)),
            Value::Bool(b) => Self::Bool(*b),
            Value::Text(s) => Self::Text(lowercase_arc(s)),
            Value::Error(e) => Self::Error(*e as u8),
        }
    }

    /// Legacy exact lookup key (`VLOOKUP` / `HLOOKUP` / `MATCH`):
    /// coerces `FValue::Empty` lookup values to `0.0` (`Number(0)`) so blank lookup keys match `0`
    /// and never match blank (`LookupKey::Empty`) table entries (LR-2).
    #[cfg(test)]
    #[inline]
    pub(crate) fn from_fvalue_legacy(v: &FValue) -> Self {
        match v {
            FValue::Empty => Self::Number(0),
            FValue::Array(a) => Self::from_fvalue_legacy(&a.get(0, 0)),
            other => Self::from_fvalue(other),
        }
    }
}

#[inline]
pub(crate) fn lowercase_str_to_arc(s: &str) -> Arc<str> {
    if !s.bytes().any(|b| b.is_ascii_uppercase() || b >= 0x80) {
        return Arc::from(s);
    }
    if s.is_ascii() {
        let mut owned = s.to_owned();
        owned.make_ascii_lowercase();
        Arc::from(owned)
    } else {
        Arc::from(s.to_lowercase())
    }
}

pub(crate) fn lowercase_arc(s: &Arc<str>) -> Arc<str> {
    if s.is_ascii() {
        if !s.bytes().any(|b| b.is_ascii_uppercase()) {
            return s.clone();
        }
        return s.to_ascii_lowercase().into();
    }
    if !s.contains('Σ') && !s.chars().any(char::is_uppercase) {
        return s.clone();
    }
    s.to_lowercase().into()
}

#[inline]
pub(crate) fn lowercase_str(s: &str) -> Arc<str> {
    if s.is_ascii() {
        if !s.bytes().any(|b| b.is_ascii_uppercase()) {
            return s.into();
        }
        return s.to_ascii_lowercase().into();
    }
    s.to_lowercase().into()
}

#[derive(Clone, Debug)]
pub(crate) enum Positions {
    One(u32),
    Many(Vec<u32>),
}

impl Positions {
    #[inline]
    pub(crate) fn first(&self) -> usize {
        match self {
            Self::One(i) => *i as usize,
            Self::Many(v) => v[0] as usize,
        }
    }

    #[inline]
    pub(crate) fn last(&self) -> usize {
        match self {
            Self::One(i) => *i as usize,
            Self::Many(v) => *v.last().unwrap() as usize,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn first_in_range(&self, min_pos: u32, max_pos: u32) -> Option<usize> {
        match self {
            Self::One(i) => (*i >= min_pos && *i <= max_pos).then_some(*i as usize),
            Self::Many(v) => {
                let idx = v.partition_point(|&p| p < min_pos);
                v.get(idx)
                    .copied()
                    .filter(|&p| p <= max_pos)
                    .map(|p| p as usize)
            }
        }
    }

    #[inline]
    pub(crate) fn last_in_range(&self, min_pos: u32, max_pos: u32) -> Option<usize> {
        match self {
            Self::One(i) => (*i >= min_pos && *i <= max_pos).then_some(*i as usize),
            Self::Many(v) => {
                let idx = v.partition_point(|&p| p <= max_pos);
                idx.checked_sub(1)
                    .map(|j| v[j])
                    .filter(|&p| p >= min_pos)
                    .map(|p| p as usize)
            }
        }
    }

    #[inline]
    pub(crate) fn as_slice_or_one<'a>(&'a self, one: &'a mut [u32; 1]) -> &'a [u32] {
        match self {
            Self::One(i) => {
                one[0] = *i;
                one.as_slice()
            }
            Self::Many(v) => v.as_slice(),
        }
    }

    fn push_sorted(&mut self, pos: u32) {
        match self {
            Self::One(existing) => {
                if *existing == pos {
                    return;
                }
                let (a, b) = if *existing < pos {
                    (*existing, pos)
                } else {
                    (pos, *existing)
                };
                *self = Self::Many(vec![a, b]);
            }
            Self::Many(list) => {
                if list.last().is_some_and(|&last| last < pos) {
                    list.push(pos);
                } else if let Err(idx) = list.binary_search(&pos) {
                    list.insert(idx, pos);
                }
            }
        }
    }

    fn remove_pos(&mut self, pos: u32) -> bool {
        match self {
            Self::One(existing) => *existing == pos,
            Self::Many(list) => {
                if let Ok(idx) = list.binary_search(&pos) {
                    list.remove(idx);
                }
                if list.len() == 1 {
                    *self = Self::One(list[0]);
                    false
                } else {
                    list.is_empty()
                }
            }
        }
    }

    fn extra_heap_bytes(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(v) => v.capacity() * std::mem::size_of::<u32>(),
        }
    }
}

#[inline]
pub(crate) fn with_lowercased_str<R>(s: &str, f: impl FnOnce(&str) -> R) -> R {
    let bytes = s.as_bytes();
    if bytes.len() <= 256 {
        let mut buf = [0u8; 256];
        let mut has_upper = false;
        let mut is_ascii = true;
        for (d, &b) in buf.iter_mut().zip(bytes) {
            if b >= 0x80 {
                is_ascii = false;
                break;
            }
            if b.is_ascii_uppercase() {
                has_upper = true;
                *d = b + 32;
            } else {
                *d = b;
            }
        }
        if is_ascii {
            if !has_upper {
                return f(s);
            }
            // Safety: ASCII case folding preserves UTF-8 validity identically.
            let lower = unsafe { std::str::from_utf8_unchecked(&buf[..bytes.len()]) };
            return f(lower);
        }
    } else if s.is_ascii() {
        if !bytes.iter().any(|b| b.is_ascii_uppercase()) {
            return f(s);
        }
        let owned = s.to_ascii_lowercase();
        return f(&owned);
    }
    if !s.contains('Σ') && !s.chars().any(char::is_uppercase) {
        return f(s);
    }
    let owned = s.to_lowercase();
    f(&owned)
}

#[inline]
fn is_pure_cjk_ideograph(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2A6DF}'
    )
}

#[inline]
fn is_modern_special_char(c: char) -> bool {
    !c.is_ascii() && !is_pure_cjk_ideograph(c)
}

/// Classify a lowercased text entry for XLOOKUP/XMATCH width/linguistic equivalence:
/// returns `(has_modern_special, is_ascii_foldable_wide)`.
/// - Pure ASCII: `(false, false)`
/// - Pure CJK + ASCII (e.g. `"订单号"`, `"北京市A01"`): `(false, false)`
/// - CJK + fullwidth punctuation (e.g. `"金额（元）"`): `(true, false)` — cannot match pure-ASCII query!
/// - Non-ASCII without CJK (e.g. `"ＡＢＣ"`, `"ß"`, `"ﬁ"`): `(true, true)` — may match pure-ASCII query!
#[inline]
fn classify_text_for_modern(s: &str) -> (bool, bool) {
    if s.is_ascii() {
        return (false, false);
    }
    let mut has_special = false;
    let mut has_cjk = false;
    for c in s.chars() {
        if c.is_ascii() {
            continue;
        }
        if is_pure_cjk_ideograph(c) {
            has_cjk = true;
        } else {
            has_special = true;
        }
    }
    (has_special, has_special && !has_cjk)
}

/// If `s` contains only ASCII and fullwidth-ASCII (`！..～`, `　`), fold to lowercase ASCII
/// without any OS `LCMapStringEx` call. Returns `None` if `s` has any other non-ASCII char.
fn try_fold_fullwidth_to_ascii(s: &str) -> Option<String> {
    if s.is_ascii() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
            '　' => out.push(' '),
            '！'..='～' => {
                let ascii = (c as u32 - 0xFEE0) as u8 as char;
                out.push(ascii.to_ascii_lowercase());
            }
            _ => return None,
        }
    }
    Some(out)
}

#[inline]
fn bigram_bloom_mask(bytes: &[u8]) -> u64 {
    let mut mask = 0u64;
    for w in bytes.windows(2) {
        let pair = u32::from(u16::from_le_bytes([w[0], w[1]]));
        let bit = pair.wrapping_mul(0x9E37_79B9) >> 26;
        mask |= 1u64 << bit;
    }
    mask
}

#[derive(Clone, Debug, Default)]
struct WildcardTextIndex {
    entries: Vec<(Arc<str>, u32, u32)>,
    /// 64-bit adjacent byte-pair Bloom filter aligned 1:1 with `entries` (0 false negatives):
    /// rejects >99.9% of non-matching unique keys in 1 CPU cycle on `*needle*` and `*suffix`.
    masks: Vec<u64>,
}

impl WildcardTextIndex {
    fn from_sorted(entries: Vec<(Arc<str>, u32, u32)>) -> Self {
        let masks = entries
            .iter()
            .map(|(k, _, _)| bigram_bloom_mask(k.as_bytes()))
            .collect();
        Self { entries, masks }
    }

    #[inline]
    fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(Arc<str>, u32, u32)>()
            + self.masks.capacity() * std::mem::size_of::<u64>()
    }
}

#[derive(Clone, Debug, Default)]
struct LookupBase {
    numbers: FxHashMap<u64, Positions>,
    texts: FxHashMap<Arc<str>, Positions>,
    bools: [Option<Positions>; 2],
    empty: Option<Positions>,
    errors: FxHashMap<u8, Positions>,
    has_fractional_num: bool,
    has_modern_special: bool,
    has_ascii_foldable_wide: bool,
    modern_text: OnceLock<Arc<FxHashMap<Vec<u8>, (usize, usize)>>>,
    sorted_texts: OnceLock<Arc<WildcardTextIndex>>,
}

impl LookupBase {
    fn with_capacity(cap: usize) -> Self {
        Self {
            numbers: FxHashMap::default(),
            texts: FxHashMap::with_capacity_and_hasher(cap.min(1024), FxBuildHasher),
            ..Self::default()
        }
    }

    pub(crate) fn with_typed_capacity(num_cap: usize, text_cap: usize) -> Self {
        Self {
            numbers: if num_cap > 0 {
                FxHashMap::with_capacity_and_hasher(num_cap, FxBuildHasher)
            } else {
                FxHashMap::default()
            },
            texts: if text_cap > 0 {
                FxHashMap::with_capacity_and_hasher(text_cap, FxBuildHasher)
            } else {
                FxHashMap::default()
            },
            ..Self::default()
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.numbers.len()
            + self.texts.len()
            + usize::from(self.bools[0].is_some())
            + usize::from(self.bools[1].is_some())
            + usize::from(self.empty.is_some())
            + self.errors.len()
    }

    #[inline]
    fn insert_next(&mut self, key: LookupKey, pos: u32) {
        match key {
            LookupKey::Empty => match &mut self.empty {
                Some(p) => p.push_sorted(pos),
                None => self.empty = Some(Positions::One(pos)),
            },
            LookupKey::Bool(b) => match &mut self.bools[usize::from(b)] {
                Some(p) => p.push_sorted(pos),
                None => self.bools[usize::from(b)] = Some(Positions::One(pos)),
            },
            LookupKey::Number(bits) => {
                if !self.has_fractional_num && f64::from_bits(bits).fract() != 0.0 {
                    self.has_fractional_num = true;
                }
                match self.numbers.get_mut(&bits) {
                    Some(p) => p.push_sorted(pos),
                    None => {
                        self.numbers.insert(bits, Positions::One(pos));
                    }
                }
            }
            LookupKey::Text(text) => {
                let (spec, wide_ascii) = classify_text_for_modern(&text);
                if spec {
                    self.has_modern_special = true;
                }
                if wide_ascii {
                    self.has_ascii_foldable_wide = true;
                }
                self.modern_text.take();
                self.sorted_texts.take();
                match self.texts.get_mut(&text) {
                    Some(p) => p.push_sorted(pos),
                    None => {
                        self.texts.insert(text, Positions::One(pos));
                    }
                }
            }
            LookupKey::Error(e) => match self.errors.get_mut(&e) {
                Some(p) => p.push_sorted(pos),
                None => {
                    self.errors.insert(e, Positions::One(pos));
                }
            },
        }
    }

    fn remove_pos(&mut self, key: &LookupKey, pos: u32) {
        match key {
            LookupKey::Empty => {
                if self.empty.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    self.empty = None;
                }
            }
            LookupKey::Bool(b) => {
                let slot = &mut self.bools[usize::from(*b)];
                if slot.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    *slot = None;
                }
            }
            LookupKey::Number(bits) => {
                if self.numbers.get_mut(bits).is_some_and(|p| p.remove_pos(pos)) {
                    self.numbers.remove(bits);
                }
            }
            LookupKey::Text(text) => {
                self.modern_text.take();
                self.sorted_texts.take();
                if self.texts.get_mut(text).is_some_and(|p| p.remove_pos(pos)) {
                    self.texts.remove(text);
                }
            }
            LookupKey::Error(e) => {
                if self.errors.get_mut(e).is_some_and(|p| p.remove_pos(pos)) {
                    self.errors.remove(e);
                }
            }
        }
    }

    fn build_modern_text(&self) -> Arc<FxHashMap<Vec<u8>, (usize, usize)>> {
        self.modern_text
            .get_or_init(|| {
                // A query containing a ligature can collate as pure ASCII
                // even when no row contains a fullwidth character.
                let mut map = FxHashMap::default();
                for (value, rows) in &self.texts {
                    let bounds = map
                        .entry(crate::collate::formula_text_key(value, true))
                        .or_insert((rows.first(), rows.last()));
                    bounds.0 = bounds.0.min(rows.first());
                    bounds.1 = bounds.1.max(rows.last());
                }
                Arc::new(map)
            })
            .clone()
    }

    fn build_sorted_texts(&self) -> Arc<WildcardTextIndex> {
        self.sorted_texts
            .get_or_init(|| {
                let mut entries: Vec<(Arc<str>, u32, u32)> = self
                    .texts
                    .iter()
                    .map(|(k, p)| (k.clone(), p.first() as u32, p.last() as u32))
                    .collect();
                entries.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
                Arc::new(WildcardTextIndex::from_sorted(entries))
            })
            .clone()
    }

    fn heap_bytes(&self) -> usize {
        let modern_bytes = self.modern_text.get().map_or(0, |m| {
            m.capacity() * (std::mem::size_of::<(Vec<u8>, (usize, usize))>() + 2)
                + m.keys().map(Vec::capacity).sum::<usize>()
        });
        let sorted_bytes = self
            .sorted_texts
            .get()
            .map_or(0, |v| v.heap_bytes());
        let num_bytes = self.numbers.capacity()
            * (std::mem::size_of::<(u64, Positions)>() + 2)
            + self
                .numbers
                .values()
                .map(Positions::extra_heap_bytes)
                .sum::<usize>();
        let text_bytes = self.texts.capacity()
            * (std::mem::size_of::<(Arc<str>, Positions)>() + 2)
            + self
                .texts
                .iter()
                .map(|(k, v)| k.len() + v.extra_heap_bytes())
                .sum::<usize>();
        let err_bytes = self.errors.capacity()
            * (std::mem::size_of::<(u8, Positions)>() + 2)
            + self
                .errors
                .values()
                .map(Positions::extra_heap_bytes)
                .sum::<usize>();
        modern_bytes + sorted_bytes + num_bytes + text_bytes + err_bytes
    }
}

#[derive(Clone, Debug, Default)]
struct LookupOverlay {
    numbers: FxHashMap<u64, Option<Positions>>,
    texts: FxHashMap<Arc<str>, Option<Positions>>,
    bools: [Option<Option<Positions>>; 2],
    empty: Option<Option<Positions>>,
    errors: FxHashMap<u8, Option<Positions>>,
    has_fractional_num: bool,
    has_modern_special: bool,
    has_ascii_foldable_wide: bool,
}

impl LookupOverlay {
    #[inline]
    fn is_empty(&self) -> bool {
        self.numbers.is_empty()
            && self.texts.is_empty()
            && self.bools[0].is_none()
            && self.bools[1].is_none()
            && self.empty.is_none()
            && self.errors.is_empty()
    }

    #[inline]
    fn len(&self) -> usize {
        self.numbers.len()
            + self.texts.len()
            + usize::from(self.bools[0].is_some())
            + usize::from(self.bools[1].is_some())
            + usize::from(self.empty.is_some())
            + self.errors.len()
    }

    fn heap_bytes(&self) -> usize {
        self.numbers.capacity() * (std::mem::size_of::<(u64, Option<Positions>)>() + 2)
            + self.texts.capacity() * (std::mem::size_of::<(Arc<str>, Option<Positions>)>() + 2)
            + self
                .texts
                .iter()
                .map(|(k, v)| k.len() + v.as_ref().map_or(0, Positions::extra_heap_bytes))
                .sum::<usize>()
            + self.errors.capacity() * (std::mem::size_of::<(u8, Option<Positions>)>() + 2)
    }
}

/// Persistent O(1) lookup index with CoW base + delta overlay:
/// - Cold builds populate `LookupBase` directly (zero overlay overhead).
/// - Single-cell / small-page edits fork `Arc<LookupBase>` in O(1) and mutate only the changed
///   keys in `LookupOverlay`, eliminating O(N) full HashMap clones!
/// - ASCII & lowercase text queries probe `texts: FxHashMap<Arc<str>, Positions>` via `&str`
///   (`Borrow<str>`) with zero heap allocation and zero `Arc` refcount traffic.
#[derive(Clone, Debug, Default)]
pub(crate) struct LookupMap {
    base: Arc<LookupBase>,
    overlay: LookupOverlay,
    overlay_modern_text: OnceLock<Arc<FxHashMap<Vec<u8>, (usize, usize)>>>,
    overlay_sorted_texts: OnceLock<Arc<WildcardTextIndex>>,
}

impl LookupMap {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self {
            base: Arc::new(LookupBase::with_capacity(cap)),
            overlay: LookupOverlay::default(),
            overlay_modern_text: OnceLock::new(),
            overlay_sorted_texts: OnceLock::new(),
        }
    }

    pub(crate) fn with_typed_capacity(num_cap: usize, text_cap: usize) -> Self {
        Self {
            base: Arc::new(LookupBase::with_typed_capacity(num_cap, text_cap)),
            overlay: LookupOverlay::default(),
            overlay_modern_text: OnceLock::new(),
            overlay_sorted_texts: OnceLock::new(),
        }
    }

    /// Fork an immutable `LookupMap` for incremental page patching without cloning `base`.
    /// Compacts `base + overlay` once `overlay` exceeds a small fraction of `base`.
    fn fork_for_patch(&self) -> Self {
        let base_len = self.base.len();
        let compact_cap = (base_len / 8).clamp(256, 4096);
        if !self.overlay.is_empty() && self.overlay.len() >= compact_cap {
            return self.compact();
        }
        Self {
            base: self.base.clone(),
            overlay: self.overlay.clone(),
            overlay_modern_text: OnceLock::new(),
            overlay_sorted_texts: OnceLock::new(),
        }
    }

    fn compact(&self) -> Self {
        let mut base = (*self.base).clone();
        base.modern_text.take();
        base.sorted_texts.take();
        for (&bits, val) in &self.overlay.numbers {
            match val {
                Some(p) => {
                    base.numbers.insert(bits, p.clone());
                }
                None => {
                    base.numbers.remove(&bits);
                }
            }
        }
        for (text, val) in &self.overlay.texts {
            match val {
                Some(p) => {
                    base.texts.insert(text.clone(), p.clone());
                }
                None => {
                    base.texts.remove(text);
                }
            }
        }
        for i in 0..2 {
            if let Some(ref ov) = self.overlay.bools[i] {
                base.bools[i] = ov.clone();
            }
        }
        if let Some(ref ov) = self.overlay.empty {
            base.empty = ov.clone();
        }
        for (&e, val) in &self.overlay.errors {
            match val {
                Some(p) => {
                    base.errors.insert(e, p.clone());
                }
                None => {
                    base.errors.remove(&e);
                }
            }
        }
        base.has_fractional_num = base
            .numbers
            .keys()
            .any(|&bits| f64::from_bits(bits).fract() != 0.0);
        base.has_modern_special = false;
        base.has_ascii_foldable_wide = false;
        for text in base.texts.keys() {
            let (spec, wide_ascii) = classify_text_for_modern(text);
            base.has_modern_special |= spec;
            base.has_ascii_foldable_wide |= wide_ascii;
        }
        Self {
            base: Arc::new(base),
            overlay: LookupOverlay::default(),
            overlay_modern_text: OnceLock::new(),
            overlay_sorted_texts: OnceLock::new(),
        }
    }

    #[inline]
    pub(crate) fn has_fractional_num(&self) -> bool {
        self.base.has_fractional_num || self.overlay.has_fractional_num
    }

    #[inline]
    fn has_modern_special(&self) -> bool {
        self.base.has_modern_special || self.overlay.has_modern_special
    }

    #[inline]
    fn has_ascii_foldable_wide(&self) -> bool {
        self.base.has_ascii_foldable_wide || self.overlay.has_ascii_foldable_wide
    }

    #[inline]
    fn get_number_positions(&self, bits: u64) -> Option<&Positions> {
        if !self.overlay.numbers.is_empty()
            && let Some(ov) = self.overlay.numbers.get(&bits)
        {
            return ov.as_ref();
        }
        self.base.numbers.get(&bits)
    }

    #[inline]
    fn get_text_positions(&self, lower_s: &str) -> Option<&Positions> {
        if !self.overlay.texts.is_empty()
            && let Some(ov) = self.overlay.texts.get(lower_s)
        {
            return ov.as_ref();
        }
        self.base.texts.get(lower_s)
    }

    #[inline]
    fn get_bool_positions(&self, b: bool) -> Option<&Positions> {
        let idx = usize::from(b);
        if let Some(ref ov) = self.overlay.bools[idx] {
            return ov.as_ref();
        }
        self.base.bools[idx].as_ref()
    }

    #[inline]
    pub(crate) fn get_empty_bounds(&self) -> Option<(usize, usize)> {
        self.get_empty_positions().map(|p| (p.first(), p.last()))
    }

    #[inline]
    fn get_empty_positions(&self) -> Option<&Positions> {
        if let Some(ref ov) = self.overlay.empty {
            return ov.as_ref();
        }
        self.base.empty.as_ref()
    }

    #[inline]
    fn get_error_positions(&self, e: u8) -> Option<&Positions> {
        if !self.overlay.errors.is_empty()
            && let Some(ov) = self.overlay.errors.get(&e)
        {
            return ov.as_ref();
        }
        self.base.errors.get(&e)
    }

    #[inline]
    fn get_positions_key(&self, key: &LookupKey) -> Option<&Positions> {
        match key {
            LookupKey::Empty => self.get_empty_positions(),
            LookupKey::Bool(b) => self.get_bool_positions(*b),
            LookupKey::Number(bits) => self.get_number_positions(*bits),
            LookupKey::Text(s) => self.get_text_positions(s.as_ref()),
            LookupKey::Error(e) => self.get_error_positions(*e),
        }
    }

    fn modern_text_positions_str(&self, lower_text: &str) -> Option<(usize, usize)> {
        let wide_ascii = self.has_ascii_foldable_wide();
        // Fast skip 1: pure-ASCII query when table has no ASCII-foldable wide entries
        // (even if the table has Chinese headers like `"金额（元）"`!).
        if lower_text.is_ascii() && !wide_ascii {
            return None;
        }
        let table_has_special = self.has_modern_special();
        // Fast skip 2: query contains only ASCII/fullwidth-ASCII (e.g. `"ＳＫＵ-００１"`) and table
        // has no ASCII-foldable wide entries -> fold fullwidth directly into `texts` without LCMapStringEx!
        if !wide_ascii
            && let Some(folded) = try_fold_fullwidth_to_ascii(lower_text)
        {
            return self
                .get_text_positions(&folded)
                .map(|p| (p.first(), p.last()));
        }
        // Fast skip 3: neither table nor query contains any width/linguistic special characters
        // (pure Chinese hanzi + ASCII) -> exact `texts` lookup is already complete!
        if !table_has_special && !lower_text.chars().any(is_modern_special_char) {
            return None;
        }

        let need_overlay = !self.overlay.texts.is_empty();
        let normalized = if !need_overlay {
            self.base.build_modern_text()
        } else {
            self.overlay_modern_text
                .get_or_init(|| {
                    let mut map: FxHashMap<Vec<u8>, (usize, usize)> = FxHashMap::default();
                    for (value, rows) in &self.base.texts {
                        if self.overlay.texts.contains_key(value) {
                            continue;
                        }
                        let bounds = map
                            .entry(crate::collate::formula_text_key(value, true))
                            .or_insert((rows.first(), rows.last()));
                        bounds.0 = bounds.0.min(rows.first());
                        bounds.1 = bounds.1.max(rows.last());
                    }
                    for (value, opt_rows) in &self.overlay.texts {
                        let Some(rows) = opt_rows else {
                            continue;
                        };
                        let bounds = map
                            .entry(crate::collate::formula_text_key(value, true))
                            .or_insert((rows.first(), rows.last()));
                        bounds.0 = bounds.0.min(rows.first());
                        bounds.1 = bounds.1.max(rows.last());
                    }
                    Arc::new(map)
                })
                .clone()
        };
        normalized
            .get(&crate::collate::formula_text_key(lower_text, true))
            .copied()
    }

    #[inline]
    pub(crate) fn get_first(&self, key: &LookupKey) -> Option<usize> {
        if let LookupKey::Text(text) = key
            && let Some((first, _)) = self.modern_text_positions_str(text)
        {
            return Some(first);
        }
        self.get_positions_key(key).map(Positions::first)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get_last(&self, key: &LookupKey) -> Option<usize> {
        if let LookupKey::Text(text) = key
            && let Some((_, last)) = self.modern_text_positions_str(text)
        {
            return Some(last);
        }
        self.get_positions_key(key).map(Positions::last)
    }

    /// Zero-allocation modern exact lookup (`XLOOKUP`/`XMATCH`) directly from `FValue`.
    #[inline]
    pub(crate) fn get_first_fvalue(&self, v: &FValue) -> Option<usize> {
        self.get_modern_fvalue(v, false)
    }

    /// Zero-allocation reverse modern exact lookup (`XLOOKUP`/`XMATCH`) directly from `FValue`.
    #[inline]
    pub(crate) fn get_last_fvalue(&self, v: &FValue) -> Option<usize> {
        self.get_modern_fvalue(v, true)
    }

    #[inline]
    fn get_modern_fvalue(&self, v: &FValue, last: bool) -> Option<usize> {
        let pick = |p: &Positions| if last { p.last() } else { p.first() };
        match v {
            FValue::Empty => self.get_empty_positions().map(pick),
            FValue::Number(n) => self
                .get_number_positions(canonical_number_bits(*n))
                .map(pick),
            FValue::Bool(b) => self.get_bool_positions(*b).map(pick),
            FValue::Error(e) => self.get_error_positions(*e as u8).map(pick),
            FValue::Text(s) => with_lowercased_str(s.as_ref(), |low| {
                if let Some((f, l)) = self.modern_text_positions_str(low) {
                    return Some(if last { l } else { f });
                }
                self.get_text_positions(low).map(pick)
            }),
            FValue::Array(a) => self.get_modern_fvalue(&a.get(0, 0), last),
            FValue::Lambda(_) => self.get_text_positions("#func!").map(pick),
        }
    }

    /// Zero-allocation legacy exact lookup (`VLOOKUP` / `HLOOKUP` / `MATCH`): coerces
    /// `FValue::Empty` key to `0.0` and never matches blank (`LookupKey::Empty`) table cells (LR-2).
    #[inline]
    pub(crate) fn get_first_legacy(&self, v: &FValue) -> Option<usize> {
        self.get_legacy_fvalue(v, false)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get_last_legacy(&self, v: &FValue) -> Option<usize> {
        self.get_legacy_fvalue(v, true)
    }

    #[inline]
    fn get_legacy_fvalue(&self, v: &FValue, last: bool) -> Option<usize> {
        let pick = |p: &Positions| if last { p.last() } else { p.first() };
        match v {
            FValue::Empty => self.get_number_positions(0).map(pick),
            FValue::Number(n) => self
                .get_number_positions(canonical_number_bits(*n))
                .map(pick),
            FValue::Bool(b) => self.get_bool_positions(*b).map(pick),
            FValue::Error(e) => self.get_error_positions(*e as u8).map(pick),
            FValue::Text(s) => with_lowercased_str(s.as_ref(), |low| {
                self.get_text_positions(low).map(pick)
            }),
            FValue::Array(a) => self.get_legacy_fvalue(&a.get(0, 0), last),
            FValue::Lambda(_) => self.get_text_positions("#func!").map(pick),
        }
    }

    /// Direct legacy text lookup from an already-unescaped `&str` (zero allocation for ASCII).
    #[inline]
    pub(crate) fn get_first_text_str(&self, s: &str) -> Option<usize> {
        with_lowercased_str(s, |low| self.get_text_positions(low).map(Positions::first))
    }

    #[inline]
    pub(crate) fn get_last_text_str(&self, s: &str) -> Option<usize> {
        with_lowercased_str(s, |low| self.get_text_positions(low).map(Positions::last))
    }

    /// Subrange legacy exact lookup (`VLOOKUP` / `MATCH(..., 0)`) on `[min_pos..=max_pos]`
    /// inside a larger cached column index (0-based offsets relative to the column index start).
    /// Returns the absolute offset in `[min_pos..=max_pos]` (caller subtracts `min_pos`).
    #[inline]
    pub(crate) fn get_legacy_in_range(
        &self,
        v: &FValue,
        min_pos: u32,
        max_pos: u32,
        last: bool,
    ) -> Option<usize> {
        let pick = |p: &Positions| {
            if last {
                p.last_in_range(min_pos, max_pos)
            } else {
                p.first_in_range(min_pos, max_pos)
            }
        };
        match v {
            FValue::Empty => self.get_number_positions(0).and_then(pick),
            FValue::Number(n) => self
                .get_number_positions(canonical_number_bits(*n))
                .and_then(pick),
            FValue::Bool(b) => self.get_bool_positions(*b).and_then(pick),
            FValue::Error(e) => self.get_error_positions(*e as u8).and_then(pick),
            FValue::Text(s) => with_lowercased_str(s.as_ref(), |low| {
                self.get_text_positions(low).and_then(pick)
            }),
            FValue::Array(a) => self.get_legacy_in_range(&a.get(0, 0), min_pos, max_pos, last),
            FValue::Lambda(_) => self.get_text_positions("#func!").and_then(pick),
        }
    }

    /// Subrange modern exact lookup (`XLOOKUP` / `XMATCH`) on `[min_pos..=max_pos]`.
    /// Returns `Some(hit)` when answered exactly in O(log k), or `None` when the caller
    /// must fall back (e.g., `FValue::Empty` or width/linguistic collation on special chars).
    #[inline]
    pub(crate) fn get_modern_in_range(
        &self,
        v: &FValue,
        min_pos: u32,
        max_pos: u32,
        last: bool,
    ) -> Option<Option<usize>> {
        let pick = |p: &Positions| {
            if last {
                p.last_in_range(min_pos, max_pos)
            } else {
                p.first_in_range(min_pos, max_pos)
            }
        };
        match v {
            FValue::Empty => None, // `empty` only stores global (first, last), not per-row positions
            FValue::Number(n) => Some(
                self.get_number_positions(canonical_number_bits(*n))
                    .and_then(pick),
            ),
            FValue::Bool(b) => Some(self.get_bool_positions(*b).and_then(pick)),
            FValue::Error(e) => Some(self.get_error_positions(*e as u8).and_then(pick)),
            FValue::Text(s) => with_lowercased_str(s.as_ref(), |low| {
                let wide_ascii = self.has_ascii_foldable_wide();
                if low.is_ascii() && !wide_ascii {
                    return Some(self.get_text_positions(low).and_then(pick));
                }
                if !wide_ascii
                    && let Some(folded) = try_fold_fullwidth_to_ascii(low)
                {
                    return Some(self.get_text_positions(&folded).and_then(pick));
                }
                if !self.has_modern_special() && !low.chars().any(is_modern_special_char) {
                    return Some(self.get_text_positions(low).and_then(pick));
                }
                None
            }),
            FValue::Array(a) => self.get_modern_in_range(&a.get(0, 0), min_pos, max_pos, last),
            FValue::Lambda(_) => Some(self.get_text_positions("#func!").and_then(pick)),
        }
    }

    /// Collect all `Positions` matching `cell == v` under Excel `BinOp::Eq` (`FValue::compare == Equal`)
    /// semantics, for multi-criteria boolean-multiplication lookup (`(Col1=k1)*(Col2=k2)`).
    /// Sets `*matches_empty = true` when blank cells also satisfy `= v` (e.g., `0`, `""`, `FALSE`, `Empty`).
    /// Returns `false` if width-sensitive linguistic collation fallback is required.
    pub(crate) fn collect_eq_positions<'a>(
        &'a self,
        v: &FValue,
        out: &mut Vec<&'a Positions>,
        matches_empty: &mut bool,
    ) -> bool {
        use std::cmp::Ordering;
        match v {
            FValue::Error(_) => true,
            FValue::Empty => {
                *matches_empty = true;
                if let Some(p) = self.get_number_positions(0) {
                    out.push(p);
                }
                if let Some(p) = self.get_text_positions("") {
                    out.push(p);
                }
                if let Some(p) = self.get_bool_positions(false) {
                    out.push(p);
                }
                true
            }
            FValue::Bool(b) => {
                if !*b {
                    *matches_empty = true;
                }
                if let Some(p) = self.get_bool_positions(*b) {
                    out.push(p);
                }
                true
            }
            FValue::Number(n) => {
                if !n.is_finite() {
                    return false;
                }
                if *n == 0.0 {
                    *matches_empty = true;
                    if let Some(p) = self.get_number_positions(0) {
                        out.push(p);
                    }
                    return true;
                }
                let exact_bits = n.to_bits();
                if let Some(p) = self.get_number_positions(exact_bits) {
                    out.push(p);
                }
                // `FValue::compare` equates non-integer floats within `2 * f64::EPSILON * scale`
                // (at most ±4 IEEE-754 ULPs). Probe neighbor ULPs only if any fractional float exists.
                if n.fract() != 0.0 || self.has_fractional_num() {
                    let mut up = *n;
                    for _ in 0..4 {
                        up = up.next_up();
                        if !up.is_finite() {
                            break;
                        }
                        if matches!(FValue::Number(up).compare(v), Ok(Ordering::Equal))
                            && let Some(p) = self.get_number_positions(canonical_number_bits(up))
                        {
                            out.push(p);
                        }
                    }
                    let mut dn = *n;
                    for _ in 0..4 {
                        dn = dn.next_down();
                        if !dn.is_finite() {
                            break;
                        }
                        if matches!(FValue::Number(dn).compare(v), Ok(Ordering::Equal))
                            && let Some(p) = self.get_number_positions(canonical_number_bits(dn))
                        {
                            out.push(p);
                        }
                    }
                }
                true
            }
            FValue::Text(s) => {
                if s.is_empty() {
                    *matches_empty = true;
                    if let Some(p) = self.get_text_positions("") {
                        out.push(p);
                    }
                    return true;
                }
                if s.unpaired_units().is_some() {
                    return false;
                }
                let raw = s.as_ref();
                let safe = if raw.is_ascii() {
                    !self.has_ascii_foldable_wide()
                } else {
                    !self.has_modern_special() && !raw.chars().any(is_modern_special_char)
                };
                if !safe {
                    return false;
                }
                with_lowercased_str(raw, |low| {
                    if let Some(p) = self.get_text_positions(low) {
                        out.push(p);
                    }
                });
                true
            }
            FValue::Array(a) => self.collect_eq_positions(&a.get(0, 0), out, matches_empty),
            FValue::Lambda(_) => false,
        }
    }

    fn sorted_texts(&self) -> Arc<WildcardTextIndex> {
        if self.overlay.texts.is_empty() {
            return self.base.build_sorted_texts();
        }
        self.overlay_sorted_texts
            .get_or_init(|| {
                let mut entries: Vec<(Arc<str>, u32, u32)> =
                    Vec::with_capacity(self.base.texts.len() + self.overlay.texts.len());
                for (k, p) in &self.base.texts {
                    if self.overlay.texts.contains_key(k) {
                        continue;
                    }
                    entries.push((k.clone(), p.first() as u32, p.last() as u32));
                }
                for (k, opt_p) in &self.overlay.texts {
                    if let Some(p) = opt_p {
                        entries.push((k.clone(), p.first() as u32, p.last() as u32));
                    }
                }
                entries.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
                Arc::new(WildcardTextIndex::from_sorted(entries))
            })
            .clone()
    }

    /// Indexed wildcard search over deduplicated text keys:
    /// - Prefix patterns (`prefix*`, `prefix*rest`, `prefix?rest`): O(log U) binary search on `sorted_texts`!
    /// - Suffix (`*suffix`) & contains (`*needle*`): flat cache-friendly scan with `ends_with` / `contains` + row-bound pruning!
    /// - General patterns & Greek sigma edge cases: flat scan with `wildcard_match_ci`.
    pub(crate) fn find_wildcard(&self, pat: &str, reverse: bool) -> Option<usize> {
        // Parse wildcard shape when case-folding is 1:1 (no contextual Greek `Σ` or multi-char lowercase).
        let can_fast_lower =
            pat.is_ascii() || (!pat.contains('Σ') && !pat.chars().any(|c| c.to_lowercase().count() > 1));

        enum WildShape<'a> {
            All,
            Prefix(String),
            PrefixThenWild(String, &'a str),
            Suffix(String),
            Contains(String),
            General,
        }

        let shape = if !can_fast_lower {
            WildShape::General
        } else {
            // Split leading literal prefix (before first unescaped `*` or `?`)
            let mut prefix = String::new();
            let mut split_at: Option<usize> = None;
            let mut chars = pat.char_indices().peekable();
            while let Some((bi, c)) = chars.next() {
                match c {
                    '*' | '?' => {
                        split_at = Some(bi);
                        break;
                    }
                    '~' => {
                        if let Some((_, lit)) = chars.next() {
                            for lc in lit.to_lowercase() {
                                prefix.push(lc);
                            }
                        }
                    }
                    other => {
                        for lc in other.to_lowercase() {
                            prefix.push(lc);
                        }
                    }
                }
            }
            if let Some(wild_pos) = split_at {
                let rest = &pat[wild_pos..];
                if !prefix.is_empty() {
                    if rest.bytes().all(|b| b == b'*') {
                        WildShape::Prefix(prefix)
                    } else {
                        WildShape::PrefixThenWild(prefix, rest)
                    }
                } else if rest.starts_with('*') {
                    // Strip leading `*`s
                    let after_stars = rest.trim_start_matches('*');
                    if after_stars.is_empty() {
                        WildShape::All
                    } else {
                        // Check if remainder is `<literal>` (Suffix) or `<literal>*...*` (Contains)
                        let mut lit = String::new();
                        let mut tail_pos: Option<usize> = None;
                        let mut valid_lit = true;
                        let mut rc = after_stars.char_indices().peekable();
                        while let Some((bi, c)) = rc.next() {
                            match c {
                                '?' => {
                                    valid_lit = false;
                                    break;
                                }
                                '*' => {
                                    tail_pos = Some(bi);
                                    break;
                                }
                                '~' => {
                                    if let Some((_, esc)) = rc.next() {
                                        for lc in esc.to_lowercase() {
                                            lit.push(lc);
                                        }
                                    }
                                }
                                other => {
                                    for lc in other.to_lowercase() {
                                        lit.push(lc);
                                    }
                                }
                            }
                        }
                        if valid_lit && !lit.is_empty() {
                            match tail_pos {
                                None => WildShape::Suffix(lit),
                                Some(tp) if after_stars[tp..].bytes().all(|b| b == b'*') => {
                                    WildShape::Contains(lit)
                                }
                                _ => WildShape::General,
                            }
                        } else {
                            WildShape::General
                        }
                    }
                } else {
                    WildShape::General
                }
            } else {
                // Pure literal (already handled by unescape_wildcard_if_literal in callers, fallback safe)
                return self.get_text_positions(&prefix).map(|p| {
                    if reverse {
                        p.last()
                    } else {
                        p.first()
                    }
                });
            }
        };

        let mut best: Option<usize> = None;
        let consider = |best: &mut Option<usize>, cand: usize| {
            let better = match *best {
                None => true,
                Some(cur) => if reverse { cand > cur } else { cand < cur },
            };
            if better {
                *best = Some(cand);
            }
        };
        let could_improve = |best: Option<usize>, cand: usize| match best {
            None => true,
            Some(cur) => if reverse { cand > cur } else { cand < cur },
        };

        let widx = self.sorted_texts();
        let sorted = widx.entries.as_slice();
        match shape {
            WildShape::All => {
                for &(_, first, last) in sorted.iter() {
                    consider(&mut best, if reverse { last } else { first } as usize);
                }
            }
            WildShape::Prefix(prefix) => {
                let start = sorted.partition_point(|(k, _, _)| k.as_ref() < prefix.as_str());
                for (k, first, last) in &sorted[start..] {
                    if !k.starts_with(prefix.as_str()) {
                        break;
                    }
                    consider(&mut best, if reverse { *last } else { *first } as usize);
                }
            }
            WildShape::PrefixThenWild(prefix, rest) => {
                let start = sorted.partition_point(|(k, _, _)| k.as_ref() < prefix.as_str());
                let plen = prefix.len();
                for (k, first, last) in &sorted[start..] {
                    if !k.starts_with(prefix.as_str()) {
                        break;
                    }
                    let cand = if reverse { *last } else { *first } as usize;
                    if could_improve(best, cand)
                        && super::functions::wildcard_match_ci(rest, &k[plen..])
                    {
                        best = Some(cand);
                    }
                }
            }
            WildShape::Suffix(suffix) => {
                let s = suffix.as_str();
                let smask = bigram_bloom_mask(s.as_bytes());
                if smask != 0 {
                    for (idx, &m) in widx.masks.iter().enumerate() {
                        if (m & smask) != smask {
                            continue;
                        }
                        let (ref k, first, last) = sorted[idx];
                        let cand = if reverse { last } else { first } as usize;
                        if could_improve(best, cand) && k.ends_with(s) {
                            best = Some(cand);
                        }
                    }
                } else {
                    for (k, first, last) in sorted.iter() {
                        let cand = if reverse { *last } else { *first } as usize;
                        if could_improve(best, cand) && k.ends_with(s) {
                            best = Some(cand);
                        }
                    }
                }
            }
            WildShape::Contains(needle) => {
                let n = needle.as_str();
                let nmask = bigram_bloom_mask(n.as_bytes());
                if nmask != 0 {
                    for (idx, &m) in widx.masks.iter().enumerate() {
                        if (m & nmask) != nmask {
                            continue;
                        }
                        let (ref k, first, last) = sorted[idx];
                        let cand = if reverse { last } else { first } as usize;
                        if could_improve(best, cand) && k.contains(n) {
                            best = Some(cand);
                        }
                    }
                } else {
                    for (k, first, last) in sorted.iter() {
                        let cand = if reverse { *last } else { *first } as usize;
                        if could_improve(best, cand) && k.contains(n) {
                            best = Some(cand);
                        }
                    }
                }
            }
            WildShape::General => {
                let pat_norm = super::functions::prepare_wildcard_pat(pat);
                for (k, first, last) in sorted.iter() {
                    let cand = if reverse { *last } else { *first } as usize;
                    if could_improve(best, cand) && super::functions::wildcard_match_ci(&pat_norm, k) {
                        best = Some(cand);
                    }
                }
            }
        }
        best
    }

    #[inline]
    pub(crate) fn insert_next(&mut self, key: LookupKey, pos: u32) {
        if self.overlay.is_empty()
            && let Some(base) = Arc::get_mut(&mut self.base)
        {
            base.insert_next(key, pos);
            return;
        }
        self.overlay_modern_text.take();
        self.overlay_sorted_texts.take();
        match key {
            LookupKey::Empty => {
                let mut cur = self
                    .overlay
                    .empty
                    .as_ref()
                    .map_or_else(|| self.base.empty.clone(), Clone::clone);
                match &mut cur {
                    Some(p) => p.push_sorted(pos),
                    None => cur = Some(Positions::One(pos)),
                }
                self.overlay.empty = Some(cur);
            }
            LookupKey::Bool(b) => {
                let idx = usize::from(b);
                let mut cur = self.overlay.bools[idx]
                    .as_ref()
                    .map_or_else(|| self.base.bools[idx].clone(), Clone::clone);
                match &mut cur {
                    Some(p) => p.push_sorted(pos),
                    None => cur = Some(Positions::One(pos)),
                }
                self.overlay.bools[idx] = Some(cur);
            }
            LookupKey::Number(bits) => {
                if !self.overlay.has_fractional_num && f64::from_bits(bits).fract() != 0.0 {
                    self.overlay.has_fractional_num = true;
                }
                let entry = self
                    .overlay
                    .numbers
                    .entry(bits)
                    .or_insert_with(|| self.base.numbers.get(&bits).cloned());
                match entry {
                    Some(p) => p.push_sorted(pos),
                    None => *entry = Some(Positions::One(pos)),
                }
            }
            LookupKey::Text(text) => {
                let (spec, wide_ascii) = classify_text_for_modern(&text);
                self.overlay.has_modern_special |= spec;
                self.overlay.has_ascii_foldable_wide |= wide_ascii;
                let entry = self
                    .overlay
                    .texts
                    .entry(text.clone())
                    .or_insert_with(|| self.base.texts.get(&text).cloned());
                match entry {
                    Some(p) => p.push_sorted(pos),
                    None => *entry = Some(Positions::One(pos)),
                }
            }
            LookupKey::Error(e) => {
                let entry = self
                    .overlay
                    .errors
                    .entry(e)
                    .or_insert_with(|| self.base.errors.get(&e).cloned());
                match entry {
                    Some(p) => p.push_sorted(pos),
                    None => *entry = Some(Positions::One(pos)),
                }
            }
        }
    }

    fn remove_pos(&mut self, key: &LookupKey, pos: u32) {
        if self.overlay.is_empty()
            && let Some(base) = Arc::get_mut(&mut self.base)
        {
            base.remove_pos(key, pos);
            return;
        }
        self.overlay_modern_text.take();
        self.overlay_sorted_texts.take();
        match key {
            LookupKey::Empty => {
                let mut cur = self
                    .overlay
                    .empty
                    .as_ref()
                    .map_or_else(|| self.base.empty.clone(), Clone::clone);
                if cur.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    cur = None;
                }
                self.overlay.empty = Some(cur);
            }
            LookupKey::Bool(b) => {
                let idx = usize::from(*b);
                let mut cur = self.overlay.bools[idx]
                    .as_ref()
                    .map_or_else(|| self.base.bools[idx].clone(), Clone::clone);
                if cur.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    cur = None;
                }
                self.overlay.bools[idx] = Some(cur);
            }
            LookupKey::Number(bits) => {
                let entry = self
                    .overlay
                    .numbers
                    .entry(*bits)
                    .or_insert_with(|| self.base.numbers.get(bits).cloned());
                if entry.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    *entry = None;
                }
            }
            LookupKey::Text(text) => {
                let entry = self
                    .overlay
                    .texts
                    .entry(text.clone())
                    .or_insert_with(|| self.base.texts.get(text).cloned());
                if entry.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    *entry = None;
                }
            }
            LookupKey::Error(e) => {
                let entry = self
                    .overlay
                    .errors
                    .entry(*e)
                    .or_insert_with(|| self.base.errors.get(e).cloned());
                if entry.as_mut().is_some_and(|p| p.remove_pos(pos)) {
                    *entry = None;
                }
            }
        }
    }

    fn set_empty_bounds(&mut self, bounds: Option<(u32, u32)>) {
        let pos = bounds.map(|(first, last)| {
            if first == last {
                Positions::One(first)
            } else {
                Positions::Many(vec![first, last])
            }
        });
        if self.overlay.is_empty()
            && let Some(base) = Arc::get_mut(&mut self.base)
        {
            base.empty = pos;
            return;
        }
        self.overlay.empty = Some(pos);
    }

    fn heap_bytes(&self) -> usize {
        let ov_modern = self.overlay_modern_text.get().map_or(0, |m| {
            m.capacity() * (std::mem::size_of::<(Vec<u8>, (usize, usize))>() + 2)
                + m.keys().map(Vec::capacity).sum::<usize>()
        });
        let ov_sorted = self
            .overlay_sorted_texts
            .get()
            .map_or(0, |v| v.heap_bytes());
        self.base.heap_bytes() + self.overlay.heap_bytes() + ov_modern + ov_sorted
    }
}

/// Group lowercased spellings by the same collation used by streamed comparisons.
/// Most lists can be shared with the source dictionary; only equivalent spellings merge.
#[derive(Clone, Debug, Default)]
pub(crate) struct CollatedRows<R>(FxHashMap<Vec<u8>, Arc<Vec<R>>>);

impl<R: Copy + Ord> CollatedRows<R> {
    pub(crate) fn new<S: AsRef<str>>(entries: impl IntoIterator<Item = (S, Arc<Vec<R>>)>) -> Self {
        use std::collections::hash_map::Entry;
        let mut map = FxHashMap::default();
        for (text, rows) in entries {
            match map.entry(crate::collate::formula_text_key(text.as_ref(), false)) {
                Entry::Vacant(v) => { v.insert(rows); }
                Entry::Occupied(mut o) => {
                    let list = Arc::make_mut(o.get_mut());
                    list.extend_from_slice(&rows);
                    list.sort_unstable();
                }
            }
        }
        Self(map)
    }

    pub(crate) fn get(&self, s: &str) -> Option<&Vec<R>> {
        self.0.get(&crate::collate::formula_text_key(s, false)).map(Arc::as_ref)
    }
}

pub(super) type Index = Arc<LookupMap>;
pub(crate) type TextDict = FxHashMap<Arc<str>, Arc<Vec<u32>>>;

/// Typed non-numeric cell key for conditional criteria indexing (`CA-2`):
/// separates truly blank (`Empty`), empty/non-empty strings (`Text`), booleans (`Bool`),
/// and errors (`Error`) so `"="`, `"<>"`, `""`, `TRUE`/`"TRUE"`, and `#N/A`/`"#N/A"`
/// never collide in O(1) criteria indexes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CondKey {
    Empty,
    Text(Arc<str>),
    Bool(bool),
    Error(ErrKind),
}

pub(crate) type TypedTextDict = FxHashMap<CondKey, Arc<Vec<u32>>>;

#[inline]
fn cond_key_extra_bytes(k: &CondKey) -> usize {
    match k {
        CondKey::Text(s) => s.len(),
        _ => 0,
    }
}
type Key = (RangeKey, bool);

#[derive(Clone, Debug)]
struct PageKeyRecord {
    slab: Option<Arc<ColSlab>>,
    rows_in_page: u16,
    nonempty_count: u16,
    first_blank: u16, // local offset in `0..rows_in_page`, or `u16::MAX` if no blank
    last_blank: u16,  // local offset in `0..rows_in_page`, or `u16::MAX` if no blank
    has_formula: bool,
    has_invalid_formula_cache: bool,
    /// Only populated for transient overlay pages where `slab` is `None`.
    overlay_keys: Option<Arc<Vec<(LookupKey, u32)>>>,
}

#[inline]
fn expected_page_rows(page_idx: u32, r1: u32, r2: u32) -> u16 {
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
    end.saturating_sub(start) as u16
}

#[derive(Clone, Copy)]
pub(crate) struct LookupEvalScope<'a> {
    pub scope: Option<&'a HashSet<CellKey>>,
    pub fast_scope: Option<&'a super::FastScope>,
    pub overlay: Option<&'a dyn Fn(u32) -> Option<Value>>,
    /// When true (e.g. full parallel DAG recalculation with `parallel_values`), any formula cell
    /// encountered in a `ColSlab::Mixed` page reads its finalized value from `overlay` instead of
    /// the pre-recalc sheet cache, producing a pass-local transient overlay column/lookup index.
    pub overlay_all_formulas: bool,
    /// When true (e.g. `Calc::new_cached` for CF/DV), already-computed formula caches on the sheet
    /// are trusted as immutable inputs and can reuse/populate `SharedLookup`.
    pub trust_formula_caches: bool,
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
    pub deadline: Option<std::time::Instant>,
}

pub(crate) enum VerticalBuildResult {
    Ready(Index, usize),
    /// Contended on `build_mu` under an interactive deadline, or cancelled/timed out.
    /// Interactive callers should abort cleanly instead of falling back to an unindexed full scan.
    Aborted,
    /// Structurally ineligible for persistent vertical caching; caller may use fallback.
    Ineligible,
}

pub(crate) enum CondBuildResult {
    Ready(Arc<SharedCondColumn>, usize),
    /// Contended on `build_mu` under an interactive deadline, or cancelled/timed out.
    /// Interactive callers should abort cleanly instead of falling back to an unindexed full scan.
    Aborted,
    /// An overlay formula cell is not yet evaluated; do not negative-cache.
    Unready,
    /// Structurally ineligible for this pass (e.g. `<256` rows, invalid coords, or formula column
    /// with no scope/overlay); safe to negative-cache for the current pass.
    Ineligible,
}

impl<'a> LookupEvalScope<'a> {
    pub const UNSCOPED: Self = Self {
        scope: None,
        fast_scope: None,
        overlay: None,
        overlay_all_formulas: false,
        trust_formula_caches: false,
        cancel: None,
        deadline: None,
    };

    #[inline]
    fn is_scoped(&self) -> bool {
        self.scope.is_some() || self.fast_scope.is_some() || self.trust_formula_caches
    }

    #[inline]
    fn has_dirty_scope(&self) -> bool {
        self.scope.is_some() || self.fast_scope.is_some()
    }

    #[inline]
    fn cell_in_scope(&self, key: CellKey) -> bool {
        if let Some(fs) = self.fast_scope {
            fs.contains(key)
        } else if let Some(s) = self.scope {
            s.contains(&key)
        } else {
            false
        }
    }

    #[inline]
    fn col_range_has_dirty(&self, si: usize, r1: u32, r2: u32, col: u32) -> bool {
        if let Some(fs) = self.fast_scope {
            return !fs.dirty_rows_in_col(si, col, r1, r2).is_empty();
        }
        if let Some(s) = self.scope {
            if (r2 - r1) as usize <= s.len() / 2 {
                for r in r1..=r2 {
                    if s.contains(&(si, r, col)) {
                        return true;
                    }
                }
                return false;
            }
            return s
                .iter()
                .any(|&(s_si, sr, sc)| s_si == si && sc == col && sr >= r1 && sr <= r2);
        }
        false
    }

    #[inline]
    fn page_has_dirty(&self, si: usize, page_idx: u32, r1: u32, r2: u32, col: u32) -> bool {
        let base = page_idx * PAGE_ROWS;
        let lo = r1.max(base);
        let hi = r2.min(base + PAGE_ROWS - 1);
        if let Some(fs) = self.fast_scope {
            return !fs.dirty_rows_in_col(si, col, lo, hi).is_empty();
        }
        if let Some(s) = self.scope {
            for r in lo..=hi {
                if s.contains(&(si, r, col)) {
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancel
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            || self.deadline.is_some_and(|d| std::time::Instant::now() >= d)
    }
}

#[derive(Clone, Debug)]
enum Keys {
    Column {
        r1: u32,
        r2: u32,
        col: u32,
        has_formula: bool,
        pages: Arc<Vec<PageKeyRecord>>,
    },
    PlainColumn(Arc<Vec<crate::cf::PageSlice>>),
    Row(Arc<Vec<Cell>>),
}

// Extending a sparse slab outside the key range can introduce allocated blank
// slots within it. Those slots do not change a lookup.
fn occupied_keys(
    pages: &[crate::cf::PageSlice],
) -> impl Iterator<Item = ((u32, usize), CellView<'_>)> {
    pages.iter().flat_map(|p| {
        let end = p.end.min(p.cells.len());
        let start = p.start.min(end);
        (start..end).filter_map(move |row| {
            p.cells
                .get_view(row as u32)
                .map(|v| ((p.page, row), v))
        })
    })
}

fn same_occupied_keys(a: &[crate::cf::PageSlice], b: &[crate::cf::PageSlice]) -> bool {
    let mut ia = occupied_keys(a);
    let mut ib = occupied_keys(b);
    loop {
        match (ia.next(), ib.next()) {
            (Some((ka, va)), Some((kb, vb))) => {
                if ka != kb || va.formula() != vb.formula() || va.value() != vb.value() {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[inline]
fn invalid_formula_cache_val(val: &Value) -> bool {
    val.is_empty()
        || matches!(val, Value::Error(ErrKind::Calc))
        || matches!(val, Value::Text(s) if s.as_ref() == "#CALC!")
}

#[allow(dead_code)]
fn invalid_formula_cache(cell: &Cell) -> bool {
    cell.formula.is_some() && invalid_formula_cache_val(&cell.value)
}

fn build_page_key_record(
    page_idx: u32,
    r1: u32,
    r2: u32,
    slab: Option<&Arc<ColSlab>>,
) -> PageKeyRecord {
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
    let rows_in_page = end.saturating_sub(start) as u16;
    let Some(cells) = slab else {
        return PageKeyRecord {
            slab: None,
            rows_in_page,
            nonempty_count: 0,
            first_blank: if rows_in_page > 0 { 0 } else { u16::MAX },
            last_blank: if rows_in_page > 0 { rows_in_page - 1 } else { u16::MAX },
            has_formula: false,
            has_invalid_formula_cache: false,
            overlay_keys: None,
        };
    };
    let slice_end = end.min(cells.len());
    if start >= slice_end {
        return PageKeyRecord {
            slab: Some(cells.clone()),
            rows_in_page,
            nonempty_count: 0,
            first_blank: if rows_in_page > 0 { 0 } else { u16::MAX },
            last_blank: if rows_in_page > 0 { rows_in_page - 1 } else { u16::MAX },
            has_formula: false,
            has_invalid_formula_cache: false,
            overlay_keys: None,
        };
    }
    let mut has_formula = false;
    let mut has_invalid = false;
    let mut nonempty_count = 0u16;
    let mut first_blank = u16::MAX;
    let mut last_blank = u16::MAX;
    let mut mark_blank = |local: u16| {
        if first_blank == u16::MAX {
            first_blank = local;
        }
        last_blank = local;
    };
    match cells.as_ref() {
        ColSlab::Numbers(ns) => {
            if NumberSlab::all_present_in(&ns.present, start, slice_end - start) {
                nonempty_count = (slice_end - start) as u16;
            } else {
                for ro in start..slice_end {
                    let local = (ro - start) as u16;
                    if (ns.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                        nonempty_count += 1;
                    } else {
                        mark_blank(local);
                    }
                }
            }
        }
        ColSlab::Values(vs) => {
            if NumberSlab::all_present_in(&vs.present, start, slice_end - start) {
                nonempty_count = (slice_end - start) as u16;
            } else {
                for ro in start..slice_end {
                    let local = (ro - start) as u16;
                    if (vs.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                        nonempty_count += 1;
                    } else {
                        mark_blank(local);
                    }
                }
            }
        }
        ColSlab::Mixed(cs) => {
            for ro in start..slice_end {
                let local = (ro - start) as u16;
                let Some(view) = cs.get_view(ro) else {
                    mark_blank(local);
                    continue;
                };
                let is_formula = view.has_formula();
                let val = view.value();
                if is_formula {
                    has_formula = true;
                    if invalid_formula_cache_val(val.as_ref()) {
                        has_invalid = true;
                    }
                }
                if val.as_ref().is_empty() {
                    mark_blank(local);
                } else {
                    nonempty_count += 1;
                }
            }
        }
    }
    if slice_end < end {
        let tail_start = (slice_end - start) as u16;
        if first_blank == u16::MAX {
            first_blank = tail_start;
        }
        last_blank = rows_in_page - 1;
    }
    PageKeyRecord {
        slab: Some(cells.clone()),
        rows_in_page,
        nonempty_count,
        first_blank,
        last_blank,
        has_formula,
        has_invalid_formula_cache: has_invalid,
        overlay_keys: None,
    }
}

/// Insert all non-empty entries of a normal `PageKeyRecord` directly into `map` without
/// allocating an intermediate `Vec<(LookupKey, u32)>`.
fn insert_page_into_map(
    page_idx: u32,
    r1: u32,
    r2: u32,
    rec: &PageKeyRecord,
    map: &mut LookupMap,
) {
    if let Some(ref ov) = rec.overlay_keys {
        for (k, pos) in ov.iter() {
            map.insert_next(k.clone(), *pos);
        }
        return;
    }
    let Some(ref cells) = rec.slab else {
        return;
    };
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize).min(cells.len());
    if start >= end {
        return;
    }
    match cells.as_ref() {
        ColSlab::Numbers(ns) => {
            if let Some(slice) = ns.contiguous_slice(start, end) {
                for (i, &n) in slice.iter().enumerate() {
                    let ro = start + i;
                    map.insert_next(LookupKey::Number(canonical_number_bits(n)), base + ro as u32 - r1);
                }
            } else {
                ns.for_each_occupied_in(start, end, |ro, n| {
                    map.insert_next(
                        LookupKey::Number(canonical_number_bits(n)),
                        base + ro as u32 - r1,
                    );
                });
            }
        }
        ColSlab::Values(vs) => {
            if let Some((codes, dict)) = vs.dict_text() {
                let mut mapped: Vec<Option<LookupKey>> = vec![None; dict.len()];
                for (ro, &code) in codes[start..end].iter().enumerate() {
                    if code == 0 {
                        continue;
                    }
                    let slot = &mut mapped[code as usize];
                    let lk = slot.get_or_insert_with(|| LookupKey::from_value(&dict[code as usize]));
                    map.insert_next(lk.clone(), base + (start + ro) as u32 - r1);
                }
            } else if let Some(ex) = vs.numeric_with_exceptions() {
                if let Some(slice) = ex.nums.contiguous_slice(start, end) {
                    for (i, &n) in slice.iter().enumerate() {
                        let ro = start + i;
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    }
                } else {
                    ex.nums.for_each_occupied_in(start, end, |ro, n| {
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    });
                }
                for &(ro, ref v) in &ex.exceptions {
                    let r = ro as usize;
                    if r >= start && r < end && !v.is_empty() {
                        map.insert_next(LookupKey::from_value(v), base + r as u32 - r1);
                    }
                }
            } else {
                vs.for_each_view_in(start, end, |ro, view| match view {
                    crate::store::CellView::Number(n) => {
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    }
                    crate::store::CellView::Value(v) => {
                        map.insert_next(LookupKey::from_value(v), base + ro as u32 - r1);
                    }
                    _ => {}
                });
            }
        }
        ColSlab::Mixed(cs) => {
            if let Some(ex) = cs.numeric_with_exceptions() {
                if let Some(slice) = ex.nums.contiguous_slice(start, end) {
                    for (i, &n) in slice.iter().enumerate() {
                        let ro = start + i;
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    }
                } else {
                    ex.nums.for_each_occupied_in(start, end, |ro, n| {
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    });
                }
                for &(ro, ref cell) in &ex.exceptions {
                    let r = ro as usize;
                    if r >= start && r < end && !cell.value.is_empty() {
                        map.insert_next(LookupKey::from_value(&cell.value), base + r as u32 - r1);
                    }
                }
            } else {
                cs.for_each_view_in(start, end, |ro, view| match view {
                    crate::store::CellView::Number(n) => {
                        map.insert_next(
                            LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    }
                    crate::store::CellView::Value(v) if !v.is_empty() => {
                        map.insert_next(LookupKey::from_value(v), base + ro as u32 - r1);
                    }
                    crate::store::CellView::Cell(cell) if !cell.value.is_empty() => {
                        map.insert_next(LookupKey::from_value(&cell.value), base + ro as u32 - r1);
                    }
                    crate::store::CellView::Shared { value, .. } => match value {
                        crate::store::SharedCellValue::Empty => {}
                        crate::store::SharedCellValue::Number(n) => {
                            map.insert_next(
                                LookupKey::Number(canonical_number_bits(n)),
                                base + ro as u32 - r1,
                            );
                        }
                        crate::store::SharedCellValue::Value(v) if !v.is_empty() => {
                            map.insert_next(LookupKey::from_value(v), base + ro as u32 - r1);
                        }
                        _ => {}
                    },
                    _ => {}
                });
            }
        }
    }
}

/// Remove all non-empty entries of a `PageKeyRecord` from `map` (used when shrinking tail pages).
fn remove_page_from_map(
    page_idx: u32,
    r1: u32,
    rec: &PageKeyRecord,
    map: &mut LookupMap,
) {
    if let Some(ref ov) = rec.overlay_keys {
        for (k, pos) in ov.iter() {
            map.remove_pos(k, *pos);
        }
        return;
    }
    let Some(ref cells) = rec.slab else {
        return;
    };
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = (start + rec.rows_in_page as usize).min(cells.len());
    if start >= end {
        return;
    }
    match cells.as_ref() {
        ColSlab::Numbers(ns) => {
            for ro in start..end {
                if let Some(n) = ns.get(ro as u32) {
                    map.remove_pos(
                        &LookupKey::Number(canonical_number_bits(n)),
                        base + ro as u32 - r1,
                    );
                }
            }
        }
        ColSlab::Values(vs) => {
            vs.for_each_view_in(start, end, |ro, view| match view {
                crate::store::CellView::Number(n) => {
                    map.remove_pos(
                        &LookupKey::Number(canonical_number_bits(n)),
                        base + ro as u32 - r1,
                    );
                }
                crate::store::CellView::Value(v) => {
                    map.remove_pos(&LookupKey::from_value(v), base + ro as u32 - r1);
                }
                _ => {}
            });
        }
        ColSlab::Mixed(cs) => {
            cs.for_each_view_in(start, end, |ro, view| match view {
                crate::store::CellView::Number(n) => {
                    map.remove_pos(
                        &LookupKey::Number(canonical_number_bits(n)),
                        base + ro as u32 - r1,
                    );
                }
                crate::store::CellView::Value(v) if !v.is_empty() => {
                    map.remove_pos(&LookupKey::from_value(v), base + ro as u32 - r1);
                }
                crate::store::CellView::Cell(cell) if !cell.value.is_empty() => {
                    map.remove_pos(&LookupKey::from_value(&cell.value), base + ro as u32 - r1);
                }
                crate::store::CellView::Shared { value, .. } => match value {
                    crate::store::SharedCellValue::Empty => {}
                    crate::store::SharedCellValue::Number(n) => {
                        map.remove_pos(
                            &LookupKey::Number(canonical_number_bits(n)),
                            base + ro as u32 - r1,
                        );
                    }
                    crate::store::SharedCellValue::Value(v) if !v.is_empty() => {
                        map.remove_pos(&LookupKey::from_value(v), base + ro as u32 - r1);
                    }
                    _ => {}
                },
                _ => {}
            });
        }
    }
}

#[inline]
fn slab_lookup_key_at(slab: Option<&Arc<ColSlab>>, ro: usize) -> Option<LookupKey> {
    let cells = slab?.as_ref();
    if ro >= cells.len() {
        return None;
    }
    match cells {
        ColSlab::Numbers(ns) => ns
            .get(ro as u32)
            .map(|n| LookupKey::Number(canonical_number_bits(n))),
        ColSlab::Values(vs) => vs.get_val_cow(ro).map(|v| LookupKey::from_value(v.as_ref())),
        ColSlab::Mixed(cs) => cs
            .value_ref(ro)
            .filter(|v| !v.as_ref().is_empty())
            .map(|v| LookupKey::from_value(v.as_ref())),
    }
}

#[inline]
fn slab_cell_same_lookup_value(
    old_slab: Option<&Arc<ColSlab>>,
    new_slab: Option<&Arc<ColSlab>>,
    ro: usize,
) -> bool {
    match (old_slab.map(Arc::as_ref), new_slab.map(Arc::as_ref)) {
        (None, None) => true,
        (Some(ColSlab::Numbers(a)), Some(ColSlab::Numbers(b))) => {
            match (a.get(ro as u32), b.get(ro as u32)) {
                (Some(x), Some(y)) => canonical_number_bits(x) == canonical_number_bits(y),
                (None, None) => true,
                _ => false,
            }
        }
        (Some(ColSlab::Values(a)), Some(ColSlab::Values(b))) => {
            let va = a.get_val_cow(ro);
            let vb = b.get_val_cow(ro);
            same_raw_opt_value(va.as_deref(), vb.as_deref())
        }
        (Some(ColSlab::Mixed(a)), Some(ColSlab::Mixed(b))) => {
            let va = a.value_ref(ro).filter(|v| !v.as_ref().is_empty());
            let vb = b.value_ref(ro).filter(|v| !v.as_ref().is_empty());
            same_raw_opt_value(va.as_deref(), vb.as_deref())
        }
        _ => false,
    }
}

#[inline]
fn same_raw_opt_value(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Number(x)), Some(Value::Number(y))) => {
            canonical_number_bits(*x) == canonical_number_bits(*y)
        }
        (Some(Value::Text(x)), Some(Value::Text(y))) => Arc::ptr_eq(x, y) || x.as_ref() == y.as_ref(),
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Some(Value::Error(x)), Some(Value::Error(y))) => x == y,
        _ => false,
    }
}

/// Row-level page diff: skips unchanged rows in O(1) without lowercasing or touching `map`,
/// so editing 1 cell in a 256-row page applies at most 1 remove + 1 insert to `LookupOverlay`!
fn diff_and_patch_page(
    page_idx: u32,
    r1: u32,
    r2: u32,
    old_rec: &PageKeyRecord,
    new_rec: &PageKeyRecord,
    map: &mut LookupMap,
) {
    if old_rec.overlay_keys.is_none()
        && let Some(ref ov) = new_rec.overlay_keys
    {
        // Row-level diff between old slab and sorted transient overlay page:
        // when only 1 formula cell in a 256-row page changed, applies 1 remove + 1 insert
        // to `LookupOverlay` instead of 256 removes + 256 inserts!
        let base = page_idx * PAGE_ROWS;
        let start = r1.saturating_sub(base) as usize;
        let old_rows = old_rec.rows_in_page as usize;
        let new_rows = new_rec.rows_in_page as usize;
        let max_rows = old_rows.max(new_rows);
        let mut oi = 0usize;
        for local in 0..max_rows {
            let ro = start + local;
            let pos = base + ro as u32 - r1;
            let old_k = if local < old_rows {
                slab_lookup_key_at(old_rec.slab.as_ref(), ro)
            } else {
                None
            };
            while oi < ov.len() && ov[oi].1 < pos {
                oi += 1;
            }
            let new_k = if oi < ov.len() && ov[oi].1 == pos {
                let k = &ov[oi].0;
                oi += 1;
                Some(k)
            } else {
                None
            };
            if old_k.as_ref() == new_k {
                continue;
            }
            if let Some(ok) = old_k {
                map.remove_pos(&ok, pos);
            }
            if let Some(nk) = new_k {
                map.insert_next(nk.clone(), pos);
            }
        }
        return;
    }
    if old_rec.overlay_keys.is_some() || new_rec.overlay_keys.is_some() {
        remove_page_from_map(page_idx, r1, old_rec, map);
        insert_page_into_map(page_idx, r1, r2, new_rec, map);
        return;
    }
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let old_rows = old_rec.rows_in_page as usize;
    let new_rows = new_rec.rows_in_page as usize;
    let common = old_rows.min(new_rows);
    for local in 0..common {
        let ro = start + local;
        if slab_cell_same_lookup_value(old_rec.slab.as_ref(), new_rec.slab.as_ref(), ro) {
            continue;
        }
        let old_k = slab_lookup_key_at(old_rec.slab.as_ref(), ro);
        let new_k = slab_lookup_key_at(new_rec.slab.as_ref(), ro);
        if old_k == new_k {
            continue;
        }
        let pos = base + ro as u32 - r1;
        if let Some(ok) = old_k {
            map.remove_pos(&ok, pos);
        }
        if let Some(nk) = new_k {
            map.insert_next(nk, pos);
        }
    }
    for local in common..old_rows {
        let ro = start + local;
        if let Some(ok) = slab_lookup_key_at(old_rec.slab.as_ref(), ro) {
            map.remove_pos(&ok, base + ro as u32 - r1);
        }
    }
    for local in common..new_rows {
        let ro = start + local;
        if let Some(nk) = slab_lookup_key_at(new_rec.slab.as_ref(), ro) {
            map.insert_next(nk, base + ro as u32 - r1);
        }
    }
}

fn page_keys_equal(
    page_idx: u32,
    r1: u32,
    old_rec: &PageKeyRecord,
    new_rec: &PageKeyRecord,
) -> bool {
    if old_rec.rows_in_page != new_rec.rows_in_page || old_rec.nonempty_count != new_rec.nonempty_count {
        return false;
    }
    if old_rec.overlay_keys.is_some() || new_rec.overlay_keys.is_some() {
        return false;
    }
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    for local in 0..old_rec.rows_in_page as usize {
        let ro = start + local;
        if slab_cell_same_lookup_value(old_rec.slab.as_ref(), new_rec.slab.as_ref(), ro) {
            continue;
        }
        if slab_lookup_key_at(old_rec.slab.as_ref(), ro) != slab_lookup_key_at(new_rec.slab.as_ref(), ro) {
            return false;
        }
    }
    true
}

fn build_page_key_record_overlay(
    si: usize,
    page_idx: u32,
    r1: u32,
    r2: u32,
    col: u32,
    slab: Option<&Arc<ColSlab>>,
    eval_scope: &LookupEvalScope<'_>,
) -> Option<PageKeyRecord> {
    let overlay_fn = eval_scope.overlay?;
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
    let rows_in_page = end.saturating_sub(start) as u16;
    let mut has_formula = false;
    let mut out = Vec::with_capacity(rows_in_page as usize);
    let mut first_blank = u16::MAX;
    let mut last_blank = u16::MAX;
    let mut mark_blank = |local: u16| {
        if first_blank == u16::MAX {
            first_blank = local;
        }
        last_blank = local;
    };
    for ro in start..end {
        let local = (ro - start) as u16;
        let abs_row = base + ro as u32;
        if eval_scope.cell_in_scope((si, abs_row, col)) {
            let val = overlay_fn(abs_row)?;
            has_formula = true;
            if val.is_empty() {
                mark_blank(local);
            } else {
                out.push((LookupKey::from_value(&val), abs_row - r1));
            }
            continue;
        }
        let Some(cells) = slab.map(Arc::as_ref) else {
            mark_blank(local);
            continue;
        };
        if ro >= cells.len() {
            mark_blank(local);
            continue;
        }
        match cells {
            ColSlab::Numbers(ns) => {
                if let Some(n) = ns.get(ro as u32) {
                    out.push((LookupKey::Number(canonical_number_bits(n)), abs_row - r1));
                } else {
                    mark_blank(local);
                }
            }
            ColSlab::Values(vs) => match vs.get_val_cow(ro) {
                None => mark_blank(local),
                Some(v) => out.push((LookupKey::from_value(v.as_ref()), abs_row - r1)),
            },
            ColSlab::Mixed(cs) => {
                let Some(view) = cs.get_view(ro) else {
                    mark_blank(local);
                    continue;
                };
                let is_formula = view.has_formula();
                let val = view.value();
                if is_formula {
                    has_formula = true;
                    if eval_scope.overlay_all_formulas {
                        let ov = overlay_fn(abs_row)?;
                        if ov.is_empty() {
                            mark_blank(local);
                        } else {
                            out.push((LookupKey::from_value(&ov), abs_row - r1));
                        }
                        continue;
                    }
                    if invalid_formula_cache_val(val.as_ref()) {
                        return None;
                    }
                }
                if val.as_ref().is_empty() {
                    mark_blank(local);
                } else {
                    out.push((LookupKey::from_value(val.as_ref()), abs_row - r1));
                }
            }
        }
    }
    let nonempty_count = out.len() as u16;
    Some(PageKeyRecord {
        slab: None,
        rows_in_page,
        nonempty_count,
        first_blank,
        last_blank,
        has_formula,
        has_invalid_formula_cache: false,
        overlay_keys: Some(Arc::new(out)),
    })
}

fn column_slabs(
    sheet: &crate::Sheet,
    r1: u32,
    r2: u32,
    col: u32,
) -> Vec<Option<Arc<ColSlab>>> {
    let first_page = r1 / PAGE_ROWS;
    let last_page = r2 / PAGE_ROWS;
    let count = (last_page - first_page + 1) as usize;
    let mut slabs = vec![None; count];
    for s in sheet.cf_pages((r1, col, r2, col)) {
        if s.page >= first_page && s.page <= last_page {
            slabs[(s.page - first_page) as usize] = Some(s.cells);
        }
    }
    slabs
}

impl Keys {
    fn capture(sheet: &crate::Sheet, key: Key) -> Self {
        let ((_, r1, c1, r2, c2), vertical) = key;
        if vertical {
            Self::PlainColumn(Arc::new(sheet.cf_pages((r1 as u32, c1 as u32, r2 as u32, c1 as u32))))
        } else {
            Self::Row(Arc::new(
                (c1..=c2)
                    .map(|c| sheet.get(r1 as u32, c as u32).map(std::borrow::Cow::into_owned).unwrap_or_default())
                    .collect(),
            ))
        }
    }

    fn matches_with_slabs(
        &self,
        sheet: &crate::Sheet,
        key: Key,
        allow_formulas: bool,
        precomputed_slabs: Option<&[Option<Arc<ColSlab>>]>,
    ) -> bool {
        let ((_, r1, c1, r2, c2), _) = key;
        match self {
            Self::Column {
                r1: cr1,
                r2: cr2,
                col,
                has_formula,
                pages,
            } => {
                if *has_formula && !allow_formulas {
                    return false;
                }
                let owned_slabs;
                let slabs = match precomputed_slabs {
                    Some(s) => s,
                    None => {
                        owned_slabs = column_slabs(sheet, *cr1, *cr2, *col);
                        owned_slabs.as_slice()
                    }
                };
                if slabs.len() != pages.len() {
                    return false;
                }
                let first_page = *cr1 / PAGE_ROWS;
                for (idx, (old, now_slab)) in pages.iter().zip(slabs.iter()).enumerate() {
                    let ptr_same = match (&old.slab, now_slab) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    };
                    if ptr_same {
                        continue;
                    }
                    let page_idx = first_page + idx as u32;
                    let rebuilt = build_page_key_record(page_idx, *cr1, *cr2, now_slab.as_ref());
                    if rebuilt.has_formula != old.has_formula
                        || (rebuilt.has_formula && !allow_formulas)
                        || rebuilt.has_invalid_formula_cache
                        || !page_keys_equal(page_idx, *cr1, old, &rebuilt)
                    {
                        return false;
                    }
                }
                true
            }
            Self::PlainColumn(old) => {
                let now = sheet.cf_pages((r1 as u32, c1 as u32, r2 as u32, c1 as u32));
                old.as_ref() == &now || same_occupied_keys(old, &now)
            }
            Self::Row(old) => (c1..=c2).zip(old.iter()).all(|(c, v)| {
                sheet
                    .get_view(r1 as u32, c as u32)
                    .map_or_else(|| v.is_blank(), |cell| cell.eq_cell(v))
            }),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Column { pages, .. } => {
                pages.capacity() * std::mem::size_of::<PageKeyRecord>()
                    + pages
                        .iter()
                        .filter_map(|p| p.overlay_keys.as_ref())
                        .map(|ov| ov.capacity() * std::mem::size_of::<(LookupKey, u32)>())
                        .sum::<usize>()
            }
            Self::PlainColumn(pages) => pages
                .iter()
                .map(|p| p.cells.payload_bytes() + std::mem::size_of::<crate::cf::PageSlice>())
                .sum(),
            Self::Row(cells) => cells.capacity() * std::mem::size_of::<Cell>(),
        }
    }
}

#[derive(Debug)]
struct Entry {
    inputs: Keys,
    version: CellVersion,
    key: Key,
    has_formula: bool,
    bytes: usize,
    index: Index,
}

// ============================================================================
// Persistent 256-Row Page-Block Conditional Column Index (Incremental Merge!)
// ============================================================================

#[derive(Debug)]
pub(crate) struct CondPage {
    pub slab: Option<Arc<ColSlab>>,
    pub start_in_slab: u16,
    pub rows_in_page: u16,
    pub has_formula: bool,
    pub has_invalid_formula_cache: bool,
    pub has_non_num: bool,
    pub has_non_finite: bool,
    pub has_bool: bool,
    pub has_error: bool,
    pub has_empty: bool,
    pub has_coerced_non_strict: bool,
    /// True iff any non-coerced text cell in this page could parse as a formatted number
    /// or date/time under `parse_excel_criteria_number` (e.g. `"1,000"`, `"12.5%"`, `"2024-01-15"`).
    pub has_formatted_num_text: bool,
    pub min_num: f64,
    pub max_num: f64,
    pub num_count: u16,
    /// Exact-integer summary metadata for fast O(pages) SUMIFS/AVERAGEIFS validation
    pub all_exact_int: bool,
    pub int_sum: i64,
    pub int_abs_sum: u64,
    /// Coerced f64 per row in page (via Value -> f64 rules matching FValue::to_number)
    pub coerced_nums: Vec<f64>,
    /// Bitmask of rows in page where to_number() succeeded (4 × 64 = 256 bits)
    pub coerced_ok: [u64; 4],
    /// Strict Value::Number mask (for single-criterion COUNTIF/SUMIF non-coerced numeric)
    pub strict_num_ok: [u64; 4],
    /// Bitmask of non-empty cells in page (4 × 64 = 256 bits)
    pub nonempty_mask: [u64; 4],
    /// Pre-sorted finite coerced numbers `(value, local_row_offset)` within this 256-row page
    pub sorted_nums: Vec<(f64, u16)>,
    /// Optional pre-lowercased texts for transient dirty-overlay pages (`None` for numeric cells)
    pub overlay_texts: Option<Vec<Option<Arc<str>>>>,
    /// Optional typed non-numeric keys for transient dirty-overlay pages (`None` for numeric cells)
    overlay_keys: Option<Vec<Option<CondKey>>>,
    /// Lazily materialized per-page lowercased text dictionary (only built when a text query runs!)
    page_text_dict: OnceLock<FxHashMap<Arc<str>, Vec<u16>>>,
    /// Lazily materialized per-page typed non-numeric dictionary (`Empty` / `Text` / `Bool` / `Error`)
    page_typed_dict: OnceLock<FxHashMap<CondKey, Vec<u16>>>,
}

impl CondPage {
    #[inline]
    pub(crate) fn has_coerced_num(&self, local: usize) -> bool {
        (self.coerced_ok[local / 64] & (1u64 << (local % 64))) != 0
    }

    #[inline]
    pub(crate) fn typed_key_at(&self, local: usize) -> Option<CondKey> {
        if let Some(ref ov) = self.overlay_keys {
            return ov.get(local).cloned().unwrap_or(Some(CondKey::Empty));
        }
        let ro = self.start_in_slab as usize + local;
        match self.slab.as_deref() {
            None => Some(CondKey::Empty),
            Some(ColSlab::Numbers(ns)) => match ns.get(ro as u32) {
                Some(_) => None,
                None => Some(CondKey::Empty),
            },
            Some(ColSlab::Values(vs)) => match vs.get_val_cow(ro) {
                None => Some(CondKey::Empty),
                Some(v) => value_to_cond_key(v.as_ref()),
            },
            Some(ColSlab::Mixed(cs)) => match cs.value_ref(ro) {
                None => Some(CondKey::Empty),
                Some(v) => value_to_cond_key(v.as_ref()),
            },
        }
    }

    /// Reconstructs an `FValue` suitable for case-insensitive criteria evaluation at `local`.
    /// Note: on transient overlay pages, `FValue::Text` carries lowercased text.
    #[inline]
    pub(crate) fn cond_fvalue_at(&self, local: usize) -> FValue {
        if (self.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0 {
            return FValue::Number(self.coerced_nums[local]);
        }
        match self.typed_key_at(local) {
            None | Some(CondKey::Empty) => FValue::Empty,
            Some(CondKey::Text(s)) => FValue::text(s),
            Some(CondKey::Bool(b)) => FValue::Bool(b),
            Some(CondKey::Error(e)) => FValue::Error(e),
        }
    }

    pub(crate) fn typed_dict(&self) -> &FxHashMap<CondKey, Vec<u16>> {
        self.page_typed_dict.get_or_init(|| {
            let mut dict: FxHashMap<CondKey, Vec<u16>> = FxHashMap::default();
            if let Some(ref ov) = self.overlay_keys {
                for (idx, key_opt) in ov.iter().enumerate() {
                    if let Some(key) = key_opt {
                        dict.entry(key.clone()).or_default().push(idx as u16);
                    }
                }
                return dict;
            }
            let start = self.start_in_slab as usize;
            match self.slab.as_deref() {
                None => {
                    dict.insert(CondKey::Empty, (0..self.rows_in_page).collect());
                }
                Some(ColSlab::Numbers(ns)) => {
                    for idx in 0..self.rows_in_page as usize {
                        let ro = start + idx;
                        if ns.get(ro as u32).is_none() {
                            dict.entry(CondKey::Empty).or_default().push(idx as u16);
                        }
                    }
                }
                Some(ColSlab::Values(vs)) => {
                    if let Some((codes, raw_dict)) = vs.dict_text() {
                        let mut mapped: Vec<Option<Option<CondKey>>> = vec![None; raw_dict.len()];
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let code = codes.get(ro).copied().unwrap_or(0);
                            let key_opt = if code == 0 {
                                Some(CondKey::Empty)
                            } else {
                                mapped[code as usize]
                                    .get_or_insert_with(|| value_to_cond_key(&raw_dict[code as usize]))
                                    .clone()
                            };
                            if let Some(key) = key_opt {
                                dict.entry(key).or_default().push(idx as u16);
                            }
                        }
                    } else if let Some(ex) = vs.numeric_with_exceptions() {
                        // Numbers produce `None` in `value_to_cond_key`; only check blanks and exceptions.
                        let end = start + self.rows_in_page as usize;
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let w = ro / 64;
                            let b = 1u64 << (ro % 64);
                            if ((ex.nums.present[w] | ex.exc_mask[w]) & b) == 0 {
                                dict.entry(CondKey::Empty).or_default().push(idx as u16);
                            }
                        }
                        for &(ro, ref v) in &ex.exceptions {
                            let r = ro as usize;
                            if r >= start && r < end
                                && let Some(key) = value_to_cond_key(v)
                            {
                                dict.entry(key).or_default().push((r - start) as u16);
                            }
                        }
                        if let Some(v) = dict.get_mut(&CondKey::Empty)
                            && !v.is_sorted()
                        {
                            v.sort_unstable();
                        }
                    } else {
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let key_opt = match vs.get_val_cow(ro) {
                                None => Some(CondKey::Empty),
                                Some(v) => value_to_cond_key(v.as_ref()),
                            };
                            if let Some(key) = key_opt {
                                dict.entry(key).or_default().push(idx as u16);
                            }
                        }
                    }
                }
                Some(ColSlab::Mixed(cs)) => {
                    if let Some(ex) = cs.numeric_with_exceptions() {
                        let end = start + self.rows_in_page as usize;
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let w = ro / 64;
                            let b = 1u64 << (ro % 64);
                            if ((ex.nums.present[w] | ex.exc_mask[w]) & b) == 0 {
                                dict.entry(CondKey::Empty).or_default().push(idx as u16);
                            }
                        }
                        for &(ro, ref cell) in &ex.exceptions {
                            let r = ro as usize;
                            if r >= start && r < end
                                && let Some(key) = value_to_cond_key(&cell.value)
                            {
                                dict.entry(key).or_default().push((r - start) as u16);
                            }
                        }
                        if let Some(v) = dict.get_mut(&CondKey::Empty)
                            && !v.is_sorted()
                        {
                            v.sort_unstable();
                        }
                    } else {
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let key_opt = match cs.value_ref(ro) {
                                None => Some(CondKey::Empty),
                                Some(v) => value_to_cond_key(v.as_ref()),
                            };
                            if let Some(key) = key_opt {
                                dict.entry(key).or_default().push(idx as u16);
                            }
                        }
                    }
                }
            }
            dict
        })
    }

    #[inline]
    pub(crate) fn lower_text_opt_at(&self, local: usize, empty_arc: &Arc<str>) -> Option<Arc<str>> {
        if let Some(ref ov) = self.overlay_texts {
            return ov.get(local).cloned().unwrap_or(Some(empty_arc.clone()));
        }
        let ro = self.start_in_slab as usize + local;
        match self.slab.as_deref() {
            None => Some(empty_arc.clone()),
            Some(ColSlab::Numbers(ns)) => match ns.get(ro as u32) {
                Some(_) => None,
                None => Some(empty_arc.clone()),
            },
            Some(ColSlab::Values(vs)) => match vs.get_val_cow(ro) {
                None => Some(empty_arc.clone()),
                Some(v) => value_to_non_num_lower_text(v.as_ref()),
            },
            Some(ColSlab::Mixed(cs)) => match cs.value_ref(ro) {
                None => Some(empty_arc.clone()),
                Some(v) => value_to_non_num_lower_text(v.as_ref()),
            },
        }
    }

    pub(crate) fn text_dict(&self) -> &FxHashMap<Arc<str>, Vec<u16>> {
        self.page_text_dict.get_or_init(|| {
            let mut dict: FxHashMap<Arc<str>, Vec<u16>> = FxHashMap::default();
            if let Some(ref ov) = self.overlay_texts {
                for (idx, txt_opt) in ov.iter().enumerate() {
                    if let Some(txt) = txt_opt {
                        dict.entry(txt.clone()).or_default().push(idx as u16);
                    }
                }
                return dict;
            }
            let start = self.start_in_slab as usize;
            let empty_arc: Arc<str> = "".into();
            match self.slab.as_deref() {
                None => {
                    dict.insert(empty_arc, (0..self.rows_in_page).collect());
                }
                Some(ColSlab::Numbers(ns)) => {
                    for idx in 0..self.rows_in_page as usize {
                        let ro = start + idx;
                        if ns.get(ro as u32).is_none() {
                            dict.entry(empty_arc.clone()).or_default().push(idx as u16);
                        }
                    }
                }
                Some(ColSlab::Values(vs)) => {
                    if let Some((codes, raw_dict)) = vs.dict_text() {
                        let mut mapped: Vec<Option<Option<Arc<str>>>> = vec![None; raw_dict.len()];
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let code = codes.get(ro).copied().unwrap_or(0);
                            let txt_opt = if code == 0 {
                                Some(empty_arc.clone())
                            } else {
                                mapped[code as usize]
                                    .get_or_insert_with(|| value_to_non_num_lower_text(&raw_dict[code as usize]))
                                    .clone()
                            };
                            if let Some(txt) = txt_opt {
                                dict.entry(txt).or_default().push(idx as u16);
                            }
                        }
                    } else if let Some(ex) = vs.numeric_with_exceptions() {
                        let end = start + self.rows_in_page as usize;
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let w = ro / 64;
                            let b = 1u64 << (ro % 64);
                            if ((ex.nums.present[w] | ex.exc_mask[w]) & b) == 0 {
                                dict.entry(empty_arc.clone()).or_default().push(idx as u16);
                            }
                        }
                        for &(ro, ref v) in &ex.exceptions {
                            let r = ro as usize;
                            if r >= start && r < end
                                && let Some(txt) = value_to_non_num_lower_text(v)
                            {
                                dict.entry(txt).or_default().push((r - start) as u16);
                            }
                        }
                        if let Some(v) = dict.get_mut(empty_arc.as_ref())
                            && !v.is_sorted()
                        {
                            v.sort_unstable();
                        }
                    } else {
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let txt_opt = match vs.get_val_cow(ro) {
                                None => Some(empty_arc.clone()),
                                Some(v) => value_to_non_num_lower_text(v.as_ref()),
                            };
                            if let Some(txt) = txt_opt {
                                dict.entry(txt).or_default().push(idx as u16);
                            }
                        }
                    }
                }
                Some(ColSlab::Mixed(cs)) => {
                    if let Some(ex) = cs.numeric_with_exceptions() {
                        let end = start + self.rows_in_page as usize;
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let w = ro / 64;
                            let b = 1u64 << (ro % 64);
                            if ((ex.nums.present[w] | ex.exc_mask[w]) & b) == 0 {
                                dict.entry(empty_arc.clone()).or_default().push(idx as u16);
                            }
                        }
                        for &(ro, ref cell) in &ex.exceptions {
                            let r = ro as usize;
                            if r >= start && r < end
                                && let Some(txt) = value_to_non_num_lower_text(&cell.value)
                            {
                                dict.entry(txt).or_default().push((r - start) as u16);
                            }
                        }
                        if let Some(v) = dict.get_mut(empty_arc.as_ref())
                            && !v.is_sorted()
                        {
                            v.sort_unstable();
                        }
                    } else {
                        for idx in 0..self.rows_in_page as usize {
                            let ro = start + idx;
                            let txt_opt = match cs.value_ref(ro) {
                                None => Some(empty_arc.clone()),
                                Some(v) => value_to_non_num_lower_text(v.as_ref()),
                            };
                            if let Some(txt) = txt_opt {
                                dict.entry(txt).or_default().push(idx as u16);
                            }
                        }
                    }
                }
            }
            dict
        })
    }
}

#[inline]
fn value_to_coerced_number(v: &Value) -> Result<f64, ErrKind> {
    match v {
        Value::Number(n) => Ok(*n),
        Value::Text(s) => {
            let t = s.trim();
            if t.is_empty() {
                Err(ErrKind::Value)
            } else {
                super::value::parse_excel_decimal(t)
                    .map(|n| if n == 0.0 { 0.0 } else { n })
                    .ok_or(ErrKind::Value)
            }
        }
        Value::Empty | Value::Bool(_) => Err(ErrKind::Value),
        Value::Error(e) => Err(*e),
    }
}

#[inline]
fn value_to_cond_key(v: &Value) -> Option<CondKey> {
    match v {
        Value::Empty => Some(CondKey::Empty),
        Value::Text(s) => Some(CondKey::Text(lowercase_arc(s))),
        Value::Bool(b) => Some(CondKey::Bool(*b)),
        Value::Error(e) => Some(CondKey::Error(*e)),
        Value::Number(_) => None,
    }
}

#[inline]
fn value_to_non_num_lower_text(v: &Value) -> Option<Arc<str>> {
    match v {
        Value::Empty => Some("".into()),
        Value::Text(s) => Some(lowercase_arc(s)),
        Value::Bool(true) => Some("true".into()),
        Value::Bool(false) => Some("false".into()),
        Value::Error(e) => Some(e.text().to_ascii_lowercase().into()),
        Value::Number(_) => None,
    }
}

static FULL_EMPTY_COND_PAGE: std::sync::LazyLock<Arc<CondPage>> = std::sync::LazyLock::new(|| {
    let rows_in_page = PAGE_ROWS as u16;
    let coerced_nums = vec![0.0; PAGE_ROWS as usize];
    let coerced_ok = [0u64; 4];
    let strict_num_ok = [0u64; 4];
    let nonempty_mask = [0u64; 4];
    let sorted_nums: Vec<(f64, u16)> = Vec::new();
    Arc::new(CondPage {
        slab: None,
        start_in_slab: 0,
        rows_in_page,
        has_formula: false,
        has_invalid_formula_cache: false,
        has_non_num: true,
        has_non_finite: false,
        has_bool: false,
        has_error: false,
        has_empty: true,
        has_coerced_non_strict: false,
        has_formatted_num_text: false,
        all_exact_int: true,
        min_num: f64::INFINITY,
        max_num: f64::NEG_INFINITY,
        num_count: 0,
        int_sum: 0,
        int_abs_sum: 0,
        coerced_ok,
        strict_num_ok,
        nonempty_mask,
        coerced_nums,
        sorted_nums,
        overlay_texts: None,
        overlay_keys: None,
        page_text_dict: OnceLock::new(),
        page_typed_dict: OnceLock::new(),
    })
});

fn build_cond_page(
    page_idx: u32,
    r1: u32,
    r2: u32,
    slab: Option<&Arc<ColSlab>>,
) -> Arc<CondPage> {
    const EXACT: u64 = 1 << 53;
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
    if slab.is_none() && start == 0 && end == PAGE_ROWS as usize {
        return FULL_EMPTY_COND_PAGE.clone();
    }
    let rows_in_page = (end - start) as u16;
    let mut coerced_nums = vec![0.0; rows_in_page as usize];
    let mut coerced_ok = [0u64; 4];
    let mut strict_num_ok = [0u64; 4];
    let mut nonempty_mask = [0u64; 4];
    let mut sorted_nums = Vec::with_capacity(rows_in_page as usize);
    let mut has_formula = false;
    let mut has_invalid_formula_cache = false;
    let mut has_non_num = false;
    let mut has_non_finite = false;
    let mut has_bool = false;
    let mut has_error = false;
    let mut has_empty = false;
    let mut has_coerced_non_strict = false;
    let mut has_formatted_num_text = false;
    let mut min_num = f64::INFINITY;
    let mut max_num = f64::NEG_INFINITY;
    let mut num_count = 0u16;
    let mut all_exact_int = true;
    let mut int_sum = 0i64;
    let mut int_abs_sum = 0u64;

    match slab.map(Arc::as_ref) {
        None => {
            if rows_in_page > 0 {
                has_empty = true;
                has_non_num = true;
            }
        }
        Some(ColSlab::Numbers(ns)) => {
            let n_rows = rows_in_page as usize;
            if let Some(slice) = ns.contiguous_slice(start, end) {
                // Dense pure numeric page: memcpy f64s + tight unbranched summary loop!
                if n_rows > 0 {
                    coerced_ok = row_range_mask(0, rows_in_page as u32 - 1);
                }
                coerced_nums.copy_from_slice(slice);
                strict_num_ok = coerced_ok;
                nonempty_mask = coerced_ok;
                for (idx, &n) in coerced_nums.iter().enumerate() {
                    if n.is_finite() {
                        num_count += 1;
                        min_num = min_num.min(n);
                        max_num = max_num.max(n);
                        sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                        if all_exact_int {
                            if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                all_exact_int = false;
                            } else {
                                let w = n as i64;
                                int_sum = int_sum.wrapping_add(w);
                                int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                if int_abs_sum > EXACT {
                                    all_exact_int = false;
                                }
                            }
                        }
                    } else {
                        has_non_finite = true;
                        all_exact_int = false;
                    }
                }
            } else {
                for idx in 0..n_rows {
                    let ro = start + idx;
                    if let Some(n) = ns.get(ro as u32) {
                        let bit = 1u64 << (idx % 64);
                        coerced_ok[idx / 64] |= bit;
                        strict_num_ok[idx / 64] |= bit;
                        nonempty_mask[idx / 64] |= bit;
                        coerced_nums[idx] = n;
                        if n.is_finite() {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    } else {
                        has_empty = true;
                        has_non_num = true;
                    }
                }
            }
        }
        Some(ColSlab::Values(vs)) => {
            if let Some((codes, raw_dict)) = vs.dict_text() {
                // Classify each distinct dictionary entry once instead of re-parsing 256 rows.
                let mut classified: Vec<Option<(Option<f64>, bool)>> = vec![None; raw_dict.len()];
                for idx in 0..rows_in_page as usize {
                    let ro = start + idx;
                    let word = idx / 64;
                    let bit = 1u64 << (idx % 64);
                    let code = codes.get(ro).copied().unwrap_or(0);
                    if code == 0 {
                        has_empty = true;
                        has_non_num = true;
                        continue;
                    }
                    nonempty_mask[word] |= bit;
                    let (coerced_opt, is_fmt) = *classified[code as usize].get_or_insert_with(|| {
                        let val = &raw_dict[code as usize];
                        match value_to_coerced_number(val) {
                            Ok(n) => (Some(n), false),
                            Err(_) => {
                                let fmt = matches!(val, Value::Text(s) if super::value::text_could_be_formatted_criteria_number(s));
                                (None, fmt)
                            }
                        }
                    });
                    if let Some(n) = coerced_opt {
                        has_coerced_non_strict = true;
                        coerced_nums[idx] = n;
                        coerced_ok[word] |= bit;
                        if n.is_finite() {
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    } else {
                        has_non_num = true;
                        if is_fmt {
                            has_formatted_num_text = true;
                        }
                    }
                }
            } else if let Some(ex) = vs.numeric_with_exceptions() {
                // Fast numeric body + sparse exceptions (`<= 16`), avoiding `dense_cache` materialization.
                let n_rows = rows_in_page as usize;
                let mut seen_mask = [0u64; 4];
                if let Some(slice) = ex.nums.contiguous_slice(start, end) {
                    if n_rows > 0 {
                        coerced_ok = row_range_mask(0, rows_in_page as u32 - 1);
                        strict_num_ok = coerced_ok;
                        nonempty_mask = coerced_ok;
                        seen_mask = coerced_ok;
                    }
                    coerced_nums.copy_from_slice(slice);
                    for (idx, &n) in coerced_nums.iter().enumerate() {
                        if n.is_finite() {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    }
                } else {
                    ex.nums.for_each_occupied_in(start, end, |ro, n| {
                        let idx = ro - start;
                        let word = idx / 64;
                        let bit = 1u64 << (idx % 64);
                        seen_mask[word] |= bit;
                        coerced_ok[word] |= bit;
                        strict_num_ok[word] |= bit;
                        nonempty_mask[word] |= bit;
                        coerced_nums[idx] = n;
                        if n.is_finite() {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    });
                }
                for &(ro, ref val) in &ex.exceptions {
                    let r = ro as usize;
                    if r < start || r >= end {
                        continue;
                    }
                    let idx = r - start;
                    let word = idx / 64;
                    let bit = 1u64 << (idx % 64);
                    seen_mask[word] |= bit;
                    nonempty_mask[word] |= bit;
                    if matches!(val, Value::Bool(_)) {
                        has_bool = true;
                    }
                    if matches!(val, Value::Error(_)) {
                        has_error = true;
                    }
                    match value_to_coerced_number(val) {
                        Ok(n) => {
                            has_coerced_non_strict = true;
                            coerced_nums[idx] = n;
                            coerced_ok[word] |= bit;
                            if n.is_finite() {
                                sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            } else {
                                has_non_finite = true;
                                all_exact_int = false;
                            }
                        }
                        Err(_) => {
                            has_non_num = true;
                            if !has_formatted_num_text
                                && let Value::Text(s) = val
                                && super::value::text_could_be_formatted_criteria_number(s)
                            {
                                has_formatted_num_text = true;
                            }
                        }
                    }
                }
                if n_rows > 0 {
                    let all_mask = row_range_mask(0, rows_in_page as u32 - 1);
                    if seen_mask != all_mask {
                        has_empty = true;
                        has_non_num = true;
                    }
                }
            } else {
                for idx in 0..rows_in_page as usize {
                    let ro = start + idx;
                    let word = idx / 64;
                    let bit = 1u64 << (idx % 64);
                    match vs.get_val_cow(ro) {
                        None => {
                            has_empty = true;
                            has_non_num = true;
                        }
                        Some(val) => {
                            let val = val.as_ref();
                            nonempty_mask[word] |= bit;
                            let is_strict = matches!(val, Value::Number(_));
                            if is_strict {
                                strict_num_ok[word] |= bit;
                            }
                            if matches!(val, Value::Bool(_)) {
                                has_bool = true;
                            }
                            if matches!(val, Value::Error(_)) {
                                has_error = true;
                            }
                            match value_to_coerced_number(val) {
                                Ok(n) => {
                                    if !is_strict {
                                        has_coerced_non_strict = true;
                                    }
                                    coerced_nums[idx] = n;
                                    coerced_ok[word] |= bit;
                                    if n.is_finite() {
                                        sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                                        if is_strict {
                                            num_count += 1;
                                            min_num = min_num.min(n);
                                            max_num = max_num.max(n);
                                            if all_exact_int {
                                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                                    all_exact_int = false;
                                                } else {
                                                    let w = n as i64;
                                                    int_sum = int_sum.wrapping_add(w);
                                                    int_abs_sum =
                                                        int_abs_sum.saturating_add(w.unsigned_abs());
                                                    if int_abs_sum > EXACT {
                                                        all_exact_int = false;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        has_non_finite = true;
                                        all_exact_int = false;
                                    }
                                }
                                Err(_) => {
                                    has_non_num = true;
                                    if !has_formatted_num_text
                                        && let Value::Text(s) = val
                                        && super::value::text_could_be_formatted_criteria_number(s)
                                    {
                                        has_formatted_num_text = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(ColSlab::Mixed(cs)) => {
            if let Some(ex) = cs.numeric_with_exceptions() {
                let n_rows = rows_in_page as usize;
                let mut seen_mask = [0u64; 4];
                if let Some(slice) = ex.nums.contiguous_slice(start, end) {
                    if n_rows > 0 {
                        coerced_ok = row_range_mask(0, rows_in_page as u32 - 1);
                        strict_num_ok = coerced_ok;
                        nonempty_mask = coerced_ok;
                        seen_mask = coerced_ok;
                    }
                    coerced_nums.copy_from_slice(slice);
                    for (idx, &n) in coerced_nums.iter().enumerate() {
                        if n.is_finite() {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    }
                } else {
                    ex.nums.for_each_occupied_in(start, end, |ro, n| {
                        let idx = ro - start;
                        let word = idx / 64;
                        let bit = 1u64 << (idx % 64);
                        seen_mask[word] |= bit;
                        coerced_ok[word] |= bit;
                        strict_num_ok[word] |= bit;
                        nonempty_mask[word] |= bit;
                        coerced_nums[idx] = n;
                        if n.is_finite() {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        } else {
                            has_non_finite = true;
                            all_exact_int = false;
                        }
                    });
                }
                for &(ro, ref cell) in &ex.exceptions {
                    let r = ro as usize;
                    if r < start || r >= end {
                        continue;
                    }
                    let idx = r - start;
                    let word = idx / 64;
                    let bit = 1u64 << (idx % 64);
                    if cell.formula.is_some() {
                        has_formula = true;
                        if invalid_formula_cache(cell) {
                            has_invalid_formula_cache = true;
                        }
                    }
                    if cell.value.is_empty() {
                        has_empty = true;
                        has_non_num = true;
                        continue;
                    }
                    seen_mask[word] |= bit;
                    nonempty_mask[word] |= bit;
                    let is_strict = matches!(cell.value, Value::Number(_));
                    if is_strict {
                        strict_num_ok[word] |= bit;
                    }
                    if matches!(cell.value, Value::Bool(_)) {
                        has_bool = true;
                    }
                    if matches!(cell.value, Value::Error(_)) {
                        has_error = true;
                    }
                    match value_to_coerced_number(&cell.value) {
                        Ok(n) => {
                            if !is_strict {
                                has_coerced_non_strict = true;
                            }
                            coerced_nums[idx] = n;
                            coerced_ok[word] |= bit;
                            if n.is_finite() {
                                sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                                if is_strict {
                                    num_count += 1;
                                    min_num = min_num.min(n);
                                    max_num = max_num.max(n);
                                    if all_exact_int {
                                        if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                            all_exact_int = false;
                                        } else {
                                            let w = n as i64;
                                            int_sum = int_sum.wrapping_add(w);
                                            int_abs_sum =
                                                int_abs_sum.saturating_add(w.unsigned_abs());
                                            if int_abs_sum > EXACT {
                                                all_exact_int = false;
                                            }
                                        }
                                    }
                                }
                            } else {
                                has_non_finite = true;
                                all_exact_int = false;
                            }
                        }
                        Err(_) => {
                            has_non_num = true;
                            if !has_formatted_num_text
                                && let Value::Text(s) = &cell.value
                                && super::value::text_could_be_formatted_criteria_number(s)
                            {
                                has_formatted_num_text = true;
                            }
                        }
                    }
                }
                if n_rows > 0 {
                    let all_mask = row_range_mask(0, rows_in_page as u32 - 1);
                    if seen_mask != all_mask {
                        has_empty = true;
                        has_non_num = true;
                    }
                }
            } else {
                for idx in 0..rows_in_page as usize {
                    let ro = start + idx;
                    let word = idx / 64;
                    let bit = 1u64 << (idx % 64);
                    match cs.get_view(ro) {
                        None => {
                            has_empty = true;
                            has_non_num = true;
                        }
                        Some(view) => {
                            let is_formula = view.has_formula();
                            let val_cow = view.value();
                            let val = val_cow.as_ref();
                            if is_formula {
                                has_formula = true;
                                if invalid_formula_cache_val(val) {
                                    has_invalid_formula_cache = true;
                                }
                            }
                            if val.is_empty() {
                                has_empty = true;
                                has_non_num = true;
                                continue;
                            }
                            nonempty_mask[word] |= bit;
                            let is_strict = matches!(val, Value::Number(_));
                            if is_strict {
                                strict_num_ok[word] |= bit;
                            }
                            if matches!(val, Value::Bool(_)) {
                                has_bool = true;
                            }
                            if matches!(val, Value::Error(_)) {
                                has_error = true;
                            }
                            match value_to_coerced_number(val) {
                                Ok(n) => {
                                    if !is_strict {
                                        has_coerced_non_strict = true;
                                    }
                                    coerced_nums[idx] = n;
                                    coerced_ok[word] |= bit;
                                    if n.is_finite() {
                                        sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                                        if is_strict {
                                            num_count += 1;
                                            min_num = min_num.min(n);
                                            max_num = max_num.max(n);
                                            if all_exact_int {
                                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                                    all_exact_int = false;
                                                } else {
                                                    let w = n as i64;
                                                    int_sum = int_sum.wrapping_add(w);
                                                    int_abs_sum =
                                                        int_abs_sum.saturating_add(w.unsigned_abs());
                                                    if int_abs_sum > EXACT {
                                                        all_exact_int = false;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        has_non_finite = true;
                                        all_exact_int = false;
                                    }
                                }
                                Err(_) => {
                                    has_non_num = true;
                                    if !has_formatted_num_text
                                        && let Value::Text(s) = val
                                        && super::value::text_could_be_formatted_criteria_number(s)
                                    {
                                        has_formatted_num_text = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !has_non_finite {
        sorted_nums.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    } else {
        sorted_nums.clear();
    }

    Arc::new(CondPage {
        slab: slab.cloned(),
        start_in_slab: start as u16,
        rows_in_page,
        has_formula,
        has_invalid_formula_cache,
        has_non_num,
        has_non_finite,
        has_bool,
        has_error,
        has_empty,
        has_coerced_non_strict,
        has_formatted_num_text,
        min_num,
        max_num,
        num_count,
        all_exact_int,
        int_sum,
        int_abs_sum,
        coerced_nums,
        coerced_ok,
        strict_num_ok,
        nonempty_mask,
        sorted_nums,
        overlay_texts: None,
        overlay_keys: None,
        page_text_dict: OnceLock::new(),
        page_typed_dict: OnceLock::new(),
    })
}

fn build_cond_page_overlay(
    si: usize,
    page_idx: u32,
    r1: u32,
    r2: u32,
    col: u32,
    slab: Option<&Arc<ColSlab>>,
    eval_scope: &LookupEvalScope<'_>,
) -> Option<Arc<CondPage>> {
    const EXACT: u64 = 1 << 53;
    let overlay_fn = eval_scope.overlay?;
    let base = page_idx * PAGE_ROWS;
    let start = r1.saturating_sub(base) as usize;
    let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
    let rows_in_page = end.saturating_sub(start) as u16;
    let mut coerced_nums = vec![0.0; rows_in_page as usize];
    let mut coerced_ok = [0u64; 4];
    let mut strict_num_ok = [0u64; 4];
    let mut nonempty_mask = [0u64; 4];
    let mut sorted_nums = Vec::with_capacity(rows_in_page as usize);
    let empty_arc: Arc<str> = "".into();
    let mut overlay_texts = Vec::with_capacity(rows_in_page as usize);
    let mut overlay_keys = Vec::with_capacity(rows_in_page as usize);
    let mut has_formula = false;
    let mut has_non_num = false;
    let mut has_non_finite = false;
    let mut has_bool = false;
    let mut has_error = false;
    let mut has_empty = false;
    let mut has_coerced_non_strict = false;
    let mut has_formatted_num_text = false;
    let mut min_num = f64::INFINITY;
    let mut max_num = f64::NEG_INFINITY;
    let mut num_count = 0u16;
    let mut all_exact_int = true;
    let mut int_sum = 0i64;
    let mut int_abs_sum = 0u64;

    for idx in 0..rows_in_page as usize {
        let ro = start + idx;
        let abs_row = base + ro as u32;
        let word = idx / 64;
        let bit = 1u64 << (idx % 64);

        let resolved: Value = if eval_scope.cell_in_scope((si, abs_row, col)) {
            has_formula = true;
            overlay_fn(abs_row)?
        } else {
            match slab.map(Arc::as_ref) {
                None => Value::Empty,
                Some(ColSlab::Numbers(ns)) => ns
                    .get(ro as u32)
                    .map(Value::Number)
                    .unwrap_or(Value::Empty),
                Some(ColSlab::Values(vs)) => {
                    vs.get_val_cow(ro).map(|v| v.into_owned()).unwrap_or(Value::Empty)
                }
                Some(ColSlab::Mixed(cs)) => match cs.get_view(ro) {
                    None => Value::Empty,
                    Some(view) => {
                        let is_formula = view.has_formula();
                        let val = view.value();
                        if is_formula {
                            has_formula = true;
                            if eval_scope.overlay_all_formulas {
                                overlay_fn(abs_row)?
                            } else {
                                if invalid_formula_cache_val(val.as_ref()) {
                                    return None;
                                }
                                val.into_owned()
                            }
                        } else {
                            val.into_owned()
                        }
                    }
                },
            }
        };

        if resolved.is_empty() {
            has_empty = true;
            has_non_num = true;
            overlay_texts.push(Some(empty_arc.clone()));
            overlay_keys.push(Some(CondKey::Empty));
        } else {
            nonempty_mask[word] |= bit;
            overlay_texts.push(value_to_non_num_lower_text(&resolved));
            overlay_keys.push(value_to_cond_key(&resolved));
            let is_strict = matches!(resolved, Value::Number(_));
            if is_strict {
                strict_num_ok[word] |= bit;
            }
            if matches!(resolved, Value::Bool(_)) {
                has_bool = true;
            }
            if matches!(resolved, Value::Error(_)) {
                has_error = true;
            }
            match value_to_coerced_number(&resolved) {
                Ok(n) => {
                    if !is_strict {
                        has_coerced_non_strict = true;
                    }
                    coerced_nums[idx] = n;
                    coerced_ok[word] |= bit;
                    if n.is_finite() {
                        sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                        if is_strict {
                            num_count += 1;
                            min_num = min_num.min(n);
                            max_num = max_num.max(n);
                            if all_exact_int {
                                if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                    all_exact_int = false;
                                } else {
                                    let w = n as i64;
                                    int_sum = int_sum.wrapping_add(w);
                                    int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                    if int_abs_sum > EXACT {
                                        all_exact_int = false;
                                    }
                                }
                            }
                        }
                    } else {
                        has_non_finite = true;
                        all_exact_int = false;
                    }
                }
                Err(_) => {
                    has_non_num = true;
                    if !has_formatted_num_text
                        && let Value::Text(s) = &resolved
                        && super::value::text_could_be_formatted_criteria_number(s)
                    {
                        has_formatted_num_text = true;
                    }
                }
            }
        }
    }

    if !has_non_finite {
        sorted_nums.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    } else {
        sorted_nums.clear();
    }

    Some(Arc::new(CondPage {
        slab: None,
        start_in_slab: start as u16,
        rows_in_page,
        has_formula,
        has_invalid_formula_cache: false,
        has_non_num,
        has_non_finite,
        has_bool,
        has_error,
        has_empty,
        has_coerced_non_strict,
        has_formatted_num_text,
        min_num,
        max_num,
        num_count,
        all_exact_int,
        int_sum,
        int_abs_sum,
        coerced_nums,
        coerced_ok,
        strict_num_ok,
        nonempty_mask,
        sorted_nums,
        overlay_texts: Some(overlay_texts),
        overlay_keys: Some(overlay_keys),
        page_text_dict: OnceLock::new(),
        page_typed_dict: OnceLock::new(),
    }))
}

#[derive(Debug)]
pub(crate) struct SharedCondColumn {
    pub r1: u32,
    pub r2: u32,
    pub col: u32,
    pub len: usize,
    pub is_transient_overlay: bool,
    pub has_formula: bool,
    pub has_non_finite: bool,
    pub has_non_num: bool,
    pub has_bool: bool,
    pub has_error: bool,
    pub has_empty: bool,
    pub has_coerced_non_strict: bool,
    pub has_non_coerced_text: bool,
    pub pages: Vec<Arc<CondPage>>,
    /// Starting row offset in `[0..len)` of each page
    pub page_offsets: Vec<u32>,
    /// Lazily materialized or incrementally merged sorted `(value, row_offset)` across `[0..len)`
    sorted_nums: OnceLock<Option<Arc<Vec<(f64, u32)>>>>,
    /// Lazily materialized or incrementally patched `lowercased_text -> Arc<Vec<u32>>`
    text_dict: OnceLock<Option<Arc<TextDict>>>,
    /// Lazily materialized or incrementally patched typed non-numeric dictionary (`Empty`/`Text`/`Bool`/`Error`)
    typed_dict: OnceLock<Option<Arc<TypedTextDict>>>,
    collated_text: OnceLock<Option<Arc<CollatedRows<u32>>>>,
    sorted_lower_texts: OnceLock<Option<Arc<Vec<(Arc<str>, Arc<Vec<u32>>)>>>>,
    sorted_collated_texts: OnceLock<Option<Arc<Vec<(Box<[u8]>, Arc<Vec<u32>>)>>>>,
}

impl SharedCondColumn {
    /// Build a `SharedCondColumn` directly from a pre-sorted external-link column slice
    /// `entries: &[(row, Value)]` covering `[r1..=r2]` with O(1) empty-page sharing and zero
    /// intermediate `Vec<FValue>` materialization.
    pub(crate) fn build_from_ext_col(
        r1: u32,
        r2: u32,
        col: u32,
        entries: &[(u32, Value)],
    ) -> Self {
        const EXACT: u64 = 1 << 53;
        let len = if r2 >= r1 { (r2 - r1) as usize + 1 } else { 0 };
        let first_page = r1 / PAGE_ROWS;
        let last_page = r2 / PAGE_ROWS;
        let num_pages = if len == 0 {
            0
        } else {
            (last_page - first_page) as usize + 1
        };
        let mut pages: Vec<Arc<CondPage>> = Vec::with_capacity(num_pages);
        let mut page_offsets: Vec<u32> = Vec::with_capacity(num_pages);
        let empty_arc: Arc<str> = Arc::from("");

        let mut has_non_finite = false;
        let mut has_non_num = false;
        let mut has_bool = false;
        let mut has_error = false;
        let mut has_empty = false;
        let mut has_coerced_non_strict = false;
        let mut has_non_coerced_text = false;

        let mut cursor = entries.partition_point(|&(r, _)| r < r1);
        let mut row_off = 0u32;

        for p_idx in first_page..=last_page {
            if len == 0 {
                break;
            }
            let base = p_idx * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
            let rows_in_page = (end - start) as u16;
            let page_r_lo = base + start as u32;
            let page_r_hi = base + end as u32 - 1;
            page_offsets.push(row_off);
            row_off += rows_in_page as u32;

            while cursor < entries.len() && entries[cursor].0 < page_r_lo {
                cursor += 1;
            }
            let slice_start = cursor;
            while cursor < entries.len() && entries[cursor].0 <= page_r_hi {
                cursor += 1;
            }
            let page_entries = &entries[slice_start..cursor];

            if page_entries.is_empty() && start == 0 && end == PAGE_ROWS as usize {
                has_empty = true;
                has_non_num = true;
                pages.push(FULL_EMPTY_COND_PAGE.clone());
                continue;
            }

            let n_rows = rows_in_page as usize;
            let mut coerced_nums = vec![0.0; n_rows];
            let mut coerced_ok = [0u64; 4];
            let mut strict_num_ok = [0u64; 4];
            let mut nonempty_mask = [0u64; 4];
            let mut sorted_nums = Vec::with_capacity(page_entries.len());
            let mut overlay_texts: Vec<Option<Arc<str>>> = vec![Some(empty_arc.clone()); n_rows];
            let mut overlay_keys: Vec<Option<CondKey>> = vec![Some(CondKey::Empty); n_rows];

            let mut p_non_num = false;
            let mut p_non_finite = false;
            let mut p_bool = false;
            let mut p_error = false;
            let mut p_empty = page_entries.len() < n_rows;
            let mut p_coerced_non_strict = false;
            let mut p_formatted_num_text = false;
            let mut min_num = f64::INFINITY;
            let mut max_num = f64::NEG_INFINITY;
            let mut num_count = 0u16;
            let mut all_exact_int = true;
            let mut int_sum = 0i64;
            let mut int_abs_sum = 0u64;

            for (r, val) in page_entries {
                let idx = (*r - page_r_lo) as usize;
                if val.is_empty() {
                    p_empty = true;
                    continue;
                }
                let word = idx / 64;
                let bit = 1u64 << (idx % 64);
                nonempty_mask[word] |= bit;
                overlay_texts[idx] = value_to_non_num_lower_text(val);
                overlay_keys[idx] = value_to_cond_key(val);
                let is_strict = matches!(val, Value::Number(_));
                if is_strict {
                    strict_num_ok[word] |= bit;
                }
                if matches!(val, Value::Bool(_)) {
                    p_bool = true;
                }
                if matches!(val, Value::Error(_)) {
                    p_error = true;
                }
                match value_to_coerced_number(val) {
                    Ok(n) => {
                        if !is_strict {
                            p_coerced_non_strict = true;
                        }
                        coerced_nums[idx] = n;
                        coerced_ok[word] |= bit;
                        if n.is_finite() {
                            sorted_nums.push((super::functions::criteria_number(n), idx as u16));
                            if is_strict {
                                num_count += 1;
                                min_num = min_num.min(n);
                                max_num = max_num.max(n);
                                if all_exact_int {
                                    if n.fract() != 0.0 || n.abs() > EXACT as f64 {
                                        all_exact_int = false;
                                    } else {
                                        let w = n as i64;
                                        int_sum = int_sum.wrapping_add(w);
                                        int_abs_sum = int_abs_sum.saturating_add(w.unsigned_abs());
                                        if int_abs_sum > EXACT {
                                            all_exact_int = false;
                                        }
                                    }
                                }
                            }
                        } else {
                            p_non_finite = true;
                            all_exact_int = false;
                        }
                    }
                    Err(_) => {
                        p_non_num = true;
                        if !p_formatted_num_text
                            && let Value::Text(s) = val
                            && super::value::text_could_be_formatted_criteria_number(s)
                        {
                            p_formatted_num_text = true;
                        }
                    }
                }
            }
            if p_empty {
                p_non_num = true;
            }
            if !p_non_finite {
                sorted_nums.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            } else {
                sorted_nums.clear();
            }

            has_non_finite |= p_non_finite;
            has_non_num |= p_non_num;
            has_bool |= p_bool;
            has_error |= p_error;
            has_empty |= p_empty;
            has_coerced_non_strict |= p_coerced_non_strict;
            has_non_coerced_text |= p_formatted_num_text;

            pages.push(Arc::new(CondPage {
                slab: None,
                start_in_slab: start as u16,
                rows_in_page,
                has_formula: false,
                has_invalid_formula_cache: false,
                has_non_num: p_non_num,
                has_non_finite: p_non_finite,
                has_bool: p_bool,
                has_error: p_error,
                has_empty: p_empty,
                has_coerced_non_strict: p_coerced_non_strict,
                has_formatted_num_text: p_formatted_num_text,
                min_num,
                max_num,
                num_count,
                all_exact_int,
                int_sum,
                int_abs_sum,
                coerced_nums,
                coerced_ok,
                strict_num_ok,
                nonempty_mask,
                sorted_nums,
                overlay_texts: Some(overlay_texts),
                overlay_keys: Some(overlay_keys),
                page_text_dict: OnceLock::new(),
                page_typed_dict: OnceLock::new(),
            }));
        }

        Self {
            r1,
            r2,
            col,
            len,
            is_transient_overlay: false,
            has_formula: false,
            has_non_finite,
            has_non_num,
            has_bool,
            has_error,
            has_empty,
            has_coerced_non_strict,
            has_non_coerced_text,
            pages,
            page_offsets,
            sorted_nums: OnceLock::new(),
            text_dict: OnceLock::new(),
            typed_dict: OnceLock::new(),
            collated_text: OnceLock::new(),
            sorted_lower_texts: OnceLock::new(),
            sorted_collated_texts: OnceLock::new(),
        }
    }

    fn build_sorted_nums_full(pages: &[Arc<CondPage>], page_offsets: &[u32]) -> Arc<Vec<(f64, u32)>> {
        let total_nums: usize = pages.iter().map(|p| p.num_count as usize).sum();
        let mut nums = Vec::with_capacity(total_nums);
        for (page, &row_base) in pages.iter().zip(page_offsets.iter()) {
            for &(val, local) in &page.sorted_nums {
                nums.push((val, row_base + local as u32));
            }
        }
        nums.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Arc::new(nums)
    }

    /// O(N) linear streaming merge of `old_sorted` (dropping entries from changed/shrunk pages)
    /// with the pre-sorted entries from `changed_pages` (including appended tail pages),
    /// avoiding O(N log N) full re-sort!
    fn merge_sorted_nums_incremental(
        old_sorted: &[(f64, u32)],
        old_pages: &[Arc<CondPage>],
        pages: &[Arc<CondPage>],
        page_offsets: &[u32],
        changed_indices: &[usize],
        new_len: u32,
    ) -> Arc<Vec<(f64, u32)>> {
        let mut delta = Vec::with_capacity(changed_indices.len() * PAGE_ROWS as usize);
        for &idx in changed_indices {
            let base = page_offsets[idx];
            for &(val, local) in &pages[idx].sorted_nums {
                delta.push((val, base + local as u32));
            }
        }
        if changed_indices.len() > 1 {
            delta.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        }

        let mut out = Vec::with_capacity((new_len as usize).min(old_sorted.len() + delta.len() + 256));
        let mut di = 0usize;

        if changed_indices.len() == 1 {
            // Hot path: single edited or tail-grown page `[lo, hi)` -> branch-predicted filter + hoisted merge
            let idx = changed_indices[0];
            let lo = page_offsets[idx];
            let old_rows = old_pages.get(idx).map_or(0, |p| p.rows_in_page as u32);
            let hi = lo + (pages[idx].rows_in_page as u32).max(old_rows);
            let dlen = delta.len();
            if dlen == 0 {
                for &(ov, orow) in old_sorted {
                    if orow < new_len && (orow < lo || orow >= hi) {
                        out.push((ov, orow));
                    }
                }
            } else {
                let mut cur_dv = delta[0].0;
                let mut cur_dr = delta[0].1;
                for &(ov, orow) in old_sorted {
                    if orow >= new_len || (orow >= lo && orow < hi) {
                        continue;
                    }
                    while di < dlen
                        && (cur_dv < ov
                            || (cur_dv == ov
                                && cur_dv.total_cmp(&ov).then_with(|| cur_dr.cmp(&orow)).is_le()))
                    {
                        out.push((cur_dv, cur_dr));
                        di += 1;
                        if di < dlen {
                            cur_dv = delta[di].0;
                            cur_dr = delta[di].1;
                        }
                    }
                    out.push((ov, orow));
                }
            }
        } else {
            let mut changed_ranges: Vec<(u32, u32)> = changed_indices
                .iter()
                .map(|&idx| {
                    let lo = page_offsets[idx];
                    let old_rows = old_pages.get(idx).map_or(0, |p| p.rows_in_page as u32);
                    (lo, lo + (pages[idx].rows_in_page as u32).max(old_rows))
                })
                .collect();
            changed_ranges.sort_unstable();
            let in_changed = |row: u32| -> bool {
                let p = changed_ranges.partition_point(|&(_, hi)| hi <= row);
                p < changed_ranges.len() && row >= changed_ranges[p].0 && row < changed_ranges[p].1
            };
            for &(ov, orow) in old_sorted {
                if orow >= new_len || in_changed(orow) {
                    continue;
                }
                while di < delta.len() {
                    let (dv, drow) = delta[di];
                    if dv.total_cmp(&ov).then_with(|| drow.cmp(&orow)).is_le() {
                        out.push((dv, drow));
                        di += 1;
                    } else {
                        break;
                    }
                }
                out.push((ov, orow));
            }
        }

        if di < delta.len() {
            out.extend_from_slice(&delta[di..]);
        }
        Arc::new(out)
    }

    fn build_text_dict_full(pages: &[Arc<CondPage>], page_offsets: &[u32]) -> Option<Arc<TextDict>> {
        let mut raw: FxHashMap<Arc<str>, Vec<u32>> = FxHashMap::default();
        let mut dict_bytes = 0usize;
        for (page, &row_base) in pages.iter().zip(page_offsets.iter()) {
            let pdict = page.text_dict();
            for (txt, locals) in pdict {
                if let Some(list) = raw.get_mut(txt) {
                    list.extend(locals.iter().map(|&off| row_base + off as u32));
                } else {
                    dict_bytes += txt.len();
                    if raw.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                        return None;
                    }
                    let mut list = Vec::with_capacity(locals.len());
                    list.extend(locals.iter().map(|&off| row_base + off as u32));
                    raw.insert(txt.clone(), list);
                }
            }
        }
        let mut dict: TextDict = FxHashMap::with_capacity_and_hasher(raw.len(), FxBuildHasher);
        for (k, mut v) in raw {
            if !v.is_sorted() {
                v.sort_unstable();
            }
            dict.insert(k, Arc::new(v));
        }
        Some(Arc::new(dict))
    }

    /// Incrementally patch `old_dict` for ONLY the keys that changed inside `changed_indices`
    /// (including tail page growth/shrink), cloning only the outer map + CoW `Arc::make_mut`!
    fn patch_text_dict_incremental(
        old_dict: &TextDict,
        old_pages: &[Arc<CondPage>],
        old_offsets: &[u32],
        new_pages: &[Arc<CondPage>],
        page_offsets: &[u32],
        changed_indices: &[usize],
    ) -> Option<Arc<TextDict>> {
        let mut dict = old_dict.clone();
        let mut dict_bytes: usize = dict.keys().map(|k| k.len()).sum();

        // 0. If tail pages were shrunk away (`old_pages.len() > new_pages.len()`), truncate their rows
        if old_pages.len() > new_pages.len() {
            let cut_lo = old_offsets[new_pages.len()];
            for rem_idx in new_pages.len()..old_pages.len() {
                for txt in old_pages[rem_idx].text_dict().keys() {
                    if let Some(arc_list) = dict.get_mut(txt) {
                        let list = Arc::make_mut(arc_list);
                        let keep = list.partition_point(|&r| r < cut_lo);
                        if keep < list.len() {
                            list.truncate(keep);
                        }
                        if list.is_empty() {
                            dict_bytes = dict_bytes.saturating_sub(txt.len());
                            dict.remove(txt);
                        }
                    }
                }
            }
        }

        for &idx in changed_indices {
            let lo = page_offsets[idx];
            let new_pd = new_pages[idx].text_dict();

            if let Some(old_page) = old_pages.get(idx) {
                let hi = lo + (new_pages[idx].rows_in_page.max(old_page.rows_in_page)) as u32;
                let old_pd = old_page.text_dict();

                // 1. Handle keys present in old page that disappeared or changed local offsets
                for (txt, old_locals) in old_pd {
                    if new_pd.get(txt) == Some(old_locals) {
                        continue;
                    }
                    if let Some(arc_list) = dict.get_mut(txt) {
                        let list = Arc::make_mut(arc_list);
                        let start = list.partition_point(|&r| r < lo);
                        let end = list.partition_point(|&r| r < hi);
                        if let Some(new_locals) = new_pd.get(txt) {
                            list.splice(
                                start..end,
                                new_locals.iter().map(|&off| lo + off as u32),
                            );
                        } else {
                            list.drain(start..end);
                            if list.is_empty() {
                                dict_bytes = dict_bytes.saturating_sub(txt.len());
                                dict.remove(txt);
                            }
                        }
                    }
                }

                // 2. Handle keys newly added in new page
                for (txt, new_locals) in new_pd {
                    if old_pd.contains_key(txt) {
                        continue;
                    }
                    if let Some(arc_list) = dict.get_mut(txt) {
                        let list = Arc::make_mut(arc_list);
                        let pos = list.partition_point(|&r| r < lo);
                        list.splice(
                            pos..pos,
                            new_locals.iter().map(|&off| lo + off as u32),
                        );
                    } else {
                        dict_bytes += txt.len();
                        if dict.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                            return None;
                        }
                        let list: Vec<u32> = new_locals.iter().map(|&off| lo + off as u32).collect();
                        dict.insert(txt.clone(), Arc::new(list));
                    }
                }
            } else {
                // Newly appended tail page (`idx >= old_pages.len()`): pure O(1) back-extend!
                for (txt, new_locals) in new_pd {
                    if let Some(arc_list) = dict.get_mut(txt) {
                        let list = Arc::make_mut(arc_list);
                        list.extend(new_locals.iter().map(|&off| lo + off as u32));
                    } else {
                        dict_bytes += txt.len();
                        if dict.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                            return None;
                        }
                        let list: Vec<u32> = new_locals.iter().map(|&off| lo + off as u32).collect();
                        dict.insert(txt.clone(), Arc::new(list));
                    }
                }
            }
        }
        Some(Arc::new(dict))
    }

    #[inline]
    pub(crate) fn sorted_nums(&self) -> Option<Arc<Vec<(f64, u32)>>> {
        if self.has_non_finite {
            return None;
        }
        self.sorted_nums
            .get_or_init(|| Some(Self::build_sorted_nums_full(&self.pages, &self.page_offsets)))
            .clone()
    }

    #[inline]
    pub(crate) fn text_dict(&self) -> Option<Arc<TextDict>> {
        self.text_dict
            .get_or_init(|| Self::build_text_dict_full(&self.pages, &self.page_offsets))
            .clone()
    }

    fn build_typed_dict_full(
        pages: &[Arc<CondPage>],
        page_offsets: &[u32],
    ) -> Option<Arc<TypedTextDict>> {
        let mut raw: FxHashMap<CondKey, Vec<u32>> = FxHashMap::default();
        let mut dict_bytes = 0usize;
        for (page, &row_base) in pages.iter().zip(page_offsets.iter()) {
            let pdict = page.typed_dict();
            for (key, locals) in pdict {
                if let Some(list) = raw.get_mut(key) {
                    list.extend(locals.iter().map(|&off| row_base + off as u32));
                } else {
                    dict_bytes += cond_key_extra_bytes(key);
                    if raw.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                        return None;
                    }
                    let mut list = Vec::with_capacity(locals.len());
                    list.extend(locals.iter().map(|&off| row_base + off as u32));
                    raw.insert(key.clone(), list);
                }
            }
        }
        let mut dict: TypedTextDict = FxHashMap::with_capacity_and_hasher(raw.len(), FxBuildHasher);
        for (k, mut v) in raw {
            if !v.is_sorted() {
                v.sort_unstable();
            }
            dict.insert(k, Arc::new(v));
        }
        Some(Arc::new(dict))
    }

    fn patch_typed_dict_incremental(
        old_dict: &TypedTextDict,
        old_pages: &[Arc<CondPage>],
        old_offsets: &[u32],
        new_pages: &[Arc<CondPage>],
        page_offsets: &[u32],
        changed_indices: &[usize],
    ) -> Option<Arc<TypedTextDict>> {
        let mut dict = old_dict.clone();
        let mut dict_bytes: usize = dict.keys().map(cond_key_extra_bytes).sum();

        if old_pages.len() > new_pages.len() {
            let cut_lo = old_offsets[new_pages.len()];
            for rem_idx in new_pages.len()..old_pages.len() {
                for key in old_pages[rem_idx].typed_dict().keys() {
                    if let Some(arc_list) = dict.get_mut(key) {
                        let list = Arc::make_mut(arc_list);
                        let keep = list.partition_point(|&r| r < cut_lo);
                        if keep < list.len() {
                            list.truncate(keep);
                        }
                        if list.is_empty() {
                            dict_bytes = dict_bytes.saturating_sub(cond_key_extra_bytes(key));
                            dict.remove(key);
                        }
                    }
                }
            }
        }

        for &idx in changed_indices {
            let lo = page_offsets[idx];
            let new_pd = new_pages[idx].typed_dict();

            if let Some(old_page) = old_pages.get(idx) {
                let hi = lo + (new_pages[idx].rows_in_page.max(old_page.rows_in_page)) as u32;
                let old_pd = old_page.typed_dict();

                for (key, old_locals) in old_pd {
                    if new_pd.get(key) == Some(old_locals) {
                        continue;
                    }
                    if let Some(arc_list) = dict.get_mut(key) {
                        let list = Arc::make_mut(arc_list);
                        let start = list.partition_point(|&r| r < lo);
                        let end = list.partition_point(|&r| r < hi);
                        if let Some(new_locals) = new_pd.get(key) {
                            list.splice(
                                start..end,
                                new_locals.iter().map(|&off| lo + off as u32),
                            );
                        } else {
                            list.drain(start..end);
                            if list.is_empty() {
                                dict_bytes = dict_bytes.saturating_sub(cond_key_extra_bytes(key));
                                dict.remove(key);
                            }
                        }
                    }
                }

                for (key, new_locals) in new_pd {
                    if old_pd.contains_key(key) {
                        continue;
                    }
                    if let Some(arc_list) = dict.get_mut(key) {
                        let list = Arc::make_mut(arc_list);
                        let pos = list.partition_point(|&r| r < lo);
                        list.splice(
                            pos..pos,
                            new_locals.iter().map(|&off| lo + off as u32),
                        );
                    } else {
                        dict_bytes += cond_key_extra_bytes(key);
                        if dict.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                            return None;
                        }
                        let list: Vec<u32> = new_locals.iter().map(|&off| lo + off as u32).collect();
                        dict.insert(key.clone(), Arc::new(list));
                    }
                }
            } else {
                for (key, new_locals) in new_pd {
                    if let Some(arc_list) = dict.get_mut(key) {
                        let list = Arc::make_mut(arc_list);
                        list.extend(new_locals.iter().map(|&off| lo + off as u32));
                    } else {
                        dict_bytes += cond_key_extra_bytes(key);
                        if dict.len() >= 131_072 || dict_bytes > 16 * 1024 * 1024 {
                            return None;
                        }
                        let list: Vec<u32> = new_locals.iter().map(|&off| lo + off as u32).collect();
                        dict.insert(key.clone(), Arc::new(list));
                    }
                }
            }
        }
        Some(Arc::new(dict))
    }

    #[inline]
    pub(crate) fn typed_dict(&self) -> Option<Arc<TypedTextDict>> {
        self.typed_dict
            .get_or_init(|| Self::build_typed_dict_full(&self.pages, &self.page_offsets))
            .clone()
    }

    pub(crate) fn collated_text_rows(&self) -> Option<&CollatedRows<u32>> {
        self.collated_text.get_or_init(|| {
            let raw = self.typed_dict()?;
            Some(Arc::new(CollatedRows::new(raw.iter().filter_map(|(k, rows)| match k {
                CondKey::Text(s) => Some((s, rows.clone())),
                _ => None,
            }))))
        }).as_deref()
    }

    /// Unique lowercased text entries sorted lexicographically by UTF-8 string for O(log U + K)
    /// literal-prefix wildcard searches and literal-substring prefiltered wildcard scans (no 16k cliff).
    pub(crate) fn sorted_lower_texts(&self) -> Option<&[(Arc<str>, Arc<Vec<u32>>)]> {
        self.sorted_lower_texts
            .get_or_init(|| {
                let raw = self.typed_dict()?;
                let mut entries: Vec<(Arc<str>, Arc<Vec<u32>>)> = raw
                    .iter()
                    .filter_map(|(k, rows)| match k {
                        CondKey::Text(s) => Some((s.clone(), rows.clone())),
                        _ => None,
                    })
                    .collect();
                entries.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
                Some(Arc::new(entries))
            })
            .as_deref()
            .map(Vec::as_slice)
    }

    /// Unique text entries sorted by Excel collation key for O(log U) relational `<`/`<=`/`>`/`>=`
    /// text queries at arbitrary dictionary cardinality.
    pub(crate) fn sorted_collated_texts(&self) -> Option<&[(Box<[u8]>, Arc<Vec<u32>>)]> {
        self.sorted_collated_texts
            .get_or_init(|| {
                let raw = self.typed_dict()?;
                let mut entries: Vec<(Box<[u8]>, Arc<Vec<u32>>)> = raw
                    .iter()
                    .filter_map(|(k, rows)| match k {
                        CondKey::Text(s) => Some((
                            crate::collate::formula_text_key(s, false).into_boxed_slice(),
                            rows.clone(),
                        )),
                        _ => None,
                    })
                    .collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                Some(Arc::new(entries))
            })
            .as_deref()
            .map(Vec::as_slice)
    }

    #[inline]
    pub(crate) fn typed_key_at(&self, row_offset: usize) -> Option<CondKey> {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return Some(CondKey::Empty);
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        page.typed_key_at(local)
    }

    #[inline]
    pub(crate) fn cond_fvalue_at(&self, row_offset: usize) -> FValue {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return FValue::Empty;
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        page.cond_fvalue_at(local)
    }

    #[inline]
    pub(crate) fn lower_text_opt_at(&self, row_offset: usize, empty_arc: &Arc<str>) -> Option<Arc<str>> {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return Some(empty_arc.clone());
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        page.lower_text_opt_at(local, empty_arc)
    }

    #[inline]
    pub(crate) fn coerced_number_at(&self, row_offset: usize) -> Option<f64> {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let page = self.pages.get(p_idx)?;
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        ((page.coerced_ok[local >> 6] & (1u64 << (local & 63))) != 0)
            .then(|| page.coerced_nums[local])
    }

    #[inline]
    pub(crate) fn strict_number_opt_at(&self, row_offset: usize) -> Option<f64> {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let page = self.pages.get(p_idx)?;
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        ((page.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0)
            .then(|| page.coerced_nums[local])
    }

    #[inline]
    pub(crate) fn is_strict_num_at(&self, row_offset: usize) -> bool {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return false;
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        (page.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0
    }

    #[inline]
    pub(crate) fn strict_number_at(&self, row_offset: usize) -> f64 {
        self.strict_number_opt_at(row_offset).unwrap_or(0.0)
    }

    #[inline]
    pub(crate) fn is_non_empty_at(&self, row_offset: usize) -> bool {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return false;
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        (page.nonempty_mask[local >> 6] & (1u64 << (local & 63))) != 0
    }

    #[inline]
    pub(crate) fn has_coerced_num_at(&self, row_offset: usize) -> bool {
        let abs_row = self.r1 + row_offset as u32;
        let p_idx = ((abs_row >> 8) - (self.r1 >> 8)) as usize;
        let Some(page) = self.pages.get(p_idx) else {
            return false;
        };
        let local = (abs_row & 255) as usize - page.start_in_slab as usize;
        (page.coerced_ok[local >> 6] & (1u64 << (local & 63))) != 0
    }

    fn approx_bytes(&self) -> usize {
        self.pages.len() * (std::mem::size_of::<CondPage>() + 256 * 24)
            + self
                .sorted_nums
                .get()
                .and_then(|o| o.as_ref())
                .map_or(0, |v| v.capacity() * 16)
            + self
                .text_dict
                .get()
                .and_then(|o| o.as_ref())
                .map_or(0, |m| m.capacity() * 48 + self.len * 4)
            + self
                .typed_dict
                .get()
                .and_then(|o| o.as_ref())
                .map_or(0, |m| m.capacity() * 56 + self.len * 4)
    }
}

pub(crate) type ApproxPosResult = (Option<Arc<Vec<usize>>>, bool);
pub(crate) type XLookupSortedIndex = Arc<Vec<(FValue, usize, usize)>>;

const MAX_APPROX_BYTES: usize = 128 * 1024 * 1024;
const MAX_APPROX_COLS: usize = 32;

#[inline]
fn approx_bytes_limit() -> usize {
    #[cfg(test)]
    {
        crate::capacity::expansion_cost::limit("approx.bytes", MAX_APPROX_BYTES)
    }
    #[cfg(not(test))]
    {
        MAX_APPROX_BYTES
    }
}

/// Persistent single-column cache for approximate lookups (`VLOOKUP(..., TRUE)`, `MATCH(..., 1/-1)`,
/// `LOOKUP`, and `XLOOKUP`/`XMATCH` approximate & binary modes).
/// Validated across unrelated sheet edits via `Arc::ptr_eq` on 256-row `ColSlab`s!
#[derive(Debug)]
pub(crate) struct SharedApproxCol {
    pub len: usize,
    pub has_formula: bool,
    slabs: Vec<Option<Arc<ColSlab>>>,
    pub data: Arc<Vec<FValue>>,
    num_pos: OnceLock<ApproxPosResult>,
    text_pos: OnceLock<ApproxPosResult>,
    bool_pos: OnceLock<ApproxPosResult>,
    any_pos: OnceLock<ApproxPosResult>,
    xlookup_sorted: OnceLock<XLookupSortedIndex>,
    owner: std::sync::Weak<SharedLookupState>,
}

impl SharedApproxCol {
    pub(super) fn positions_for_kind(
        &self,
        kind: super::functions::LookupKind,
    ) -> &ApproxPosResult {
        let slot = match kind {
            super::functions::LookupKind::Number => &self.num_pos,
            super::functions::LookupKind::Text => &self.text_pos,
            super::functions::LookupKind::Bool => &self.bool_pos,
            super::functions::LookupKind::AnyNonError => &self.any_pos,
        };
        let was_init = slot.get().is_some();
        let res = slot.get_or_init(|| {
            let (p, desc) = kind.positions_with_desc_sorted(&self.data, self.len, 1);
            (p.map(Arc::new), desc)
        });
        if !was_init {
            self.sync_owner_approx_bytes();
        }
        res
    }

    pub(crate) fn xlookup_sorted(&self) -> &XLookupSortedIndex {
        let was_init = self.xlookup_sorted.get().is_some();
        let res = self.xlookup_sorted.get_or_init(|| {
            Arc::new(super::functions::xlookup_build_sorted_index(
                &self.data,
                self.len,
                1,
            ))
        });
        if !was_init {
            self.sync_owner_approx_bytes();
        }
        res
    }

    fn sync_owner_approx_bytes(&self) {
        let Some(state) = self.owner.upgrade() else {
            return;
        };
        let Ok(mut guard) = state.caches.lock() else {
            return;
        };
        let max_bytes = approx_bytes_limit();
        let mut target_pos = None;
        for (idx, entry) in guard.approx.iter_mut().enumerate() {
            if std::ptr::eq(Arc::as_ptr(&entry.col), self as *const SharedApproxCol) {
                entry.bytes = entry.col.approx_bytes();
                target_pos = Some(idx);
                break;
            }
        }
        let Some(pos) = target_pos else {
            return;
        };
        if guard.approx[pos].bytes > max_bytes {
            guard.approx.remove(pos);
            return;
        }
        if let Some(updated) = guard.approx.remove(pos) {
            guard.approx.push_back(updated);
        }
        while guard.approx.len() > 1
            && guard.approx.iter().map(|e| e.bytes).sum::<usize>() > max_bytes
        {
            guard.approx.pop_front();
        }
    }

    fn slabs_match(&self, slabs: &[Option<Arc<ColSlab>>]) -> bool {
        self.slabs.len() == slabs.len()
            && self
                .slabs
                .iter()
                .zip(slabs.iter())
                .all(|(a, b)| match (a, b) {
                    (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                    (None, None) => true,
                    _ => false,
                })
    }

    fn approx_bytes(&self) -> usize {
        let pos_bytes = |cell: &OnceLock<ApproxPosResult>| {
            cell.get()
                .and_then(|(p, _)| p.as_ref())
                .map_or(0, |v| v.capacity() * std::mem::size_of::<usize>())
        };
        self.len * std::mem::size_of::<FValue>()
            + self.slabs.capacity() * std::mem::size_of::<Option<Arc<ColSlab>>>()
            + pos_bytes(&self.num_pos)
            + pos_bytes(&self.text_pos)
            + pos_bytes(&self.bool_pos)
            + pos_bytes(&self.any_pos)
            + self
                .xlookup_sorted
                .get()
                .map_or(0, |v| v.capacity() * std::mem::size_of::<(FValue, usize, usize)>())
    }
}

#[inline]
fn value_to_fvalue_fast(v: &Value) -> FValue {
    match v {
        Value::Empty => FValue::Empty,
        Value::Number(n) => FValue::Number(*n),
        Value::Text(s) => FValue::text(s.clone()),
        Value::Bool(b) => FValue::Bool(*b),
        Value::Error(e) => FValue::Error(*e),
    }
}

#[derive(Debug)]
struct ApproxEntry {
    version: CellVersion,
    key: RangeKey,
    bytes: usize,
    col: Arc<SharedApproxCol>,
}

#[derive(Debug)]
struct CondEntry {
    version: CellVersion,
    key: RangeKey,
    bytes: usize,
    col: Arc<SharedCondColumn>,
}

#[derive(Debug)]
struct OrderedEntry {
    val_range: Option<RangeKey>,
    cond_range: RangeKey,
    need_minmax: bool,
    cond_col: Arc<SharedCondColumn>,
    val_col: Option<Arc<SharedCondColumn>>,
    built: Arc<super::conditional_index::BuiltOrdered>,
}

#[derive(Debug)]
struct GroupedEntry {
    val_range: Option<RangeKey>,
    cond_ranges: Vec<RangeKey>,
    numeric: Vec<bool>,
    cond_cols: Vec<Arc<SharedCondColumn>>,
    val_col: Option<Arc<SharedCondColumn>>,
    built: Arc<super::functions::BuiltGroups>,
}

pub(crate) type ExtLookupCacheKey = (usize, i64, i64, i64, i64, bool);

#[derive(Debug)]
struct ExtLookupEntry {
    source: std::sync::Weak<std::collections::BTreeMap<(usize, u32, u32), Value>>,
    key: ExtLookupCacheKey,
    bytes: usize,
    index: Index,
}

#[derive(Debug)]
struct ExtBoundsEntry {
    source: std::sync::Weak<std::collections::BTreeMap<(usize, u32, u32), Value>>,
    slot: usize,
    bounds: (u32, u32),
}

#[derive(Debug, Default)]
struct InnerCaches {
    exact: VecDeque<Entry>,
    approx: VecDeque<ApproxEntry>,
    ext_exact: VecDeque<ExtLookupEntry>,
    ext_bounds: VecDeque<ExtBoundsEntry>,
    cond: VecDeque<CondEntry>,
    ordered: VecDeque<OrderedEntry>,
    grouped: VecDeque<GroupedEntry>,
    recalc_dynamic_watches: Option<(
        Vec<crate::store::CellVersion>,
        Arc<FxHashMap<super::deps::CellKey, super::deps::DynamicWatch>>,
        crate::model::DateSystem,
        i64,
    )>,
}

const BUILD_MU_SHARDS: usize = 16;

#[derive(Debug)]
struct SharedLookupState {
    caches: Mutex<InnerCaches>,
    /// Per-column sharded single-flight mutexes (`col & 15`): prevents thundering-herd
    /// duplicate builds on the same column while letting independent columns build in parallel.
    build_mu: [Mutex<()>; BUILD_MU_SHARDS],
}

impl Default for SharedLookupState {
    fn default() -> Self {
        Self {
            caches: Mutex::new(InnerCaches::default()),
            build_mu: std::array::from_fn(|_| Mutex::new(())),
        }
    }
}

#[cfg(test)]
pub(super) struct AllBuildMuGuard<'a> {
    _guards: Vec<std::sync::MutexGuard<'a, ()>>,
}

fn insert_exact_entry(
    exact: &mut VecDeque<Entry>,
    entry: Entry,
    max_entries: usize,
    max_bytes: usize,
) {
    // Keep at most 2 snapshots per `full_key` (latest + 1 prior snapshot for concurrent/test
    // readers), preventing repeated edits on one table from filling all slots and evicting
    // other lookup columns!
    const MAX_PER_KEY: usize = 2;
    let key = entry.key;
    let mut same_key_count = exact.iter().filter(|e| e.key == key).count();
    while same_key_count >= MAX_PER_KEY {
        if let Some(pos) = exact.iter().position(|e| e.key == key) {
            exact.remove(pos);
            same_key_count -= 1;
        } else {
            break;
        }
    }
    let bytes = entry.bytes;
    while !exact.is_empty()
        && (exact.len() >= max_entries
            || bytes + exact.iter().map(|e| e.bytes).sum::<usize>() > max_bytes)
    {
        exact.pop_front();
    }
    if bytes <= max_bytes {
        exact.push_back(entry);
    }
}

/// Owned by the sheet; clones can reuse immutable results, including from another worker.
/// CellVersion distinguishes divergent edits to cloned snapshots, not just a revision counter.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedLookup(Arc<SharedLookupState>);

impl SharedLookup {
    #[cfg(test)]
    pub(super) fn lock_build_mu_for_test(&self) -> AllBuildMuGuard<'_> {
        let _guards = self.0.build_mu.iter().map(|m| m.lock().unwrap()).collect();
        AllBuildMuGuard { _guards }
    }

    #[cfg(test)]
    pub(super) fn lock_build_mu_col_for_test(&self, col: u32) -> std::sync::MutexGuard<'_, ()> {
        self.0.build_mu[(col as usize) & (BUILD_MU_SHARDS - 1)]
            .lock()
            .unwrap()
    }

    pub(super) fn get(&self, sheet: &crate::Sheet, key: Key) -> Option<Index> {
        let mut candidates: Vec<(Keys, Index)> = Vec::new();
        {
            let mut guard = self.0.caches.lock().ok()?;
            if let Some(pos) = guard.exact.iter().rposition(|e| {
                e.key == key && !e.has_formula && e.version == *sheet.cell_version()
            }) {
                let entry = guard.exact.remove(pos)?;
                let hit = entry.index.clone();
                guard.exact.push_back(entry);
                return Some(hit);
            }
            for entry in guard.exact.iter().rev() {
                if e_matches_plain_key(entry, key) {
                    candidates.push((entry.inputs.clone(), entry.index.clone()));
                    if candidates.len() >= 2 {
                        break;
                    }
                }
            }
        }
        // Validate slabs/row cells OUTSIDE `caches.lock()` so concurrent readers are never blocked.
        for (inputs, index) in candidates {
            if inputs.matches_with_slabs(sheet, key, false, None) {
                if let Ok(mut guard) = self.0.caches.lock()
                    && let Some(pos) = guard
                        .exact
                        .iter()
                        .rposition(|e| e.key == key && Arc::ptr_eq(&e.index, &index))
                {
                    let mut entry = guard.exact.remove(pos).unwrap();
                    entry.version = sheet.cell_version().clone();
                    guard.exact.push_back(entry);
                }
                return Some(index);
            }
        }
        None
    }

    pub(super) fn insert(&self, sheet: &crate::Sheet, key: Key, index: Index) {
        const BYTES: usize = 256 * 1024 * 1024;
        const MAX_ENTRIES: usize = 64;
        let version = sheet.cell_version();
        let inputs = Keys::capture(sheet, key);
        let bytes = inputs.bytes() + index.heap_bytes();
        if bytes > BYTES {
            return;
        }
        let Ok(mut guard) = self.0.caches.lock() else {
            return;
        };
        if guard
            .exact
            .iter()
            .any(|e| e.version == *version && e.key == key)
        {
            return;
        }
        insert_exact_entry(
            &mut guard.exact,
            Entry {
                inputs,
                version: version.clone(),
                key,
                has_formula: false,
                bytes,
                index,
            },
            MAX_ENTRIES,
            BYTES,
        );
    }

    pub(crate) fn set_recalc_dynamic_watches(
        &self,
        versions: Vec<crate::store::CellVersion>,
        watches: Arc<FxHashMap<super::deps::CellKey, super::deps::DynamicWatch>>,
        ctx: super::functions::EvalCtx,
    ) {
        if let Ok(mut guard) = self.0.caches.lock() {
            let day = ctx
                .now_snapshot
                .filter(|v| v.is_finite())
                .map_or(0, |v| v.floor() as i64);
            guard.recalc_dynamic_watches = Some((versions, watches, ctx.date_system, day));
        }
    }

    #[cfg(test)]
    pub(crate) fn get_recalc_dynamic_watches(
        &self,
        wb: &crate::Workbook,
    ) -> Option<Arc<FxHashMap<super::deps::CellKey, super::deps::DynamicWatch>>> {
        self.recalc_snapshot(wb).map(|(watches, _)| watches)
    }

    /// Calculation day and dynamic reads belong to the very same accepted
    /// calculation. A superseded clone cannot certify a different book.
    pub(super) fn recalc_snapshot(
        &self,
        wb: &crate::Workbook,
    ) -> Option<(
        Arc<FxHashMap<super::deps::CellKey, super::deps::DynamicWatch>>,
        i64,
    )> {
        let guard = self.0.caches.lock().ok()?;
        let (versions, watches, epoch, day) = guard.recalc_dynamic_watches.as_ref()?;
        if *epoch != wb.date_system || versions.len() != wb.sheets.len() {
            return None;
        }
        for (v, sh) in versions.iter().zip(wb.sheets.iter()) {
            if *v != *sh.cell_version() {
                return None;
            }
        }
        Some((watches.clone(), *day))
    }

    /// Returns true if a warm `SharedCondColumn` (even from a prior snapshot or prior tail length)
    /// exists on the same `(sheet, r1, col)`.
    pub(crate) fn has_cond_column(&self, range: RangeKey) -> bool {
        self.0.caches.lock().ok().is_some_and(|g| {
            g.cond.iter().any(|e| {
                e.key == range
                    || (e.key.0 == range.0
                        && e.key.1 == range.1
                        && e.key.2 == range.2
                        && e.key.4 == range.4)
            })
        })
    }

    /// Persistent `BuiltOrdered` lookup/patcher across recalc passes!
    /// - 0ns `Arc::clone` when `cond_sc` and `val_sc` match by `Arc::ptr_eq`;
    /// - O(changed_rows * log M + blocks) delta patch when `cond_sc` is unchanged and `<= 4` `val_sc` pages changed;
    /// - Zero-sort `build_from_cond` otherwise.
    pub(crate) fn get_or_build_ordered_persistent(
        &self,
        val_range: Option<RangeKey>,
        cond_range: RangeKey,
        need_minmax: bool,
        cond_sc: &Arc<SharedCondColumn>,
        val_sc: Option<&Arc<SharedCondColumn>>,
    ) -> Option<Arc<super::conditional_index::BuiltOrdered>> {
        const MAX_ORDERED: usize = 48;
        let can_persist = !cond_sc.is_transient_overlay
            && val_sc.is_none_or(|v| !v.is_transient_overlay);

        let mut patch_base: Option<(
            Arc<SharedCondColumn>,
            Arc<super::conditional_index::BuiltOrdered>,
        )> = None;

        if let Ok(mut guard) = self.0.caches.lock() {
            if let Some(pos) = guard.ordered.iter().rposition(|e| {
                e.val_range == val_range
                    && e.cond_range == cond_range
                    && e.need_minmax == need_minmax
                    && Arc::ptr_eq(&e.cond_col, cond_sc)
                    && match (&e.val_col, val_sc) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    }
            }) {
                let entry = guard.ordered.remove(pos).unwrap();
                let hit = entry.built.clone();
                guard.ordered.push_back(entry);
                return Some(hit);
            }
            if let Some(new_vc) = val_sc
                && let Some(prev) = guard.ordered.iter().rev().find(|e| {
                    e.cond_range == cond_range
                        && e.need_minmax == need_minmax
                        && e.val_range.is_some_and(|ovr| {
                            ovr.0 == val_range.unwrap().0
                                && ovr.1 == val_range.unwrap().1
                                && ovr.2 == val_range.unwrap().2
                                && ovr.4 == val_range.unwrap().4
                        })
                        && Arc::ptr_eq(&e.cond_col, cond_sc)
                        && e.val_col.as_ref().is_some_and(|ovc| ovc.len == new_vc.len)
                })
                && let Some(ref old_vc) = prev.val_col
            {
                patch_base = Some((old_vc.clone(), prev.built.clone()));
            }
        }

        let built = if let Some((old_vc, prev_built)) = patch_base
            && let Some(new_vc) = val_sc
            && let Some(patched) =
                prev_built.try_patch_values_from_cond(cond_sc, &old_vc, new_vc, need_minmax)
        {
            Arc::new(patched)
        } else {
            Arc::new(super::conditional_index::BuiltOrdered::build_from_cond(
                cond_sc,
                val_sc.map(Arc::as_ref),
                need_minmax,
            )?)
        };

        if can_persist && let Ok(mut guard) = self.0.caches.lock() {
            guard.ordered.retain(|e| {
                !(e.val_range == val_range
                    && e.cond_range == cond_range
                    && e.need_minmax == need_minmax)
            });
            while guard.ordered.len() >= MAX_ORDERED {
                guard.ordered.pop_front();
            }
            guard.ordered.push_back(OrderedEntry {
                val_range,
                cond_range,
                need_minmax,
                cond_col: cond_sc.clone(),
                val_col: val_sc.cloned(),
                built: built.clone(),
            });
        }
        Some(built)
    }

    /// Persistent `BuiltGroups` lookup across recalc passes via `SharedCondColumn` `Arc::ptr_eq`!
    pub(crate) fn get_grouped_persistent(
        &self,
        val_range: Option<RangeKey>,
        cond_ranges: &[RangeKey],
        numeric: &[bool],
        cond_cols: &[Arc<SharedCondColumn>],
        val_col: Option<&Arc<SharedCondColumn>>,
    ) -> Option<Arc<super::functions::BuiltGroups>> {
        let mut guard = self.0.caches.lock().ok()?;
        let pos = guard.grouped.iter().rposition(|e| {
            e.val_range == val_range
                && e.cond_ranges == cond_ranges
                && e.numeric == numeric
                && e.cond_cols.len() == cond_cols.len()
                && e.cond_cols
                    .iter()
                    .zip(cond_cols.iter())
                    .all(|(a, b)| Arc::ptr_eq(a, b))
                && match (&e.val_col, val_col) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
        })?;
        let entry = guard.grouped.remove(pos)?;
        let hit = entry.built.clone();
        guard.grouped.push_back(entry);
        Some(hit)
    }

    pub(crate) fn put_grouped_persistent(
        &self,
        val_range: Option<RangeKey>,
        cond_ranges: Vec<RangeKey>,
        numeric: Vec<bool>,
        cond_cols: Vec<Arc<SharedCondColumn>>,
        val_col: Option<Arc<SharedCondColumn>>,
        built: Arc<super::functions::BuiltGroups>,
    ) {
        const MAX_GROUPED: usize = 32;
        if cond_cols.iter().any(|c| c.is_transient_overlay)
            || val_col.as_ref().is_some_and(|v| v.is_transient_overlay)
        {
            return;
        }
        let Ok(mut guard) = self.0.caches.lock() else {
            return;
        };
        guard.grouped.retain(|e| {
            !(e.val_range == val_range
                && e.cond_ranges == cond_ranges
                && e.numeric == numeric)
        });
        while guard.grouped.len() >= MAX_GROUPED
            || guard.grouped.iter().map(|e| e.built.map.len()).sum::<usize>() + built.map.len()
                > 262_144
        {
            if guard.grouped.pop_front().is_none() {
                break;
            }
        }
        guard.grouped.push_back(GroupedEntry {
            val_range,
            cond_ranges,
            numeric,
            cond_cols,
            val_col,
            built,
        });
    }

    /// Acquire the per-column sharded single-flight `build_mu` lock:
    /// - Interactive passes (`deadline.is_some()`) use non-blocking `try_lock()` so the UI thread
    ///   never stalls behind a background worker's multi-hundred-thousand-row index build.
    /// - Background/unbudgeted passes (`deadline.is_none()`) block normally to prevent duplicate builds.
    #[inline]
    fn acquire_build_mu(
        &self,
        col: u32,
        eval_scope: &LookupEvalScope<'_>,
    ) -> Option<std::sync::MutexGuard<'_, ()>> {
        let mu = &self.0.build_mu[(col as usize) & (BUILD_MU_SHARDS - 1)];
        if eval_scope.deadline.is_some() {
            if eval_scope.is_cancelled() {
                return None;
            }
            mu.try_lock().ok()
        } else {
            mu.lock().ok()
        }
    }

    /// Persistent external-link lookup cache keyed by `Weak<BTreeMap>` identity from
    /// `ExternalCache.0`: because `ExternalCache::insert` uses `Arc::make_mut` (which clones
    /// whenever `weak_count > 0`), `Weak::upgrade() + Arc::ptr_eq` is O(1) and 100% sound!
    pub(crate) fn get_ext_lookup(
        &self,
        source: &Arc<std::collections::BTreeMap<(usize, u32, u32), Value>>,
        key: ExtLookupCacheKey,
    ) -> Option<Index> {
        let mut guard = self.0.caches.lock().ok()?;
        let pos = guard.ext_exact.iter().rposition(|e| {
            e.key == key && e.source.upgrade().is_some_and(|a| Arc::ptr_eq(&a, source))
        })?;
        let entry = guard.ext_exact.remove(pos)?;
        let hit = entry.index.clone();
        guard.ext_exact.push_back(entry);
        Some(hit)
    }

    pub(crate) fn put_ext_lookup(
        &self,
        source: &Arc<std::collections::BTreeMap<(usize, u32, u32), Value>>,
        key: ExtLookupCacheKey,
        index: Index,
    ) {
        const MAX_EXT_ENTRIES: usize = 32;
        const MAX_EXT_BYTES: usize = 128 * 1024 * 1024;
        let bytes = index.heap_bytes();
        if bytes > MAX_EXT_BYTES {
            return;
        }
        let Ok(mut guard) = self.0.caches.lock() else {
            return;
        };
        guard.ext_exact.retain(|e| e.source.strong_count() > 0);
        if guard.ext_exact.iter().any(|e| {
            e.key == key && e.source.upgrade().is_some_and(|a| Arc::ptr_eq(&a, source))
        }) {
            return;
        }
        while !guard.ext_exact.is_empty()
            && (guard.ext_exact.len() >= MAX_EXT_ENTRIES
                || bytes + guard.ext_exact.iter().map(|e| e.bytes).sum::<usize>() > MAX_EXT_BYTES)
        {
            guard.ext_exact.pop_front();
        }
        guard.ext_exact.push_back(ExtLookupEntry {
            source: Arc::downgrade(source),
            key,
            bytes,
            index,
        });
    }

    pub(crate) fn get_ext_bounds(
        &self,
        source: &Arc<std::collections::BTreeMap<(usize, u32, u32), Value>>,
        slot: usize,
    ) -> Option<(u32, u32)> {
        let guard = self.0.caches.lock().ok()?;
        guard
            .ext_bounds
            .iter()
            .rev()
            .find(|e| e.slot == slot && e.source.upgrade().is_some_and(|a| Arc::ptr_eq(&a, source)))
            .map(|e| e.bounds)
    }

    pub(crate) fn put_ext_bounds(
        &self,
        source: &Arc<std::collections::BTreeMap<(usize, u32, u32), Value>>,
        slot: usize,
        bounds: (u32, u32),
    ) {
        const MAX_EXT_BOUNDS: usize = 64;
        let Ok(mut guard) = self.0.caches.lock() else {
            return;
        };
        guard.ext_bounds.retain(|e| e.source.strong_count() > 0);
        if guard.ext_bounds.iter().any(|e| {
            e.slot == slot && e.source.upgrade().is_some_and(|a| Arc::ptr_eq(&a, source))
        }) {
            return;
        }
        while guard.ext_bounds.len() >= MAX_EXT_BOUNDS {
            guard.ext_bounds.pop_front();
        }
        guard.ext_bounds.push_back(ExtBoundsEntry {
            source: Arc::downgrade(source),
            slot,
            bounds,
        });
    }

    /// Commit an already-built vertical lookup index (e.g. from a converged formula-column recalc
    /// pass) directly into `SharedLookup` after `write_back` has updated `sheet`'s slabs, so the
    /// next edit/recalc gets an instant O(1) hit or O(changed_rows) incremental patch!
    pub(crate) fn commit_vertical_after_writeback(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        index: Index,
    ) {
        const BYTES: usize = 256 * 1024 * 1024;
        const MAX_ENTRIES: usize = 64;

        let (_, r1_i, c1_i, r2_i, c2_i) = range;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i || (r2_i - r1_i) < 255 {
            return;
        }
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let full_key: Key = (range, true);
        let version = sheet.cell_version();
        let mut prev_pages: Option<Arc<Vec<PageKeyRecord>>> = None;
        if let Ok(guard) = self.0.caches.lock() {
            for e in guard.exact.iter().rev() {
                if e.key == full_key {
                    if e.version == *version {
                        return;
                    }
                    if prev_pages.is_none()
                        && let Keys::Column { pages, .. } = &e.inputs
                    {
                        prev_pages = Some(pages.clone());
                    }
                }
            }
        }
        let Ok(_build_guard) = self.0.build_mu[(col as usize) & (BUILD_MU_SHARDS - 1)].lock()
        else {
            return;
        };
        let slabs = column_slabs(sheet, r1, r2, col);
        let first_page = r1 / PAGE_ROWS;
        let mut pages = Vec::with_capacity(slabs.len());
        let mut has_formula = false;
        let old_slice = prev_pages
            .as_deref()
            .filter(|p| p.len() == slabs.len());
        for (idx, slab) in slabs.iter().enumerate() {
            if let Some(old_p) = old_slice.and_then(|s| s.get(idx))
                && old_p.overlay_keys.is_none()
                && !old_p.has_invalid_formula_cache
                && match (&old_p.slab, slab) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
            {
                has_formula |= old_p.has_formula;
                pages.push(old_p.clone());
                continue;
            }
            let rec = build_page_key_record(first_page + idx as u32, r1, r2, slab.as_ref());
            if rec.has_invalid_formula_cache {
                return;
            }
            has_formula |= rec.has_formula;
            pages.push(rec);
        }
        let inputs = Keys::Column {
            r1,
            r2,
            col,
            has_formula,
            pages: Arc::new(pages),
        };
        let bytes = inputs.bytes() + index.heap_bytes();
        if bytes <= BYTES
            && let Ok(mut guard) = self.0.caches.lock()
        {
            if guard
                .exact
                .iter()
                .any(|e| e.key == full_key && e.version == *version)
            {
                return;
            }
            insert_exact_entry(
                &mut guard.exact,
                Entry {
                    inputs,
                    version: version.clone(),
                    key: full_key,
                    has_formula,
                    bytes,
                    index,
                },
                MAX_ENTRIES,
                BYTES,
            );
        }
    }

    /// Persistent single-column cache for approximate lookups (`VLOOKUP(..., TRUE)`, `MATCH(..., 1/-1)`,
    /// `LOOKUP`, and `XLOOKUP`/`XMATCH` approximate & binary modes).
    pub(crate) fn get_or_build_approx_col(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        eval_scope: &LookupEvalScope<'_>,
    ) -> Option<(Arc<SharedApproxCol>, usize)> {
        let max_approx_bytes = approx_bytes_limit();

        let (si, r1_i, c1_i, r2_i, c2_i) = range;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
            return None;
        }
        if eval_scope.is_cancelled() {
            return None;
        }
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let len = (r2 - r1 + 1) as usize;
        if !(256..=1_048_576).contains(&len) {
            return None;
        }
        let is_scoped = eval_scope.is_scoped();
        let has_dirty_in_range =
            eval_scope.has_dirty_scope() && eval_scope.col_range_has_dirty(si, r1, r2, col);
        if has_dirty_in_range {
            return None;
        }
        let allow_formulas = is_scoped && !eval_scope.overlay_all_formulas;

        // 1. Fast path under short lock (NO slab scans while holding `caches.lock()`).
        let mut candidates: Vec<Arc<SharedApproxCol>> = Vec::new();
        if let Ok(mut guard) = self.0.caches.lock() {
            if let Some(pos) = guard.approx.iter().rposition(|e| {
                e.key == range
                    && (!e.col.has_formula || allow_formulas)
                    && e.version == *sheet.cell_version()
            }) {
                let entry = guard.approx.remove(pos).unwrap();
                let hit = entry.col.clone();
                guard.approx.push_back(entry);
                return Some((hit, 0));
            }
            for entry in guard.approx.iter().rev() {
                if entry.key == range && (!entry.col.has_formula || allow_formulas) {
                    candidates.push(entry.col.clone());
                    if candidates.len() >= 2 {
                        break;
                    }
                }
            }
        }
        let mut precomputed_slabs: Option<Vec<Option<Arc<ColSlab>>>> = None;
        if !candidates.is_empty() {
            let slabs = column_slabs(sheet, r1, r2, col);
            for cand in candidates {
                if cand.slabs_match(&slabs) {
                    if let Ok(mut guard) = self.0.caches.lock()
                        && let Some(pos) = guard
                            .approx
                            .iter()
                            .rposition(|e| e.key == range && Arc::ptr_eq(&e.col, &cand))
                    {
                        let mut entry = guard.approx.remove(pos).unwrap();
                        entry.version = sheet.cell_version().clone();
                        guard.approx.push_back(entry);
                    }
                    return Some((cand, 0));
                }
            }
            precomputed_slabs = Some(slabs);
        }

        let _build_guard = self.acquire_build_mu(col, eval_scope)?;
        if let Ok(mut guard) = self.0.caches.lock()
            && let Some(pos) = guard.approx.iter().rposition(|e| {
                e.key == range
                    && (!e.col.has_formula || allow_formulas)
                    && e.version == *sheet.cell_version()
            })
        {
            let entry = guard.approx.remove(pos).unwrap();
            let hit = entry.col.clone();
            guard.approx.push_back(entry);
            return Some((hit, 0));
        }

        let slabs = precomputed_slabs.unwrap_or_else(|| column_slabs(sheet, r1, r2, col));
        let first_page = r1 / PAGE_ROWS;
        let any_formula_slab = slabs
            .iter()
            .enumerate()
            .any(|(idx, s)| slab_has_formula(s.as_ref(), first_page + idx as u32, r1, r2));
        if any_formula_slab && !allow_formulas {
            return None;
        }

        let mut data = Vec::with_capacity(len);
        let mut has_formula = false;
        for (idx, slab) in slabs.iter().enumerate() {
            if (idx & 31) == 31 && eval_scope.is_cancelled() {
                return None;
            }
            let page_idx = first_page + idx as u32;
            let base = page_idx * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let end = ((r2 - base) as usize + 1).min(PAGE_ROWS as usize);
            let rows_in_page = end.saturating_sub(start);
            match slab.as_deref() {
                None => data.resize(data.len() + rows_in_page, FValue::Empty),
                Some(ColSlab::Numbers(ns)) => {
                    let slice_end = end.min(ns.len());
                    if start < slice_end {
                        if let Some(slice) = ns.contiguous_slice(start, slice_end) {
                            data.extend(slice.iter().map(|&n| FValue::Number(n)));
                        } else {
                            for ro in start..slice_end {
                                if let Some(n) = ns.get(ro as u32) {
                                    data.push(FValue::Number(n));
                                } else {
                                    data.push(FValue::Empty);
                                }
                            }
                        }
                    }
                    if slice_end < end {
                        data.resize(data.len() + (end - slice_end.max(start)), FValue::Empty);
                    }
                }
                Some(ColSlab::Values(vs)) => {
                    let slice_end = end.min(vs.len());
                    if start < slice_end {
                        if let Some((codes, raw_dict)) = vs.dict_text() {
                            for &code in &codes[start..slice_end] {
                                data.push(value_to_fvalue_fast(&raw_dict[code as usize]));
                            }
                        } else if let Some(ex) = vs.numeric_with_exceptions() {
                            let base_len = data.len();
                            if let Some(slice) = ex.nums.contiguous_slice(start, slice_end) {
                                data.extend(slice.iter().map(|&n| FValue::Number(n)));
                            } else {
                                for ro in start..slice_end {
                                    if let Some(n) = ex.nums.get(ro as u32) {
                                        data.push(FValue::Number(n));
                                    } else {
                                        data.push(FValue::Empty);
                                    }
                                }
                            }
                            for &(ro, ref v) in &ex.exceptions {
                                let r = ro as usize;
                                if r >= start && r < slice_end {
                                    data[base_len + (r - start)] = value_to_fvalue_fast(v);
                                }
                            }
                        } else {
                            for ro in start..slice_end {
                                match vs.get_val_cow(ro) {
                                    Some(v) => data.push(value_to_fvalue_fast(v.as_ref())),
                                    None => data.push(FValue::Empty),
                                }
                            }
                        }
                    }
                    if slice_end < end {
                        data.resize(data.len() + (end - slice_end.max(start)), FValue::Empty);
                    }
                }
                Some(ColSlab::Mixed(cs)) => {
                    let slice_end = end.min(cs.len());
                    if start < slice_end {
                        if let Some(ex) = cs.numeric_with_exceptions() {
                            let base_len = data.len();
                            if let Some(slice) = ex.nums.contiguous_slice(start, slice_end) {
                                data.extend(slice.iter().map(|&n| FValue::Number(n)));
                            } else {
                                for ro in start..slice_end {
                                    if let Some(n) = ex.nums.get(ro as u32) {
                                        data.push(FValue::Number(n));
                                    } else {
                                        data.push(FValue::Empty);
                                    }
                                }
                            }
                            for &(ro, ref cell) in &ex.exceptions {
                                let r = ro as usize;
                                if r >= start && r < slice_end {
                                    if cell.formula.is_some() {
                                        has_formula = true;
                                        if !allow_formulas || invalid_formula_cache(cell) {
                                            return None;
                                        }
                                    }
                                    data[base_len + (r - start)] =
                                        value_to_fvalue_fast(&cell.value);
                                }
                            }
                        } else {
                            for ro in start..slice_end {
                                let Some(view) = cs.get_view(ro) else {
                                    data.push(FValue::Empty);
                                    continue;
                                };
                                let is_formula = view.has_formula();
                                let val = view.value();
                                if is_formula {
                                    has_formula = true;
                                    if !allow_formulas || invalid_formula_cache_val(val.as_ref()) {
                                        return None;
                                    }
                                }
                                data.push(value_to_fvalue_fast(val.as_ref()));
                            }
                        }
                    }
                    if slice_end < end {
                        data.resize(data.len() + (end - slice_end.max(start)), FValue::Empty);
                    }
                }
            }
        }
        debug_assert_eq!(data.len(), len);
        let built = Arc::new(SharedApproxCol {
            len,
            has_formula,
            slabs,
            data: Arc::new(data),
            num_pos: OnceLock::new(),
            text_pos: OnceLock::new(),
            bool_pos: OnceLock::new(),
            any_pos: OnceLock::new(),
            xlookup_sorted: OnceLock::new(),
            owner: Arc::downgrade(&self.0),
        });
        let bytes = built.approx_bytes();
        if bytes <= max_approx_bytes
            && let Ok(mut guard) = self.0.caches.lock()
        {
            const MAX_PER_KEY: usize = 2;
            for entry in guard.approx.iter_mut() {
                entry.bytes = entry.col.approx_bytes();
            }
            let mut same = guard.approx.iter().filter(|e| e.key == range).count();
            while same >= MAX_PER_KEY {
                if let Some(pos) = guard.approx.iter().position(|e| e.key == range) {
                    guard.approx.remove(pos);
                    same -= 1;
                } else {
                    break;
                }
            }
            while !guard.approx.is_empty()
                && (guard.approx.len() >= MAX_APPROX_COLS
                    || bytes + guard.approx.iter().map(|e| e.bytes).sum::<usize>()
                        > max_approx_bytes)
            {
                guard.approx.pop_front();
            }
            guard.approx.push_back(ApproxEntry {
                version: sheet.cell_version().clone(),
                key: range,
                bytes,
                col: built.clone(),
            });
        }
        Some((built, len))
    }

    /// Page-aware lookup builder/updater for single-column vertical lookups.
    /// Reuses unchanged 256-row slabs via `Arc::ptr_eq`, incrementally patches single-cell edits
    /// in O(changed_rows) via CoW `LookupOverlay` (zero full-map clone!), supports tail row
    /// growth/shrink, and handles page-level dirty formula overlays.
    pub(super) fn get_or_build_vertical(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        eval_scope: &LookupEvalScope<'_>,
    ) -> Option<(Index, usize)> {
        match self.get_or_build_vertical_status(sheet, range, eval_scope) {
            VerticalBuildResult::Ready(ix, reads) => Some((ix, reads)),
            VerticalBuildResult::Aborted | VerticalBuildResult::Ineligible => None,
        }
    }

    pub(super) fn get_or_build_vertical_status(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        eval_scope: &LookupEvalScope<'_>,
    ) -> VerticalBuildResult {
        const BYTES: usize = 256 * 1024 * 1024;
        const MAX_ENTRIES: usize = 64;

        let (si, r1_i, c1_i, r2_i, c2_i) = range;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
            return VerticalBuildResult::Ineligible;
        }
        if eval_scope.is_cancelled() {
            return VerticalBuildResult::Aborted;
        }
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let is_scoped = eval_scope.is_scoped();
        let has_dirty_in_range =
            eval_scope.has_dirty_scope() && eval_scope.col_range_has_dirty(si, r1, r2, col);
        let allow_formulas = is_scoped && !has_dirty_in_range && !eval_scope.overlay_all_formulas;
        let full_key: Key = (range, true);

        // 1. Fast lock check for exact CellVersion hit; move slab validation OUTSIDE `caches.lock()`!
        let mut fast_candidates: Vec<(Keys, Index)> = Vec::new();
        if !has_dirty_in_range && let Ok(mut guard) = self.0.caches.lock() {
            if let Some(pos) = guard.exact.iter().rposition(|e| {
                e.key == full_key
                    && (!e.has_formula || allow_formulas)
                    && e.version == *sheet.cell_version()
            }) {
                let entry = guard.exact.remove(pos).unwrap();
                let hit = entry.index.clone();
                guard.exact.push_back(entry);
                return VerticalBuildResult::Ready(hit, 0);
            }
            for entry in guard.exact.iter().rev() {
                if entry.key == full_key && (!entry.has_formula || allow_formulas) {
                    fast_candidates.push((entry.inputs.clone(), entry.index.clone()));
                    if fast_candidates.len() >= 2 {
                        break;
                    }
                }
            }
        }
        let mut precomputed_slabs: Option<Vec<Option<Arc<ColSlab>>>> = None;
        if !fast_candidates.is_empty() {
            let slabs = column_slabs(sheet, r1, r2, col);
            for (inputs, index) in fast_candidates {
                if inputs.matches_with_slabs(sheet, full_key, allow_formulas, Some(&slabs)) {
                    if let Ok(mut guard) = self.0.caches.lock()
                        && let Some(pos) = guard
                            .exact
                            .iter()
                            .rposition(|e| e.key == full_key && Arc::ptr_eq(&e.index, &index))
                    {
                        let mut entry = guard.exact.remove(pos).unwrap();
                        entry.version = sheet.cell_version().clone();
                        guard.exact.push_back(entry);
                    }
                    return VerticalBuildResult::Ready(index, 0);
                }
            }
            precomputed_slabs = Some(slabs);
        }

        if has_dirty_in_range && eval_scope.overlay.is_none() {
            return VerticalBuildResult::Ineligible;
        }

        // Per-column sharded single-flight lock: independent columns build concurrently;
        // budgeted interactive passes never stall behind a background worker on the same shard.
        let Some(_build_guard) = self.acquire_build_mu(col, eval_scope) else {
            return VerticalBuildResult::Aborted;
        };

        // Re-check exact CellVersion after acquiring build_mu and select best base candidate
        // (exact range first, then same `(si, r1, col)` for tail growth/shrink).
        let mut base_candidate: Option<(Arc<Vec<PageKeyRecord>>, Index, bool)> = None;
        let mut same_col_base: Option<(Arc<Vec<PageKeyRecord>>, Index, bool)> = None;
        if let Ok(mut guard) = self.0.caches.lock() {
            if !has_dirty_in_range
                && let Some(pos) = guard.exact.iter().rposition(|e| {
                    e.key == full_key
                        && (!e.has_formula || allow_formulas)
                        && e.version == *sheet.cell_version()
                })
            {
                let entry = guard.exact.remove(pos).unwrap();
                let hit = entry.index.clone();
                guard.exact.push_back(entry);
                return VerticalBuildResult::Ready(hit, 0);
            }
            for entry in guard.exact.iter().rev() {
                if let Keys::Column { pages, .. } = &entry.inputs {
                    if entry.key == full_key && base_candidate.is_none() {
                        base_candidate = Some((pages.clone(), entry.index.clone(), entry.has_formula));
                    } else if same_col_base.is_none()
                        && entry.key.1
                        && entry.key.0.0 == si
                        && entry.key.0.1 == r1_i
                        && entry.key.0.2 == c1_i
                        && entry.key.0.4 == c2_i
                    {
                        same_col_base = Some((pages.clone(), entry.index.clone(), entry.has_formula));
                    }
                }
            }
        }
        if base_candidate.is_none() {
            base_candidate = same_col_base;
        }

        let slabs = precomputed_slabs.unwrap_or_else(|| column_slabs(sheet, r1, r2, col));
        let first_page = r1 / PAGE_ROWS;
        let total_pages = slabs.len();
        let any_formula_slab = slabs
            .iter()
            .enumerate()
            .any(|(idx, s)| slab_has_formula(s.as_ref(), first_page + idx as u32, r1, r2));
        if any_formula_slab && !is_scoped && !eval_scope.overlay_all_formulas {
            return VerticalBuildResult::Ineligible;
        }
        let is_transient =
            has_dirty_in_range || (eval_scope.overlay_all_formulas && any_formula_slab);
        if is_transient && eval_scope.overlay.is_none() {
            return VerticalBuildResult::Ineligible;
        }

        // 2. Incremental page-delta patch using CoW `LookupOverlay` (zero full-map clone!).
        if let Some((old_pages, old_index, old_has_formula)) = base_candidate {
            let old_len = old_pages.len();
            let common_len = old_len.min(total_pages);
            let mut changed_common = Vec::new();
            for idx in 0..common_len {
                let page_idx = first_page + idx as u32;
                let exp_rows = expected_page_rows(page_idx, r1, r2);
                let old = &old_pages[idx];
                let dirty_page = (has_dirty_in_range
                    && eval_scope.page_has_dirty(si, page_idx, r1, r2, col))
                    || (eval_scope.overlay_all_formulas
                        && slab_has_formula(slabs[idx].as_ref(), page_idx, r1, r2));
                let same_ptr = !dirty_page
                    && old.rows_in_page == exp_rows
                    && match (&old.slab, &slabs[idx]) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    };
                if !same_ptr {
                    changed_common.push((idx, dirty_page));
                }
            }
            let tail_added = total_pages.saturating_sub(old_len);
            let tail_removed = old_len.saturating_sub(total_pages);
            let delta_pages = changed_common.len() + tail_added + tail_removed;
            if delta_pages == 0 && !is_transient && (!old_has_formula || allow_formulas) {
                if let Ok(mut guard) = self.0.caches.lock()
                    && let Some(pos) = guard
                        .exact
                        .iter()
                        .rposition(|e| e.key == full_key && Arc::ptr_eq(&e.index, &old_index))
                {
                    let mut entry = guard.exact.remove(pos).unwrap();
                    entry.version = sheet.cell_version().clone();
                    guard.exact.push_back(entry);
                }
                return VerticalBuildResult::Ready(old_index, 0);
            }
            let max_span = total_pages.max(old_len).max(4);
            if (total_pages >= 8 || is_scoped || eval_scope.overlay_all_formulas)
                && delta_pages > 0
                && delta_pages * 4 <= max_span
            {
                let mut new_pages = old_pages.as_ref().clone();
                let mut patched_map = old_index.fork_for_patch();
                let mut reads = 0usize;
                let mut valid = true;

                // Remove keys from shrunk tail pages `[total_pages..old_len)`
                for idx in total_pages..old_len {
                    let page_idx = first_page + idx as u32;
                    remove_page_from_map(page_idx, r1, &new_pages[idx], &mut patched_map);
                }
                new_pages.truncate(common_len);

                // Patch modified pages in `[0..common_len)` at row granularity!
                for (step, (idx, dirty_page)) in changed_common.into_iter().enumerate() {
                    if (step & 31) == 31 && eval_scope.is_cancelled() {
                        return VerticalBuildResult::Aborted;
                    }
                    let page_idx = first_page + idx as u32;
                    let rebuilt = if dirty_page {
                        let Some(r) = build_page_key_record_overlay(
                            si,
                            page_idx,
                            r1,
                            r2,
                            col,
                            slabs[idx].as_ref(),
                            eval_scope,
                        ) else {
                            valid = false;
                            break;
                        };
                        r
                    } else {
                        let r = build_page_key_record(page_idx, r1, r2, slabs[idx].as_ref());
                        if (r.has_formula && !is_scoped) || r.has_invalid_formula_cache {
                            valid = false;
                            break;
                        }
                        r
                    };
                    diff_and_patch_page(page_idx, r1, r2, &new_pages[idx], &rebuilt, &mut patched_map);
                    reads += rebuilt.rows_in_page as usize;
                    new_pages[idx] = rebuilt;
                }

                // Append grown tail pages `[old_len..total_pages)`
                if valid {
                    for idx in old_len..total_pages {
                        if ((idx - old_len) & 31) == 31 && eval_scope.is_cancelled() {
                            return VerticalBuildResult::Aborted;
                        }
                        let page_idx = first_page + idx as u32;
                        let dirty_page = (has_dirty_in_range
                            && eval_scope.page_has_dirty(si, page_idx, r1, r2, col))
                            || (eval_scope.overlay_all_formulas
                                && slab_has_formula(slabs[idx].as_ref(), page_idx, r1, r2));
                        let rebuilt = if dirty_page {
                            let Some(r) = build_page_key_record_overlay(
                                si,
                                page_idx,
                                r1,
                                r2,
                                col,
                                slabs[idx].as_ref(),
                                eval_scope,
                            ) else {
                                valid = false;
                                break;
                            };
                            r
                        } else {
                            let r = build_page_key_record(page_idx, r1, r2, slabs[idx].as_ref());
                            if (r.has_formula && !is_scoped) || r.has_invalid_formula_cache {
                                valid = false;
                                break;
                            }
                            r
                        };
                        insert_page_into_map(page_idx, r1, r2, &rebuilt, &mut patched_map);
                        reads += rebuilt.rows_in_page as usize;
                        new_pages.push(rebuilt);
                    }
                }

                if valid {
                    let has_formula = new_pages.iter().any(|p| p.has_formula);
                    if !has_formula || is_scoped || eval_scope.overlay_all_formulas {
                        patched_map.set_empty_bounds(first_blank_offset(&new_pages));
                        let index = Arc::new(patched_map);
                        if !is_transient {
                            let inputs = Keys::Column {
                                r1,
                                r2,
                                col,
                                has_formula,
                                pages: Arc::new(new_pages),
                            };
                            let bytes = inputs.bytes() + index.heap_bytes();
                            if bytes <= BYTES
                                && let Ok(mut guard) = self.0.caches.lock()
                            {
                                insert_exact_entry(
                                    &mut guard.exact,
                                    Entry {
                                        inputs,
                                        version: sheet.cell_version().clone(),
                                        key: full_key,
                                        has_formula,
                                        bytes,
                                        index: index.clone(),
                                    },
                                    MAX_ENTRIES,
                                    BYTES,
                                );
                            }
                        }
                        return VerticalBuildResult::Ready(index, reads.min((r2 - r1 + 1) as usize));
                    }
                }
            }
        }

        // 3. Full page-wise build directly from Store slabs (zero Vec<FValue>, zero Vec<(LookupKey,u32)>!)
        let mut pages = Vec::with_capacity(total_pages);
        let mut has_formula = false;
        let mut num_est = 0usize;
        let mut other_est = 0usize;
        for (idx, slab) in slabs.iter().enumerate() {
            if (idx & 31) == 31 && eval_scope.is_cancelled() {
                return VerticalBuildResult::Aborted;
            }
            let page_idx = first_page + idx as u32;
            let dirty_page = (has_dirty_in_range
                && eval_scope.page_has_dirty(si, page_idx, r1, r2, col))
                || (eval_scope.overlay_all_formulas
                    && slab_has_formula(slab.as_ref(), page_idx, r1, r2));
            let rec = if dirty_page {
                let Some(r) = build_page_key_record_overlay(
                    si,
                    page_idx,
                    r1,
                    r2,
                    col,
                    slab.as_ref(),
                    eval_scope,
                ) else {
                    return if eval_scope.is_cancelled() {
                        VerticalBuildResult::Aborted
                    } else {
                        VerticalBuildResult::Ineligible
                    };
                };
                r
            } else {
                let r = build_page_key_record(page_idx, r1, r2, slab.as_ref());
                if (r.has_formula && !is_scoped) || r.has_invalid_formula_cache {
                    return VerticalBuildResult::Ineligible;
                }
                r
            };
            has_formula |= rec.has_formula;
            match rec.slab.as_deref() {
                Some(ColSlab::Numbers(_)) => num_est += rec.nonempty_count as usize,
                _ => other_est += rec.nonempty_count as usize,
            }
            pages.push(rec);
        }
        let total_rows = (r2 - r1 + 1) as usize;
        let mut map = LookupMap::with_typed_capacity(num_est, other_est);
        for (idx, page) in pages.iter().enumerate() {
            if (idx & 31) == 31 && eval_scope.is_cancelled() {
                return VerticalBuildResult::Aborted;
            }
            let page_idx = first_page + idx as u32;
            insert_page_into_map(page_idx, r1, r2, page, &mut map);
        }
        map.set_empty_bounds(first_blank_offset(&pages));
        let index = Arc::new(map);
        if !is_transient {
            let inputs = Keys::Column {
                r1,
                r2,
                col,
                has_formula,
                pages: Arc::new(pages),
            };
            let bytes = inputs.bytes() + index.heap_bytes();
            if bytes <= BYTES
                && let Ok(mut guard) = self.0.caches.lock()
            {
                insert_exact_entry(
                    &mut guard.exact,
                    Entry {
                        inputs,
                        version: sheet.cell_version().clone(),
                        key: full_key,
                        has_formula,
                        bytes,
                        index: index.clone(),
                    },
                    MAX_ENTRIES,
                    BYTES,
                );
            }
        }
        VerticalBuildResult::Ready(index, total_rows)
    }

    /// Persistent 256-row page-block conditional column cache with O(N) incremental sorted merge,
    /// O(diff) incremental text-dictionary patching, tail row growth/shrink, and page-level dirty overlays!
    pub(crate) fn get_or_build_cond_column(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        eval_scope: &LookupEvalScope<'_>,
    ) -> Option<(Arc<SharedCondColumn>, usize)> {
        match self.get_or_build_cond_column_status(sheet, range, eval_scope) {
            CondBuildResult::Ready(col, reads) => Some((col, reads)),
            CondBuildResult::Aborted | CondBuildResult::Unready | CondBuildResult::Ineligible => {
                None
            }
        }
    }

    pub(crate) fn get_or_build_cond_column_status(
        &self,
        sheet: &crate::Sheet,
        range: RangeKey,
        eval_scope: &LookupEvalScope<'_>,
    ) -> CondBuildResult {
        const MAX_COND_BYTES: usize = 256 * 1024 * 1024;
        const MAX_COND_COLS: usize = 64;

        let (si, r1_i, c1_i, r2_i, c2_i) = range;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
            return CondBuildResult::Ineligible;
        }
        if eval_scope.is_cancelled() {
            return CondBuildResult::Aborted;
        }
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let len = (r2 - r1 + 1) as usize;
        if !(256..=1_048_576).contains(&len) {
            return CondBuildResult::Ineligible;
        }
        let is_scoped = eval_scope.is_scoped();
        let has_dirty_in_range =
            eval_scope.has_dirty_scope() && eval_scope.col_range_has_dirty(si, r1, r2, col);
        let allow_formulas = is_scoped && !has_dirty_in_range && !eval_scope.overlay_all_formulas;

        // Fast exact CellVersion check (or per-column slab Arc::ptr_eq check) without taking build_mu!
        let mut fast_slab_candidate: Option<Arc<SharedCondColumn>> = None;
        if !has_dirty_in_range && let Ok(guard) = self.0.caches.lock() {
            for entry in guard.cond.iter().rev().filter(|e| e.key == range) {
                if !entry.col.has_formula || allow_formulas {
                    if entry.version == *sheet.cell_version() {
                        return CondBuildResult::Ready(entry.col.clone(), 0);
                    }
                    if !eval_scope.overlay_all_formulas
                        && fast_slab_candidate.is_none()
                        && entry.col.len == len
                    {
                        fast_slab_candidate = Some(entry.col.clone());
                    }
                }
            }
        }
        let mut precomputed_slabs: Option<Vec<Option<Arc<ColSlab>>>> = None;
        if let Some(prev) = fast_slab_candidate {
            let slabs = column_slabs(sheet, r1, r2, col);
            if prev.pages.len() == slabs.len()
                && prev
                    .pages
                    .iter()
                    .zip(slabs.iter())
                    .all(|(p, now)| match (&p.slab, now) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    })
            {
                if let Ok(mut guard) = self.0.caches.lock()
                    && let Some(entry) = guard
                        .cond
                        .iter_mut()
                        .rev()
                        .find(|e| e.key == range && Arc::ptr_eq(&e.col, &prev))
                {
                    entry.version = sheet.cell_version().clone();
                }
                return CondBuildResult::Ready(prev, 0);
            }
            precomputed_slabs = Some(slabs);
        }

        if has_dirty_in_range && eval_scope.overlay.is_none() {
            return CondBuildResult::Ineligible;
        }

        // Single-flight serialize incremental merge / cold build per column shard;
        // never block a budgeted interactive UI pass if a background worker holds this shard.
        let Some(_build_guard) = self.acquire_build_mu(col, eval_scope) else {
            return CondBuildResult::Aborted;
        };

        let mut base: Option<Arc<SharedCondColumn>> = None;
        let mut same_col_base: Option<Arc<SharedCondColumn>> = None;
        if let Ok(guard) = self.0.caches.lock() {
            for entry in guard.cond.iter().rev() {
                if entry.key == range {
                    if !has_dirty_in_range
                        && (!entry.col.has_formula || allow_formulas)
                        && entry.version == *sheet.cell_version()
                    {
                        return CondBuildResult::Ready(entry.col.clone(), 0);
                    }
                    if base.is_none() {
                        base = Some(entry.col.clone());
                    }
                } else if same_col_base.is_none()
                    && entry.key.0 == si
                    && entry.key.1 == r1_i
                    && entry.key.2 == c1_i
                    && entry.key.4 == c2_i
                {
                    same_col_base = Some(entry.col.clone());
                }
            }
        }
        if base.is_none() {
            base = same_col_base;
        }

        let slabs = precomputed_slabs.unwrap_or_else(|| column_slabs(sheet, r1, r2, col));
        let first_page = r1 / PAGE_ROWS;
        let any_formula_slab = slabs
            .iter()
            .enumerate()
            .any(|(idx, s)| slab_has_formula(s.as_ref(), first_page + idx as u32, r1, r2));
        // O(pages) pre-check: avoid allocating & sorting CondPages only to discard on a formula page.
        if any_formula_slab && !is_scoped && !eval_scope.overlay_all_formulas {
            return CondBuildResult::Ineligible;
        }
        let is_transient_overlay =
            has_dirty_in_range || (eval_scope.overlay_all_formulas && any_formula_slab);
        if is_transient_overlay && eval_scope.overlay.is_none() {
            return CondBuildResult::Ineligible;
        }

        if !is_transient_overlay
            && let Some(prev) = &base
            && prev.len == len
            && prev.pages.len() == slabs.len()
            && (!prev.has_formula || allow_formulas)
            && prev
                .pages
                .iter()
                .zip(slabs.iter())
                .all(|(p, now)| match (&p.slab, now) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                })
        {
            if let Ok(mut guard) = self.0.caches.lock()
                && let Some(entry) = guard
                    .cond
                    .iter_mut()
                    .rev()
                    .find(|e| e.key == range && Arc::ptr_eq(&e.col, prev))
            {
                entry.version = sheet.cell_version().clone();
            }
            return CondBuildResult::Ready(prev.clone(), 0);
        }

        let mut pages = Vec::with_capacity(slabs.len());
        let mut page_offsets = Vec::with_capacity(slabs.len());
        let mut changed_indices = Vec::new();
        let mut has_formula = false;
        let mut has_non_finite = false;
        let mut has_non_num = false;
        let mut has_bool = false;
        let mut has_error = false;
        let mut has_empty = false;
        let mut has_coerced_non_strict = false;
        let mut has_non_coerced_text = false;
        let mut reads = 0usize;
        let mut row_cursor = 0u32;

        for (idx, slab) in slabs.iter().enumerate() {
            if (idx & 31) == 31 && eval_scope.is_cancelled() {
                return CondBuildResult::Aborted;
            }
            page_offsets.push(row_cursor);
            let page_idx = first_page + idx as u32;
            let exp_rows = expected_page_rows(page_idx, r1, r2);
            let dirty_page = (has_dirty_in_range
                && eval_scope.page_has_dirty(si, page_idx, r1, r2, col))
                || (eval_scope.overlay_all_formulas
                    && slab_has_formula(slab.as_ref(), page_idx, r1, r2));
            let reused = if !dirty_page {
                base.as_ref().and_then(|prev| {
                    let old_p = prev.pages.get(idx)?;
                    let same = old_p.rows_in_page == exp_rows
                        && match (&old_p.slab, slab) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            (None, None) => true,
                            _ => false,
                        };
                    same.then(|| old_p.clone())
                })
            } else {
                None
            };
            let page = match reused {
                Some(p) => p,
                None => {
                    changed_indices.push(idx);
                    let built = if dirty_page {
                        let Some(b) = build_cond_page_overlay(
                            si,
                            page_idx,
                            r1,
                            r2,
                            col,
                            slab.as_ref(),
                            eval_scope,
                        ) else {
                            return if eval_scope.is_cancelled() {
                                CondBuildResult::Aborted
                            } else {
                                CondBuildResult::Unready
                            };
                        };
                        b
                    } else {
                        build_cond_page(page_idx, r1, r2, slab.as_ref())
                    };
                    reads += built.rows_in_page as usize;
                    built
                }
            };
            if !dirty_page && ((page.has_formula && !is_scoped) || page.has_invalid_formula_cache) {
                return CondBuildResult::Ineligible;
            }
            has_formula |= page.has_formula;
            has_non_finite |= page.has_non_finite;
            has_non_num |= page.has_non_num;
            has_bool |= page.has_bool;
            has_error |= page.has_error;
            has_empty |= page.has_empty;
            has_coerced_non_strict |= page.has_coerced_non_strict;
            has_non_coerced_text |= page.has_formatted_num_text;
            row_cursor += page.rows_in_page as u32;
            pages.push(page);
        }

        // Incrementally merge `sorted_nums` and patch `text_dict` / `typed_dict` when only a small fraction
        // of 256-row pages changed or grew/shrunk at the tail!
        let sorted_nums_cell = OnceLock::new();
        let text_dict_cell = OnceLock::new();
        let typed_dict_cell = OnceLock::new();

        if let Some(prev) = &base {
            let shrunk_pages = prev.pages.len().saturating_sub(pages.len());
            let total_delta = changed_indices.len() + shrunk_pages;
            let max_span = pages.len().max(prev.pages.len()).max(8);
            if total_delta > 0 && total_delta * 8 <= max_span {
                if !has_non_finite
                    && let Some(Some(old_sorted)) = prev.sorted_nums.get()
                {
                    let merged = SharedCondColumn::merge_sorted_nums_incremental(
                        old_sorted,
                        &prev.pages,
                        &pages,
                        &page_offsets,
                        &changed_indices,
                        len as u32,
                    );
                    let _ = sorted_nums_cell.set(Some(merged));
                }
                if let Some(Some(old_dict)) = prev.text_dict.get() {
                    let patched = SharedCondColumn::patch_text_dict_incremental(
                        old_dict,
                        &prev.pages,
                        &prev.page_offsets,
                        &pages,
                        &page_offsets,
                        &changed_indices,
                    );
                    let _ = text_dict_cell.set(patched);
                }
                if let Some(Some(old_typed)) = prev.typed_dict.get() {
                    let patched = SharedCondColumn::patch_typed_dict_incremental(
                        old_typed,
                        &prev.pages,
                        &prev.page_offsets,
                        &pages,
                        &page_offsets,
                        &changed_indices,
                    );
                    let _ = typed_dict_cell.set(patched);
                }
            }
        }

        let built = Arc::new(SharedCondColumn {
            r1,
            r2,
            col,
            len,
            is_transient_overlay,
            has_formula,
            has_non_finite,
            has_non_num,
            has_bool,
            has_error,
            has_empty,
            has_coerced_non_strict,
            has_non_coerced_text,
            pages,
            page_offsets,
            sorted_nums: sorted_nums_cell,
            text_dict: text_dict_cell,
            typed_dict: typed_dict_cell,
            collated_text: OnceLock::new(),
            sorted_lower_texts: OnceLock::new(),
            sorted_collated_texts: OnceLock::new(),
        });
        if !is_transient_overlay {
            let bytes = built.approx_bytes();
            if bytes <= MAX_COND_BYTES
                && let Ok(mut guard) = self.0.caches.lock()
            {
                guard.cond.retain(|e| e.key != range);
                while guard.cond.len() >= MAX_COND_COLS
                    || bytes + guard.cond.iter().map(|e| e.bytes).sum::<usize>() > MAX_COND_BYTES
                {
                    guard.cond.pop_front();
                }
                guard.cond.push_back(CondEntry {
                    version: sheet.cell_version().clone(),
                    key: range,
                    bytes,
                    col: built.clone(),
                });
            }
        }
        CondBuildResult::Ready(built, reads)
    }
}

#[inline]
fn slab_has_formula(slab: Option<&Arc<ColSlab>>, page_idx: u32, r1: u32, r2: u32) -> bool {
    if let Some(arc) = slab
        && let ColSlab::Mixed(cs) = arc.as_ref()
    {
        let base = page_idx * PAGE_ROWS;
        let lo = r1.saturating_sub(base) as usize;
        let hi = ((r2 - base) as usize + 1).min(cs.len());
        cs.has_formula_in(lo, hi)
    } else {
        false
    }
}

#[inline]
fn e_matches_plain_key(entry: &Entry, key: Key) -> bool {
    entry.key == key && !entry.has_formula
}

fn first_blank_offset(pages: &[PageKeyRecord]) -> Option<(u32, u32)> {
    let mut first = None;
    let mut last = None;
    let mut row_base = 0u32;
    for p in pages {
        if p.first_blank != u16::MAX {
            if first.is_none() {
                first = Some(row_base + p.first_blank as u32);
            }
            last = Some(row_base + p.last_blank as u32);
        }
        row_base += p.rows_in_page as u32;
    }
    first.zip(last)
}

pub(crate) type CompositeIndex = Arc<CompositeLookupMap>;

#[derive(Clone, Copy)]
enum CompositeProbePart<'a> {
    Empty,
    Bool(bool),
    Num(u64),
    Text(&'a str),
}

#[inline]
fn write_composite_probe_part(
    part: CompositeProbePart<'_>,
    buf: &mut [u8; 256],
    pos: &mut usize,
    heap: &mut Option<Vec<u8>>,
) {
    #[inline]
    fn push_bytes(
        bytes: &[u8],
        buf: &mut [u8; 256],
        pos: &mut usize,
        heap: &mut Option<Vec<u8>>,
    ) {
        if let Some(v) = heap.as_mut() {
            v.extend_from_slice(bytes);
        } else if *pos + bytes.len() <= buf.len() {
            buf[*pos..*pos + bytes.len()].copy_from_slice(bytes);
            *pos += bytes.len();
        } else {
            let mut v = Vec::with_capacity(*pos + bytes.len() + 32);
            v.extend_from_slice(&buf[..*pos]);
            v.extend_from_slice(bytes);
            *heap = Some(v);
        }
    }

    match part {
        CompositeProbePart::Empty => push_bytes(&[0], buf, pos, heap),
        CompositeProbePart::Bool(b) => push_bytes(&[if b { 2 } else { 1 }], buf, pos, heap),
        CompositeProbePart::Num(bits) => {
            let mut tmp = [0u8; 9];
            tmp[0] = 3;
            tmp[1..9].copy_from_slice(&bits.to_le_bytes());
            push_bytes(&tmp, buf, pos, heap);
        }
        CompositeProbePart::Text(raw) => {
            with_lowercased_str(raw, |low| {
                let mut hdr = [0u8; 5];
                hdr[0] = 4;
                hdr[1..5].copy_from_slice(&(low.len() as u32).to_le_bytes());
                push_bytes(&hdr, buf, pos, heap);
                push_bytes(low.as_bytes(), buf, pos, heap);
            });
        }
    }
}

/// Shared multi-column composite-key exact lookup index for boolean-multiplication lookups
/// (`XLOOKUP(1, (A=x)*(B=y), C)`, `XMATCH`, `MATCH(..., 0)`, `LOOKUP(1, 0/(...), C)`).
///
/// Each row's normalized key tuple is encoded into a compact, collision-free, length-prefixed
/// type-tagged byte key (`Box<[u8]>` implementing `Borrow<[u8]>`) so query probes run in O(1)
/// with zero heap allocation on stack buffers (`<= 256` bytes).
#[derive(Clone, Debug)]
pub(crate) struct CompositeLookupMap {
    arity: usize,
    map: FxHashMap<Box<[u8]>, Positions>,
    col_has_empty: Vec<bool>,
    col_has_fractional: Vec<bool>,
    col_has_modern_special: Vec<bool>,
    col_has_ascii_foldable_wide: Vec<bool>,
    col_has_unpaired_utf16: Vec<bool>,
    pub(crate) first_error_row: Option<u32>,
    pub(crate) last_error_row: Option<u32>,
}

impl CompositeLookupMap {
    pub(crate) fn with_capacity(arity: usize, est_rows: usize) -> Self {
        Self {
            arity,
            map: FxHashMap::with_capacity_and_hasher(est_rows.min(65_536), FxBuildHasher),
            col_has_empty: vec![false; arity],
            col_has_fractional: vec![false; arity],
            col_has_modern_special: vec![false; arity],
            col_has_ascii_foldable_wide: vec![false; arity],
            col_has_unpaired_utf16: vec![false; arity],
            first_error_row: None,
            last_error_row: None,
        }
    }

    /// Insert a single row offset `row_off` with scalar values `vals` (len == `self.arity`).
    /// Rows where any column holds an Error / Lambda / non-finite float cannot satisfy
    /// `(Col1=x1)*(Col2=x2) == 1` and are excluded from `map` (while recording error bounds).
    pub(crate) fn insert_row(&mut self, row_off: u32, vals: &[FValue], key_buf: &mut Vec<u8>) {
        debug_assert_eq!(vals.len(), self.arity);
        for v in vals {
            match v {
                FValue::Error(_) => {
                    if self.first_error_row.is_none() {
                        self.first_error_row = Some(row_off);
                    }
                    self.last_error_row = Some(row_off);
                    return;
                }
                FValue::Lambda(_) => return,
                FValue::Number(n) if !n.is_finite() => return,
                _ => {}
            }
        }
        key_buf.clear();
        for (j, v) in vals.iter().enumerate() {
            match v {
                FValue::Empty => {
                    self.col_has_empty[j] = true;
                    key_buf.push(0);
                }
                FValue::Bool(b) => {
                    key_buf.push(if *b { 2 } else { 1 });
                }
                FValue::Number(n) => {
                    if n.fract() != 0.0 {
                        self.col_has_fractional[j] = true;
                    }
                    key_buf.push(3);
                    key_buf.extend_from_slice(&canonical_number_bits(*n).to_le_bytes());
                }
                FValue::Text(s) => {
                    if s.unpaired_units().is_some() {
                        self.col_has_unpaired_utf16[j] = true;
                    }
                    let (spec, wide_ascii) = classify_text_for_modern(s.as_ref());
                    self.col_has_modern_special[j] |= spec;
                    self.col_has_ascii_foldable_wide[j] |= wide_ascii;
                    with_lowercased_str(s.as_ref(), |low| {
                        key_buf.push(4);
                        key_buf.extend_from_slice(&(low.len() as u32).to_le_bytes());
                        key_buf.extend_from_slice(low.as_bytes());
                    });
                }
                FValue::Array(a) => {
                    let s = a.get(0, 0);
                    match s {
                        FValue::Empty => {
                            self.col_has_empty[j] = true;
                            key_buf.push(0);
                        }
                        FValue::Bool(b) => key_buf.push(if b { 2 } else { 1 }),
                        FValue::Number(n) if n.is_finite() => {
                            if n.fract() != 0.0 {
                                self.col_has_fractional[j] = true;
                            }
                            key_buf.push(3);
                            key_buf.extend_from_slice(&canonical_number_bits(n).to_le_bytes());
                        }
                        FValue::Text(t) => {
                            if t.unpaired_units().is_some() {
                                self.col_has_unpaired_utf16[j] = true;
                            }
                            let (spec, wide_ascii) = classify_text_for_modern(t.as_ref());
                            self.col_has_modern_special[j] |= spec;
                            self.col_has_ascii_foldable_wide[j] |= wide_ascii;
                            with_lowercased_str(t.as_ref(), |low| {
                                key_buf.push(4);
                                key_buf.extend_from_slice(&(low.len() as u32).to_le_bytes());
                                key_buf.extend_from_slice(low.as_bytes());
                            });
                        }
                        FValue::Error(_) => {
                            if self.first_error_row.is_none() {
                                self.first_error_row = Some(row_off);
                            }
                            self.last_error_row = Some(row_off);
                            return;
                        }
                        _ => return,
                    }
                }
                FValue::Error(_) | FValue::Lambda(_) => unreachable!(),
            }
        }
        if let Some(pos) = self.map.get_mut(key_buf.as_slice()) {
            pos.push_sorted(row_off);
        } else {
            self.map
                .insert(key_buf.as_slice().into(), Positions::One(row_off));
        }
    }

    /// Probe all `Positions` buckets matching `vals` under exact Excel `BinOp::Eq`
    /// (`FValue::compare == Equal`) semantics, including `Empty == 0 / "" / FALSE` and
    /// `±4 ULP` float tolerance. Returns `false` if collation/surrogate/combinatorial
    /// fallback is required.
    pub(crate) fn probe_positions<'a>(
        &'a self,
        vals: &[&FValue],
        out: &mut Vec<&'a Positions>,
    ) -> bool {
        use std::cmp::Ordering;
        if vals.len() != self.arity || self.arity == 0 || self.arity > 8 {
            return false;
        }
        let mut cands = [[CompositeProbePart::Empty; 9]; 8];
        let mut lens = [0usize; 8];
        let mut total_combos = 1usize;

        for (j, &v) in vals.iter().enumerate() {
            let mut cnt = 0usize;
            match v {
                FValue::Error(_) => return true,
                FValue::Lambda(_) | FValue::Array(_) => return false,
                FValue::Empty => {
                    cands[j][cnt] = CompositeProbePart::Num(0);
                    cnt += 1;
                    cands[j][cnt] = CompositeProbePart::Text("");
                    cnt += 1;
                    cands[j][cnt] = CompositeProbePart::Bool(false);
                    cnt += 1;
                    if self.col_has_empty[j] {
                        cands[j][cnt] = CompositeProbePart::Empty;
                        cnt += 1;
                    }
                }
                FValue::Bool(b) => {
                    cands[j][cnt] = CompositeProbePart::Bool(*b);
                    cnt += 1;
                    if !*b && self.col_has_empty[j] {
                        cands[j][cnt] = CompositeProbePart::Empty;
                        cnt += 1;
                    }
                }
                FValue::Number(n) => {
                    if !n.is_finite() {
                        return false;
                    }
                    if *n == 0.0 {
                        cands[j][cnt] = CompositeProbePart::Num(0);
                        cnt += 1;
                        if self.col_has_empty[j] {
                            cands[j][cnt] = CompositeProbePart::Empty;
                            cnt += 1;
                        }
                    } else {
                        cands[j][cnt] = CompositeProbePart::Num(n.to_bits());
                        cnt += 1;
                        if n.fract() != 0.0 || self.col_has_fractional[j] {
                            let mut up = *n;
                            for _ in 0..4 {
                                up = up.next_up();
                                if !up.is_finite() {
                                    break;
                                }
                                if matches!(FValue::Number(up).compare(v), Ok(Ordering::Equal)) {
                                    cands[j][cnt] =
                                        CompositeProbePart::Num(canonical_number_bits(up));
                                    cnt += 1;
                                }
                            }
                            let mut dn = *n;
                            for _ in 0..4 {
                                dn = dn.next_down();
                                if !dn.is_finite() {
                                    break;
                                }
                                if matches!(FValue::Number(dn).compare(v), Ok(Ordering::Equal)) {
                                    cands[j][cnt] =
                                        CompositeProbePart::Num(canonical_number_bits(dn));
                                    cnt += 1;
                                }
                            }
                        }
                    }
                }
                FValue::Text(s) => {
                    if s.unpaired_units().is_some() || self.col_has_unpaired_utf16[j] {
                        return false;
                    }
                    let raw = s.as_ref();
                    let safe = if raw.is_ascii() {
                        !self.col_has_ascii_foldable_wide[j]
                    } else {
                        !self.col_has_modern_special[j] && !raw.chars().any(is_modern_special_char)
                    };
                    if !safe {
                        return false;
                    }
                    cands[j][cnt] = CompositeProbePart::Text(raw);
                    cnt += 1;
                    if raw.is_empty() && self.col_has_empty[j] {
                        cands[j][cnt] = CompositeProbePart::Empty;
                        cnt += 1;
                    }
                }
            }
            lens[j] = cnt;
            total_combos = total_combos.saturating_mul(cnt);
            if total_combos > 32 {
                return false;
            }
        }

        let mut stack_buf = [0u8; 256];
        let mut heap_buf: Option<Vec<u8>> = None;

        if total_combos == 1 {
            let mut pos = 0usize;
            for j in 0..self.arity {
                write_composite_probe_part(cands[j][0], &mut stack_buf, &mut pos, &mut heap_buf);
            }
            let slice = heap_buf.as_deref().unwrap_or(&stack_buf[..pos]);
            if let Some(p) = self.map.get(slice) {
                out.push(p);
            }
            return true;
        }

        let mut idx = [0usize; 8];
        for _ in 0..total_combos {
            let mut pos = 0usize;
            if let Some(v) = heap_buf.as_mut() {
                v.clear();
            }
            for j in 0..self.arity {
                write_composite_probe_part(
                    cands[j][idx[j]],
                    &mut stack_buf,
                    &mut pos,
                    &mut heap_buf,
                );
            }
            let slice = heap_buf.as_deref().unwrap_or(&stack_buf[..pos]);
            if let Some(p) = self.map.get(slice) {
                out.push(p);
            }
            for j in (0..self.arity).rev() {
                idx[j] += 1;
                if idx[j] < lens[j] {
                    break;
                }
                idx[j] = 0;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Sheet, Value};

    #[test]
    fn mutations_outside_lookup_keys_reuse_the_index_in_divergent_snapshots() {
        for vertical in [false, true] {
            let value = |v| Cell {
                value: Value::Number(v),
                formula: None,
            };
            let mut sheet = Sheet::new("keys");
            sheet.set(0, 0, value(1.));
            let cache = SharedLookup::default();
            let key = ((0, 0, 0, 100, 3), vertical);
            let index = Index::default();
            cache.insert(&sheet, key, index.clone());
            let mut changed = sheet.clone();
            changed.set(30, 2, value(7.));
            changed.set(150, 0, value(8.));
            assert!(Arc::ptr_eq(&index, &cache.get(&changed, key).unwrap()));
            let (r, c) = if vertical { (30, 0) } else { (0, 2) };
            changed.set(r, c, value(3.));
            assert!(cache.get(&changed, key).is_none());
            assert!(Arc::ptr_eq(&index, &cache.get(&sheet, key).unwrap()));
        }
    }

    #[test]
    fn incremental_page_patch_updates_only_modified_page_and_preserves_prior_snapshot() {
        let mut sheet = Sheet::new("Data");
        for r in 0..2048u32 {
            sheet.set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64 * 10.0),
                    formula: None,
                },
            );
        }
        let range = (0, 0, 0, 2047, 0);
        let (idx1, reads1) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads1, 2048);
        assert_eq!(
            idx1.get_first(&LookupKey::from_fvalue(&FValue::Number(500.0))),
            Some(50)
        );

        let mut edited = sheet.clone();
        edited.set(
            50,
            0,
            Cell {
                value: Value::Number(999_999.0),
                formula: None,
            },
        );
        let (idx2, reads2) = edited
            .shared_lookup
            .get_or_build_vertical(&edited, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads2, 256);
        assert_eq!(
            idx2.get_first(&LookupKey::from_fvalue(&FValue::Number(500.0))),
            None
        );
        assert_eq!(
            idx2.get_first(&LookupKey::from_fvalue(&FValue::Number(999_999.0))),
            Some(50)
        );
        let (idx_orig, reads_orig) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads_orig, 0);
        assert!(Arc::ptr_eq(&idx1, &idx_orig));
    }

    #[test]
    fn incremental_cond_column_merge_matches_full_sort_and_text_dict() {
        let mut sheet = Sheet::new("Data");
        for r in 0..2048u32 {
            sheet.set(
                r,
                0,
                Cell {
                    value: Value::Number((r % 50) as f64),
                    formula: None,
                },
            );
        }
        let range = (0, 0, 0, 2047, 0);
        let (c1, _) = sheet
            .shared_lookup
            .get_or_build_cond_column(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        let _ = c1.sorted_nums().unwrap();
        let _ = c1.text_dict().unwrap();

        let mut edited = sheet.clone();
        edited.set(
            1000,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        let (c2, reads2) = edited
            .shared_lookup
            .get_or_build_cond_column(&edited, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads2, 256);
        let fresh_lookup = SharedLookup::default();
        let (fresh, _) = fresh_lookup
            .get_or_build_cond_column(&edited, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(c2.sorted_nums().unwrap(), fresh.sorted_nums().unwrap());
        assert_eq!(c2.text_dict().unwrap(), fresh.text_dict().unwrap());
    }

    #[test]
    fn lr2_legacy_lookup_coerces_empty_key_to_zero_and_never_matches_blank_cells() {
        let mut sheet = Sheet::new("Data");
        // Table A1:A5 = [1, (blank), 0, "", 2]
        sheet.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        // row 1 left blank
        sheet.set(2, 0, Cell { value: Value::Number(0.0), formula: None });
        sheet.set(3, 0, Cell { value: Value::Text("".into()), formula: None });
        sheet.set(4, 0, Cell { value: Value::Number(2.0), formula: None });

        let (idx, _) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, (0, 0, 0, 4, 0), &LookupEvalScope::UNSCOPED)
            .unwrap();

        // XLOOKUP (LookupKey::from_fvalue): Empty matches blank row 1!
        assert_eq!(idx.get_first(&LookupKey::from_fvalue(&FValue::Empty)), Some(1));
        assert_eq!(idx.get_last(&LookupKey::from_fvalue(&FValue::Empty)), Some(1));

        // Legacy VLOOKUP/HLOOKUP/MATCH (get_first_legacy): Empty coerces to 0.0 -> matches row 2!
        assert_eq!(idx.get_first_legacy(&FValue::Empty), Some(2));
        assert_eq!(idx.get_last_legacy(&FValue::Empty), Some(2));
        assert_eq!(idx.get_first_legacy(&FValue::Number(0.0)), Some(2));
        assert_eq!(idx.get_first_legacy(&FValue::Text("".into())), Some(3));

        // Table without 0: A1:A3 = [1, (blank), 2] -> Empty legacy lookup must NOT match blank row 1!
        let mut sheet_no_zero = Sheet::new("NoZero");
        sheet_no_zero.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sheet_no_zero.set(2, 0, Cell { value: Value::Number(2.0), formula: None });
        let (idx2, _) = sheet_no_zero
            .shared_lookup
            .get_or_build_vertical(&sheet_no_zero, (0, 0, 0, 2, 0), &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(idx2.get_first(&LookupKey::from_fvalue(&FValue::Empty)), Some(1));
        assert_eq!(idx2.get_first_legacy(&FValue::Empty), None);
        assert_eq!(idx2.get_first_legacy(&FValue::Number(0.0)), None);
        assert_eq!(idx2.get_first_legacy(&FValue::Text("".into())), None);
        assert_eq!(idx2.get_first_legacy(&FValue::Bool(false)), None);
    }

    #[test]
    fn ca2_cond_column_treats_non_finite_text_as_text_and_typed_dict_separates_types() {
        let mut sheet = Sheet::new("Mixed");
        sheet.set(0, 0, Cell { value: Value::Text("INF".into()), formula: None });
        sheet.set(1, 0, Cell { value: Value::Text("NaN".into()), formula: None });
        sheet.set(2, 0, Cell { value: Value::Text("1e309".into()), formula: None });
        sheet.set(3, 0, Cell { value: Value::Number(10.0), formula: None });
        // row 4 blank (Value::Empty)
        sheet.set(5, 0, Cell { value: Value::Text("".into()), formula: None });
        sheet.set(6, 0, Cell { value: Value::Bool(true), formula: None });
        sheet.set(7, 0, Cell { value: Value::Text("TRUE".into()), formula: None });
        sheet.set(8, 0, Cell { value: Value::Error(ErrKind::Na), formula: None });
        sheet.set(9, 0, Cell { value: Value::Text("#N/A".into()), formula: None });
        for r in 10..512u32 {
            sheet.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }

        let range = (0, 0, 0, 511, 0);
        let (sc, _) = sheet
            .shared_lookup
            .get_or_build_cond_column(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        // "INF"/"NaN"/"1e309" must NOT set has_non_finite or poison sorted_nums!
        assert!(!sc.has_non_finite);
        assert!(sc.has_bool);
        assert!(sc.has_error);
        assert!(sc.has_empty);
        let nums = sc.sorted_nums().expect("sorted_nums must remain valid");
        assert_eq!(nums.len(), 503); // row 3 + rows 10..512

        let typed = sc.typed_dict().expect("typed_dict");
        assert_eq!(typed.get(&CondKey::Text("inf".into())).map(|v| v.as_slice()), Some(&[0][..]));
        assert_eq!(typed.get(&CondKey::Text("nan".into())).map(|v| v.as_slice()), Some(&[1][..]));
        assert_eq!(typed.get(&CondKey::Text("1e309".into())).map(|v| v.as_slice()), Some(&[2][..]));
        assert_eq!(typed.get(&CondKey::Empty).map(|v| v.as_slice()), Some(&[4][..]));
        assert_eq!(typed.get(&CondKey::Text("".into())).map(|v| v.as_slice()), Some(&[5][..]));
        assert_eq!(typed.get(&CondKey::Bool(true)).map(|v| v.as_slice()), Some(&[6][..]));
        assert_eq!(typed.get(&CondKey::Text("true".into())).map(|v| v.as_slice()), Some(&[7][..]));
        assert_eq!(typed.get(&CondKey::Error(ErrKind::Na)).map(|v| v.as_slice()), Some(&[8][..]));
        assert_eq!(typed.get(&CondKey::Text("#n/a".into())).map(|v| v.as_slice()), Some(&[9][..]));

        // Verify incremental typed_dict patching on a single-cell edit matches fresh build!
        let mut edited = sheet.clone();
        edited.set(300, 0, Cell { value: Value::Bool(false), formula: None });
        let (sc2, reads2) = edited
            .shared_lookup
            .get_or_build_cond_column(&edited, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads2, 256);
        let fresh_lookup = SharedLookup::default();
        let (fresh, _) = fresh_lookup
            .get_or_build_cond_column(&edited, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(sc2.typed_dict().unwrap(), fresh.typed_dict().unwrap());
    }

    #[test]
    fn cond_column_reuses_slabs_on_unrelated_edit_even_while_build_mu_held() {
        let mut sheet = Sheet::new("CondFastReuse");
        for r in 0..512u32 {
            sheet.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let range = (0, 0, 0, 511, 0);
        let (sc1, reads1) = sheet
            .shared_lookup
            .get_or_build_cond_column(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads1, 512);

        // Edit an unrelated column (col 5): bumps sheet cell_version, leaves col 0 slabs identical.
        let mut edited = sheet.clone();
        edited.set(10, 5, Cell { value: Value::Text("typing".into()), formula: None });

        // Simulate an active background recalc holding `build_mu`.
        let _bg_guard = edited.shared_lookup.lock_build_mu_for_test();
        let budgeted = LookupEvalScope {
            deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(5)),
            ..LookupEvalScope::UNSCOPED
        };
        match edited
            .shared_lookup
            .get_or_build_cond_column_status(&edited, range, &budgeted)
        {
            CondBuildResult::Ready(sc2, reads2) => {
                assert_eq!(reads2, 0);
                assert!(Arc::ptr_eq(&sc1, &sc2), "must reuse unchanged column index without taking build_mu");
            }
            other => panic!("expected Ready via slab Arc::ptr_eq fast path, got {:?}", std::mem::discriminant(&other)),
        }
    }

    #[test]
    fn budgeted_lookup_aborts_immediately_when_build_mu_contended() {
        let mut sheet = Sheet::new("Contended");
        for r in 0..512u32 {
            sheet.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let range = (0, 0, 0, 511, 0);
        let _ = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        let _ = sheet
            .shared_lookup
            .get_or_build_cond_column(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();

        // Edit inside col 0 so slab Arc changes and a rebuild would be required.
        let mut edited = sheet.clone();
        edited.set(10, 0, Cell { value: Value::Number(9999.0), formula: None });

        // Hold build_mu on this thread: a blocking `.lock()` would deadlock forever;
        // interactive deadline passes must return Aborted immediately via `try_lock()`.
        let _bg_guard = edited.shared_lookup.lock_build_mu_for_test();
        let budgeted = LookupEvalScope {
            deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(5)),
            ..LookupEvalScope::UNSCOPED
        };
        assert!(matches!(
            edited.shared_lookup.get_or_build_vertical_status(&edited, range, &budgeted),
            VerticalBuildResult::Aborted
        ));
        assert!(matches!(
            edited.shared_lookup.get_or_build_cond_column_status(&edited, range, &budgeted),
            CondBuildResult::Aborted
        ));
    }

    #[test]
    fn sharded_build_mu_allows_independent_columns_under_deadline() {
        let mut sheet = Sheet::new("Shards");
        for r in 0..512u32 {
            sheet.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sheet.set(r, 1, Cell { value: Value::Number((r * 2) as f64), formula: None });
        }
        // Hold shard for column 0 only; column 1 (different shard `1 & 15`) must build cleanly!
        let _col0_guard = sheet.shared_lookup.lock_build_mu_col_for_test(0);
        let budgeted = LookupEvalScope {
            deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(5)),
            ..LookupEvalScope::UNSCOPED
        };
        assert!(matches!(
            sheet.shared_lookup.get_or_build_vertical_status(&sheet, (0, 0, 0, 511, 0), &budgeted),
            VerticalBuildResult::Aborted
        ));
        match sheet
            .shared_lookup
            .get_or_build_vertical_status(&sheet, (0, 0, 1, 511, 1), &budgeted)
        {
            VerticalBuildResult::Ready(ix, reads) => {
                assert_eq!(reads, 512);
                assert_eq!(ix.get_first_legacy(&FValue::Number(200.0)), Some(100));
            }
            _ => panic!("independent column shard must not abort"),
        }
    }

    #[test]
    fn cow_overlay_patch_compaction_and_xlookup_chinese_headers_preserve_semantics() {
        let mut sheet = Sheet::new("Orders");
        sheet.set(0, 0, Cell { value: Value::Text("订单号".into()), formula: None });
        sheet.set(1, 0, Cell { value: Value::Text("金额（元）".into()), formula: None });
        sheet.set(2, 0, Cell { value: Value::Text("ＡＢＣ".into()), formula: None });
        for r in 3..2048u32 {
            sheet.set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("ORD-{r:04}").into()),
                    formula: None,
                },
            );
        }
        let range = (0, 0, 0, 2047, 0);
        let (idx1, reads1) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads1, 2048);

        // ASCII lookup hits directly; fullwidth/halfwidth equivalence still works for XLOOKUP!
        assert_eq!(idx1.get_first_fvalue(&FValue::text("ord-0500")), Some(500));
        assert_eq!(idx1.get_first_fvalue(&FValue::text("ORD-0500")), Some(500));
        assert_eq!(idx1.get_first_fvalue(&FValue::text("订单号")), Some(0));
        assert_eq!(idx1.get_first_fvalue(&FValue::text("金额(元)")), Some(1));
        assert_eq!(idx1.get_first_fvalue(&FValue::text("abc")), Some(2));
        assert_eq!(idx1.get_first_legacy(&FValue::text("ORD-0500")), Some(500));

        // Perform 5 edits across different pages -> CoW overlay patching without full-map clone!
        let mut cur = sheet.clone();
        for (row, code) in [(10u32, "NEW-10"), (300, "NEW-300"), (600, "ORD-0500")] {
            cur.set(row, 0, Cell { value: Value::Text(code.into()), formula: None });
            let (idx_next, reads_next) = cur
                .shared_lookup
                .get_or_build_vertical(&cur, range, &LookupEvalScope::UNSCOPED)
                .unwrap();
            assert_eq!(reads_next, 256);
            assert_eq!(idx_next.get_first_fvalue(&FValue::text(code)), Some(if code == "ORD-0500" { 500 } else { row as usize }));
            if code == "ORD-0500" {
                assert_eq!(idx_next.get_last_fvalue(&FValue::text("ORD-0500")), Some(600));
            }
        }
        // Verify original snapshot `idx1` is still untouched!
        assert_eq!(idx1.get_first_fvalue(&FValue::text("ORD-0010")), Some(10));
        assert_eq!(idx1.get_first_fvalue(&FValue::text("NEW-10")), None);

        // Verify `commit_vertical_after_writeback` and `SharedApproxCol` reuse across unrelated edit.
        let mut num_sheet = Sheet::new("Nums");
        for r in 0..512u32 {
            num_sheet.set(r, 0, Cell { value: Value::Number((512 - r) as f64), formula: None });
        }
        let nrange = (0, 0, 0, 511, 0);
        let (ac1, areads1) = num_sheet
            .shared_lookup
            .get_or_build_approx_col(&num_sheet, nrange, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(areads1, 512);
        let (_, is_desc) = ac1.positions_for_kind(super::super::functions::LookupKind::Number);
        assert!(*is_desc);
        let mut num_other = num_sheet.clone();
        num_other.set(5, 4, Cell { value: Value::Number(99.0), formula: None });
        let (ac2, areads2) = num_other
            .shared_lookup
            .get_or_build_approx_col(&num_other, nrange, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(areads2, 0);
        assert!(Arc::ptr_eq(&ac1, &ac2));
    }

    #[test]
    fn ocr_c2_literal_to_formula_transition_updates_has_formula_flag() {
        let mut sheet = Sheet::new("Sheet1");
        sheet.set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        for r in 1..300u32 {
            sheet.set(r, 0, Cell { value: Value::Number(1000.0 + r as f64), formula: None });
        }
        let range = (0, 0, 0, 299, 0);
        // 1. Build pure-literal vertical lookup index (`has_formula == false`).
        let (ix1, reads1) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &LookupEvalScope::UNSCOPED)
            .unwrap();
        assert_eq!(reads1, 300);
        assert_eq!(ix1.get_first_fvalue(&FValue::Number(100.0)), Some(0));

        // 2. Replace A1 with a formula `=Sheet2!Z1` holding the SAME cached value 100.
        sheet.set(
            0,
            0,
            Cell {
                value: Value::Number(100.0),
                formula: Some("=Sheet2!Z1".into()),
            },
        );
        // 3. A scoped lookup (`allow_formulas == true`, scope does not contain A1) must NOT
        //    keep `entry.has_formula == false` while stamping the new `CellVersion`.
        let scope = std::collections::HashSet::from([(0usize, 0u32, 5u32)]);
        let scoped = LookupEvalScope {
            scope: Some(&scope),
            ..LookupEvalScope::UNSCOPED
        };
        let (ix2, _) = sheet
            .shared_lookup
            .get_or_build_vertical(&sheet, range, &scoped)
            .unwrap();
        assert_eq!(ix2.get_first_fvalue(&FValue::Number(100.0)), Some(0));

        // 4. Subsequent unscoped lookup (`allow_formulas == false`, as in `recalc_all_force`)
        //    MUST NOT hit the cached entry via the fast `CellVersion` path!
        assert!(matches!(
            sheet
                .shared_lookup
                .get_or_build_vertical_status(&sheet, range, &LookupEvalScope::UNSCOPED),
            VerticalBuildResult::Ineligible
        ));
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use crate::{Cell, Value, Workbook};

    // #80: SharedApproxCol lazy xlookup_sorted build must sync ApproxEntry.bytes and trim excess capacity.
    #[test]
    fn m5p3b_80_approx_cache_updates_budget_after_lazy_sorted_index() {
        let mut wb = Workbook::new_blank();
        for r in 0..1024u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(((r / 64) + 1) as f64),
                    formula: None,
                },
            );
        }
        // Start with binary XMATCH (search_mode=2), which populates SharedApproxCol without xlookup_sorted.
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=XMATCH(7.5,A1:A1024,1,2)".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        let bin_pos = match wb.sheets[0].value(0, 1) {
            Value::Number(v) => v,
            other => panic!("binary XMATCH expected Number, got {other:?}"),
        };
        assert!(
            (449.0..=512.0).contains(&bin_pos),
            "binary XMATCH position {bin_pos} outside 449..=512"
        );
        {
            let guard = wb.sheets[0].shared_lookup.0.caches.lock().unwrap();
            assert_eq!(guard.approx.len(), 1);
            let entry = &guard.approx[0];
            assert!(
                entry.col.xlookup_sorted.get().is_none(),
                "binary search must not eagerly allocate xlookup_sorted"
            );
            assert_eq!(entry.bytes, entry.col.approx_bytes());
        }

        // Transition to forward (1) and reverse (-1) approximate XMATCH on the same column.
        wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=XMATCH(7.5,A1:A1024,1,1)".into()),
            },
        );
        wb.sheets[0].set(
            2,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=XMATCH(7.5,A1:A1024,1,-1)".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(449.0));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(512.0));
        {
            let guard = wb.sheets[0].shared_lookup.0.caches.lock().unwrap();
            assert_eq!(guard.approx.len(), 1);
            let entry = &guard.approx[0];
            let sorted = entry
                .col
                .xlookup_sorted
                .get()
                .expect("forward/reverse approximate XMATCH must populate xlookup_sorted");
            assert_eq!(sorted.len(), 16);
            assert!(
                sorted.capacity() <= sorted.len() * 2,
                "deduplicated xlookup_sorted retained bloated capacity {} for {} unique keys",
                sorted.capacity(),
                sorted.len()
            );
            assert_eq!(
                entry.bytes,
                entry.col.approx_bytes(),
                "ApproxEntry.bytes ({}) drifted from live approx_bytes() ({}) after lazy xlookup_sorted init",
                entry.bytes,
                entry.col.approx_bytes()
            );
        }

        // Unrelated edit reuse + inserting another approximate column must keep all entries accounted.
        wb.sheets[0].set(
            0,
            2,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        for r in 0..1024u32 {
            wb.sheets[0].set(
                r,
                3,
                Cell {
                    value: Value::Number(((r / 64) + 1) as f64),
                    formula: None,
                },
            );
        }
        wb.sheets[0].set(
            0,
            4,
            Cell {
                value: Value::Empty,
                formula: Some("=XMATCH(7.5,D1:D1024,1,1)".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(449.0));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(512.0));
        assert_eq!(wb.sheets[0].value(0, 4), Value::Number(449.0));
        {
            let guard = wb.sheets[0].shared_lookup.0.caches.lock().unwrap();
            assert_eq!(guard.approx.len(), 2);
            for entry in &guard.approx {
                assert_eq!(entry.bytes, entry.col.approx_bytes());
            }
        }

        // Lazy xlookup_sorted build must also trigger budget eviction when total exceeds cap.
        let mut evict_sheet = crate::Sheet::new("Evict");
        for r in 0..1024u32 {
            evict_sheet.set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
            evict_sheet.set(
                r,
                1,
                Cell {
                    value: Value::Number((r + 2000) as f64),
                    formula: None,
                },
            );
        }
        let (ac1, _) = evict_sheet
            .shared_lookup
            .get_or_build_approx_col(&evict_sheet, (0, 0, 0, 1023, 0), &super::LookupEvalScope::UNSCOPED)
            .unwrap();
        let (ac2, _) = evict_sheet
            .shared_lookup
            .get_or_build_approx_col(&evict_sheet, (0, 0, 1, 1023, 1), &super::LookupEvalScope::UNSCOPED)
            .unwrap();
        let base_one = ac1.approx_bytes();
        let sorted_extra = 1024 * std::mem::size_of::<(super::FValue, usize, usize)>();
        let tight_cap = base_one + sorted_extra + base_one / 2;
        assert!(base_one * 2 < tight_cap);
        assert!(base_one * 2 + sorted_extra > tight_cap);
        crate::capacity::expansion_cost::observe(Some(("approx.bytes", tight_cap)), || {
            let s = ac2.xlookup_sorted();
            assert_eq!(s.len(), 1024);
        });
        {
            let guard = evict_sheet.shared_lookup.0.caches.lock().unwrap();
            let total: usize = guard.approx.iter().map(|e| e.bytes).sum();
            assert_eq!(guard.approx.len(), 1, "older approx entry must be evicted after lazy sorted growth");
            assert!(std::sync::Arc::ptr_eq(&guard.approx[0].col, &ac2));
            assert_eq!(guard.approx[0].bytes, guard.approx[0].col.approx_bytes());
            assert!(total <= tight_cap, "approx cache total {total} exceeded cap {tight_cap}");
        }
    }
}
