use crate::biff_text::BiffText;
use std::{
    borrow::Cow,
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    sync::{Arc, Mutex},
};

/// Spreadsheet strings are sequences of UTF-16 code units. Most can use the
/// existing shared UTF-8 storage directly. Legacy MID and REPLACE may also
/// return an unpaired surrogate, which must survive cell references and XLSX.
#[derive(Clone, Debug)]
pub struct CellText(Repr);

#[derive(Clone, Debug)]
enum Repr {
    Unicode(Arc<str>),
    Unpaired(Arc<Unpaired>),
    Biff(Arc<AnnotatedText>),
    Ooxml(Arc<OoxmlText>),
}

#[derive(Debug, PartialEq)]
struct OoxmlText {
    display: Arc<str>,
    units: Option<Box<[u16]>>,
    runs: Vec<crate::richtext::RunSource>,
}

#[derive(Debug)]
struct AnnotatedText {
    display: Arc<str>,
    source: Arc<BiffText>,
}

// Formula and lookup equality depend on UTF-16 text. Storage identity also
// distinguishes source formatting and pronunciation attached to the literal.
impl PartialEq for CellText {
    fn eq(&self, other: &Self) -> bool {
        match (self.unpaired_units(), other.unpaired_units()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.as_ref() == other.as_ref(),
            _ => false,
        }
    }
}
impl Eq for CellText {}
impl Hash for CellText {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if let Some(units) = self.unpaired_units() {
            1u8.hash(state);
            units.hash(state);
        } else {
            0u8.hash(state);
            self.as_ref().hash(state);
        }
    }
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Unpaired {
    units: Box<[u16]>,
    display: Arc<str>,
}

impl CellText {
    pub(crate) fn with_run_sources(self, runs: Vec<crate::richtext::RunSource>) -> Self {
        if runs.is_empty() {
            return self;
        }
        // Keep the same non-recursive access to display text and UTF-16 units as
        // ordinary literals. Only rich literals carry the additional source data.
        Self(Repr::Ooxml(Arc::new(OoxmlText {
            display: Arc::clone(&self),
            units: self.unpaired_units().map(Into::into),
            runs,
        })))
    }

    pub(crate) fn run_sources(&self) -> &[crate::richtext::RunSource] {
        match &self.0 {
            Repr::Ooxml(source) => &source.runs,
            _ => &[],
        }
    }

    pub(crate) fn with_biff_text(display: Arc<str>, source: Arc<BiffText>) -> Self {
        Self(Repr::Biff(Arc::new(AnnotatedText { display, source })))
    }

    pub(crate) fn biff_text(&self) -> Option<&BiffText> {
        match &self.0 {
            Repr::Biff(t) => Some(&t.source),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn shares_storage(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Unicode(a), Repr::Unicode(b)) => Arc::ptr_eq(a, b),
            (Repr::Unpaired(a), Repr::Unpaired(b)) => Arc::ptr_eq(a, b),
            (Repr::Biff(a), Repr::Biff(b)) => Arc::ptr_eq(a, b),
            (Repr::Ooxml(a), Repr::Ooxml(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Dictionary entries can be shared only when replacement preserves every
    /// literal attribute. Formula equality above intentionally compares text alone.
    #[inline]
    pub(crate) fn same_stored_value(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Unicode(a), Repr::Unicode(b)) => Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref(),
            (Repr::Unpaired(a), Repr::Unpaired(b)) => a == b,
            (Repr::Ooxml(a), Repr::Ooxml(b)) => Arc::ptr_eq(a, b) || a == b,
            (Repr::Biff(a), Repr::Biff(b)) => {
                Arc::ptr_eq(a, b) || (a.display == b.display && a.source == b.source)
            }
            _ => false,
        }
    }

    /// Create a plain Unicode `CellText`, interning short strings (`<= 128 B`)
    /// through the bounded thread-local 2-way cache.
    #[inline]
    pub fn from_interned(s: &str) -> Self {
        Self(Repr::Unicode(crate::model::intern_short_str(s)))
    }

    /// Create a plain Unicode `CellText` from an owned `String`, interning short
    /// strings (`<= 128 B`) and converting longer strings directly into `Arc<str>`.
    #[inline]
    pub fn from_interned_owned(s: String) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        if s.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES {
            Self(Repr::Unicode(crate::model::intern_short_str(&s)))
        } else {
            Self(Repr::Unicode(Arc::<str>::from(s)))
        }
    }

    /// Canonicalize a plain Unicode short `CellText` (`<= 128 B`) through the current
    /// thread's short-string cache without allocating on a miss. Preserves `Unpaired`,
    /// `Biff`, and long strings untouched.
    #[inline]
    pub(crate) fn intern_existing(&self) -> Self {
        match &self.0 {
            Repr::Unicode(arc) if arc.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES => {
                Self(Repr::Unicode(crate::model::intern_short_arc(Arc::clone(arc))))
            }
            _ => self.clone(),
        }
    }

    #[inline]
    pub(crate) fn into_interned(self) -> Self {
        match self.0 {
            Repr::Unicode(arc) if arc.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES => {
                Self(Repr::Unicode(crate::model::intern_short_arc(arc)))
            }
            other => Self(other),
        }
    }

    pub fn from_utf16(units: Vec<u16>) -> Self {
        if units.is_empty() {
            return Self::default();
        }
        // Fast zero-String-allocation stack UTF-8 decode for short valid UTF-16 (<= 128 UTF-8 B).
        if units.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES {
            let mut stack = [0u8; crate::model::SHORT_STR_INTERN_MAX_BYTES];
            let mut len = 0usize;
            let mut overflow = false;
            let mut unpaired = false;
            for item in char::decode_utf16(units.iter().copied()) {
                match item {
                    Ok(ch) => {
                        let need = ch.len_utf8();
                        if len + need > stack.len() {
                            overflow = true;
                            break;
                        }
                        ch.encode_utf8(&mut stack[len..len + need]);
                        len += need;
                    }
                    Err(_) => {
                        unpaired = true;
                        break;
                    }
                }
            }
            if !overflow && !unpaired {
                // Safety: every byte in `stack[..len]` was written by `char::encode_utf8`.
                let s = unsafe { std::str::from_utf8_unchecked(&stack[..len]) };
                return Self::from_interned(s);
            }
            if unpaired {
                return Self(Repr::Unpaired(Arc::new(Unpaired {
                    display: String::from_utf16_lossy(&units).into(),
                    units: units.into_boxed_slice(),
                })));
            }
        }
        match String::from_utf16(&units) {
            Ok(text) => Self::from_interned_owned(text),
            Err(_) => Self(Repr::Unpaired(Arc::new(Unpaired {
                display: String::from_utf16_lossy(&units).into(),
                units: units.into_boxed_slice(),
            }))),
        }
    }

    /// Decode UTF-16 code units without touching the formula thread-local cache
    /// (used by workbook-scoped XLSX loaders that manage their own bounded pool).
    pub(crate) fn from_utf16_uninterned(units: Vec<u16>) -> Self {
        if units.is_empty() {
            return Self::default();
        }
        match String::from_utf16(&units) {
            Ok(text) => Arc::<str>::from(text).into(),
            Err(_) => Self(Repr::Unpaired(Arc::new(Unpaired {
                display: String::from_utf16_lossy(&units).into(),
                units: units.into_boxed_slice(),
            }))),
        }
    }

    pub fn unpaired_units(&self) -> Option<&[u16]> {
        match &self.0 {
            Repr::Unicode(_) | Repr::Biff(_) => None,
            Repr::Unpaired(text) => Some(&text.units),
            Repr::Ooxml(source) => source.units.as_deref(),
        }
    }

    pub(crate) fn utf16(&self) -> Cow<'_, [u16]> {
        match self.unpaired_units() {
            Some(units) => Cow::Borrowed(units),
            None => Cow::Owned(self.encode_utf16().collect()),
        }
    }

    /// Exact length in UTF-16 code units (the unit of Excel's cell text limit).
    pub(crate) fn utf16_len(&self) -> usize {
        match self.unpaired_units() {
            Some(units) => units.len(),
            None if self.is_ascii() => self.len(),
            None => self.encode_utf16().count(),
        }
    }

    /// `self & other`, or `None` when the result would pass the 32,767-unit cell
    /// limit (Excel's `#VALUE!`). The length is checked before anything is copied.
    pub(crate) fn concat(&self, other: &Self) -> Option<Self> {
        let bytes = self.len().checked_add(other.len())?;
        if !within_cell_text_limit(bytes, || self.utf16_len() + other.utf16_len()) {
            return None;
        }
        Some(self.concat_unchecked(other))
    }

    fn concat_unchecked(&self, other: &Self) -> Self {
        if self.unpaired_units().is_some() || other.unpaired_units().is_some() {
            let mut units = self.utf16().into_owned();
            units.extend_from_slice(&other.utf16());
            return Self::from_utf16(units);
        }
        if self.is_empty() {
            if other.is_empty() {
                return Self::default();
            }
            let arc = Arc::clone(other);
            return if arc.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES {
                Self(Repr::Unicode(crate::model::intern_short_arc(arc)))
            } else {
                Self(Repr::Unicode(arc))
            };
        }
        if other.is_empty() {
            let arc = Arc::clone(self);
            return if arc.len() <= crate::model::SHORT_STR_INTERN_MAX_BYTES {
                Self(Repr::Unicode(crate::model::intern_short_arc(arc)))
            } else {
                Self(Repr::Unicode(arc))
            };
        }
        let total = self.len() + other.len();
        if total <= crate::model::SHORT_STR_INTERN_MAX_BYTES {
            let mut stack = [0u8; crate::model::SHORT_STR_INTERN_MAX_BYTES];
            stack[..self.len()].copy_from_slice(self.as_bytes());
            stack[self.len()..total].copy_from_slice(other.as_bytes());
            // Safety: concatenating two valid UTF-8 `&str` slices yields valid UTF-8.
            let combined = unsafe { std::str::from_utf8_unchecked(&stack[..total]) };
            return Self::from_interned(combined);
        }
        let mut result = String::with_capacity(total);
        result.push_str(self);
        result.push_str(other);
        Arc::<str>::from(result).into()
    }
}

impl Deref for CellText {
    type Target = Arc<str>;

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Repr::Unicode(s) => s,
            Repr::Unpaired(s) => &s.display,
            Repr::Biff(s) => &s.display,
            Repr::Ooxml(source) => &source.display,
        }
    }
}

impl From<Arc<str>> for CellText {
    fn from(s: Arc<str>) -> Self {
        Self(Repr::Unicode(s))
    }
}

impl AsRef<str> for CellText {
    fn as_ref(&self) -> &str {
        self.deref().as_ref()
    }
}

impl Default for CellText {
    fn default() -> Self {
        crate::model::StringPool::empty_arc().into()
    }
}

impl From<&str> for CellText {
    fn from(s: &str) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        Arc::<str>::from(s).into()
    }
}

impl From<String> for CellText {
    fn from(s: String) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        Arc::<str>::from(s).into()
    }
}

impl fmt::Display for CellText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

/// Excel and WPS cap a cell's text at 32,767 UTF-16 code units; text-building
/// formula results beyond it are `#VALUE!`.
pub(crate) const CELL_TEXT_MAX_UTF16: usize = 32_767;

/// Whether text of `utf8_bytes` UTF-8 bytes fits the cell text limit. A UTF-16
/// unit takes 1–3 UTF-8 bytes (a surrogate pair takes 4 bytes for 2 units, and a
/// lone surrogate is displayed as the 3-byte U+FFFD), so `units <= bytes <= 3 * units`:
/// both ends are decided in O(1) and `exact_units` only runs in between.
#[inline]
pub(crate) fn within_cell_text_limit(utf8_bytes: usize, exact_units: impl FnOnce() -> usize) -> bool {
    if utf8_bytes <= CELL_TEXT_MAX_UTF16 {
        return true;
    }
    if utf8_bytes > CELL_TEXT_MAX_UTF16 * 3 {
        return false;
    }
    exact_units() <= CELL_TEXT_MAX_UTF16
}

/// Whether a plain string fits the cell text limit.
#[inline]
pub(crate) fn str_within_cell_text_limit(s: &str) -> bool {
    within_cell_text_limit(s.len(), || s.encode_utf16().count())
}

#[derive(Default)]
pub(crate) struct CellTextBuffer {
    text: String,
    wide: Option<Vec<u16>>,
    /// Exact UTF-16 length of `text`, tracked once `try_push` neared the cell limit.
    text_units: Option<usize>,
}

impl CellTextBuffer {
    /// Appends `piece` unless the result would pass the 32,767-unit cell limit, in
    /// which case nothing is copied and `false` is returned. Exact counting starts
    /// only once the UTF-8 total passes the limit, and is then kept incrementally.
    pub fn try_push(&mut self, piece: &CellText) -> bool {
        let known_units = match &self.wide {
            Some(wide) => Some(wide.len()),
            None => self.text_units,
        };
        // UTF-8 bytes bound UTF-16 units from above.
        let upper = known_units.unwrap_or(self.text.len()).saturating_add(piece.len());
        let mut piece_units = None;
        if upper > CELL_TEXT_MAX_UTF16 {
            let current = match known_units {
                Some(units) => units,
                None => {
                    if self.text.len() > CELL_TEXT_MAX_UTF16 * 3 {
                        return false;
                    }
                    let units = self.text.encode_utf16().count();
                    self.text_units = Some(units);
                    units
                }
            };
            if current > CELL_TEXT_MAX_UTF16
                || piece.len() > (CELL_TEXT_MAX_UTF16 - current) * 3
            {
                return false;
            }
            let pu = piece.utf16_len();
            if pu > CELL_TEXT_MAX_UTF16 - current {
                return false;
            }
            piece_units = Some(pu);
        }
        if self.wide.is_none()
            && let Some(units) = self.text_units
        {
            self.text_units = Some(units + piece_units.unwrap_or_else(|| piece.utf16_len()));
        }
        self.push(piece);
        true
    }

    /// Appends plain UTF-8 `piece` unless the result would pass the 32,767-unit cell
    /// limit, in which case nothing is copied and `false` is returned.
    pub fn try_push_str(&mut self, piece: &str) -> bool {
        let known_units = match &self.wide {
            Some(wide) => Some(wide.len()),
            None => self.text_units,
        };
        let upper = known_units.unwrap_or(self.text.len()).saturating_add(piece.len());
        let mut piece_units = None;
        if upper > CELL_TEXT_MAX_UTF16 {
            let current = match known_units {
                Some(units) => units,
                None => {
                    if self.text.len() > CELL_TEXT_MAX_UTF16 * 3 {
                        return false;
                    }
                    let units = self.text.encode_utf16().count();
                    self.text_units = Some(units);
                    units
                }
            };
            if current > CELL_TEXT_MAX_UTF16
                || piece.len() > (CELL_TEXT_MAX_UTF16 - current) * 3
            {
                return false;
            }
            let pu = if piece.is_ascii() { piece.len() } else { piece.encode_utf16().count() };
            if pu > CELL_TEXT_MAX_UTF16 - current {
                return false;
            }
            piece_units = Some(pu);
        }
        if let Some(wide) = &mut self.wide {
            wide.extend(piece.encode_utf16());
        } else {
            if let Some(units) = self.text_units {
                let pu = piece_units.unwrap_or_else(|| {
                    if piece.is_ascii() { piece.len() } else { piece.encode_utf16().count() }
                });
                self.text_units = Some(units + pu);
            }
            self.text.push_str(piece);
        }
        true
    }

    pub fn push(&mut self, text: &CellText) {
        if let Some(new) = text.unpaired_units() {
            let wide = self
                .wide
                .get_or_insert_with(|| self.text.encode_utf16().collect());
            wide.extend_from_slice(new);
        } else if let Some(wide) = &mut self.wide {
            wide.extend(text.encode_utf16());
        } else {
            self.text.push_str(text);
        }
    }

    pub fn finish(self) -> CellText {
        match self.wide {
            Some(units) => CellText::from_utf16(units),
            None => CellText::from_interned_owned(self.text),
        }
    }

    pub fn finish_uninterned(self) -> CellText {
        match self.wide {
            Some(units) => CellText::from_utf16_uninterned(units),
            None => self.text.into(),
        }
    }
}

const SHARED_INTERN_SHARDS: usize = 64;
const SHARED_INTERN_SETS_PER_SHARD: usize = 128;
const SHARED_INTERN_WAYS: usize = 4; // 64 × 128 × 4 = 32,768 bounded slots (~512 KB full table)

/// Bounded, lock-sharded L2 string interning pool scoped to a single workbook load
/// or parallel recalculation pass (dropped immediately when the operation completes).
///
/// Each of the 64 shards lazily allocates a 128-set × 4-way LRU table (`8 KB` per
/// touched shard, `512 KB` max across all shards; zero heap allocation when unused).
pub(crate) struct SharedTextInterner {
    shards: [Mutex<Vec<[Option<Arc<str>>; SHARED_INTERN_WAYS]>>; SHARED_INTERN_SHARDS],
}

impl Default for SharedTextInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedTextInterner {
    pub(crate) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(Vec::new())),
        }
    }

    #[inline]
    fn shard_and_set(h: u64) -> (usize, usize) {
        // Uses bits 24..30 for shard and 16..23 for set, completely disjoint from L1 bits 0..12.
        let shard = ((h >> 24) as usize) & (SHARED_INTERN_SHARDS - 1);
        let set = ((h >> 16) as usize) & (SHARED_INTERN_SETS_PER_SHARD - 1);
        (shard, set)
    }

    #[inline]
    pub(crate) fn intern_str_with_hash(&self, s: &str, h: u64) -> Arc<str> {
        let (shard_idx, set_idx) = Self::shard_and_set(h);
        let mut sets = self.shards[shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if sets.is_empty() {
            sets.resize_with(SHARED_INTERN_SETS_PER_SHARD, || [None, None, None, None]);
        }
        let set = &mut sets[set_idx];
        for way in 0..SHARED_INTERN_WAYS {
            if let Some(existing) = &set[way]
                && existing.len() == s.len()
                && existing.as_ref() == s
            {
                let out = Arc::clone(existing);
                if way > 0 {
                    set[..=way].rotate_right(1);
                }
                return out;
            }
        }
        let arc: Arc<str> = s.into();
        set.rotate_right(1);
        set[0] = Some(Arc::clone(&arc));
        arc
    }

    #[inline]
    pub(crate) fn intern_arc_with_hash(&self, arc: Arc<str>, h: u64) -> Arc<str> {
        let (shard_idx, set_idx) = Self::shard_and_set(h);
        let mut sets = self.shards[shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if sets.is_empty() {
            sets.resize_with(SHARED_INTERN_SETS_PER_SHARD, || [None, None, None, None]);
        }
        let set = &mut sets[set_idx];
        for way in 0..SHARED_INTERN_WAYS {
            if let Some(existing) = &set[way]
                && (Arc::ptr_eq(existing, &arc)
                    || (existing.len() == arc.len() && existing.as_ref() == arc.as_ref()))
            {
                let out = Arc::clone(existing);
                if way > 0 {
                    set[..=way].rotate_right(1);
                }
                return out;
            }
        }
        set.rotate_right(1);
        set[0] = Some(Arc::clone(&arc));
        arc
    }
}

/// Lock-free per-worker 2-way set-associative L1 cache optionally backed by a
/// bounded `SharedTextInterner` L2 pool. Lazily allocates its L1 table on first
/// short string (zero heap allocation when a worker never encounters eligible text).
pub(crate) struct LocalTextInterner<'a> {
    sets: Vec<[Option<Arc<str>>; 2]>,
    l1_sets: usize,
    max_bytes: usize,
    shared: Option<&'a SharedTextInterner>,
}

impl<'a> LocalTextInterner<'a> {
    #[inline]
    pub(crate) fn new(
        l1_sets: usize,
        max_bytes: usize,
        shared: Option<&'a SharedTextInterner>,
    ) -> Self {
        debug_assert!(l1_sets.is_power_of_two() && l1_sets <= (1 << 16));
        Self {
            sets: Vec::new(),
            l1_sets,
            max_bytes,
            shared,
        }
    }

    /// Per-worker formula-recalc L1 (`1024 sets × 2 ways = 2048 slots`, `32 KB` lazy)
    /// backed by a recalc-scoped `SharedTextInterner` for `<= 128 B` text results.
    #[inline]
    pub(crate) fn new_formula(shared: &'a SharedTextInterner) -> Self {
        Self::new(1024, crate::model::SHORT_STR_INTERN_MAX_BYTES, Some(shared))
    }

    #[inline]
    pub(crate) fn intern_str(&mut self, s: &str) -> Arc<str> {
        if s.is_empty() {
            return crate::model::StringPool::empty_arc();
        }
        if s.len() > self.max_bytes {
            return s.into();
        }
        let h = crate::model::hash_short_bytes(s.as_bytes());
        if self.sets.is_empty() {
            self.sets.resize_with(self.l1_sets, || [None, None]);
        }
        let idx = (h as usize) & (self.l1_sets - 1);
        let set = &mut self.sets[idx];
        if let Some(a) = &set[0]
            && a.len() == s.len()
            && a.as_ref() == s
        {
            return Arc::clone(a);
        }
        if let Some(b) = &set[1]
            && b.len() == s.len()
            && b.as_ref() == s
        {
            let out = Arc::clone(b);
            set.swap(0, 1);
            return out;
        }
        let arc = match self.shared {
            Some(l2) => l2.intern_str_with_hash(s, h),
            None => Arc::<str>::from(s),
        };
        set[1] = set[0].replace(Arc::clone(&arc));
        arc
    }

    #[inline]
    pub(crate) fn intern_arc(&mut self, arc: Arc<str>) -> Arc<str> {
        if arc.is_empty() {
            return crate::model::StringPool::empty_arc();
        }
        if arc.len() > self.max_bytes {
            return arc;
        }
        let h = crate::model::hash_short_bytes(arc.as_bytes());
        if self.sets.is_empty() {
            self.sets.resize_with(self.l1_sets, || [None, None]);
        }
        let idx = (h as usize) & (self.l1_sets - 1);
        let set = &mut self.sets[idx];
        if let Some(a) = &set[0]
            && (Arc::ptr_eq(a, &arc) || (a.len() == arc.len() && a.as_ref() == arc.as_ref()))
        {
            return Arc::clone(a);
        }
        if let Some(b) = &set[1]
            && (Arc::ptr_eq(b, &arc) || (b.len() == arc.len() && b.as_ref() == arc.as_ref()))
        {
            let out = Arc::clone(b);
            set.swap(0, 1);
            return out;
        }
        let canonical = match self.shared {
            Some(l2) => l2.intern_arc_with_hash(arc, h),
            None => arc,
        };
        set[1] = set[0].replace(Arc::clone(&canonical));
        canonical
    }

    #[inline]
    pub(crate) fn intern_cell_text(&mut self, ct: CellText) -> CellText {
        match ct.0 {
            Repr::Unicode(arc) if arc.len() <= self.max_bytes => {
                CellText(Repr::Unicode(self.intern_arc(arc)))
            }
            other => CellText(other),
        }
    }
}

impl serde::Serialize for CellText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.unpaired_units() {
            Some(units) => serde::Serialize::serialize(units, serializer),
            None => serializer.serialize_str(self),
        }
    }
}

impl<'de> serde::Deserialize<'de> for CellText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum WireText {
            Unicode(String),
            Utf16(Vec<u16>),
        }
        Ok(match WireText::deserialize(deserializer)? {
            WireText::Unicode(s) => s.into(),
            WireText::Utf16(units) => Self::from_utf16(units),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_string_interning_bounds_evicts_and_preserves_special_reprs() {
        crate::model::clear_short_str_tls();

        // Short ASCII & CJK (<= 128 B) share identical Arc<str> pointers
        let a1 = CellText::from_interned("华东-Q1");
        let a2 = CellText::from_interned("华东-Q1");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(a1.shares_storage(&a2));

        // Exact 128 B boundary is interned; 129 B bypasses interning accurately
        let s128 = "a".repeat(128);
        let b1 = CellText::from_interned(&s128);
        let b2 = CellText::from_interned_owned(s128.clone());
        assert!(Arc::ptr_eq(&b1, &b2));
        assert_eq!(b1.as_ref(), s128);

        let s129 = "b".repeat(129);
        let l1 = CellText::from_interned(&s129);
        let l2 = CellText::from_interned_owned(s129.clone());
        assert_eq!(l1.as_ref(), s129);
        assert_eq!(l2.as_ref(), s129);
        assert!(!Arc::ptr_eq(&l1, &l2));

        // Empty strings all share the single static empty Arc<str>
        let e1 = CellText::default();
        let e2 = CellText::from("");
        let e3 = CellText::from_interned("");
        let e4 = CellText::from_utf16(Vec::new());
        assert!(Arc::ptr_eq(&e1, &e2));
        assert!(Arc::ptr_eq(&e1, &e3));
        assert!(Arc::ptr_eq(&e1, &e4));

        // CellText::from_utf16 interns short valid UTF-16 and preserves unpaired surrogates
        let u16_valid: Vec<u16> = "Dept-财务".encode_utf16().collect();
        let u1 = CellText::from_utf16(u16_valid.clone());
        let u2 = CellText::from_utf16(u16_valid);
        assert!(Arc::ptr_eq(&u1, &u2));
        assert_eq!(u1.as_ref(), "Dept-财务");

        let unpaired = CellText::from_utf16(vec![0x0041, 0xD800, 0x0042]);
        assert_eq!(unpaired.unpaired_units(), Some(&[0x0041, 0xD800, 0x0042][..]));

        // CellText::concat uses stack buffer + interning for short strings, handles long & BiffText
        let c1 = CellText::from("PRE-").concat(&CellText::from("OK")).unwrap();
        let c2 = CellText::from("PRE-").concat(&CellText::from("OK")).unwrap();
        assert!(Arc::ptr_eq(&c1, &c2));
        assert_eq!(c1.as_ref(), "PRE-OK");

        let long_c = CellText::from("x".repeat(100)).concat(&CellText::from("y".repeat(60))).unwrap();
        assert_eq!(long_c.len(), 160);
        assert!(long_c.starts_with("xxxx") && long_c.ends_with("yyyy"));

        // CellTextBuffer::finish interns short results
        let mut buf1 = CellTextBuffer::default();
        buf1.push(&CellText::from("AB"));
        buf1.push(&CellText::from("CD"));
        let mut buf2 = CellTextBuffer::default();
        buf2.push(&CellText::from("A"));
        buf2.push(&CellText::from("BCD"));
        let f1 = buf1.finish();
        let f2 = buf2.finish();
        assert!(Arc::ptr_eq(&f1, &f2));

        // Bounded eviction + TLS cleanup: inserting 10,000 unique strings drops evicted slots
        // and `clear_short_str_tls()` drops all remaining cached Arc refs back to strong_count == 1.
        let mut kept: Vec<CellText> = Vec::with_capacity(10_000);
        for i in 0..10_000u32 {
            kept.push(CellText::from_interned(&format!("uniq-key-{i:06}")));
        }
        let retained_before_clear = kept.iter().filter(|ct| Arc::strong_count(ct) > 1).count();
        assert!(
            retained_before_clear <= 2048,
            "TLS cache must stay strictly bounded at <= 2048 slots, got {retained_before_clear}"
        );
        crate::model::clear_short_str_tls();
        let retained_after_clear = kept.iter().filter(|ct| Arc::strong_count(ct) > 1).count();
        assert_eq!(retained_after_clear, 0, "clear_short_str_tls must release all cached refs");
    }

    #[test]
    fn shared_and_local_interner_unifies_across_threads_and_releases_on_drop() {
        let shared = Arc::new(SharedTextInterner::new());
        let labels: Vec<String> = (0..64).map(|i| format!("Region-{i:02}-部门")).collect();

        let mut handles = Vec::new();
        for _ in 0..4 {
            let shared_c = Arc::clone(&shared);
            let labels_c = labels.clone();
            handles.push(std::thread::spawn(move || {
                let mut local = LocalTextInterner::new(1024, 256, Some(&shared_c));
                labels_c
                    .iter()
                    .map(|s| local.intern_str(s))
                    .collect::<Vec<_>>()
            }));
        }
        let per_thread: Vec<Vec<Arc<str>>> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();

        for i in 0..labels.len() {
            let base = &per_thread[0][i];
            for t in 1..4 {
                assert!(
                    Arc::ptr_eq(base, &per_thread[t][i]),
                    "thread {t} string {i} ({}) must share Arc<str> via SharedTextInterner",
                    labels[i]
                );
            }
        }

        // Dropping SharedTextInterner immediately releases L2 references (strong_count == 4 thread outputs).
        drop(shared);
        for i in 0..labels.len() {
            assert_eq!(Arc::strong_count(&per_thread[0][i]), 4);
        }

        // Bounded L2 capacity: flooding with 40,000 unique strings stays <= 32,768 retained entries.
        let bounded = SharedTextInterner::new();
        let mut local = LocalTextInterner::new(512, 256, Some(&bounded));
        let mut uniques: Vec<Arc<str>> = Vec::with_capacity(40_000);
        for i in 0..40_000u32 {
            uniques.push(local.intern_str(&format!("flood-{i:06}")));
        }
        drop(local);
        let retained_l2 = uniques.iter().filter(|a| Arc::strong_count(a) > 1).count();
        assert!(
            retained_l2 <= SHARED_INTERN_SHARDS * SHARED_INTERN_SETS_PER_SHARD * SHARED_INTERN_WAYS,
            "L2 cache exceeded bounded slot ceiling: {retained_l2}"
        );
        drop(bounded);
        assert_eq!(
            uniques.iter().filter(|a| Arc::strong_count(a) > 1).count(),
            0,
            "dropping SharedTextInterner must release all L2 refs"
        );
    }
}
