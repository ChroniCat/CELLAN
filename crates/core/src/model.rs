use crate::store::{CellStyles, CellView, ColSlab, ColSlice, Store};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct CellRef {
    pub row: u32, // 0-based
    pub col: u32, // 0-based
}

impl CellRef {
    pub fn new(row: u32, col: u32) -> Self {
        Self { row, col }
    }
}

pub use crate::cell_text::CellText;
pub use crate::layout::{AxisStyles, StyleSpan};

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Value {
    #[default]
    Empty,
    Number(f64),
    Text(CellText),
    Bool(bool),
    /// 真正的错误值（`=1/0` 算出来的），与「用户输入的文本 `#DIV/0!`」是两回事。
    Error(crate::formula::ErrKind),
}

/// 驻留字符串池：在单次流式加载、排序或聚合中将重复文本去重为共享 `Arc<str>`，
/// 命中已有文本时零堆分配（直接 `HashSet<Arc<str>>::get(&str)` 后递增引用计数）。
#[derive(Clone, Debug, Default)]
pub struct StringPool {
    table: std::collections::HashSet<std::sync::Arc<str>>,
}

impl StringPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            table: std::collections::HashSet::with_capacity(cap),
        }
    }

    #[inline]
    pub fn empty_arc() -> std::sync::Arc<str> {
        static EMPTY: std::sync::OnceLock<std::sync::Arc<str>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| "".into()).clone()
    }

    pub fn intern(&mut self, s: &str) -> std::sync::Arc<str> {
        if s.is_empty() {
            return Self::empty_arc();
        }
        if let Some(existing) = self.table.get(s) {
            return existing.clone();
        }
        let arc: std::sync::Arc<str> = s.into();
        self.table.insert(arc.clone());
        arc
    }

    pub fn intern_owned(&mut self, s: String) -> std::sync::Arc<str> {
        if s.is_empty() {
            return Self::empty_arc();
        }
        if let Some(existing) = self.table.get(s.as_str()) {
            return existing.clone();
        }
        let arc: std::sync::Arc<str> = s.into();
        self.table.insert(arc.clone());
        arc
    }

    pub fn intern_arc(&mut self, s: std::sync::Arc<str>) -> std::sync::Arc<str> {
        if s.is_empty() {
            return Self::empty_arc();
        }
        if let Some(existing) = self.table.get(s.as_ref()) {
            return existing.clone();
        }
        self.table.insert(s.clone());
        s
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }
}

/// 零堆分配栈缓冲数字格式化回调：保留 Excel 15 位有效数字精度，避免极小数截断成 0。
#[inline]
pub fn with_formatted_number<R>(n: f64, f: impl FnOnce(&str) -> R) -> R {
    use std::fmt::Write;
    if n.is_nan() || n.is_infinite() {
        return f("#NUM!");
    }
    if n == 0.0 {
        return f("0");
    }
    let abs = n.abs();
    if n.fract() == 0.0 && abs < 1e15 {
        let mut buf = [0u8; 24];
        return f(crate::style::format_i64_into(n as i64, &mut buf));
    }
    if abs >= 1e15 || abs < 1e-10 {
        let mut stack = crate::style::StackFmt::<64>::new();
        if write!(stack, "{:.14e}", n).is_ok() {
            let s = stack.as_str();
            if let Some((mant, exp_s)) = s.split_once('e') {
                let mut m = mant.trim_end_matches('0');
                if let Some(stripped) = m.strip_suffix('.') {
                    m = stripped;
                }
                if m == "-0" {
                    return f("0");
                }
                let exp: i32 = exp_s.parse().unwrap_or(0);
                let mut out = crate::style::StackFmt::<64>::new();
                if write!(
                    out,
                    "{}E{}{:02}",
                    m,
                    if exp < 0 { '-' } else { '+' },
                    exp.abs()
                )
                .is_ok()
                {
                    return f(out.as_str());
                }
            }
        }
        return f(&format!("{n:E}"));
    }
    // 1e-10 <= |n| < 1e15：按 15 位有效数字决定小数位数，再去掉尾零
    let exp = abs.log10().floor() as i32;
    let dec = (14 - exp).clamp(0, 24) as usize;
    let mut stack = crate::style::StackFmt::<64>::new();
    if write!(stack, "{n:.dec$}").is_ok() {
        stack.trim_decimal_zeros_from(0);
        let s = stack.as_str();
        if s == "-0" {
            return f("0");
        }
        return f(s);
    }
    let s = format!("{n:.dec$}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    f(if trimmed == "-0" { "0" } else { trimmed })
}

/// 数字显示：整数不带小数点，小数最多 10 位并去掉尾零
#[inline]
pub fn format_number(n: f64) -> String {
    with_formatted_number(n, str::to_owned)
}

/// 线程局部短字符串驻留最大字节数（`<= 128 B`）。
pub(crate) const SHORT_STR_INTERN_MAX_BYTES: usize = 128;

const SHORT_STR_INTERN_SETS: usize = 1024; // 1024 sets × 2 ways = 2048 slots (~32 KB table)

/// 快速 64 位短字节切片哈希（8 字节字宽 FxHash + splitmix64 尾混洗，
/// 确保高位与低位均有完整雪崩分布，供 L1 集合 / L2 分片与集合无重叠切分）。
#[inline]
pub(crate) fn hash_short_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517cc1b727220a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_ne_bytes(c.try_into().unwrap());
        h = (h.rotate_left(5) ^ v).wrapping_mul(K);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = 0u64;
        for &b in rem {
            tail = (tail << 8) | u64::from(b);
        }
        h = (h.rotate_left(5) ^ tail).wrapping_mul(K);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h
}

thread_local! {
    /// 2 路组相联线程局部短字符串驻留池（1024 组 × 2 路 = 2048 槽，惰性分配，满表 32 KB）。
    static SHORT_STR_CACHE: std::cell::RefCell<Vec<[Option<std::sync::Arc<str>>; 2]>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// 清空当前线程的短字符串驻留缓存（供持久化工作池空闲回收时释放已关闭工作簿的 `Arc<str>` 引用）。
pub(crate) fn clear_short_str_tls() {
    let _ = SHORT_STR_CACHE.try_with(|cell| {
        if let Ok(mut sets) = cell.try_borrow_mut() {
            sets.clear();
            sets.shrink_to_fit();
        }
    });
}

/// 线程局部短字符串 2 路组相联驻留池（2048 槽，仅驻留 `<= 128 B` 文本），
/// 让运行期 `parse_input`、查找替换、分列、公式文本求值等高频路径自动共享同一 `Arc<str>` 分配。
#[inline]
pub fn intern_short_str(s: &str) -> std::sync::Arc<str> {
    if s.is_empty() {
        return StringPool::empty_arc();
    }
    if s.len() > SHORT_STR_INTERN_MAX_BYTES {
        return s.into();
    }
    let h = hash_short_bytes(s.as_bytes());
    let set_idx = (h as usize) & (SHORT_STR_INTERN_SETS - 1);
    SHORT_STR_CACHE.with(|cell| {
        let mut sets = cell.borrow_mut();
        if sets.is_empty() {
            sets.resize_with(SHORT_STR_INTERN_SETS, || [None, None]);
        }
        let set = &mut sets[set_idx];
        if let Some(a) = &set[0]
            && a.len() == s.len()
            && a.as_ref() == s
        {
            return std::sync::Arc::clone(a);
        }
        if let Some(b) = &set[1]
            && b.len() == s.len()
            && b.as_ref() == s
        {
            let out = std::sync::Arc::clone(b);
            set.swap(0, 1);
            return out;
        }
        let arc: std::sync::Arc<str> = s.into();
        set[1] = set[0].replace(std::sync::Arc::clone(&arc));
        arc
    })
}

/// 将已有的短 `Arc<str>` 经当前线程 2 路驻留池归一化（命中时复用同一 `Arc<str>`，未命中时零堆分配直接登记返回），
/// 让并行工作线程产出的重复短文本在写回主线程时收敛为同一共享指针。
#[inline]
pub fn intern_short_arc(arc: std::sync::Arc<str>) -> std::sync::Arc<str> {
    if arc.is_empty() {
        return StringPool::empty_arc();
    }
    if arc.len() > SHORT_STR_INTERN_MAX_BYTES {
        return arc;
    }
    let h = hash_short_bytes(arc.as_bytes());
    let set_idx = (h as usize) & (SHORT_STR_INTERN_SETS - 1);
    SHORT_STR_CACHE.with(|cell| {
        let mut sets = cell.borrow_mut();
        if sets.is_empty() {
            sets.resize_with(SHORT_STR_INTERN_SETS, || [None, None]);
        }
        let set = &mut sets[set_idx];
        if let Some(a) = &set[0]
            && (std::sync::Arc::ptr_eq(a, &arc) || (a.len() == arc.len() && a.as_ref() == arc.as_ref()))
        {
            return std::sync::Arc::clone(a);
        }
        if let Some(b) = &set[1]
            && (std::sync::Arc::ptr_eq(b, &arc) || (b.len() == arc.len() && b.as_ref() == arc.as_ref()))
        {
            let out = std::sync::Arc::clone(b);
            set.swap(0, 1);
            return out;
        }
        set[1] = set[0].replace(std::sync::Arc::clone(&arc));
        arc
    })
}

impl Value {
    /// Copy cell contents without carrying character-level source formatting
    /// or pronunciation. Other text keeps its original UTF-16 representation.
    pub fn without_character_formatting(&self) -> Self {
        match self {
            Self::Text(text) if text.biff_text().is_some() => {
                Self::Text(std::sync::Arc::clone(text).into())
            }
            value => value.clone(),
        }
    }

    pub(crate) fn same_stored_value(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Text(a), Self::Text(b)) => a.same_stored_value(b),
            (a, b) => a == b,
        }
    }

    /// 原始未格式化文本（数字去掉多余的 .0，**不应用**日期/货币/百分比等数字格式）。
    /// 仅用于内部匹配键、序列化、公式或调试；面向用户界面展示时请改用
    /// `Workbook::display_cell` 或 `crate::style::format_cell_display`。
    pub fn display(&self) -> String {
        match self {
            Value::Empty => String::new(),
            Value::Number(n) => format_number(*n),
            Value::Text(s) => s.to_string(),
            Value::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
            Value::Error(e) => e.text().to_string(),
        }
    }

    /// 零堆分配访问显示字符串（`Text`/`Bool`/`Error`/`Empty` 直接借用，`Number` 走栈缓冲）
    #[inline]
    pub fn with_display_str<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        match self {
            Value::Empty => f(""),
            Value::Number(n) => with_formatted_number(*n, f),
            Value::Text(s) => f(s.as_ref()),
            Value::Bool(b) => f(if *b { "TRUE" } else { "FALSE" }),
            Value::Error(e) => f(e.text()),
        }
    }

    /// 用户输入解析：识别数字、日期/时间、百分比、千分位、货币、TRUE/FALSE，前导撇号强制文本（短文本自动驻留去重）
    pub fn parse_input(s: &str) -> Value {
        crate::input_parse::parse_cell_input(s, "", DateSystem::D1900).value
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Value::Empty)
    }

    #[inline]
    pub fn text(s: impl Into<CellText>) -> Self {
        Value::Text(s.into())
    }

    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    pub value: Value,
    /// Immutable source, shared across calculation snapshots, undo and page-column copies.
    pub formula: Option<std::sync::Arc<str>>,
}

impl Cell {
    pub(crate) fn biff_text(&self) -> Option<&crate::biff_text::BiffText> {
        match (&self.formula, &self.value) {
            (None, Value::Text(t)) => t.biff_text(),
            _ => None,
        }
    }

    /// Formula caches are calculated state. Compare only the editable input.
    pub fn same_input(&self, other: &Self) -> bool {
        if self.formula.is_some() || other.formula.is_some() {
            return self.formula == other.formula;
        }
        self.value.same_stored_value(&other.value)
    }

    pub fn is_blank(&self) -> bool {
        self.value.is_empty() && self.formula.is_none()
    }
}

/// 单元格内容的输入归属分类：单次读取即可区分真实作者输入与动态/数组公式派生尾格。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputOrigin {
    /// 无真实作者输入且非溢出尾格（空白单元格）。
    Empty,
    /// 用户直接输入的字面量（数值、文本、布尔、错误等，无公式）。
    Literal,
    /// 用户输入的公式（普通公式、CSE 数组锚点或动态数组锚点）。
    Formula,
    /// 公式溢出的派生尾格（底层存储值仅为计算缓存，并非用户真实输入）。
    SpillTail,
}

/// 单元格统一输入状态快照：作为「真实作者输入 / 归属分类 / 显式动态数组声明」的唯一事实源。
///
/// 不变量：
/// - `Empty` / `SpillTail` 时，`input` 恒为 `None`，`declared_dynamic` 恒为 `false`；
/// - `Literal` 时，`input` 恒为 `Some(...)` 且无公式，`declared_dynamic` 恒为 `false`；
/// - `Formula` 时，`input` 恒为 `Some(...)` 且含公式，`declared_dynamic` 反映是否存在显式动态数组声明。
#[derive(Clone, Debug, PartialEq)]
pub struct CellInputState<'a> {
    pub input: Option<Cow<'a, Cell>>,
    pub origin: InputOrigin,
    pub declared_dynamic: bool,
}

impl<'a> CellInputState<'a> {
    /// 是否存在真实作者输入（字面量或公式）。
    #[inline]
    pub fn is_authored(&self) -> bool {
        matches!(self.origin, InputOrigin::Literal | InputOrigin::Formula)
    }

    /// 是否为公式溢出的派生尾格。
    #[inline]
    pub fn is_spill_tail(&self) -> bool {
        self.origin == InputOrigin::SpillTail
    }

    /// 是否为空白单元格（既无作者输入也非溢出尾格）。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.origin == InputOrigin::Empty
    }

    /// 是否为用户直接输入的字面量。
    #[inline]
    pub fn is_literal(&self) -> bool {
        self.origin == InputOrigin::Literal
    }

    /// 是否为用户输入的公式。
    #[inline]
    pub fn is_formula(&self) -> bool {
        self.origin == InputOrigin::Formula
    }

    /// 是否为显式声明的动态数组公式。
    #[inline]
    pub fn is_declared_dynamic(&self) -> bool {
        self.declared_dynamic
    }

    /// 比较真实作者输入是否与期望 `Cell` 一致（`Empty` 与 `SpillTail` 均视为无作者输入，匹配空白格）。
    #[inline]
    pub fn same_authored_input(&self, expected: &Cell) -> bool {
        match self.input.as_deref() {
            Some(cell) => cell.same_input(expected),
            None => expected.is_blank(),
        }
    }
}

// Source formatting follows the literal through moves and copies. Reassigning
// the same literal keeps any explicit formatting edits already made to the cell.
fn replacement_projection(
    before: Option<&crate::biff_text::BiffText>,
    after: Option<&crate::biff_text::BiffText>,
) -> Option<Vec<crate::richtext::RichRun>> {
    match (before, after) {
        (None, None) => None,
        (Some(a), Some(b)) if std::ptr::eq(a, b) || a == b => None,
        (_, Some(b)) => Some(b.projection.clone()),
        (Some(_), None) => Some(Vec::new()),
    }
}

fn next_metadata_rev() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Rarely edited per-cell metadata shared by save, calculation and undo snapshots.
#[derive(Clone, Debug)]
pub struct CellMetadata<K, V> {
    map: std::sync::Arc<HashMap<K, V>>,
    rev: u64,
}

impl<K, V> Default for CellMetadata<K, V> {
    fn default() -> Self { Self { map: Default::default(), rev: 0 } }
}

impl<K, V> From<HashMap<K, V>> for CellMetadata<K, V> {
    fn from(map: HashMap<K, V>) -> Self {
        let rev = if map.is_empty() { 0 } else { next_metadata_rev() };
        Self { map: std::sync::Arc::new(map), rev }
    }
}

impl<K: Eq + std::hash::Hash, V> FromIterator<(K, V)> for CellMetadata<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let map: HashMap<K, V> = iter.into_iter().collect();
        let rev = if map.is_empty() { 0 } else { next_metadata_rev() };
        Self { map: std::sync::Arc::new(map), rev }
    }
}

impl<K, V> CellMetadata<K, V> {
    pub fn new() -> Self { Self::default() }

    #[inline]
    pub fn revision(&self) -> u64 { self.rev }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.map, &other.map)
    }

    pub fn clear(&mut self) {
        if let Some(unique) = std::sync::Arc::get_mut(&mut self.map) {
            if !unique.is_empty() {
                unique.clear();
                self.rev = next_metadata_rev();
            }
        } else if !self.map.is_empty() {
            self.map = Default::default();
            self.rev = next_metadata_rev();
        }
    }

    #[inline]
    pub fn remove_if_present(&mut self, key: &K) -> Option<V>
    where
        K: Eq + std::hash::Hash + Clone,
        V: Clone,
    {
        if self.map.is_empty() || !self.map.contains_key(key) {
            return None;
        }
        self.rev = next_metadata_rev();
        std::sync::Arc::make_mut(&mut self.map).remove(key)
    }
}

impl<K: Eq + std::hash::Hash, V, const N: usize> From<[(K, V); N]> for CellMetadata<K, V> {
    fn from(entries: [(K, V); N]) -> Self {
        Self::from(HashMap::from(entries))
    }
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> Extend<(K, V)> for CellMetadata<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        let mut iter = iter.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        self.rev = next_metadata_rev();
        std::sync::Arc::make_mut(&mut self.map).extend(iter);
    }
}

impl<K: Eq + std::hash::Hash + serde::Serialize, V: serde::Serialize> serde::Serialize
    for CellMetadata<K, V>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.map.serialize(serializer)
    }
}

impl<'de, K: Eq + std::hash::Hash + serde::Deserialize<'de>, V: serde::Deserialize<'de>>
    serde::Deserialize<'de> for CellMetadata<K, V>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        HashMap::<K, V>::deserialize(deserializer).map(Self::from)
    }
}

impl<K, V> std::ops::Deref for CellMetadata<K, V> {
    type Target = HashMap<K, V>;
    fn deref(&self) -> &Self::Target { &self.map }
}

impl<K: Clone, V: Clone> std::ops::DerefMut for CellMetadata<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.rev = next_metadata_rev();
        std::sync::Arc::make_mut(&mut self.map)
    }
}

impl<K: Clone, V: Clone> IntoIterator for CellMetadata<K, V> {
    type Item = (K, V);
    type IntoIter = std::collections::hash_map::IntoIter<K, V>;
    fn into_iter(self) -> Self::IntoIter { std::sync::Arc::unwrap_or_clone(self.map).into_iter() }
}

impl<K: Eq + std::hash::Hash, V: PartialEq> PartialEq for CellMetadata<K, V> {
    fn eq(&self, other: &Self) -> bool { std::sync::Arc::ptr_eq(&self.map, &other.map) || self.map == other.map }
}

impl<K: Eq + std::hash::Hash, V: PartialEq> PartialEq<HashMap<K, V>> for CellMetadata<K, V> {
    fn eq(&self, other: &HashMap<K, V>) -> bool { &*self.map == other }
}

impl<K: Eq + std::hash::Hash, V: Eq> Eq for CellMetadata<K, V> {}

/// Copy-on-write set wrapper for sparse cell/coordinate sets (`spilled`, `ignored_errors`).
#[derive(Clone, Debug)]
pub struct CellSet<T>(std::sync::Arc<std::collections::HashSet<T>>);

impl<T> Default for CellSet<T> {
    fn default() -> Self { Self(Default::default()) }
}

impl<T> From<std::collections::HashSet<T>> for CellSet<T> {
    fn from(set: std::collections::HashSet<T>) -> Self { Self(std::sync::Arc::new(set)) }
}

impl<T: Eq + std::hash::Hash> FromIterator<T> for CellSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(std::sync::Arc::new(iter.into_iter().collect()))
    }
}

impl<T> CellSet<T> {
    pub fn new() -> Self { Self::default() }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn clear(&mut self) {
        if let Some(unique) = std::sync::Arc::get_mut(&mut self.0) {
            unique.clear();
        } else if !self.0.is_empty() {
            self.0 = Default::default();
        }
    }

    #[inline]
    pub fn remove_if_present(&mut self, value: &T) -> bool
    where
        T: Eq + std::hash::Hash + Clone,
    {
        if self.0.is_empty() || !self.0.contains(value) {
            return false;
        }
        std::sync::Arc::make_mut(&mut self.0).remove(value)
    }
}

impl<T> std::ops::Deref for CellSet<T> {
    type Target = std::collections::HashSet<T>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl<T: Clone> std::ops::DerefMut for CellSet<T> {
    fn deref_mut(&mut self) -> &mut Self::Target { std::sync::Arc::make_mut(&mut self.0) }
}

impl<T: Eq + std::hash::Hash> PartialEq for CellSet<T> {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl<T: Eq + std::hash::Hash> PartialEq<std::collections::HashSet<T>> for CellSet<T> {
    fn eq(&self, other: &std::collections::HashSet<T>) -> bool {
        &*self.0 == other
    }
}

impl<T: Eq + std::hash::Hash> Eq for CellSet<T> {}

impl<T: Clone> IntoIterator for CellSet<T> {
    type Item = T;
    type IntoIter = std::collections::hash_set::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        std::sync::Arc::unwrap_or_clone(self.0).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a CellSet<T> {
    type Item = &'a T;
    type IntoIter = std::collections::hash_set::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter { self.0.iter() }
}

/// Copy-on-write vector wrapper for rarely mutated heavy lists (such as `Sheet::charts`).
#[derive(Clone, Debug)]
pub struct SharedList<T>(std::sync::Arc<Vec<T>>);

impl<T> Default for SharedList<T> {
    fn default() -> Self { Self(Default::default()) }
}

impl<T> From<Vec<T>> for SharedList<T> {
    fn from(vec: Vec<T>) -> Self { Self(std::sync::Arc::new(vec)) }
}

impl<T> FromIterator<T> for SharedList<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(std::sync::Arc::new(iter.into_iter().collect()))
    }
}

impl<T> SharedList<T> {
    pub fn new() -> Self { Self::default() }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn clear(&mut self) {
        if let Some(unique) = std::sync::Arc::get_mut(&mut self.0) {
            unique.clear();
        } else if !self.0.is_empty() {
            self.0 = Default::default();
        }
    }
}

impl<T: Clone> SharedList<T> {
    pub fn push(&mut self, value: T) {
        std::sync::Arc::make_mut(&mut self.0).push(value);
    }
}

impl<T> std::ops::Deref for SharedList<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl<T: Clone> std::ops::DerefMut for SharedList<T> {
    fn deref_mut(&mut self) -> &mut Self::Target { std::sync::Arc::make_mut(&mut self.0) }
}

impl<T> AsRef<[T]> for SharedList<T> {
    fn as_ref(&self) -> &[T] { &self.0 }
}

impl<T: PartialEq> PartialEq for SharedList<T> {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl<T: PartialEq> PartialEq<Vec<T>> for SharedList<T> {
    fn eq(&self, other: &Vec<T>) -> bool { self.0.as_slice() == other.as_slice() }
}

impl<T: PartialEq> PartialEq<[T]> for SharedList<T> {
    fn eq(&self, other: &[T]) -> bool { self.0.as_slice() == other }
}

impl<T: PartialEq> PartialEq<&[T]> for SharedList<T> {
    fn eq(&self, other: &&[T]) -> bool { self.0.as_slice() == *other }
}

impl<T: Eq> Eq for SharedList<T> {}

impl<T: Clone> IntoIterator for SharedList<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        std::sync::Arc::unwrap_or_clone(self.0).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a SharedList<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter { self.0.iter() }
}

impl<'a, T: Clone> IntoIterator for &'a mut SharedList<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter { std::sync::Arc::make_mut(&mut self.0).iter_mut() }
}

/// Threshold (in `(page, col)` entries) above which `CellJournal::insert_rect`
/// stores a compact inclusive rectangle instead of expanding page bitmaps.
const JOURNAL_COMPACT_RECT_PAGES: u64 = 64;

#[inline]
fn journal_rect_area((r1, c1, r2, c2): (u32, u32, u32, u32)) -> usize {
    ((u64::from(r2) - u64::from(r1) + 1) * (u64::from(c2) - u64::from(c1) + 1)) as usize
}

#[inline]
fn journal_rects_contain(rects: &[(u32, u32, u32, u32)], key: &CellRef) -> bool {
    rects
        .iter()
        .any(|&(r1, c1, r2, c2)| key.row >= r1 && key.row <= r2 && key.col >= c1 && key.col <= c2)
}

#[inline]
fn journal_rects_page_mask(rects: &[(u32, u32, u32, u32)], p: u32, col: u32) -> [u64; 4] {
    let base = p * crate::store::PAGE_ROWS;
    let end = base + (crate::store::PAGE_ROWS - 1);
    let mut mask = [0u64; 4];
    for &(r1, c1, r2, c2) in rects {
        if col < c1 || col > c2 || r2 < base || r1 > end {
            continue;
        }
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
        let m = crate::store::row_range_mask(lo, hi);
        for w in 0..4 {
            mask[w] |= m[w];
        }
        if mask == [u64::MAX; 4] {
            break;
        }
    }
    mask
}

/// Subtract `cut` from `base`, appending up to 4 pairwise-disjoint inclusive sub-rectangles.
fn journal_rect_diff_into(
    base: (u32, u32, u32, u32),
    cut: (u32, u32, u32, u32),
    out: &mut Vec<(u32, u32, u32, u32)>,
) {
    let (r1, c1, r2, c2) = base;
    let (cr1, cc1, cr2, cc2) = cut;
    if r2 < cr1 || r1 > cr2 || c2 < cc1 || c1 > cc2 {
        out.push(base);
        return;
    }
    let ir1 = r1.max(cr1);
    let ir2 = r2.min(cr2);
    let ic1 = c1.max(cc1);
    let ic2 = c2.min(cc2);
    if r1 < ir1 {
        out.push((r1, c1, ir1 - 1, c2));
    }
    if ir2 < r2 {
        out.push((ir2 + 1, c1, r2, c2));
    }
    if c1 < ic1 {
        out.push((ir1, c1, ir2, ic1 - 1));
    }
    if ic2 < c2 {
        out.push((ir1, ic2 + 1, ir2, c2));
    }
}

fn journal_subtract_rects(
    base: (u32, u32, u32, u32),
    cuts: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    let mut cur = vec![base];
    let mut next = Vec::new();
    for &cut in cuts {
        next.clear();
        for r in cur.drain(..) {
            journal_rect_diff_into(r, cut, &mut next);
        }
        std::mem::swap(&mut cur, &mut next);
        if cur.is_empty() {
            break;
        }
    }
    cur
}

/// The existing rectangles are disjoint and already coalesced. Only the
/// incoming rectangle can create a new neighbour, even after a merge.
fn push_journal_rect(
    rects: &mut Vec<(u32, u32, u32, u32)>,
    mut piece: (u32, u32, u32, u32),
) {
    while let Some(index) = rects.iter().position(|&(r1, c1, r2, c2)| {
        #[cfg(test)]
        crate::capacity::expansion_cost::add("style.neighbors", 1);
        let (a, b, x, y) = piece;
        (r1 == a && r2 == x && (c2.checked_add(1) == Some(b) || y.checked_add(1) == Some(c1)))
            || (c1 == b && c2 == y && (r2.checked_add(1) == Some(a) || x.checked_add(1) == Some(r1)))
    }) {
        let (a, b, x, y) = rects.swap_remove(index);
        piece = (a.min(piece.0), b.min(piece.1), x.max(piece.2), y.max(piece.3));
    }
    rects.push(piece);
}

fn coalesce_journal_rects(rects: &mut Vec<(u32, u32, u32, u32)>) {
    if rects.len() <= 1 {
        return;
    }
    loop {
        let before = rects.len();
        rects.sort_unstable_by_key(|&(r1, c1, r2, _)| (r1, r2, c1));
        rects.dedup_by(|next, prev| {
            if prev.0 == next.0 && prev.2 == next.2 && prev.3.checked_add(1) == Some(next.1) {
                prev.3 = next.3;
                true
            } else {
                false
            }
        });
        rects.sort_unstable_by_key(|&(r1, c1, _, c2)| (c1, c2, r1));
        rects.dedup_by(|next, prev| {
            if prev.1 == next.1 && prev.3 == next.3 && prev.2.checked_add(1) == Some(next.0) {
                prev.2 = next.2;
                true
            } else {
                false
            }
        });
        if rects.len() == before {
            break;
        }
    }
}

/// Page-level 256-row bitmap journal (`cleared` and `style_edits`) with compact
/// pairwise-disjoint rectangle spans for large/whole-axis rectangles.
/// Invariants:
/// - `rects` are pairwise disjoint and non-empty (`r1 <= r2 && c1 <= c2`).
/// - No bit set in `pages` lies inside any rectangle in `rects`.
/// - `len` equals the exact total number of distinct cells in `pages` and `rects`.
#[derive(Clone, Debug, Default)]
pub struct CellJournal {
    pages: std::sync::Arc<HashMap<(u32, u32), [u64; 4]>>,
    rects: std::sync::Arc<Vec<(u32, u32, u32, u32)>>,
    // Conservative upper bound. Removing or splitting rectangles can only lower it.
    rect_bottom: u32,
    len: usize,
}

impl PartialEq for CellJournal {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        if std::sync::Arc::ptr_eq(&self.pages, &other.pages)
            && std::sync::Arc::ptr_eq(&self.rects, &other.rects)
        {
            return true;
        }
        if self.rects.is_empty() && other.rects.is_empty() {
            return self.pages == other.pages;
        }
        if self.pages.is_empty() && other.pages.is_empty() {
            return *self.rects == *other.rects
                || self
                    .rects
                    .iter()
                    .all(|&r| journal_subtract_rects(r, &other.rects).is_empty());
        }
        // Equal cardinalities: `self == other` iff `self ⊆ other`.
        for (&(p, col), &bits) in self.pages.iter() {
            let mut covered = other.pages.get(&(p, col)).copied().unwrap_or([0; 4]);
            if !other.rects.is_empty() {
                let rm = journal_rects_page_mask(&other.rects, p, col);
                for w in 0..4 {
                    covered[w] |= rm[w];
                }
            }
            for w in 0..4 {
                if (bits[w] & !covered[w]) != 0 {
                    return false;
                }
            }
        }
        let max_other_page_cells = other.pages.len().saturating_mul(crate::store::PAGE_ROWS as usize);
        let mut leftover_cells = 0usize;
        for &r in self.rects.iter() {
            for sub in journal_subtract_rects(r, &other.rects) {
                leftover_cells = leftover_cells.saturating_add(journal_rect_area(sub));
                if leftover_cells > max_other_page_cells {
                    return false;
                }
                let (sr1, sc1, sr2, sc2) = sub;
                let fp = sr1 / crate::store::PAGE_ROWS;
                let lp = sr2 / crate::store::PAGE_ROWS;
                for p in fp..=lp {
                    let base = p * crate::store::PAGE_ROWS;
                    let lo = sr1.saturating_sub(base);
                    let hi = (sr2 - base).min(crate::store::PAGE_ROWS - 1);
                    let need = crate::store::row_range_mask(lo, hi);
                    for col in sc1..=sc2 {
                        let Some(have) = other.pages.get(&(p, col)) else {
                            return false;
                        };
                        for w in 0..4 {
                            if (need[w] & !have[w]) != 0 {
                                return false;
                            }
                        }
                    }
                }
            }
        }
        true
    }
}

impl Eq for CellJournal {}

impl<const N: usize> From<[CellRef; N]> for CellJournal {
    fn from(keys: [CellRef; N]) -> Self {
        keys.into_iter().collect()
    }
}

impl FromIterator<CellRef> for CellJournal {
    fn from_iter<T: IntoIterator<Item = CellRef>>(iter: T) -> Self {
        let mut out = Self::default();
        out.extend(iter);
        out
    }
}

impl Extend<CellRef> for CellJournal {
    fn extend<T: IntoIterator<Item = CellRef>>(&mut self, iter: T) {
        let mut iter = iter.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        let has_rects = !self.rects.is_empty();
        let pages = std::sync::Arc::make_mut(&mut self.pages);
        for key in iter {
            if has_rects && journal_rects_contain(&self.rects, &key) {
                continue;
            }
            let p = key.row / crate::store::PAGE_ROWS;
            let off = (key.row % crate::store::PAGE_ROWS) as usize;
            let mask = 1u64 << (off % 64);
            let entry = pages.entry((p, key.col)).or_default();
            if entry[off / 64] & mask == 0 {
                entry[off / 64] |= mask;
                self.len += 1;
            }
        }
    }
}

impl<'a> Extend<&'a CellRef> for CellJournal {
    fn extend<T: IntoIterator<Item = &'a CellRef>>(&mut self, iter: T) {
        self.extend(iter.into_iter().copied());
    }
}

impl CellJournal {
    #[inline]
    pub fn len(&self) -> usize { self.len }

    #[inline]
    pub fn is_empty(&self) -> bool { self.len == 0 }

    #[inline]
    pub(crate) fn page_masks(&self) -> &HashMap<(u32, u32), [u64; 4]> {
        &self.pages
    }

    #[inline]
    pub(crate) fn rects(&self) -> &[(u32, u32, u32, u32)] {
        &self.rects
    }

    #[inline]
    pub fn contains(&self, key: &CellRef) -> bool {
        if !self.rects.is_empty() && journal_rects_contain(&self.rects, key) {
            return true;
        }
        let Some(bits) = self.pages.get(&(key.row / crate::store::PAGE_ROWS, key.col)) else {
            return false;
        };
        let off = (key.row % crate::store::PAGE_ROWS) as usize;
        (bits[off / 64] & (1u64 << (off % 64))) != 0
    }

    /// 覆盖全部标记的最小矩形，开销与页数成正比，不逐格展开。
    pub(crate) fn bounds(&self) -> Option<(u32, u32, u32, u32)> {
        let pages = self.pages.iter().filter_map(|(&(p, col), bits)| {
            let lo = (0..4).find(|&w| bits[w] != 0)?;
            let hi = (0..4).rev().find(|&w| bits[w] != 0)?;
            let base = p * crate::store::PAGE_ROWS;
            let first = base + lo as u32 * 64 + bits[lo].trailing_zeros();
            let last = base + hi as u32 * 64 + 63 - bits[hi].leading_zeros();
            Some((first, col, last, col))
        });
        pages
            .chain(self.rects.iter().copied())
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
    }

    pub fn insert(&mut self, key: CellRef) -> bool {
        if self.contains(&key) {
            return false;
        }
        let p = key.row / crate::store::PAGE_ROWS;
        let off = (key.row % crate::store::PAGE_ROWS) as usize;
        let entry = std::sync::Arc::make_mut(&mut self.pages).entry((p, key.col)).or_default();
        entry[off / 64] |= 1u64 << (off % 64);
        self.len += 1;
        true
    }

    /// Batch-mark an entire rectangle `[r1..=r2, c1..=c2]`.
    /// Small rectangles use 64-bit word masks per `(page, col)`; large / whole-axis
    /// rectangles are stored as compact disjoint intervals in O(1) memory & time.
    pub fn insert_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) {
        if r1 > r2 || c1 > c2 {
            return;
        }
        let first_p = r1 / crate::store::PAGE_ROWS;
        let last_p = r2 / crate::store::PAGE_ROWS;
        let pages_needed =
            (u64::from(last_p) - u64::from(first_p) + 1) * (u64::from(c2) - u64::from(c1) + 1);
        if pages_needed > JOURNAL_COMPACT_RECT_PAGES {
            // A visible-only fill appends row bands in ascending order. Beyond
            // a gap neither subtraction nor neighbour lookup can find a match.
            let separated = r1 > self.rect_bottom.saturating_add(1);
            self.rect_bottom = self.rect_bottom.max(r2);
            if separated && self.pages.is_empty() {
                let piece = (r1, c1, r2, c2);
                self.len += journal_rect_area(piece);
                std::sync::Arc::make_mut(&mut self.rects).push(piece);
                return;
            }
            let pieces = if separated || self.rects.is_empty() {
                vec![(r1, c1, r2, c2)]
            } else {
                journal_subtract_rects((r1, c1, r2, c2), &self.rects)
            };
            if pieces.is_empty() {
                return;
            }
            if !self.pages.is_empty() {
                let mut removed_page_bits = 0usize;
                let pages = std::sync::Arc::make_mut(&mut self.pages);
                pages.retain(|&(p, col), bits| {
                    let rm = journal_rects_page_mask(&pieces, p, col);
                    if rm != [0; 4] {
                        for w in 0..4 {
                            let hit = bits[w] & rm[w];
                            if hit != 0 {
                                bits[w] &= !hit;
                                removed_page_bits += hit.count_ones() as usize;
                            }
                        }
                    }
                    *bits != [0; 4]
                });
                self.len -= removed_page_bits;
            }
            let rects = std::sync::Arc::make_mut(&mut self.rects);
            for piece in pieces {
                self.len += journal_rect_area(piece);
                if separated {
                    rects.push(piece);
                } else {
                    push_journal_rect(rects, piece);
                }
            }
            return;
        }

        let has_rects = !self.rects.is_empty();
        let pages = std::sync::Arc::make_mut(&mut self.pages);
        for p in first_p..=last_p {
            let base = p * crate::store::PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
            let base_mask = crate::store::row_range_mask(lo, hi);
            for col in c1..=c2 {
                let mut mask = base_mask;
                if has_rects {
                    let rm = journal_rects_page_mask(&self.rects, p, col);
                    for w in 0..4 {
                        mask[w] &= !rm[w];
                    }
                    if mask == [0; 4] {
                        continue;
                    }
                }
                let entry = pages.entry((p, col)).or_default();
                for w in 0..4 {
                    let added = mask[w] & !entry[w];
                    if added != 0 {
                        entry[w] |= added;
                        self.len += added.count_ones() as usize;
                    }
                }
            }
        }
    }

    pub fn remove(&mut self, key: &CellRef) -> bool {
        if !self.contains(key) {
            return false;
        }
        if !self.rects.is_empty() && journal_rects_contain(&self.rects, key) {
            let mut new_rects = Vec::with_capacity(self.rects.len() + 3);
            let cut = (key.row, key.col, key.row, key.col);
            for &rect in self.rects.iter() {
                journal_rect_diff_into(rect, cut, &mut new_rects);
            }
            coalesce_journal_rects(&mut new_rects);
            self.rects = std::sync::Arc::new(new_rects);
            self.len -= 1;
            return true;
        }
        let page_key = (key.row / crate::store::PAGE_ROWS, key.col);
        let off = (key.row % crate::store::PAGE_ROWS) as usize;
        let pages = std::sync::Arc::make_mut(&mut self.pages);
        if let Some(bits) = pages.get_mut(&page_key) {
            bits[off / 64] &= !(1u64 << (off % 64));
            if *bits == [0; 4] {
                pages.remove(&page_key);
            }
            self.len -= 1;
            return true;
        }
        false
    }

    pub fn clear(&mut self) {
        if let Some(unique) = std::sync::Arc::get_mut(&mut self.pages) {
            unique.clear();
        } else if !self.pages.is_empty() {
            self.pages = Default::default();
        }
        if let Some(unique) = std::sync::Arc::get_mut(&mut self.rects) {
            unique.clear();
        } else if !self.rects.is_empty() {
            self.rects = Default::default();
        }
        self.rect_bottom = 0;
        self.len = 0;
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.pages, &other.pages)
            && std::sync::Arc::ptr_eq(&self.rects, &other.rects)
    }

    /// Page- and rectangle-level bitwise difference: removes all entries present in `other`
    /// without per-cell decoding or expanding compact rectangles.
    pub fn subtract(&mut self, other: &Self) {
        if self.is_empty() || other.is_empty() {
            return;
        }
        if self.ptr_eq(other) {
            self.clear();
            return;
        }
        if !other.rects.is_empty() {
            if !self.rects.is_empty() {
                let mut new_rects = Vec::with_capacity(self.rects.len());
                let mut old_area = 0usize;
                let mut new_area = 0usize;
                for &r in self.rects.iter() {
                    old_area += journal_rect_area(r);
                    for sub in journal_subtract_rects(r, &other.rects) {
                        new_area += journal_rect_area(sub);
                        new_rects.push(sub);
                    }
                }
                coalesce_journal_rects(&mut new_rects);
                self.rects = std::sync::Arc::new(new_rects);
                self.len -= old_area - new_area;
            }
            if !self.pages.is_empty() {
                let mut removed = 0usize;
                let pages = std::sync::Arc::make_mut(&mut self.pages);
                pages.retain(|&(p, col), bits| {
                    let rm = journal_rects_page_mask(&other.rects, p, col);
                    if rm != [0; 4] {
                        for w in 0..4 {
                            let hit = bits[w] & rm[w];
                            if hit != 0 {
                                bits[w] &= !hit;
                                removed += hit.count_ones() as usize;
                            }
                        }
                    }
                    *bits != [0; 4]
                });
                self.len -= removed;
            }
        }
        if !other.pages.is_empty() {
            if !self.pages.is_empty() {
                let mut removed = 0usize;
                let pages = std::sync::Arc::make_mut(&mut self.pages);
                pages.retain(|&(p, col), bits| {
                    if let Some(other_bits) = other.pages.get(&(p, col)) {
                        for w in 0..4 {
                            let hit = bits[w] & other_bits[w];
                            if hit != 0 {
                                bits[w] &= !hit;
                                removed += hit.count_ones() as usize;
                            }
                        }
                    }
                    *bits != [0; 4]
                });
                self.len -= removed;
            }
            if !self.rects.is_empty() {
                for (&(p, col), &other_bits) in other.pages.iter() {
                    if journal_rects_page_mask(&self.rects, p, col) != [0; 4] {
                        self.clear_page_mask(p, col, other_bits);
                    }
                }
            }
        }
    }

    pub(crate) fn remove_if_present(&mut self, key: &CellRef) {
        let _ = self.remove(key);
    }

    /// Bitwise OR a 256-row mask directly into page `(p, col)` without decoding coordinates.
    pub(crate) fn or_page_mask(&mut self, p: u32, col: u32, mut mask: [u64; 4]) {
        if mask == [0; 4] {
            return;
        }
        if !self.rects.is_empty() {
            let rm = journal_rects_page_mask(&self.rects, p, col);
            for w in 0..4 {
                mask[w] &= !rm[w];
            }
            if mask == [0; 4] {
                return;
            }
        }
        let pages = std::sync::Arc::make_mut(&mut self.pages);
        let entry = pages.entry((p, col)).or_default();
        for w in 0..4 {
            let added = mask[w] & !entry[w];
            if added != 0 {
                entry[w] |= added;
                self.len += added.count_ones() as usize;
            }
        }
    }

    /// Bitwise clear a 256-row mask from page `(p, col)` without decoding coordinates.
    pub(crate) fn clear_page_mask(&mut self, p: u32, col: u32, mask: [u64; 4]) {
        if self.len == 0 || mask == [0; 4] {
            return;
        }
        if self.pages.contains_key(&(p, col)) {
            let pages = std::sync::Arc::make_mut(&mut self.pages);
            if let Some(entry) = pages.get_mut(&(p, col)) {
                for w in 0..4 {
                    let removed = entry[w] & mask[w];
                    if removed != 0 {
                        entry[w] &= !removed;
                        self.len -= removed.count_ones() as usize;
                    }
                }
                if *entry == [0; 4] {
                    pages.remove(&(p, col));
                }
            }
        }
        if !self.rects.is_empty() {
            let base = p * crate::store::PAGE_ROWS;
            let end = base + (crate::store::PAGE_ROWS - 1);
            let hits = self
                .rects
                .iter()
                .any(|&(r1, c1, r2, c2)| col >= c1 && col <= c2 && r1 <= end && r2 >= base);
            if hits {
                let page_cut = (base, col, end, col);
                let mut kept_in_page = [0u64; 4];
                let mut new_rects = Vec::with_capacity(self.rects.len() + 4);
                let mut rect_removed = 0usize;
                for &rect in self.rects.iter() {
                    if col >= rect.1 && col <= rect.3 && rect.0 <= end && rect.2 >= base {
                        let ir1 = rect.0.max(base);
                        let ir2 = rect.2.min(end);
                        let m = crate::store::row_range_mask(ir1 - base, ir2 - base);
                        for w in 0..4 {
                            let removed = m[w] & mask[w];
                            rect_removed += removed.count_ones() as usize;
                            kept_in_page[w] |= m[w] & !mask[w];
                        }
                        journal_rect_diff_into(rect, page_cut, &mut new_rects);
                    } else {
                        new_rects.push(rect);
                    }
                }
                coalesce_journal_rects(&mut new_rects);
                self.rects = std::sync::Arc::new(new_rects);
                self.len -= rect_removed;
                if kept_in_page != [0; 4] {
                    let pages = std::sync::Arc::make_mut(&mut self.pages);
                    let entry = pages.entry((p, col)).or_default();
                    for w in 0..4 {
                        entry[w] |= kept_in_page[w];
                    }
                }
            }
        }
    }

    /// Word-level retention across `(page, col)` bitmasks without per-cell decoding.
    pub(crate) fn retain_page_masks(&mut self, mut f: impl FnMut(u32, u32, &mut [u64; 4])) {
        if self.len == 0 {
            return;
        }
        let mut new_len = 0usize;
        if !self.pages.is_empty() {
            let pages = std::sync::Arc::make_mut(&mut self.pages);
            pages.retain(|&(pi, col), bits| {
                f(pi, col, bits);
                let cnt = (bits[0].count_ones()
                    + bits[1].count_ones()
                    + bits[2].count_ones()
                    + bits[3].count_ones()) as usize;
                new_len += cnt;
                cnt > 0
            });
        }
        if !self.rects.is_empty() {
            let old_rects = std::mem::take(&mut self.rects);
            let pages = std::sync::Arc::make_mut(&mut self.pages);
            let mut kept_rects = Vec::new();
            for &(r1, c1, r2, c2) in old_rects.iter() {
                let fp = r1 / crate::store::PAGE_ROWS;
                let lp = r2 / crate::store::PAGE_ROWS;
                let mut mutated = false;
                for p in fp..=lp {
                    let base = p * crate::store::PAGE_ROWS;
                    let lo = r1.saturating_sub(base);
                    let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
                    let orig = crate::store::row_range_mask(lo, hi);
                    for col in c1..=c2 {
                        let mut bits = orig;
                        f(p, col, &mut bits);
                        if !mutated {
                            if bits == orig {
                                continue;
                            }
                            mutated = true;
                            // Preserve untouched full prefix pages as a compact rect instead of expanding.
                            if p > fp {
                                let prefix = (r1, c1, base - 1, c2);
                                new_len += journal_rect_area(prefix);
                                kept_rects.push(prefix);
                            }
                            // Backfill untouched prefix columns on the current page `p`.
                            for prev_col in c1..col {
                                let entry = pages.entry((p, prev_col)).or_default();
                                for w in 0..4 {
                                    let added = orig[w] & !entry[w];
                                    entry[w] |= added;
                                    new_len += added.count_ones() as usize;
                                }
                            }
                        }
                        if bits != [0; 4] {
                            let entry = pages.entry((p, col)).or_default();
                            for w in 0..4 {
                                let added = bits[w] & !entry[w];
                                entry[w] |= added;
                                new_len += added.count_ones() as usize;
                            }
                        }
                    }
                }
                if !mutated {
                    new_len += journal_rect_area((r1, c1, r2, c2));
                    kept_rects.push((r1, c1, r2, c2));
                }
            }
            self.rects = std::sync::Arc::new(kept_rects);
        }
        self.len = new_len;
    }

    pub fn payload_bytes(&self) -> usize {
        self.pages.capacity()
            * (std::mem::size_of::<(u32, u32)>() + std::mem::size_of::<[u64; 4]>() + 1)
            + self.rects.capacity() * std::mem::size_of::<(u32, u32, u32, u32)>()
    }

    /// Page- and rectangle-level union with `other` (zero per-cell decoding).
    pub fn union_from(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        if self.ptr_eq(other) {
            return;
        }
        for &(r1, c1, r2, c2) in other.rects.iter() {
            self.insert_rect(r1, c1, r2, c2);
        }
        if !other.pages.is_empty() {
            let has_rects = !self.rects.is_empty();
            let pages = std::sync::Arc::make_mut(&mut self.pages);
            for (&(p, col), words) in other.pages.iter() {
                let mut mask = *words;
                if has_rects {
                    let rm = journal_rects_page_mask(&self.rects, p, col);
                    for w in 0..4 {
                        mask[w] &= !rm[w];
                    }
                    if mask == [0; 4] {
                        continue;
                    }
                }
                let entry = pages.entry((p, col)).or_default();
                for w in 0..4 {
                    let added = mask[w] & !entry[w];
                    if added != 0 {
                        entry[w] |= added;
                        self.len += added.count_ones() as usize;
                    }
                }
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = CellRef> + '_ {
        let page_iter = self.pages.iter().flat_map(|(&(p, col), words)| {
            let base = p * crate::store::PAGE_ROWS;
            words.iter().enumerate().flat_map(move |(w, &bits)| {
                let mut bits = bits;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some(CellRef::new(base + w as u32 * 64 + tz, col))
                })
            })
        });
        let rect_iter = self.rects.iter().flat_map(|&(r1, c1, r2, c2)| {
            (r1..=r2).flat_map(move |r| (c1..=c2).map(move |c| CellRef::new(r, c)))
        });
        page_iter.chain(rect_iter)
    }

    pub fn drain(&mut self) -> impl Iterator<Item = CellRef> {
        let old = std::mem::take(self);
        let page_iter =
            std::sync::Arc::unwrap_or_clone(old.pages)
                .into_iter()
                .flat_map(|((p, col), words)| {
                    let base = p * crate::store::PAGE_ROWS;
                    words.into_iter().enumerate().flat_map(move |(w, mut bits)| {
                        std::iter::from_fn(move || {
                            if bits == 0 {
                                return None;
                            }
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            Some(CellRef::new(base + w as u32 * 64 + tz, col))
                        })
                    })
                });
        let rect_iter = std::sync::Arc::unwrap_or_clone(old.rects)
            .into_iter()
            .flat_map(|(r1, c1, r2, c2)| {
                (r1..=r2).flat_map(move |r| (c1..=c2).map(move |c| CellRef::new(r, c)))
            });
        page_iter.chain(rect_iter)
    }

    pub fn retain(&mut self, mut f: impl FnMut(&CellRef) -> bool) {
        if self.is_empty() {
            return;
        }
        let mut new_len = 0usize;
        if !self.pages.is_empty() {
            std::sync::Arc::make_mut(&mut self.pages).retain(|&(p, col), words| {
                let base = p * crate::store::PAGE_ROWS;
                let mut keep_page = false;
                for (w, word) in words.iter_mut().enumerate() {
                    let mut bits = *word;
                    let mut kept = 0u64;
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        let bit = 1u64 << tz;
                        let cref = CellRef::new(base + w as u32 * 64 + tz, col);
                        if f(&cref) {
                            kept |= bit;
                            new_len += 1;
                        }
                        bits &= bits - 1;
                    }
                    *word = kept;
                    keep_page |= kept != 0;
                }
                keep_page
            });
        }
        if !self.rects.is_empty() {
            let old_rects = std::mem::take(&mut self.rects);
            let mut kept_rects = Vec::new();
            let mut extra_pages: Vec<(u32, u32, [u64; 4])> = Vec::new();
            for &(r1, c1, r2, c2) in old_rects.iter() {
                let mut mutated = false;
                let fp = r1 / crate::store::PAGE_ROWS;
                let lp = r2 / crate::store::PAGE_ROWS;
                for p in fp..=lp {
                    let base = p * crate::store::PAGE_ROWS;
                    let lo = r1.saturating_sub(base);
                    let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
                    let orig = crate::store::row_range_mask(lo, hi);
                    for col in c1..=c2 {
                        let mut bits = [0u64; 4];
                        let mut page_kept = 0usize;
                        let mut page_all = true;
                        for off in lo..=hi {
                            let cref = CellRef::new(base + off, col);
                            if f(&cref) {
                                bits[(off / 64) as usize] |= 1u64 << (off % 64);
                                page_kept += 1;
                            } else {
                                page_all = false;
                            }
                        }
                        if !mutated {
                            if page_all {
                                continue;
                            }
                            mutated = true;
                            if p > fp {
                                let prefix = (r1, c1, base - 1, c2);
                                new_len += journal_rect_area(prefix);
                                kept_rects.push(prefix);
                            }
                            let full_cnt = (hi - lo + 1) as usize;
                            for prev_col in c1..col {
                                extra_pages.push((p, prev_col, orig));
                                new_len += full_cnt;
                            }
                        }
                        if page_kept > 0 {
                            extra_pages.push((p, col, bits));
                            new_len += page_kept;
                        }
                    }
                }
                if !mutated {
                    kept_rects.push((r1, c1, r2, c2));
                    new_len += journal_rect_area((r1, c1, r2, c2));
                }
            }
            if !extra_pages.is_empty() {
                let pages = std::sync::Arc::make_mut(&mut self.pages);
                for (p, col, bits) in extra_pages {
                    let entry = pages.entry((p, col)).or_default();
                    for w in 0..4 {
                        entry[w] |= bits[w];
                    }
                }
            }
            self.rects = std::sync::Arc::new(kept_rects);
        }
        self.len = new_len;
    }
}

impl<'a> IntoIterator for &'a CellJournal {
    type Item = CellRef;
    type IntoIter = Box<dyn Iterator<Item = CellRef> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

impl<'a, K, V> IntoIterator for &'a CellMetadata<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = std::collections::hash_map::Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter { self.map.iter() }
}

impl<'a, K: Clone, V: Clone> IntoIterator for &'a mut CellMetadata<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = std::collections::hash_map::IterMut<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.rev = next_metadata_rev();
        std::sync::Arc::make_mut(&mut self.map).iter_mut()
    }
}

pub(crate) struct RemappedRows {
    cells: Store,
    styles: CellStyles,
    cleared: CellJournal,
    rich_vm: Option<CellMetadata<CellRef, u32>>,
}

impl RemappedRows {
    pub(crate) fn apply(self, sheet: &mut Sheet) {
        let old_cells = std::mem::replace(&mut sheet.cells, self.cells);
        sheet.cleared = self.cleared;
        if let Some(rich_vm) = self.rich_vm {
            sheet.rich_vm = rich_vm;
        }
        sheet.finish_axis_remap_with_old_cells(self.styles, Some(old_cells));
    }
}

/// Tracks whether removing/replacing a dynamic array anchor cleared generated
/// spill tails awaiting recalculation. Retains up to 4 small retired rectangles
/// inline (zero heap allocation, `Copy`) so incremental recalculation can seed
/// their exact footprint without falling back to a full workbook recalculation;
/// larger or overflowed clears mark `unbounded = true` and force a full recalc.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RetiredSpills {
    count: u8,
    unbounded: bool,
    rects: [(u32, u32, u32, u32); 4],
}

impl RetiredSpills {
    const MAX_RECTS: usize = 4;
    const MAX_RECT_CELLS: u64 = 1_024;

    #[inline]
    pub(crate) fn any(self) -> bool {
        self.unbounded || self.count > 0
    }

    #[inline]
    pub(crate) fn is_unbounded(self) -> bool {
        self.unbounded
    }

    #[inline]
    pub(crate) fn rects(&self) -> &[(u32, u32, u32, u32)] {
        &self.rects[..usize::from(self.count)]
    }

    pub(crate) fn clear(&mut self) {
        self.count = 0;
        self.unbounded = false;
    }

    pub(crate) fn record(&mut self, rect: (u32, u32, u32, u32)) {
        if self.unbounded {
            return;
        }
        let area = u64::from(rect.2.saturating_sub(rect.0).saturating_add(1))
            .saturating_mul(u64::from(rect.3.saturating_sub(rect.1).saturating_add(1)));
        if area > Self::MAX_RECT_CELLS {
            self.unbounded = true;
            self.count = 0;
            return;
        }
        let n = usize::from(self.count);
        if self.rects[..n].contains(&rect) {
            return;
        }
        if n < Self::MAX_RECTS {
            self.rects[n] = rect;
            self.count += 1;
        } else {
            self.unbounded = true;
            self.count = 0;
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        if other.unbounded {
            self.unbounded = true;
            self.count = 0;
            return;
        }
        for &r in other.rects() {
            self.record(r);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Sheet {
    pub name: String,
    /// Runtime identity survives snapshots, renames and reordering. Save
    /// acknowledgements must never identify a sheet by its current index/name.
    pub identity: u64,
    /// Persistent audit sheet slot bound to `Workbook.audit.log` across renames,
    /// saves and reopens. Cleared on newly created or duplicated sheets.
    pub audit_sheet_idx: Option<u16>,
    /// Immutable exact-match indexes shared by calculation snapshots of this sheet.
    pub(crate) shared_lookup: crate::formula::lookup_cache::SharedLookup,
    /// Stable worksheet part in the loaded OOXML package. Renaming/reordering a
    /// sheet must retain its original relationships and other unmodeled content.
    /// A duplicated/new sheet has no source part.
    pub source_part: Option<String>,
    /// Independently parsed tail of the native cache directory, shared by all
    /// source sheets so deleting a target cannot orphan its SXVIEW.
    pub(crate) biff8_imports: Option<std::sync::Arc<[u16]>>,
    /// Source digest and zero-based tab ordinal. This binding survives moves
    /// and renames, but cannot identify a copied sheet or another generation.
    pub(crate) biff8_origin: Option<([u8; 32], usize)>,
    /// The source has implicit row/cell coordinates or out-of-range column
    /// dimensions that require normalization before umya reads a temporary copy.
    pub(crate) source_needs_dom_repair: bool,
    /// 分页列式存储（见 store.rs）：页内按列连续，扫描快、每格只占 40 字节
    pub(crate) cells: Store,
    /// Cell storage revision represented by the current OOXML source part.
    /// Recalculation can change formula caches without marking a user edit.
    pub(crate) saved_cells: Option<crate::store::CellVersion>,
    /// Copy-on-write value snapshot matching a verified worksheet ZIP entry.
    pub(crate) source_cells: Option<crate::xlsx::SourceCells>,
    pub(crate) display_style_revision: u64,
    /// `display_style_revision` under which every input and result of this sheet was last
    /// rounded by a full displayed-precision calculation.
    pub(crate) displayed_precision_rev: Option<u64>,
    pub(crate) coordinate_revision: u64,
    /// Pending internal-link resize evidence is local to this sheet and this session.
    pub(crate) link_projections: Option<std::sync::Arc<Vec<crate::external::LinkProjection>>>,
    /// Local proof of successful reconciliation highlights. Not a serialized style.
    pub(crate) reconciliation: Option<std::sync::Arc<crate::reconcile::OwnedFills>>,
    /// Monotonic revision bumped whenever formula text on this sheet may have been added,
    /// modified, removed, or remapped; unaffected by plain-value edits or formula cache updates.
    pub(crate) formula_revision: u64,
    /// 被清空过的单元格：保存时要真的从文件里删掉，否则旧值会残留
    pub cleared: CellJournal,
    /// 被动态数组公式溢出占用的单元格（重算前要清掉）
    pub spilled: CellSet<CellRef>,
    /// Allows ordinary saves to skip inspecting cached spill rectangles.
    pub(crate) spill_tail_overwritten: bool,
    /// 动态数组锚点 → 本次重算写回的精确形状 (rows, cols)。1×1 也记录；
    /// 跨表只重算时用它识别可信锚点，不能靠 spilled 邻接尾格猜形状。
    pub spill_shapes: CellMetadata<CellRef, (u32, u32)>,
    /// Removing a dynamic anchor erases its old spill footprint before the dependency
    /// graph is updated. Readers of those tail cells need recalculation.
    pub(crate) removed_spill_requires_recalc: RetiredSpills,
    /// Dynamic formula declarations imported from OOXML, independent of the
    /// current spill cache. A declared formula can legitimately return a scalar.
    pub(crate) declared_dynamic_formulas: CellSet<CellRef>,
    /// 老式 CSE 数组公式：锚点 → 覆盖区域（保存时要写回 t="array" ref）
    pub arrays: Vec<(CellRef, (u32, u32, u32, u32))>,
    /// Excel 表格对象（ListObject）
    pub tables: Vec<crate::table::Table>,
    /// 图片（位置 + 部件或内存字节；编辑后由保存写回 drawing）
    pub pictures: Vec<crate::pic::Picture>,
    /// 图片被增删改过，保存时要重写 drawing
    pub pictures_dirty: bool,
    /// 正在从文件加载（加载期间的 set 不算编辑）
    pub loading: bool,
    /// 这张表被改过没有：没改过就整段沿用原文件的 XML，别让 umya 重写
    pub edited: bool,
    /// 格式动过没有（动过就不能整段沿用基准的样式表）
    pub styles_dirty: bool,
    /// 合并单元格区域 (r1, c1, r2, c2)（CoW 共享 + 单调版本号 + 内置二分索引）
    pub merges: crate::merges::Merges,
    /// 列宽（只有被设置过的列才有条目）
    pub cols: crate::layout::Axis,
    /// 行高
    pub rows: crate::layout::Axis,
    /// 由自动换行/自适应行高自动设置的行集合（区别于用户手动设定的固定行高 `customHeight="1"`）
    pub auto_row_heights: crate::layout::HiddenIndices,
    /// 有样式的单元格 → 样式表索引（只存有样式的格子，稀疏）
    pub styles: crate::store::CellStyles,
    /// 整列默认样式（列区间 -> 样式表索引，CoW 区间压缩）
    pub col_styles: AxisStyles,
    /// 整行默认样式（行区间 -> 样式表索引，CoW 区间压缩）
    pub row_styles: AxisStyles,
    /// 用户改过样式的格子（保存时只需要回写这些，不必重写整表样式）
    pub style_edits: CellJournal,
    /// 整列样式被改过
    pub col_styles_dirty: bool,
    /// 整行样式被改过
    pub row_styles_dirty: bool,
    /// 合并区域被改过，保存时要同步
    pub merges_dirty: bool,
    /// 条件格式
    pub cf: crate::cf::CfSheet,
    /// 条件格式被改过，保存时要同步
    pub cf_dirty: bool,
    /// 数据验证
    pub dv: Vec<crate::dv::DataValidation>,
    /// 数据验证被改过
    pub dv_dirty: bool,
    /// 批注
    pub notes: CellMetadata<CellRef, crate::notes::Note>,
    /// 批注被改过
    pub notes_dirty: bool,
    /// Excel 365 原生线程批注（支持多轮回复与已解决状态，保存时写入 `xl/threadedComments/` + `xl/persons/`）
    pub threads: CellMetadata<CellRef, crate::notes::ThreadedComment>,
    /// 线程批注被改过
    pub threads_dirty: bool,
    /// 冻结窗格：(冻结行数, 冻结列数)
    pub freeze: Option<(u32, u32)>,
    /// 冻结设置被改过
    pub freeze_dirty: bool,
    /// 自动筛选
    pub filter: Option<crate::sort_filter::Filter>,
    /// 被筛选隐藏的行（渲染时按高度 0 处理）
    pub hidden_rows: crate::layout::HiddenIndices,
    /// 当前 `hidden_rows` 是否包含活跃的就地高级筛选掩码（与普通自动筛选/表格筛选区分，
    /// 避免普通筛选表格在单元格/条件变更后被误判为高级筛选而跳过重算）
    pub in_place_advanced_filter: bool,
    /// 用户手动隐藏的行（和筛选隐藏分开，筛选重算不会清掉）
    pub hidden_rows_user: crate::layout::HiddenIndices,
    /// 用户手动隐藏的列
    pub hidden_cols: crate::layout::HiddenIndices,
    /// 列宽/行高/隐藏状态被改过：保存时要重写 <cols> 和行属性
    pub layout_dirty: bool,
    /// 方案管理器里的方案（写进 <scenarios>）
    pub scenarios: Vec<crate::scenarios::Scenario>,
    pub scenario_settings: crate::scenarios::ScenarioSettings,
    /// 方案列表被改过
    pub scenarios_dirty: bool,
    /// 被用户「忽略错误」的单元格（写进 <ignoredErrors>）
    pub ignored_errors: CellSet<(u32, u32)>,
    /// 忽略列表被改过
    pub ignored_errors_dirty: bool,
    /// 分级显示设置：明细在下方 / 在右侧 / 显示分级符号
    pub outline_summary_below: bool,
    pub outline_summary_right: bool,
    pub outline_symbols: bool,
    /// 分级设置被改过
    pub outline_pr_dirty: bool,
    /// 分级显示（组合）级别：行/列 → 1..=7；不在表里表示不在任何分级里（CoW 共享）
    pub row_levels: CellMetadata<u32, u8>,
    pub col_levels: CellMetadata<u32, u8>,
    /// 筛选状态被改过
    pub filter_dirty: bool,
    /// 页面设置
    pub page: crate::page::PageSetup,
    /// 页面设置被改过
    pub page_dirty: bool,
    /// 图表（CoW 共享避免渲染与快照每帧深拷）
    pub charts: SharedList<crate::charts::Chart>,
    /// 图表增删改/锚点/引用被改过：保存时同步写回 chart/drawing 部件
    pub charts_dirty: bool,
    /// 在内存中删除、待保存时从 zip 摘除的 `(drawing_part, chart_part)` 列表
    pub deleted_charts: Vec<(String, String)>,
    /// 工作表标签颜色（RGB）
    pub tab_color: Option<[u8; 3]>,
    /// 标签颜色被改过：保存时要写 <sheetPr><tabColor>
    pub tab_color_dirty: bool,
    /// 表格对象被改过（新建/删除/转换）：保存时要同步 table 部件
    pub tables_dirty: bool,
    /// 工作表保护（None = 未保护）
    pub protection: Option<crate::protection::SheetProtection>,
    /// 保护状态被改过
    pub protect_dirty: bool,
    /// 允许编辑的区域（OOXML `<protectedRanges>`）
    pub protected_ranges: Vec<crate::protection::ProtectedRange>,
    /// 允许编辑区域被改过
    pub protected_ranges_dirty: bool,
    /// 单元格富文本（有记录时优先于纯文本绘制）
    pub rich: CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>,
    /// 富文本被改过
    pub rich_dirty: bool,
    /// 单元格富值元数据索引（OOXML `<c vm="N">`，覆盖 Place-in-Cell 图片、联动数据类型与现代错误子类型）
    pub rich_vm: CellMetadata<CellRef, u32>,
    /// 由显式跨簿转移带来的原生图片。索引跟随 rich_vm 移动，媒体按引用共享。
    pub(crate) native_images: CellMetadata<u32, crate::xlsx::NativeImage>,
    /// Only the legacy room delta replay path may pair two consecutive
    /// operations. Ordinary edits and history never infer an image from an error.
    pub(crate) overwritten_vm: HashMap<CellRef, (u32, Cell)>,
    /// 原 .xls 里的富文本（读入或保存后更新）。改写格子只会去掉其中的条目，仍可原包写回。
    pub(crate) biff8_source_rich: CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>,
    /// 单元格超链接
    pub hyperlinks: CellMetadata<(u32, u32), crate::hyperlinks::Hyperlink>,
    pub hyperlinks_dirty: bool,
    /// 单元格迷你图（Excel 的 x14 sparklineGroups）
    pub sparklines: Vec<crate::sparkline::Sparkline>,
    /// 迷你图被改过：保存时要重写工作表 extLst
    pub sparklines_dirty: bool,
    /// 文本框（drawing 里的 xdr:sp）
    pub textboxes: Vec<crate::textbox::TextBox>,
    /// 文本框被改过：保存时重写 drawing 部件
    pub textboxes_dirty: bool,
    /// 连接线（`cxnSp`）与组合子形状（`grpSp`）的只读渲染投影（不参与选中/直接重写）
    pub display_shapes: Vec<crate::textbox::DisplayShape>,
    /// 外来绘图锚点（`grpSp`/`cxnSp`/SmartArt/`oneCellAnchor` 形状等），结构位移时同步更新坐标
    pub foreign_anchors: Vec<crate::textbox::ForeignAnchor>,
    /// 外来绘图锚点被行/列结构操作移动过：保存时原地回填 `<from>`/`<to>`
    pub foreign_anchors_dirty: bool,
    /// 工作表被隐藏（workbook.xml 的 `state="hidden"`）
    pub hidden: bool,
    /// 工作表深度隐藏（workbook.xml 的 `state="veryHidden"`；普通取消隐藏不可见）
    pub very_hidden: bool,
    pub hidden_dirty: bool,
    /// 每表视图缩放百分比（10..=400，默认 100；持久化到 `<sheetView zoomScale="..."/>`）
    pub zoom_scale: u16,
    /// 是否显示网格线（默认 true；持久化到 `<sheetView showGridLines="..."/>`）
    pub show_gridlines: bool,
    /// 是否显示行列标题（默认 true；持久化到 `<sheetView showRowColHeaders="..."/>`）
    pub show_headings: bool,
    /// 视图设置（缩放/网格线/标题）被改过
    pub view_dirty: bool,
    /// 文件记录的初始活动单元格 `(row, col)`（0-based，来自 `<selection activeCell="..."/>` / BIFF8 `SELECTION` / BIFF12 `BrtSel`）。
    pub open_active_cell: Option<(u32, u32)>,
    /// 文件记录的初始左上角可见滚动位置 `(row, col)`（0-based，来自 `<sheetView topLeftCell="..."/>` / `<pane topLeftCell="..."/>` / BIFF8 `WINDOW2`/`PANE` / BIFF12 `BrtWsView`/`BrtPane`）。
    pub open_top_left: Option<(u32, u32)>,
}

/// 工作表可见性状态（对齐 OOXML `<sheet state="..."/>`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SheetVisibility {
    #[default]
    Visible,
    Hidden,
    VeryHidden,
}

/// Builds an independent, row-filtered export. Only a newly allocated sheet can be
/// populated here. Callers supply the projected formula or cached value for each cell.
pub struct FilteredSheetBuilder(Sheet);

impl FilteredSheetBuilder {
    pub fn new(src_sh: &Sheet, kept_rows: &[u32], header_rows: u32) -> Self {
        let mut dst_sh = Sheet::new(src_sh.name.clone());
        dst_sh.cols = src_sh.cols.clone();
        dst_sh.hidden_cols = src_sh.hidden_cols.clone();
        dst_sh.col_styles = src_sh.col_styles.clone();
        if !dst_sh.col_styles.is_empty() {
            dst_sh.col_styles_dirty = true;
        }

        dst_sh.rows = crate::layout::Axis::new(src_sh.rows.default_size());
        for (dst_idx, &src_r) in kept_rows.iter().enumerate() {
            let dst_r = dst_idx as u32;
            dst_sh.rows.set(dst_r, src_sh.rows.size(src_r));
            if let Some(&rsid) = src_sh.row_styles.get(&src_r) {
                dst_sh.row_styles.insert(dst_r, rsid);
                dst_sh.row_styles_dirty = true;
            }
        }
        dst_sh.layout_dirty = true;

        if let Some((fr, fc)) = src_sh.freeze
            && (fr == 0 || fr <= header_rows)
        {
            dst_sh.freeze = Some((fr, fc));
            dst_sh.freeze_dirty = true;
        }

        Self(dst_sh)
    }

    pub fn push_cell(
        &mut self,
        row: u32,
        col: u32,
        cell: Cell,
        rich: Option<&Vec<crate::richtext::RichRun>>,
    ) {
        if !cell.is_blank() {
            self.0.set(row, col, cell);
        }
        if let Some(runs) = rich {
            self.0.rich.insert((row, col), runs.clone());
            self.0.rich_dirty = true;
        }
    }

    /// Restore only an entire output whose rows survived filtering in order.
    pub fn push_formula_output(
        &mut self,
        source: &Sheet,
        anchor: CellRef,
        row: u32,
        shape: (u32, u32),
        fixed: bool,
    ) {
        let target = CellRef::new(row, anchor.col);
        let (h, w) = shape;
        if fixed {
            self.0
                .arrays
                .push((target, (row, anchor.col, row + h - 1, anchor.col + w - 1)));
            if shape == (1, 1) || source.formula_output_shape(anchor) != Some(shape) {
                return;
            }
        } else {
            self.0.set_dynamic_formula_declaration(
                row,
                anchor.col,
                source.is_declared_dynamic_formula(anchor.row, anchor.col),
            );
        }
        self.0.spill_shapes.insert(target, shape);
        if shape != (1, 1) {
            let bounds = (
                anchor.row,
                anchor.col,
                anchor.row + h - 1,
                anchor.col + w - 1,
            );
            for (cell, _) in source.iter_rect_views(bounds) {
                if source.spilled.contains(&cell) {
                    self.0
                        .spilled
                        .insert(CellRef::new(row + (cell.row - anchor.row), cell.col));
                }
            }
        }
    }

    pub fn push_style(&mut self, row: u32, col: u32, sid: u16) {
        self.0.set_explicit_style(row, col, Some(sid));
        self.0.styles_dirty = true;
    }

    pub fn finish(self) -> Sheet {
        self.0
    }
}

fn clipped_hidden_intervals(
    set: &crate::layout::HiddenIndices,
    r1: u32,
    r2: u32,
) -> impl Iterator<Item = (u32, u32)> + '_ {
    let ivs = set.intervals();
    let first = ivs.partition_point(|&(_, hi)| hi < r1);
    ivs[first..]
        .iter()
        .take_while(move |&&(lo, _)| lo <= r2)
        .map(move |&(lo, hi)| (lo.max(r1), hi.min(r2)))
}

fn hidden_equal_in_range(
    a: &crate::layout::HiddenIndices,
    b: &crate::layout::HiddenIndices,
    r1: u32,
    r2: u32,
) -> bool {
    a == b || clipped_hidden_intervals(a, r1, r2).eq(clipped_hidden_intervals(b, r1, r2))
}

impl Sheet {
    /// A standalone sheet uses the standard 15 pt workbook grid.
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_default_row_height(name, crate::layout::STANDARD_ROW_H)
    }

    /// Blank CELLAN tabs and legacy files without a height keep the native grid.
    pub fn new_blank(name: impl Into<String>) -> Self {
        Self::with_default_row_height(name, crate::layout::DEFAULT_ROW_H)
    }

    fn with_default_row_height(name: impl Into<String>, default_row_height: f32) -> Self {
        Self {
            name: name.into(),
            identity: next_sheet_identity(),
            audit_sheet_idx: None,
            shared_lookup: Default::default(),
            source_part: None,
            biff8_imports: None,
            biff8_origin: None,
            source_needs_dom_repair: false,
            cells: Store::default(),
            saved_cells: None,
            source_cells: None,
            display_style_revision: 0,
            displayed_precision_rev: None,
            coordinate_revision: 0,
            link_projections: None,
            reconciliation: None,
            formula_revision: 0,
            cleared: CellJournal::default(),
            spilled: CellSet::default(),
            spill_tail_overwritten: false,
            spill_shapes: CellMetadata::default(),
            removed_spill_requires_recalc: RetiredSpills::default(),
            declared_dynamic_formulas: CellSet::default(),
            arrays: Vec::new(),
            tables: Vec::new(),
            pictures: Vec::new(),
            pictures_dirty: false,
            loading: false,
            edited: false,
            styles_dirty: false,
            merges: crate::merges::Merges::default(),
            cols: crate::layout::Axis::new(crate::layout::DEFAULT_COL_W),
            rows: crate::layout::Axis::new(default_row_height),
            styles: crate::store::CellStyles::default(),
            col_styles: Default::default(),
            row_styles: Default::default(),
            style_edits: CellJournal::default(),
            col_styles_dirty: false,
            row_styles_dirty: false,
            merges_dirty: false,
            cf: crate::cf::CfSheet::default(),
            cf_dirty: false,
            dv: Vec::new(),
            dv_dirty: false,
            notes: Default::default(),
            notes_dirty: false,
            threads: Default::default(),
            threads_dirty: false,
            freeze: None,
            freeze_dirty: false,
            filter: None,
            hidden_rows: Default::default(),
            in_place_advanced_filter: false,
            hidden_rows_user: Default::default(),
            auto_row_heights: Default::default(),
            hidden_cols: Default::default(),
            layout_dirty: false,
            scenarios: Vec::new(),
            scenario_settings: Default::default(),
            scenarios_dirty: false,
            ignored_errors: CellSet::default(),
            ignored_errors_dirty: false,
            outline_summary_below: true,
            outline_summary_right: true,
            outline_symbols: true,
            outline_pr_dirty: false,
            row_levels: Default::default(),
            col_levels: Default::default(),
            filter_dirty: false,
            page: crate::page::PageSetup::default(),
            page_dirty: false,
            charts: SharedList::default(),
            charts_dirty: false,
            deleted_charts: Vec::new(),
            tab_color: None,
            tab_color_dirty: false,
            tables_dirty: false,
            protection: None,
            protect_dirty: false,
            protected_ranges: Vec::new(),
            protected_ranges_dirty: false,
            rich: Default::default(),
            rich_dirty: false,
            rich_vm: Default::default(),
            native_images: Default::default(),
            overwritten_vm: Default::default(),
            biff8_source_rich: Default::default(),
            hyperlinks: Default::default(),
            hyperlinks_dirty: false,
            sparklines: Vec::new(),
            sparklines_dirty: false,
            textboxes: Vec::new(),
            textboxes_dirty: false,
            display_shapes: Vec::new(),
            foreign_anchors: Vec::new(),
            foreign_anchors_dirty: false,
            hidden: false,
            very_hidden: false,
            hidden_dirty: false,
            zoom_scale: 100,
            show_gridlines: true,
            show_headings: true,
            view_dirty: false,
            open_active_cell: None,
            open_top_left: None,
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden || self.very_hidden
    }

    /// Read-only worksheet name accessor.
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Stable runtime worksheet identity accessor.
    #[inline]
    pub fn identity(&self) -> u64 {
        self.identity
    }

    /// Read-only view of charts on this sheet.
    #[inline]
    pub fn charts(&self) -> &[crate::charts::Chart] {
        &self.charts
    }

    /// Read-only view of sparklines on this sheet.
    #[inline]
    pub fn sparklines(&self) -> &[crate::sparkline::Sparkline] {
        &self.sparklines
    }

    /// Read-only view of merged cell ranges on this sheet.
    #[inline]
    pub fn merges(&self) -> &[(u32, u32, u32, u32)] {
        &self.merges
    }

    /// Read-only view of structured tables on this sheet.
    #[inline]
    pub fn tables(&self) -> &[crate::table::Table] {
        &self.tables
    }

    pub fn visibility(&self) -> SheetVisibility {
        if self.very_hidden {
            SheetVisibility::VeryHidden
        } else if self.hidden {
            SheetVisibility::Hidden
        } else {
            SheetVisibility::Visible
        }
    }

    pub fn set_visibility(&mut self, v: SheetVisibility) {
        let (h, vh) = match v {
            SheetVisibility::Visible => (false, false),
            SheetVisibility::Hidden => (true, false),
            SheetVisibility::VeryHidden => (true, true),
        };
        if self.hidden != h || self.very_hidden != vh {
            self.hidden = h;
            self.very_hidden = vh;
            self.hidden_dirty = true;
        }
    }

    /// 查找覆盖 `(r, c)` 的「允许编辑区域」条目
    pub fn cell_in_protected_range(&self, r: u32, c: u32) -> Option<&crate::protection::ProtectedRange> {
        self.protected_ranges.iter().find(|pr| pr.contains(r, c))
    }

    /// A copy inserted as a new sheet must not inherit the original identity.
    pub fn renew_identity(&mut self) {
        self.identity = next_sheet_identity();
        self.audit_sheet_idx = None;
        self.source_part = None;
        self.biff8_imports = None;
        self.biff8_origin = None;
        self.source_needs_dom_repair = false;
        self.saved_cells = None;
        self.source_cells = None;
    }

    #[inline]
    pub fn get(&self, r: u32, c: u32) -> Option<Cow<'_, Cell>> {
        self.cells.get(r, c)
    }

    /// Summary results must not replace authored inputs or projected content.
    /// A style on an otherwise empty cell is not user data.
    pub fn occupied_for_summary(&self, r: u32, c: u32) -> bool {
        !self.input_state(r, c).is_empty() || self.rich_vm.contains_key(&CellRef::new(r, c))
    }

    /// 统一单元格输入状态读取：一次判清真实作者输入、归属（`Empty`/`Literal`/`Formula`/`SpillTail`）
    /// 与显式动态数组声明，取代外部拼凑 `get() + spilled.contains() + is_declared_dynamic_formula()`。
    #[inline]
    pub fn input_state(&self, r: u32, c: u32) -> CellInputState<'_> {
        let key = CellRef::new(r, c);
        if self.spilled.contains(&key) {
            return CellInputState {
                input: None,
                origin: InputOrigin::SpillTail,
                declared_dynamic: false,
            };
        }
        match self.get(r, c) {
            Some(cell) if !cell.is_blank() => {
                if cell.formula.is_some() {
                    CellInputState {
                        input: Some(cell),
                        origin: InputOrigin::Formula,
                        declared_dynamic: self.declared_dynamic_formulas.contains(&key),
                    }
                } else {
                    CellInputState {
                        input: Some(cell),
                        origin: InputOrigin::Literal,
                        declared_dynamic: false,
                    }
                }
            }
            _ => CellInputState {
                input: None,
                origin: InputOrigin::Empty,
                declared_dynamic: false,
            },
        }
    }

    /// Collaboration and history send/record authored inputs, never the cached result of a spill.
    /// A blocker cleared just before a recalc must still be sent as an empty cell.
    /// 直接复用 `input_state` 保持唯一事实源。
    #[inline]
    pub fn authored_input(&self, r: u32, c: u32) -> Option<Cow<'_, Cell>> {
        self.input_state(r, c).input
    }

    /// An empty collaboration input acknowledges an absent user value. It must
    /// not evict a generated result, especially when automatic calculation is off.
    #[inline]
    pub fn is_redundant_spill_clear(&self, r: u32, c: u32, input: &Cell) -> bool {
        input.is_blank() && self.spilled.contains(&CellRef::new(r, c))
    }

    #[inline]
    pub fn get_view(&self, r: u32, c: u32) -> Option<CellView<'_>> {
        self.cells.get_view(r, c)
    }

    #[inline]
    pub fn get_f64(&self, r: u32, c: u32) -> Option<f64> {
        self.cells.get_f64(r, c)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn get_f64_plain(&self, r: u32, c: u32) -> Option<f64> {
        self.cells.get_f64_plain(r, c)
    }

    #[inline]
    pub fn formula_of(&self, r: u32, c: u32) -> Option<&str> {
        self.cells.formula_of(r, c)
    }

    #[inline]
    pub fn formula_ref_of(&self, r: u32, c: u32) -> Option<crate::store::FormulaRef<'_>> {
        self.cells.formula_ref_of(r, c)
    }

    pub(crate) fn saved_spill_shapes(&self) -> CellMetadata<CellRef, (u32, u32)> {
        let mut shapes = self.spill_shapes.clone();
        for anchor in &self.declared_dynamic_formulas {
            if !shapes.contains_key(anchor) {
                shapes.insert(*anchor, (1, 1));
            }
        }
        shapes
    }

    /// Known extent of an array result, including an explicitly dynamic scalar.
    /// The extent alone does not distinguish fixed arrays from dynamic outputs.
    /// Callers preserving the formula must also check the array registration.
    pub fn formula_output_shape(&self, at: CellRef) -> Option<(u32, u32)> {
        self.spill_shapes.get(&at).copied()
            .or_else(|| self.declared_dynamic_formulas.contains(&at).then_some((1, 1)))
    }

    pub fn dynamic_formula_declarations(&self) -> &CellSet<CellRef> {
        &self.declared_dynamic_formulas
    }

    /// True if a removed dynamic formula or overwritten spill tail still awaits recalculation.
    pub fn has_pending_spill_invalidation(&self) -> bool {
        self.removed_spill_requires_recalc.any() || self.spill_tail_overwritten
    }

    pub fn is_declared_dynamic_formula(&self, row: u32, col: u32) -> bool {
        self.declared_dynamic_formulas.contains(&CellRef::new(row, col))
    }

    /// Clipboard and history replace the input declaration even for identical formula text.
    pub fn set_with_dynamic_declaration(&mut self, row: u32, col: u32, cell: Cell, declared: bool) {
        let formula = cell.formula.is_some();
        self.set(row, col, cell);
        if formula {
            self.set_dynamic_formula_declaration(row, col, declared);
        }
    }

    /// Fill a column segment `[first..=end]` (excluding `skip_row`) with a formula translated
    /// from `anchor_row`. Uses compact `SharedFormulaSlab` runs for large spans (zero per-cell
    /// `Arc<str>` allocation), or a single shared `Arc<str>` for row-invariant formulas.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_formula_column(
        &mut self,
        col: u32,
        first: u32,
        end: u32,
        skip_row: u32,
        anchor_row: u32,
        formula: &str,
        row_invariant: bool,
    ) -> usize {
        if col >= crate::sync::MAX_COLS || first > end {
            return 0;
        }
        let end = end.min(crate::sync::MAX_ROWS - 1);
        let total = (end - first) as usize + 1 - usize::from((first..=end).contains(&skip_row));
        if total == 0 {
            return 0;
        }
        let tpl = crate::refs::SharedFormulaTemplate::compile_normalized(formula);
        let can_use_shared = if row_invariant {
            total >= 32 && !tpl.has_relative() && tpl.render_cow(0, 0).as_ref() == formula
        } else {
            total >= 32
                && !tpl.has_qualified()
                && !tpl.has_mixed_range()
                && !tpl.has_relative_col_range()
                && tpl.render_cow(0, 0).as_ref() == formula
                && (end <= anchor_row
                    || tpl.render_cow(1, 0).as_ref()
                        == crate::refs::translate(formula, 1, 0, &self.name))
                && (first >= anchor_row
                    || tpl.render_cow(-1, 0).as_ref()
                        == crate::refs::translate(formula, -1, 0, &self.name))
        };
        if can_use_shared {
            if !self.rich.is_empty() {
                let drop_rich: Vec<(u32, u32)> = self
                    .rich
                    .keys()
                    .copied()
                    .filter(|&(r, c)| c == col && (first..=end).contains(&r) && r != skip_row)
                    .collect();
                for key in drop_rich {
                    self.rich.remove_if_present(&key);
                }
            }
            if !self.spilled.is_empty() {
                let drop_spilled: Vec<CellRef> = self
                    .spilled
                    .iter()
                    .copied()
                    .filter(|k| k.col == col && (first..=end).contains(&k.row) && k.row != skip_row)
                    .collect();
                for key in drop_spilled {
                    if self.spilled.remove_if_present(&key) {
                        self.spill_tail_overwritten = true;
                    }
                }
            }
            if !self.declared_dynamic_formulas.is_empty() || !self.spill_shapes.is_empty() {
                let mut drop_dyn: Vec<CellRef> = self
                    .declared_dynamic_formulas
                    .iter()
                    .copied()
                    .filter(|k| k.col == col && (first..=end).contains(&k.row) && k.row != skip_row)
                    .collect();
                for &k in self.spill_shapes.keys() {
                    if k.col == col
                        && (first..=end).contains(&k.row)
                        && k.row != skip_row
                        && !self.declared_dynamic_formulas.contains(&k)
                    {
                        drop_dyn.push(k);
                    }
                }
                for key in drop_dyn {
                    self.forget_dynamic_declaration(key);
                }
            }
            if !self.cleared.is_empty() {
                for r in first..=end {
                    if r != skip_row {
                        self.cleared.remove_if_present(&CellRef::new(r, col));
                    }
                }
            }
            let template = std::sync::Arc::new(tpl);
            for r in first..=end {
                if r == skip_row {
                    continue;
                }
                let dr = if row_invariant {
                    0
                } else {
                    (i64::from(r) - i64::from(anchor_row)) as i32
                };
                self.cells
                    .set_shared_formula(r, col, Value::Empty, template.clone(), dr, 0);
            }
            if !self.loading {
                self.edited = true;
            }
            self.bump_formula_revision();
            return total;
        }
        if row_invariant {
            let shared_formula: std::sync::Arc<str> = std::sync::Arc::from(formula);
            for r in first..=end {
                if r == skip_row {
                    continue;
                }
                self.set(
                    r,
                    col,
                    Cell {
                        formula: Some(shared_formula.clone()),
                        value: Value::Empty,
                    },
                );
            }
        } else {
            let sheet_name = self.name.clone();
            let use_fast = !formula.contains('!');
            let mut fill_cache = crate::refs::FillFormulas::default();
            for r in first..=end {
                if r == skip_row {
                    continue;
                }
                let dr = i64::from(r) - i64::from(anchor_row);
                let f = if use_fast {
                    fill_cache.translate(formula, dr, 0)
                } else {
                    crate::refs::translate(formula, dr, 0, &sheet_name)
                };
                self.set(
                    r,
                    col,
                    Cell {
                        formula: Some(f.into()),
                        value: Value::Empty,
                    },
                );
            }
        }
        total
    }

    pub fn set_dynamic_formula_declaration(&mut self, row: u32, col: u32, declared: bool) {
        if self.is_declared_dynamic_formula(row, col) == declared { return; }
        let key = CellRef::new(row, col);
        if declared {
            if self.formula_ref_of(row, col).is_none() { return; }
            self.declared_dynamic_formulas.insert(key);
        } else {
            self.forget_dynamic_declaration(key);
        }
        if !self.loading {
            self.edited = true;
        }
    }

    fn forget_dynamic_declaration(&mut self, key: CellRef) {
        self.declared_dynamic_formulas.remove_if_present(&key);
        if !self.spill_shapes.contains_key(&key) {
            return;
        }
        if self.arrays.iter().any(|&(a, _)| a == key) {
            return;
        }
        let Some((h, w)) = self.spill_shapes.remove(&key) else { return };
        if h > 1 || w > 1 {
            // Once the input formula is replaced, an immediate Save As must
            // not serialize its old footprint. A user-overwritten tail has
            // already lost its ownership in `spilled` and is kept.
            let bottom = key.row.saturating_add(h.saturating_sub(1));
            let right = key.col.saturating_add(w.saturating_sub(1));
            if self.clear_generated_tails(key, bottom, right) {
                self.removed_spill_requires_recalc
                    .record((key.row, key.col, bottom, right));
            }
        }
    }

    fn forget_dynamic_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) {
        let mut removed: Vec<CellRef> = self
            .declared_dynamic_formulas
            .iter()
            .copied()
            .filter(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
            .collect();
        for &k in self.spill_shapes.keys() {
            if (r1..=r2).contains(&k.row)
                && (c1..=c2).contains(&k.col)
                && !self.declared_dynamic_formulas.contains(&k)
            {
                removed.push(k);
            }
        }
        for k in removed { self.forget_dynamic_declaration(k); }
    }

    #[inline]
    pub(crate) fn formula_arc_of(&self, r: u32, c: u32) -> Option<&std::sync::Arc<str>> {
        self.cells.formula_arc_of(r, c)
    }

    /// Attach a formula decoded/expanded during file loading, preserving any
    /// already-loaded cached value without setting user-edit state (`edited`).
    fn attach_loaded_formula(&mut self, r: u32, c: u32, formula: std::sync::Arc<str>) {
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        self.cleared.remove_if_present(&CellRef::new(r, c));
        if !self.cells.set_formula_in_place(r, c, formula.clone()) {
            self.cells.set(
                r,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(formula),
                },
            );
        }
        self.bump_formula_revision();
    }

    /// Loader-only write for XLSX/XLS shared formula expansion.
    /// Preserves the cell's loaded cached value and never marks `edited`.
    pub(crate) fn load_shared_formula(&mut self, r: u32, c: u32, formula: std::sync::Arc<str>) {
        self.attach_loaded_formula(r, c, formula);
    }

    /// Loader-only write for template-backed XLSX/XLS shared formulas.
    /// Preserves any already-loaded cached value without allocating per-cell `Arc<str>`
    /// and never marks `edited`.
    pub(crate) fn load_shared_formula_template(
        &mut self,
        r: u32,
        c: u32,
        template: std::sync::Arc<crate::refs::SharedFormulaTemplate>,
        dr: i32,
        dc: i32,
    ) {
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        self.cleared.remove_if_present(&CellRef::new(r, c));
        self.cells.attach_shared_formula_template(r, c, template, dr, dc);
        self.bump_formula_revision();
    }

    /// Loader-only write for a cell with both a cached value and a shared formula template
    /// (zero per-cell `Arc<str>` allocation, never marks `edited`).
    pub(crate) fn set_loaded_shared_formula(
        &mut self,
        r: u32,
        c: u32,
        value: Value,
        template: std::sync::Arc<crate::refs::SharedFormulaTemplate>,
        dr: i32,
        dc: i32,
    ) {
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        self.cleared.remove_if_present(&CellRef::new(r, c));
        self.cells.set_shared_formula(r, c, value, template, dr, dc);
        self.bump_formula_revision();
    }

    /// Loader-only write for XLS BIFF8 array formula expansion.
    /// Preserves the cell's loaded cached value and never marks `edited`.
    pub(crate) fn load_array_formula(&mut self, r: u32, c: u32, formula: std::sync::Arc<str>) {
        self.attach_loaded_formula(r, c, formula);
    }

    /// Restore a cell's editable input and dynamic-spill ownership during undo/redo replay.
    /// Keeps `spilled`, `spill_tail_overwritten`, `edited`, `rich`, `cleared`, and
    /// `formula_revision` immediately consistent—including same-value spill overwrites.
    pub(crate) fn restore_cell_from_history(
        &mut self,
        r: u32,
        c: u32,
        cell: Option<Cell>,
        restore_spilled: Option<bool>,
    ) {
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        if let Some(cell) = cell {
            self.set(r, c, cell);
        }
        if let Some(is_spilled) = restore_spilled {
            let key = CellRef::new(r, c);
            if is_spilled {
                if self.spilled.insert(key) && !self.loading {
                    self.edited = true;
                }
            } else if self.spilled.remove_if_present(&key) {
                self.spill_tail_overwritten = true;
                if !self.loading {
                    self.edited = true;
                }
            }
        }
    }

    /// Controlled write for collaboration replay. Enforces the same immediate
    /// metadata invariants as user edits (`spilled`, dynamic declarations, rich
    /// text, BIFF projections, `cleared`, `edited`, and `formula_revision`).
    pub(crate) fn apply_collab_cell(&mut self, r: u32, c: u32, cell: Cell) {
        if !self.is_redundant_spill_clear(r, c, &cell) {
            self.set(r, c, cell);
        }
    }

    /// A cached dynamic array rectangle can still include a user input if
    /// saving precedes recalculation. Reopening that rectangle would mark the
    /// input as a generated tail again. Static CSE arrays own their rectangle.
    pub(crate) fn blocked_spills_for_save(&self) -> Vec<(CellRef, u32, u32)> {
        if !self.spill_tail_overwritten {
            return Vec::new();
        }
        self.spill_shapes.iter().filter_map(|(&anchor, &(h, w))| {
            if h <= 1 && w <= 1 || self.arrays.iter().any(|&(k, _)| k == anchor) {
                return None;
            }
            let bottom = anchor.row.saturating_add(h.saturating_sub(1));
            let right = anchor.col.saturating_add(w.saturating_sub(1));
            let blocked = self.iter_rect_views((anchor.row, anchor.col, bottom, right)).any(|(k, _)| {
                k != anchor && !self.spilled.contains(&k)
            });
            blocked.then_some((anchor, bottom, right))
        }).collect()
    }

    /// Manual calculation retains the cached anchor value. Only retire the
    /// obsolete generated footprint in the private serialized snapshot.
    pub(crate) fn retire_spill_for_save(&mut self, anchor: CellRef, bottom: u32, right: u32) {
        self.spill_shapes.insert(anchor, (0, 0));
        self.clear_generated_tails(anchor, bottom, right);
    }

    /// Return a fixed formula to its pending state after replaying the
    /// corresponding calculated version. Keep its registered rectangle.
    pub(crate) fn restore_pending_array(&mut self, group: crate::transfer::CopiedGroup) {
        let anchor = group.anchor();
        if group.fixed
            && !group.cached
            && self.spill_shapes.get(&anchor) == Some(&group.shape())
            && self.arrays.contains(&(anchor, group.rect))
            && self.clear_generated_tails(anchor, group.rect.2, group.rect.3)
        {
            self.spill_tail_overwritten = true;
            self.edited = true;
        }
    }

    fn clear_generated_tails(&mut self, anchor: CellRef, bottom: u32, right: u32) -> bool {
        if self.spilled.is_empty() || bottom < anchor.row || right < anchor.col {
            return false;
        }
        // Many small arrays should not rescan all other arrays' tails.
        let area = (u64::from(bottom - anchor.row) + 1)
            .saturating_mul(u64::from(right - anchor.col) + 1);
        let tails: Vec<_> = if area <= self.spilled.len() as u64 {
            (anchor.row..=bottom)
                .flat_map(|r| (anchor.col..=right).map(move |c| CellRef::new(r, c)))
                .filter(|k| *k != anchor && self.spilled.contains(k))
                .collect()
        } else {
            self.spilled.iter().copied().filter(|k| {
                *k != anchor
                    && (anchor.row..=bottom).contains(&k.row)
                    && (anchor.col..=right).contains(&k.col)
            }).collect()
        };
        let changed = !tails.is_empty();
        for tail in tails {
            self.spilled.remove_if_present(&tail);
            if let Some(removed) = self.cells.remove(tail.row, tail.col) {
                if removed.formula.is_some() {
                    self.bump_formula_revision();
                }
                self.cleared.insert(tail);
            }
        }
        changed
    }

    /// Update the formula of an existing cell in place (used by reference rewriters).
    pub(crate) fn set_formula_in_place(&mut self, r: u32, c: u32, formula: std::sync::Arc<str>) -> bool {
        let changed = self.cells.set_formula_in_place(r, c, formula);
        if changed {
            self.bump_formula_revision();
        }
        if changed && !self.loading {
            self.edited = true;
        }
        changed
    }

    /// Template-level parallel rewrite for sheet rename or deletion.
    /// Preserves `SharedFormulaSlab` storage and optionally collects `(CellRef, old, new)` for undo.
    pub(crate) fn rewrite_sheet_name_in_formulas(
        &mut self,
        old_sheet: &str,
        new_sheet: Option<&str>,
        three_d_order: Option<&[String]>,
        collect: bool,
    ) -> Vec<(CellRef, std::sync::Arc<str>, std::sync::Arc<str>)> {
        let (changed, log) = self.cells.rewrite_sheet_name_in_formulas(
            crate::refs::SheetTransform::Rename { old: old_sheet, new: new_sheet, order: three_d_order },
            collect,
        );
        if changed {
            self.bump_formula_revision();
            if !self.loading {
                self.edited = true;
            }
        }
        log
    }

    pub(crate) fn rewrite_for_placement(&mut self, transform: crate::refs::SheetTransform<'_>) {
        if self.cells.rewrite_sheet_name_in_formulas(transform, false).0 {
            self.bump_formula_revision();
            self.edited = true;
        }
    }

    /// Parallel qualified-formula rewrite on this sheet (skips pages without `!` in O(1)).
    /// When `collect` is `true`, returns `(CellRef, old_formula, new_formula)` for every changed cell.
    #[allow(dead_code)]
    pub(crate) fn rewrite_qualified_formulas_parallel<F>(
        &mut self,
        foreign_sheet: &str,
        collect: bool,
        rewrite_one: F,
    ) -> Vec<(CellRef, std::sync::Arc<str>, std::sync::Arc<str>)>
    where
        F: Fn(&str) -> Option<std::sync::Arc<str>> + Sync,
    {
        let (changed, log) = if collect {
            let log = self
                .cells
                .rewrite_formulas_parallel_collect(Some(foreign_sheet), rewrite_one);
            (!log.is_empty(), log)
        } else {
            let changed = self
                .cells
                .rewrite_formulas_parallel(Some(foreign_sheet), rewrite_one);
            (changed, Vec::new())
        };
        if changed {
            self.bump_formula_revision();
            if !self.loading {
                self.edited = true;
            }
        }
        log
    }

    /// Strip formulas (keeping cached values and auto-demoting `Mixed` -> `Numbers`/`Values` slabs)
    /// across rectangle `[r1..=r2, c1..=c2]`. Returns count of cells whose formula was cleared.
    #[allow(dead_code)]
    pub(crate) fn strip_formulas_in_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
        let cleared = self.cells.strip_formulas_in_rect(r1, c1, r2, c2, &mut self.cleared);
        if cleared > 0 {
            self.bump_formula_revision();
            self.forget_dynamic_rect(r1, c1, r2, c2);
        }
        if cleared > 0 && !self.loading {
            self.edited = true;
        }
        cleared
    }

    pub(crate) fn foreign_formula_cells<'a>(
        &'a self,
        sheet_name: &'a str,
    ) -> impl Iterator<Item = (CellRef, crate::store::CellView<'a>)> {
        let quoted = format!("'{}'", sheet_name.replace('\'', "''"));
        self.cells.foreign_formula_cells().filter(move |(_, view)| {
            // Every qualified local reference accepted by the rewriter ends in
            // one of these spellings before '!'. It handles final token boundaries,
            // strings and external books itself, so a false positive stays harmless.
            let Some(fr) = view.formula_ref() else { return false };
            if !fr.contains_bang() {
                return false;
            }
            let formula = fr.as_cow();
            formula.match_indices('!').any(|(end, _)| {
                [sheet_name.as_bytes(), quoted.as_bytes()].iter().any(|name| {
                    end >= name.len()
                        && formula.as_bytes()[end - name.len()..end].eq_ignore_ascii_case(name)
                })
            })
        })
    }

    pub fn has_formulas(&self) -> bool { self.cells.has_formulas() }

    pub fn formula_count(&self) -> usize { self.cells.formula_count() }

    #[inline]
    pub fn value_ref(&self, r: u32, c: u32) -> Cow<'_, Value> {
        self.cells.value_ref(r, c)
    }

    #[inline]
    pub fn value(&self, r: u32, c: u32) -> Value {
        self.cells.value(r, c)
    }

    pub fn contains(&self, r: u32, c: u32) -> bool {
        self.cells.contains(r, c)
    }

    /// Clipboard history must guard these source-bound fonts and pronunciations
    /// along with any subsequent edits to the cell's rich-text runs.
    pub fn has_source_character_data(&self, row: u32, col: u32) -> bool {
        self.get_view(row, col)
            .and_then(|cell| cell.literal_text())
            .and_then(CellText::biff_text)
            .is_some()
    }

    /// Sparse O(pages * non-numeric slabs) check for whether any cell in `rects`
    /// carries BIFF8 source character resources (`BiffText`).
    pub fn has_source_character_data_in_rects(&self, rects: &[(u32, u32, u32, u32)]) -> bool {
        if self.cells.is_empty() {
            return false;
        }
        for &(r1, c1, r2, c2) in rects {
            if r1 > r2 || c1 > c2 {
                continue;
            }
            let p1 = r1 / crate::store::PAGE_ROWS;
            let p2 = r2 / crate::store::PAGE_ROWS;
            for (pi, page) in self.cells.iter_pages_in(p1, p2) {
                let base = pi * crate::store::PAGE_ROWS;
                let start_ro = r1.saturating_sub(base);
                let end_ro = page.n_rows.min((r2 - base).saturating_add(1));
                if start_ro >= end_ro {
                    continue;
                }
                for (_, slab) in page.cols.iter_entries_in(c1, c2) {
                    let mut found = false;
                    match slab.as_ref() {
                        crate::store::ColSlab::Numbers(_) => {}
                        crate::store::ColSlab::Values(vs) => {
                            vs.for_each_occupied(|ro, v| {
                                let ro = ro as u32;
                                if !found
                                    && ro >= start_ro
                                    && ro < end_ro
                                    && let Value::Text(t) = v
                                    && t.biff_text().is_some()
                                {
                                    found = true;
                                }
                            });
                        }
                        crate::store::ColSlab::Mixed(cs) => {
                            cs.for_each_occupied(|ro, c| {
                                let ro = ro as u32;
                                if !found
                                    && ro >= start_ro
                                    && ro < end_ro
                                    && c.biff_text().is_some()
                                {
                                    found = true;
                                }
                            });
                        }
                    }
                    if found {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Collect all coordinates in `rect` carrying character-level formatting (`Sheet::rich`
    /// runs or BIFF8 `BiffText` source character resources).
    pub fn collect_character_formatting_keys_in_rect(
        &self,
        rect: (u32, u32, u32, u32),
        out: &mut Vec<(u32, u32)>,
    ) {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 {
            return;
        }
        if !self.rich.is_empty() {
            for &(r, c) in self.rich.keys() {
                if r >= r1 && r <= r2 && c >= c1 && c <= c2 {
                    out.push((r, c));
                }
            }
        }
        if self.cells.is_empty() {
            return;
        }
        let p1 = r1 / crate::store::PAGE_ROWS;
        let p2 = r2 / crate::store::PAGE_ROWS;
        for (pi, page) in self.cells.iter_pages_in(p1, p2) {
            let base = pi * crate::store::PAGE_ROWS;
            let start_ro = r1.saturating_sub(base);
            let end_ro = page.n_rows.min((r2 - base).saturating_add(1));
            if start_ro >= end_ro {
                continue;
            }
            for (col, slab) in page.cols.iter_entries_in(c1, c2) {
                match slab.as_ref() {
                    crate::store::ColSlab::Numbers(_) => {}
                    crate::store::ColSlab::Values(vs) => {
                        vs.for_each_occupied(|ro, v| {
                            let ro = ro as u32;
                            if ro >= start_ro
                                && ro < end_ro
                                && let Value::Text(t) = v
                                && t.biff_text().is_some()
                            {
                                out.push((base + ro, col));
                            }
                        });
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        cs.for_each_occupied(|ro, c| {
                            let ro = ro as u32;
                            if ro >= start_ro && ro < end_ro && c.biff_text().is_some() {
                                out.push((base + ro, col));
                            }
                        });
                    }
                }
            }
        }
    }

    /// Clear character-level rich-text runs (`Sheet::rich`) and BIFF8 `BiffText` character
    /// formatting on `(row, col)` while preserving the cell's plain text string.
    pub fn strip_character_formatting_cell(&mut self, row: u32, col: u32) -> bool {
        let mut changed = false;
        if !self.rich.is_empty() && self.rich.remove(&(row, col)).is_some() {
            self.rich_dirty = true;
            changed = true;
        }
        let plain = self
            .authored_input(row, col)
            .and_then(|cell| match (&cell.formula, &cell.value) {
                (None, Value::Text(t)) if t.biff_text().is_some() => Some(t.as_ref().to_owned()),
                _ => None,
            });
        if let Some(plain) = plain {
            self.set(
                row,
                col,
                Cell {
                    value: Value::text(plain),
                    formula: None,
                },
            );
            changed = true;
        }
        if changed {
            self.bump_display_style_revision();
        }
        changed
    }

    /// Sparse O(rich + non-numeric slabs) clear of character-level rich runs and BIFF8
    /// `BiffText` formatting inside `r1..=r2, c1..=c2` while keeping plain text intact.
    pub fn strip_character_formatting_rect(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
    ) -> bool {
        if r1 > r2 || c1 > c2 {
            return false;
        }
        let mut changed = false;
        if !self.rich.is_empty() {
            let rich_keys: Vec<(u32, u32)> = self
                .rich
                .keys()
                .copied()
                .filter(|&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
                .collect();
            for pos in rich_keys {
                if self.rich.remove(&pos).is_some() {
                    self.rich_dirty = true;
                    changed = true;
                }
            }
        }
        let mut biff_cells: Vec<(u32, u32, String)> = Vec::new();
        if !self.cells.is_empty() {
            let p1 = r1 / crate::store::PAGE_ROWS;
            let p2 = r2 / crate::store::PAGE_ROWS;
            for (pi, page) in self.cells.iter_pages_in(p1, p2) {
                let base = pi * crate::store::PAGE_ROWS;
                let start_ro = r1.saturating_sub(base);
                let end_ro = page.n_rows.min((r2 - base).saturating_add(1));
                if start_ro >= end_ro {
                    continue;
                }
                for (col, slab) in page.cols.iter_entries_in(c1, c2) {
                    match slab.as_ref() {
                        crate::store::ColSlab::Numbers(_) => {}
                        crate::store::ColSlab::Values(vs) => {
                            vs.for_each_occupied(|ro, v| {
                                let ro = ro as u32;
                                if ro >= start_ro
                                    && ro < end_ro
                                    && let Value::Text(t) = v
                                    && t.biff_text().is_some()
                                {
                                    biff_cells.push((base + ro, col, t.as_ref().to_owned()));
                                }
                            });
                        }
                        crate::store::ColSlab::Mixed(cs) => {
                            cs.for_each_occupied(|ro, c| {
                                let ro = ro as u32;
                                if ro >= start_ro
                                    && ro < end_ro
                                    && let (None, Value::Text(t)) = (&c.formula, &c.value)
                                    && t.biff_text().is_some()
                                {
                                    biff_cells.push((base + ro, col, t.as_ref().to_owned()));
                                }
                            });
                        }
                    }
                }
            }
        }
        for (r, c, plain) in biff_cells {
            if !self.spilled.contains(&CellRef::new(r, c)) {
                self.set(
                    r,
                    c,
                    Cell {
                        value: Value::text(plain),
                        formula: None,
                    },
                );
                changed = true;
            }
        }
        if changed {
            self.bump_display_style_revision();
        }
        changed
    }

    /// Plan a leading/trailing whitespace trim for an authored literal text cell at `(row, col)`,
    /// preserving character-level `RichRun`s and BIFF8 source character resources (`BiffText`) on
    /// the remaining characters.
    ///
    /// Returns `None` if `(row, col)` is not an authored text literal with leading or trailing
    /// whitespace. Otherwise returns `Some((next_cell, next_rich))`.
    pub fn plan_trim_whitespace_cell(
        &self,
        row: u32,
        col: u32,
        cell_style: &crate::style::CellStyle,
    ) -> Option<(Cell, Option<Vec<crate::richtext::RichRun>>)> {
        let input = self.authored_input(row, col)?;
        if input.formula.is_some() {
            return None;
        }
        let Value::Text(cell_text) = &input.value else {
            return None;
        };
        let raw = cell_text.as_ref();
        let trimmed = raw.trim();
        if trimmed.len() == raw.len() {
            return None;
        }
        if trimmed.is_empty() {
            return Some((Cell::default(), None));
        }
        let start_byte = raw.len() - raw.trim_start().len();
        let end_byte = raw.trim_end().len();
        let old_rich = self.rich.get(&(row, col));
        if let Some(source) = cell_text.biff_text() {
            let user_edited_rich = old_rich.is_some()
                && old_rich.map(Vec::as_slice).unwrap_or_default() != source.projection.as_slice();
            if let Some(next_biff) = source.trim_slice(raw, start_byte, end_byte, user_edited_rich) {
                let next_rich = if !user_edited_rich {
                    (!next_biff.projection.is_empty()).then(|| next_biff.projection.clone())
                } else {
                    old_rich
                        .and_then(|cur| crate::richtext::slice_runs_bytes(cur, raw, start_byte, end_byte))
                        .and_then(|sliced| {
                            if !next_biff.projection.is_empty() {
                                Some(sliced)
                            } else if sliced.is_empty()
                                || sliced.iter().all(crate::richtext::RichRun::is_plain)
                                || crate::richtext::runs_match_cell_style(&sliced, cell_style)
                            {
                                None
                            } else {
                                Some(sliced)
                            }
                        })
                };
                let value = Value::Text(CellText::with_biff_text(trimmed.into(), next_biff));
                return Some((Cell { value, formula: None }, next_rich));
            }
        }
        let next_rich = old_rich
            .and_then(|runs| crate::richtext::trim_runs_whitespace(runs, raw, cell_style));
        Some((
            Cell {
                value: Value::text(trimmed),
                formula: None,
            },
            next_rich,
        ))
    }

    fn set_biff_projection(&mut self, pos: (u32, u32), runs: Vec<crate::richtext::RichRun>) {
        if runs.is_empty() {
            self.rich_dirty |= self.rich.remove(&pos).is_some();
        } else if self.rich.get(&pos) != Some(&runs) {
            self.rich.insert(pos, runs);
            self.rich_dirty = true;
        }
    }

    fn detach_changed_vm(&mut self, key: CellRef, next: &Cell) {
        if self.loading || (self.rich_vm.is_empty() && self.overwritten_vm.is_empty()) {
            return;
        }
        self.overwritten_vm.remove(&key);
        if self.rich_vm.contains_key(&key)
            && self.get(key.row, key.col).as_deref() != Some(next)
        {
            self.rich_vm.remove(&key);
        }
    }

    pub fn set(&mut self, r: u32, c: u32, cell: Cell) {
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        if !self.loading {
            self.edited = true;
        }
        let key = CellRef::new(r, c);
        if !self.loading
            && (self.declared_dynamic_formulas.contains(&key)
                || self.spill_shapes.contains_key(&key))
            && match (self.formula_ref_of(r, c), cell.formula.as_deref()) {
                (Some(fr), Some(new_f)) => !fr.matches_str(new_f),
                (None, None) => false,
                _ => true,
            }
        {
            self.forget_dynamic_declaration(key);
        }
        // 往溢出区里写东西 = 用户覆盖：从这个集合里摘掉，重算时才会判成 #SPILL!，
        // 而不是被 clear_spills 当成旧溢出值删掉（那会静默吞掉用户输入）。
        // 溢出写回自己是先 set 再 insert，顺序不受影响。
        if !self.loading && self.spilled.remove_if_present(&key) {
            self.spill_tail_overwritten = true;
        }
        self.detach_changed_vm(key, &cell);
        if cell.is_blank() {
            if !self.loading && !self.rich.is_empty() && self.rich.remove(&(r, c)).is_some() {
                self.rich_dirty = true;
            }
            if let Some(removed) = self.cells.remove(r, c) {
                if removed.formula.is_some() {
                    self.bump_formula_revision();
                }
                self.cleared.insert(key);
            }
            return;
        }
        let pos = (r, c);
        if !self.loading && (cell.biff_text().is_some() || self.rich.contains_key(&pos)) {
            let previous = self.get_view(r, c).and_then(|v| v.literal_text()).and_then(CellText::biff_text);
            if let Some(runs) = replacement_projection(previous, cell.biff_text()) {
                self.set_biff_projection(pos, runs);
            } else if self.rich.get(&pos).is_some_and(|runs| {
                !matches!((&cell.formula, &cell.value), (None, Value::Text(t)) if crate::richtext::runs_text(runs) == t.as_ref())
            }) {
                self.rich.remove(&pos);
                self.rich_dirty = true;
            }
        }
        let formula_changed = if let Some(new_f) = cell.formula.as_deref() {
            self.cells
                .formula_ref_of(r, c)
                .is_none_or(|fr| !fr.matches_str(new_f))
        } else {
            self.cells.has_formulas() && self.cells.formula_ref_of(r, c).is_some()
        };
        if formula_changed {
            self.bump_formula_revision();
        }
        self.cleared.remove_if_present(&key);
        self.cells.set(r, c, cell);
    }

    pub fn remove(&mut self, r: u32, c: u32) -> Option<Cell> {
        let key = CellRef::new(r, c);
        if !self.loading {
            self.edited = true;
            if !self.rich.is_empty() && self.rich.remove(&(r, c)).is_some() {
                self.rich_dirty = true;
            }
            self.detach_changed_vm(key, &Cell::default());
            // A clear followed by a write can happen before the next recalculation.
            // Keep checking the cached rectangle even though the tail marker is gone.
            self.spill_tail_overwritten |= self.spilled.remove_if_present(&key);
        }
        let out = self.cells.remove(r, c);
        if out.as_ref().is_some_and(|c| c.formula.is_some()) {
            self.bump_formula_revision();
        }
        self.forget_dynamic_declaration(key);
        // 删掉的格子要登记，否则保存时会把基准文件里的旧值又写回去
        // （拖动移动、剪切这类「先删后写」的操作全靠这个）
        if out.is_some() {
            self.cleared.insert(key);
        }
        out
    }

    /// Slab-level removal of all cells in `[r1..=r2, c1..=c2]` in `O(occupied pages * cols)`.
    /// Drops full 256-row column slabs in O(1) without per-cell shifts and records all
    /// removed cells into `self.cleared` while updating rich text, spills, and formula revision.
    pub fn remove_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        if !self.loading {
            self.edited = true;
            if !self.rich.is_empty()
                && self
                    .rich
                    .keys()
                    .any(|&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
            {
                self.rich
                    .retain(|&(r, c), _| !(r >= r1 && r <= r2 && c >= c1 && c <= c2));
                self.rich_dirty = true;
            }
            if !self.rich_vm.is_empty()
                && self
                    .rich_vm
                    .keys()
                    .any(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            {
                let gone: Vec<CellRef> = self
                    .rich_vm
                    .keys()
                    .copied()
                    .filter(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
                    .collect();
                for key in gone {
                    self.detach_changed_vm(key, &Cell::default());
                }
            }
            if !self.spilled.is_empty()
                && self
                    .spilled
                    .iter()
                    .any(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            {
                self.spilled
                    .retain(|k| !(k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2));
                self.spill_tail_overwritten = true;
            }
        }
        if !self.declared_dynamic_formulas.is_empty() || !self.spill_shapes.is_empty() {
            self.forget_dynamic_rect(r1, c1, r2, c2);
        }
        let (removed, removed_formula) =
            self.cells
                .remove_rect_recording(r1, c1, r2, c2, Some(&mut self.cleared));
        if removed_formula {
            self.bump_formula_revision();
        }
        removed
    }

    /// Stable revision hash of this sheet's row/column outline levels and summary flags.
    /// Unaffected by ordinary cell edits, allowing UI outline caches to stay hot.
    #[inline]
    pub fn outline_revision(&self) -> u64 {
        let mut h = self.row_levels.revision().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= self.col_levels.revision().rotate_left(17);
        h ^= (u64::from(self.outline_summary_below) << 1)
            | (u64::from(self.outline_summary_right) << 2)
            | (u64::from(self.outline_symbols) << 3);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^ (h >> 31)
    }

    /// O(|overlapping row_styles spans|) check whether every cell in `(r1..=r2, col)` has
    /// inherited axis style (`row_styles.get(r).or(col_styles.get(col)).unwrap_or(0)`) == `expected`.
    pub(crate) fn is_axis_default_uniform(&self, r1: u32, r2: u32, col: u32, expected: u16) -> bool {
        if r1 > r2 {
            return true;
        }
        let col_default = self.col_styles.get(&col).copied().unwrap_or(0);
        if self.row_styles.is_empty() {
            return col_default == expected;
        }
        let mut covered = r1;
        for sp in self.row_styles.spans_in_range(r1, r2) {
            if sp.start > covered && col_default != expected {
                return false;
            }
            if sp.style_id != expected {
                return false;
            }
            if sp.end >= r2 {
                return true;
            }
            covered = sp.end + 1;
        }
        col_default == expected
    }

    /// Slab-level check whether every cell in `(r1..=r2, col)` has effective `style_of(r, col) == expected`.
    pub(crate) fn is_col_rect_uniform_style(&self, r1: u32, r2: u32, col: u32, expected: u16) -> bool {
        if r1 > r2 {
            return true;
        }
        let p1 = r1 / crate::store::PAGE_ROWS;
        let p2 = r2 / crate::store::PAGE_ROWS;
        for pi in p1..=p2 {
            let base = pi * crate::store::PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
            match self.styles.page_col(pi, col).map(|sc| sc.as_ref()) {
                None => {
                    if !self.is_axis_default_uniform(base + lo, base + hi, col, expected) {
                        return false;
                    }
                }
                Some(crate::store::StyleColumn::Uniform(id)) => {
                    if *id != expected {
                        return false;
                    }
                }
                Some(sparse) => {
                    for off in lo..=hi {
                        let sid = sparse
                            .get(off)
                            .copied()
                            .unwrap_or_else(|| {
                                self.row_styles
                                    .get(&(base + off))
                                    .or_else(|| self.col_styles.get(&col))
                                    .copied()
                                    .unwrap_or(0)
                            });
                        if sid != expected {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// 诊断用：转发到 Store::stats（页数 / 列基调槽数 / 槽位里的 Cell 数）。
    pub fn cells_stats(&self) -> (usize, usize, usize) {
        self.cells.stats()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn clear(&mut self) {
        self.spill_tail_overwritten = false;
        if !self.declared_dynamic_formulas.is_empty() {
            for key in std::mem::take(&mut self.declared_dynamic_formulas) {
                self.spill_shapes.remove(&key);
            }
        }
        if self.cells.has_formulas() {
            self.bump_formula_revision();
        }
        self.rich_vm.clear();
        self.overwritten_vm.clear();
        self.cells.clear();
    }

    /// 按行、列升序遍历所有单元格
    pub(crate) fn cells(&self) -> &Store { &self.cells }

    pub(crate) fn replace_cell_store(&mut self, cells: Store) {
        self.bump_formula_revision();
        let old = std::mem::replace(&mut self.cells, cells);
        if old.len() >= crate::store::LARGE_STORE_DISPOSAL_CELLS {
            crate::store::offload_large_drop(old);
        }
    }

    pub fn formula_cells(&self) -> impl Iterator<Item = (CellRef, crate::store::CellView<'_>)> {
        self.cells.formula_cells()
    }

    /// Formula cells in this calculated sheet whose cache might differ from `live`.
    /// Callers still check current formula ownership and dependencies before adoption.
    pub fn formula_cache_candidates<'a>(
        &'a self,
        live: &'a Self,
    ) -> impl Iterator<Item = (CellRef, crate::store::CellView<'a>)> + 'a {
        self.cells.formula_cache_candidates(&live.cells)
    }

    fn remapped_rich_vm_axis(
        rich_vm: &CellMetadata<CellRef, u32>,
        rows: bool,
        at: u32,
        map: impl Fn(u32) -> Option<u32>,
    ) -> Option<CellMetadata<CellRef, u32>> {
        if rich_vm.is_empty() {
            return None;
        }
        let affected = rich_vm
            .keys()
            .any(|k| if rows { k.row >= at } else { k.col >= at });
        if !affected {
            return None;
        }
        let mut next = HashMap::new();
        for (&k, &vm) in rich_vm.iter() {
            let mapped = if rows {
                if k.row < at {
                    Some(k)
                } else {
                    map(k.row).map(|nr| CellRef::new(nr, k.col))
                }
            } else if k.col < at {
                Some(k)
            } else {
                map(k.col).map(|nc| CellRef::new(k.row, nc))
            };
            if let Some(nk) = mapped {
                next.insert(nk, vm);
            }
        }
        Some(next.into())
    }

    /// 按排序/去重行（列）置换重排 `rich_vm`，确保 Place-in-Cell 图片等 `vm` 绑定跟随行/列移动。
    pub(crate) fn gather_rich_vm(
        &mut self,
        source: &CellMetadata<CellRef, u32>,
        region: (u32, u32, u32, u32),
        order: &[u32],
        horizontal: bool,
    ) {
        if source.is_empty() && self.rich_vm.is_empty() {
            return;
        }
        let (r1, c1, r2, c2) = region;
        if r1 > r2 || c1 > c2 {
            return;
        }
        let in_rect = |k: &CellRef| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2;
        if !source.keys().any(in_rect) && !self.rich_vm.keys().any(in_rect) {
            return;
        }
        let first = if horizontal { c1 } else { r1 };
        let last = if horizontal { c2 } else { r2 };
        let mut inverse: HashMap<u32, u32> = HashMap::with_capacity(order.len());
        for (i, &src) in order.iter().enumerate() {
            let dst = first + i as u32;
            if dst <= last {
                inverse.insert(src, dst);
            }
        }
        self.rich_vm.retain(|k, _| !in_rect(k));
        self.overwritten_vm.retain(|k, _| !in_rect(k));
        for (&k, &vm) in source.iter() {
            if !in_rect(&k) {
                continue;
            }
            let src_line = if horizontal { k.col } else { k.row };
            if let Some(&dst_line) = inverse.get(&src_line) {
                let dst = if horizontal {
                    CellRef::new(k.row, dst_line)
                } else {
                    CellRef::new(dst_line, k.col)
                };
                self.rich_vm.insert(dst, vm);
            }
        }
    }

    /// Row workers rebuild from shared pages. Keep the live sheet intact until all workers finish.
    pub(crate) fn prepare_row_remap(&mut self, at: u32, map: impl Fn(u32) -> Option<u32> + Copy) -> RemappedRows {
        let mut cells = self.cells.clone();
        let mut cleared = self.cleared.clone();
        cells.remap_axis(true, at, map, &mut cleared);
        let mut styles = self.styles.clone();
        styles.remap_axis(true, at, map);
        let rich_vm = Self::remapped_rich_vm_axis(&self.rich_vm, true, at, map);
        RemappedRows { cells, styles, cleared, rich_vm }
    }

    pub(crate) fn remap_cell_axis(&mut self, rows: bool, at: u32, map: impl Fn(u32) -> Option<u32> + Copy) {
        if rows {
            self.prepare_row_remap(at, map).apply(self);
            return;
        }
        self.cells.remap_axis(false, at, map, &mut self.cleared);
        let mut styles = self.styles.clone();
        styles.remap_axis(false, at, map);
        if let Some(rich_vm) = Self::remapped_rich_vm_axis(&self.rich_vm, false, at, map) {
            self.rich_vm = rich_vm;
        }
        self.finish_axis_remap(styles);
    }

    /// Fast axis remap for internal projections / `BaselineBook` materialization that
    /// never track save-time `cleared` or `style_edits` journals.
    #[allow(dead_code)]
    pub(crate) fn remap_cell_axis_no_journal(
        &mut self,
        rows: bool,
        at: u32,
        map: impl Fn(u32) -> Option<u32> + Copy,
    ) {
        self.cells.remap_axis_no_journal(rows, at, map);
        self.styles.remap_axis(rows, at, map);
        if let Some(rich_vm) = Self::remapped_rich_vm_axis(&self.rich_vm, rows, at, map) {
            self.rich_vm = rich_vm;
        }
        self.bump_formula_revision();
        self.edited = true;
    }

    fn finish_axis_remap(&mut self, styles: CellStyles) {
        self.finish_axis_remap_with_old_cells(styles, None);
    }

    fn finish_axis_remap_with_old_cells(&mut self, styles: CellStyles, old_cells: Option<Store>) {
        self.bump_formula_revision();
        self.styles.diff_into_journal(&styles, &mut self.style_edits);
        let old_styles = std::mem::replace(&mut self.styles, styles);
        // Removing an old cell on disk also removes its format. Reapply any
        // explicitly styled blank which now occupies that same position.
        self.styles.intersect_journal_into(&self.cleared, &mut self.style_edits);
        if !self.style_edits.is_empty() {
            self.styles_dirty = true;
            self.display_style_revision = next_sheet_identity();
        }
        self.edited = true;
        let offload_cells = old_cells
            .as_ref()
            .is_some_and(|c| c.len() >= crate::store::LARGE_STORE_DISPOSAL_CELLS);
        let offload_styles = old_styles.len() >= crate::store::LARGE_STORE_DISPOSAL_CELLS;
        if offload_cells || offload_styles {
            crate::store::offload_large_drop((
                offload_cells.then_some(old_cells).flatten(),
                offload_styles.then_some(old_styles),
            ));
        }
    }

    pub(crate) fn permute_cell_band(&mut self, rows: bool, lo: u32, hi: u32, map: impl Fn(u32) -> u32 + Copy) {
        if lo >= hi {
            return;
        }
        self.bump_formula_revision();
        self.cells.permute_band(rows, lo, hi, map, &mut self.cleared);
        if !self.rich_vm.is_empty()
            && self
                .rich_vm
                .keys()
                .any(|k| {
                    let p = if rows { k.row } else { k.col };
                    p >= lo && p < hi
                })
        {
            let mut next = HashMap::new();
            for (&k, &vm) in self.rich_vm.iter() {
                let nk = if rows {
                    if k.row >= lo && k.row < hi {
                        CellRef::new(map(k.row), k.col)
                    } else {
                        k
                    }
                } else if k.col >= lo && k.col < hi {
                    CellRef::new(k.row, map(k.col))
                } else {
                    k
                };
                next.insert(nk, vm);
            }
            self.rich_vm = next.into();
        }
        let old_styles = self.styles.clone();
        self.styles.permute_band(rows, lo, hi, map);
        old_styles.diff_into_journal(&self.styles, &mut self.style_edits);
        self.styles.intersect_journal_into(&self.cleared, &mut self.style_edits);
        if !self.style_edits.is_empty() {
            self.styles_dirty = true;
            self.display_style_revision = next_sheet_identity();
        }
        self.edited = true;
        if old_styles.len() >= crate::store::LARGE_STORE_DISPOSAL_CELLS {
            crate::store::offload_large_drop(old_styles);
        }
    }

    pub(crate) fn changed_cells(&self, other: &Sheet) -> impl Iterator<Item = CellRef> {
        self.cells.changed_keys(&other.cells)
    }

    pub fn cell_revision(&self) -> u64 { self.cells.revision() }

    #[inline]
    pub fn formula_revision(&self) -> u64 { self.formula_revision }

    #[inline]
    pub(crate) fn bump_formula_revision(&mut self) {
        self.formula_revision = next_sheet_identity();
    }

    pub fn cell_version(&self) -> &crate::store::CellVersion { &self.cells.version }

    pub fn same_cells_in(&self, prior: &Self, rects: &[(u32,u32,u32,u32)], formulas: bool) -> bool {
        self.cells.same_cells_in(&prior.cells, rects, formulas)
    }

    /// Compare explicit style IDs only. Row/column defaults and the style table
    /// are separate inputs. Skip shared pages and clip changed columns to the
    /// requested rows, including the two partial pages at the ends.
    pub fn same_explicit_styles_in(
        &self, before: &crate::store::CellStyles, (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> bool {
        use crate::store::{PAGE_ROWS, PageCols};
        use std::sync::Arc;
        if self.styles.version() == before.version() || r1 > r2 || c1 > c2 {
            return true;
        }
        let (first, last) = (r1 / PAGE_ROWS, r2 / PAGE_ROWS);
        let removed = before.iter_pages_in(first, last).filter(|(p, _)| self.styles.page(*p).is_none());
        self.styles.iter_pages_in(first, last).chain(removed).all(|(p, _)| {
            let (live, old) = (self.styles.page(p), before.page(p));
            if live.zip(old).is_some_and(|(a, b)| Arc::ptr_eq(a, b)) {
                return true;
            }
            let base = p * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            PageCols::all_union_cols_in(
                live.map(|page| &page.cols), old.map(|page| &page.cols), c1, c2,
                |col, a, b| {
                    if a.zip(b).is_some_and(|(a, b)| Arc::ptr_eq(a, b)) {
                        return true;
                    }
                    a.into_iter().flat_map(|s| s.iter_entries_in(p, col, lo, hi))
                        .eq(b.into_iter().flat_map(|s| s.iter_entries_in(p, col, lo, hi)))
                },
            )
        })
    }

    pub fn same_display_styles_in(&self, prior: &Self, rects: &[(u32,u32,u32,u32)],
        current_styles: &crate::style::StyleTable, prior_styles: &crate::style::StyleTable) -> bool {
        let equal = |a, b| current_styles.get(a).format == prior_styles.get(b).format;
        let same_axis = |a: &AxisStyles, b: &AxisStyles, overlaps: &dyn Fn(u32, u32) -> bool| -> bool {
            if a.ptr_eq(b) {
                return a
                    .spans()
                    .iter()
                    .all(|s| !overlaps(s.start, s.end) || equal(s.style_id, s.style_id));
            }
            let (sa_slice, sb_slice) = (a.spans(), b.spans());
            let (mut i, mut j) = (0usize, 0usize);
            let mut ca = sa_slice.first().copied();
            let mut cb = sb_slice.first().copied();
            while ca.is_some() || cb.is_some() {
                match (ca, cb) {
                    (Some(sa), None) => {
                        if overlaps(sa.start, sa.end) { return false; }
                        i += 1;
                        ca = sa_slice.get(i).copied();
                    }
                    (None, Some(sb)) => {
                        if overlaps(sb.start, sb.end) { return false; }
                        j += 1;
                        cb = sb_slice.get(j).copied();
                    }
                    (Some(sa), Some(sb)) => {
                        if sa.end < sb.start {
                            if overlaps(sa.start, sa.end) { return false; }
                            i += 1;
                            ca = sa_slice.get(i).copied();
                        } else if sb.end < sa.start {
                            if overlaps(sb.start, sb.end) { return false; }
                            j += 1;
                            cb = sb_slice.get(j).copied();
                        } else {
                            if sa.start < sb.start && overlaps(sa.start, sb.start - 1) {
                                return false;
                            }
                            if sb.start < sa.start && overlaps(sb.start, sa.start - 1) {
                                return false;
                            }
                            let ov_lo = sa.start.max(sb.start);
                            let ov_hi = sa.end.min(sb.end);
                            if overlaps(ov_lo, ov_hi) && !equal(sa.style_id, sb.style_id) {
                                return false;
                            }
                            if sa.end > ov_hi {
                                ca = Some(StyleSpan::new(ov_hi + 1, sa.end, sa.style_id));
                            } else {
                                i += 1;
                                ca = sa_slice.get(i).copied();
                            }
                            if sb.end > ov_hi {
                                cb = Some(StyleSpan::new(ov_hi + 1, sb.end, sb.style_id));
                            } else {
                                j += 1;
                                cb = sb_slice.get(j).copied();
                            }
                        }
                    }
                    (None, None) => break,
                }
            }
            true
        };
        let row_overlaps = |lo: u32, hi: u32| {
            rects.is_empty() || rects.iter().any(|&(r1, _, r2, _)| lo <= r2 && hi >= r1)
        };
        let col_overlaps = |lo: u32, hi: u32| {
            rects.is_empty() || rects.iter().any(|&(_, c1, _, c2)| lo <= c2 && hi >= c1)
        };
        same_axis(&self.row_styles, &prior.row_styles, &row_overlaps)
            && same_axis(&self.col_styles, &prior.col_styles, &col_overlaps)
            && self.styles.changed_keys(&prior.styles).chain(prior.styles.changed_keys(&self.styles)).all(|k| {
                (!rects.is_empty() && !rects.iter().any(|&(r1,c1,r2,c2)| r1 <= k.row && k.row <= r2 && c1 <= k.col && k.col <= c2))
                    || equal(self.style_of(k.row,k.col), prior.style_of(k.row,k.col))
            })
    }

    pub(crate) fn cell_data_needs_save(&self) -> bool {
        self.edited || !self.cleared.is_empty() || match &self.saved_cells {
            Some(saved) => saved != self.cell_version(),
            None => !self.spilled.is_empty(),
        }
    }

    pub(crate) fn has_pending_sheet_metadata(&self) -> bool {
        self.styles_dirty || self.row_styles_dirty || self.col_styles_dirty || !self.style_edits.is_empty()
            || self.pictures_dirty || self.merges_dirty || self.cf_dirty || self.dv_dirty
            || self.notes_dirty || self.threads_dirty || self.freeze_dirty || self.layout_dirty || self.scenarios_dirty
            || self.ignored_errors_dirty || self.outline_pr_dirty || self.filter_dirty || self.page_dirty
            || self.charts_dirty || self.tab_color_dirty || self.tables_dirty || self.protect_dirty
            || self.protected_ranges_dirty
            || self.rich_dirty || self.hyperlinks_dirty || self.sparklines_dirty || self.textboxes_dirty
            || self.foreign_anchors_dirty
            || self.hidden_dirty || self.view_dirty
    }

    /// Update only the cached evaluation value of an existing formula cell.
    /// Does not mark `edited`, change `formula_revision`, or mutate literal/spill/rich metadata.
    pub fn set_formula_cache(&mut self, r: u32, c: u32, value: Value) {
        if self
            .get_view(r, c)
            .is_some_and(|cell| cell.has_formula() && cell.value().as_ref() != &value)
        {
            if !self.loading && !self.rich_vm.is_empty() {
                self.rich_vm.remove(&CellRef::new(r, c));
            }
            self.cells.set_formula_cache(r, c, value);
        }
    }

    pub fn display_style_revision(&self) -> u64 { self.display_style_revision }

    pub fn coordinate_revision(&self) -> u64 { self.coordinate_revision }

    pub(crate) fn coordinates_shifted(&mut self) {
        self.coordinate_revision = next_sheet_identity();
        self.display_style_revision = self.coordinate_revision;
        self.overwritten_vm.clear();
        self.reconciliation = None;
    }

    pub(crate) fn stored_cells(&self) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        self.cells.stored_cells()
    }

    /// 工作表受保护且单元格样式标记为隐藏公式时返回 `true`。
    #[inline]
    pub fn is_formula_hidden(&self, styles: &crate::style::StyleTable, row: u32, col: u32) -> bool {
        self.protection.as_ref().is_some_and(|p| p.sheet)
            && styles.get(self.style_of(row, col)).hidden
    }

    /// Whether `rect` holds a formula that sheet protection currently hides.
    pub fn has_hidden_formula_in(
        &self,
        styles: &crate::style::StyleTable,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        self.protection.as_ref().is_some_and(|p| p.sheet)
            && self.iter_rect_views(rect).any(|(k, view)| {
                view.formula_ref().is_some() && self.is_formula_hidden(styles, k.row, k.col)
            })
    }

    /// Whether copying the formulas of `src` into `dst` would reveal one that is hidden: the
    /// destination of a protected sheet keeps its own hidden flags.
    pub fn copy_reveals_hidden_formula(
        &self,
        styles: &crate::style::StyleTable,
        src: (u32, u32, u32, u32),
        dst: (u32, u32, u32, u32),
    ) -> bool {
        self.has_hidden_formula_in(styles, src)
            && (dst.0..=dst.2)
                .any(|r| (dst.1..=dst.3).any(|c| !self.is_formula_hidden(styles, r, c)))
    }

    /// Keep cell data, formula declarations and number formats for background search and replace.
    pub fn search_snapshot(&self) -> Self {
        let mut snapshot = Self::new(&self.name);
        snapshot.cells = self.cells.clone();
        snapshot.rich_vm = self.rich_vm.clone();
        snapshot.native_images = self.native_images.clone();
        snapshot.spilled = self.spilled.clone();
        snapshot.declared_dynamic_formulas = self.declared_dynamic_formulas.clone();
        snapshot.spill_tail_overwritten = self.spill_tail_overwritten;
        snapshot.identity = self.identity;
        snapshot.coordinate_revision = self.coordinate_revision;
        snapshot.display_style_revision = self.display_style_revision;
        snapshot.formula_revision = self.formula_revision;
        snapshot.styles = self.styles.clone();
        snapshot.row_styles = self.row_styles.clone();
        snapshot.col_styles = self.col_styles.clone();
        snapshot.protection = self.protection.clone();
        snapshot
    }

    /// Inputs used by delayed clipboard rendering and by internal sparse paste.
    pub fn clipboard_snapshot(&self) -> Self {
        let mut snapshot = self.search_snapshot();
        snapshot.merges = self.merges.clone();
        snapshot.rich = self.rich.clone();
        snapshot.hyperlinks = self.hyperlinks.clone();
        snapshot.hidden_cols = self.hidden_cols.clone();
        snapshot.hidden_rows = self.hidden_rows.clone();
        snapshot.hidden_rows_user = self.hidden_rows_user.clone();
        snapshot.cols = self.cols.clone();
        snapshot.rows = self.rows.clone();
        snapshot.auto_row_heights = self.auto_row_heights.clone();
        snapshot
    }

    /// 该行当前是否处于「自动行高」状态（尚未被用户手动固定行高）：
    /// - 行高为工作表默认值，或虽高于默认值但标记为自动换行/自适应撑高。
    #[inline]
    pub fn is_row_auto_height(&self, r: u32) -> bool {
        self.rows.custom_size_at(r).is_none() || self.auto_row_heights.contains(&r)
    }

    /// 设置由自动换行/自适应计算出的行高，并同步维护 `auto_row_heights` 标记。
    pub fn set_auto_row_height(&mut self, r: u32, h: f32) {
        self.rows.set(r, h);
        if self.rows.custom_size_at(r).is_some() {
            self.auto_row_heights.insert(r);
        } else {
            self.auto_row_heights.remove(&r);
        }
    }

    /// 设置用户手动指定的固定行高，清除 `auto_row_heights` 标记。
    pub fn set_manual_row_height(&mut self, r: u32, h: f32) {
        self.rows.set(r, h);
        self.auto_row_heights.remove(&r);
    }

    /// Inputs used by selection statistics. Cell contents share their COW column
    /// storage with the live sheet, and unrelated workbook metadata stays there.
    pub fn selection_stats_snapshot(&self) -> Self {
        self.selection_stats_snapshot_with_filter(self.hidden_rows.is_empty())
    }

    pub fn selection_stats_snapshot_with_filter(&self, with_filter: bool) -> Self {
        let mut snapshot = Self::new(&self.name);
        snapshot.cells = self.cells.clone();
        snapshot.rows = self.rows.clone();
        snapshot.hidden_rows = self.hidden_rows.clone();
        snapshot.hidden_rows_user = self.hidden_rows_user.clone();
        if with_filter {
            snapshot.filter = self.filter.clone();
            snapshot.tables = self.tables.iter().filter(|t| t.filter.is_some()).cloned().collect();
        }
        snapshot
    }

    /// Lightweight CoW snapshot for background data validation and formula evaluation.
    /// Reuses `Arc`-backed storage/styles/merges/hidden sets in O(1) while skipping heavy
    /// non-validation objects (`pictures`, `textboxes`, `charts`, `threads`, `cf`, `notes`,
    /// `scenarios`, `sparklines`, etc.).
    pub fn validation_snapshot(&self, include_dv: bool) -> Self {
        let mut snapshot = Self::new(&self.name);
        snapshot.identity = self.identity;
        snapshot.cells = self.cells.clone();
        snapshot.shared_lookup = self.shared_lookup.clone();
        snapshot.styles = self.styles.clone();
        snapshot.row_styles = self.row_styles.clone();
        snapshot.col_styles = self.col_styles.clone();
        snapshot.spilled = self.spilled.clone();
        snapshot.spill_shapes = self.spill_shapes.clone();
        snapshot.declared_dynamic_formulas = self.declared_dynamic_formulas.clone();
        snapshot.merges = self.merges.clone();
        snapshot.hidden_rows = self.hidden_rows.clone();
        snapshot.hidden_rows_user = self.hidden_rows_user.clone();
        snapshot.hidden_cols = self.hidden_cols.clone();
        snapshot.cols = self.cols.clone();
        snapshot.coordinate_revision = self.coordinate_revision;
        snapshot.display_style_revision = self.display_style_revision;
        snapshot.formula_revision = self.formula_revision;
        snapshot.hidden = self.hidden;
        snapshot.very_hidden = self.very_hidden;
        snapshot.tables = self.tables.clone();
        snapshot.arrays = self.arrays.clone();
        snapshot.protection = self.protection.clone();
        snapshot.removed_spill_requires_recalc = self.removed_spill_requires_recalc;
        snapshot.spill_tail_overwritten = self.spill_tail_overwritten;
        if include_dv {
            snapshot.dv = self.dv.clone();
        }
        snapshot
    }

    /// Only copy the fields read by the row/column reorder planner. The
    /// worker journals its own changes separately from concurrent save receipts.
    pub fn reorder_snapshot(&self) -> Self {
        let mut snapshot = self.search_snapshot();
        snapshot.identity = self.identity;
        snapshot.link_projections = self.link_projections.clone();
        snapshot.merges = self.merges.clone();
        snapshot.arrays = self.arrays.clone();
        snapshot.spilled = self.spilled.clone();
        snapshot.spill_shapes = self.spill_shapes.clone();
        snapshot.notes = self.notes.clone();
        snapshot.threads = self.threads.clone();
        snapshot.hyperlinks = self.hyperlinks.clone();
        snapshot.rich = self.rich.clone();
        snapshot.hidden_rows = self.hidden_rows.clone();
        snapshot.hidden_rows_user = self.hidden_rows_user.clone();
        snapshot
    }

    pub fn matches_reorder_source(&self, source: &Self) -> bool {
        self.identity == source.identity && self.cell_version() == source.cell_version()
            && self.name == source.name && self.styles == source.styles
            && self.row_styles == source.row_styles && self.col_styles == source.col_styles
            && self.merges == source.merges && self.arrays == source.arrays && self.spilled == source.spilled
            && self.notes == source.notes && self.threads == source.threads && self.hyperlinks == source.hyperlinks && self.rich == source.rich
            && self.rich_vm == source.rich_vm
            && self.spill_shapes == source.spill_shapes
            && self.declared_dynamic_formulas == source.declared_dynamic_formulas
            && self.hidden_rows == source.hidden_rows && self.hidden_rows_user == source.hidden_rows_user
    }

    /// 单元格、行、列的样式自快照以来都没变过。
    pub fn same_style_sources(&self, before: &Self) -> bool {
        self.styles == before.styles
            && self.row_styles == before.row_styles
            && self.col_styles == before.col_styles
    }

    /// CSV writes cells, while a sort also depends on cached values and formats.
    /// Changed storage slabs can be shared with the worker even on very large sheets.
    pub fn csv_inputs_match(&self, before: &Self, keys: &[(u32, u32)]) -> bool {
        self.csv_inputs_match_region(before, keys, &[])
    }

    /// Retain exact ragged writes. Avoid expanding rectangles into individual cells.
    pub fn csv_inputs_match_rects(&self, before: &Self, rects: &[crate::transfer::Rect]) -> bool {
        self.csv_inputs_match_region(before, &[], rects)
    }

    fn csv_inputs_match_region(
        &self,
        before: &Self,
        keys: &[(u32, u32)],
        rects: &[crate::transfer::Rect],
    ) -> bool {
        use crate::transfer::{RegionCoverage, region_coverage};
        use std::collections::HashSet;
        let mut conflicts = Vec::new();
        if self.merges != before.merges {
            let old: HashSet<_> = before.merges.iter().copied().collect();
            let new: HashSet<_> = self.merges.iter().copied().collect();
            conflicts.extend(old.symmetric_difference(&new).copied());
        }
        if self.arrays != before.arrays {
            let old: HashSet<_> = before.arrays.iter().copied().collect();
            let new: HashSet<_> = self.arrays.iter().copied().collect();
            conflicts.extend(old.symmetric_difference(&new).map(|&(_, rect)| rect));
        }
        let mut point = |k: &CellRef| conflicts.push((k.row, k.col, k.row, k.col));
        if self.spilled != before.spilled {
            self.spilled.symmetric_difference(&before.spilled).for_each(&mut point);
        }
        if self.declared_dynamic_formulas != before.declared_dynamic_formulas {
            self.declared_dynamic_formulas.symmetric_difference(&before.declared_dynamic_formulas)
                .for_each(&mut point);
        }
        if !self.spill_shapes.ptr_eq(&before.spill_shapes) {
            for k in self.spill_shapes.keys().chain(before.spill_shapes.keys()) {
                if self.spill_shapes.get(k) != before.spill_shapes.get(k) {
                    point(k);
                }
            }
        }
        if !self.rich.ptr_eq(&before.rich) {
            for &(r, c) in self.rich.keys().chain(before.rich.keys()) {
                if self.rich.get(&(r, c)) != before.rich.get(&(r, c)) {
                    point(&CellRef::new(r, c));
                }
            }
        }
        if !self.rich_vm.ptr_eq(&before.rich_vm) {
            for k in self.rich_vm.keys().chain(before.rich_vm.keys()) {
                if self.rich_vm.get(k) != before.rich_vm.get(k) {
                    point(k);
                }
            }
        }
        if self.cell_version() != before.cell_version() {
            for k in self.changed_cells(before).chain(before.changed_cells(self)) {
                if !self.get_view(k.row, k.col).zip(before.get_view(k.row, k.col))
                    .is_some_and(|(a, b)| a.same_input(&b))
                {
                    point(&k);
                }
            }
        }
        region_coverage(&conflicts, keys, rects).iter().all(|&v| v == RegionCoverage::Disjoint)
    }

    /// The worker only retires owners. Keep every live owner outside the writes,
    /// even if another operation changed it while the file was being parsed.
    pub fn take_import_changes(&mut self, before: &Self, result: &mut Self) {
        self.take_row_changes(result);
        if before.arrays != result.arrays {
            crate::peer_meta::install_legacy_arrays_on_sheet(self, &result.arrays);
        }
        if before.declared_dynamic_formulas != result.declared_dynamic_formulas {
            for k in before.declared_dynamic_formulas.difference(&result.declared_dynamic_formulas) {
                self.declared_dynamic_formulas.remove_if_present(k);
            }
        }
        if before.spill_shapes != result.spill_shapes {
            for k in before.spill_shapes.keys() {
                if !result.spill_shapes.contains_key(k) {
                    self.spill_shapes.remove(k);
                }
            }
        }
        if before.formula_revision != result.formula_revision {
            self.bump_formula_revision();
        }
    }

    pub fn same_sort_region(&self, before: &Self, rect: (u32,u32,u32,u32)) -> bool {
        let (r1,c1,r2,c2) = rect;
        let inside = |k: CellRef| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col);
        let intersects = |&(a,b,c,d): &(u32,u32,u32,u32)| a <= r2 && c >= r1 && b <= c2 && d >= c1;
        let axis_matches = |live: &AxisStyles, old: &AxisStyles, first: u32, last: u32| {
            live.equal_in_range(old, first, last)
        };
        // Equal error placeholders can still belong to different in-cell pictures.
        // Check both sparse key sets for inserts/removals as well as replacements.
        (self.rich_vm.ptr_eq(&before.rich_vm) || self.rich_vm.keys().chain(before.rich_vm.keys())
            .all(|k| !inside(*k) || self.rich_vm.get(k) == before.rich_vm.get(k)))
            && self.same_cells_in(before, &[rect], true) && self.same_cells_in(before, &[rect], false)
            && self.merges.iter().filter(|r| intersects(r)).eq(before.merges.iter().filter(|r| intersects(r)))
            && self.arrays.iter().filter(|(_,r)| intersects(r)).eq(before.arrays.iter().filter(|(_,r)| intersects(r)))
            && !self.spilled.symmetric_difference(&before.spilled).any(|k| inside(*k))
            && !self.declared_dynamic_formulas.symmetric_difference(&before.declared_dynamic_formulas)
                .any(|k| inside(*k))
            && (self.rich == before.rich || self.rich.keys().chain(before.rich.keys())
                .all(|&(r,c)| !inside(CellRef::new(r,c)) || self.rich.get(&(r,c)) == before.rich.get(&(r,c))))
            && (self.notes == before.notes || self.notes.keys().chain(before.notes.keys())
                .all(|k| !inside(*k) || self.notes.get(k) == before.notes.get(k)))
            && (self.threads == before.threads || self.threads.keys().chain(before.threads.keys())
                .all(|k| !inside(*k) || self.threads.get(k) == before.threads.get(k)))
            && (self.hyperlinks == before.hyperlinks || self.hyperlinks.iter().chain(before.hyperlinks.iter())
                .all(|(&pos, link)| !intersects(&link.rect(pos)) || self.hyperlinks.get(&pos) == before.hyperlinks.get(&pos)))
            && axis_matches(&self.row_styles, &before.row_styles, r1, r2)
            && axis_matches(&self.col_styles, &before.col_styles, c1, c2)
            && !self.styles.changed_keys(&before.styles).chain(before.styles.changed_keys(&self.styles)).any(inside)
            && hidden_equal_in_range(&self.hidden_rows, &before.hidden_rows, r1, r2)
            && hidden_equal_in_range(&self.hidden_rows_user, &before.hidden_rows_user, r1, r2)
    }

    /// Carry concurrent edits outside a validated operation into its prepared COW pages.
    /// Live save journals already own those edits. Only the worker's writes need new entries.
    pub fn rebase_row_changes(&self, before: &Sheet, prepared: &mut Sheet, in_target: impl Fn(CellRef) -> bool) {
        if self.cell_version() != before.cell_version() {
            for k in self.changed_cells(before).filter(|k| !in_target(*k)) {
                // A fresh calculation can change a retired tail's cached value.
                // Rebase a concurrent user edit here, never the old owner's cache.
                if before.spilled.contains(&k) && self.spilled.contains(&k)
                    && !prepared.spilled.contains(&k)
                {
                    continue;
                }
                if let Some(cell) = self.get_view(k.row, k.col) {
                    prepared.cells.set(k.row, k.col, cell.to_cell());
                }
            }
            for k in before.changed_cells(self).filter(|k| !in_target(*k) && !self.contains(k.row, k.col)) {
                prepared.cells.remove(k.row,k.col);
            }
        }
        for k in self.spilled.symmetric_difference(&before.spilled).filter(|k| !in_target(**k)) {
            if self.spilled.contains(k) { prepared.spilled.insert(*k); }
            else { prepared.spilled.remove_if_present(k); }
        }
        if prepared.styles_dirty {
            for k in self.styles.changed_keys(&before.styles) {
                if let Some(&id) = self.styles.get(&k) { prepared.styles.insert(k,id); }
            }
            for k in before.styles.changed_keys(&self.styles).filter(|k| self.styles.get(k).is_none()) {
                prepared.styles.remove(&k);
            }
        }
        if prepared.notes_dirty && self.notes != before.notes {
            for (k, v) in &self.notes {
                if !in_target(*k) && before.notes.get(k) != Some(v) {
                    prepared.notes.insert(*k, v.clone());
                }
            }
            for k in before.notes.keys() {
                if !in_target(*k) && !self.notes.contains_key(k) {
                    prepared.notes.remove(k);
                }
            }
        }
        if prepared.rich_dirty && self.rich != before.rich {
            for (&pos, runs) in &self.rich {
                if before.rich.get(&pos) != Some(runs) { prepared.rich.insert(pos,runs.clone()); }
            }
            for pos in before.rich.keys() {
                if !self.rich.contains_key(pos) { prepared.rich.remove(pos); }
            }
        }
        if prepared.hyperlinks_dirty && self.hyperlinks != before.hyperlinks {
            for (&pos, link) in &self.hyperlinks {
                if before.hyperlinks.get(&pos) != Some(link) { prepared.hyperlinks.insert(pos, link.clone()); }
            }
            for pos in before.hyperlinks.keys() {
                if !self.hyperlinks.contains_key(pos) { prepared.hyperlinks.remove(pos); }
            }
        }
        if prepared.threads_dirty && self.threads != before.threads {
            for (k, v) in &self.threads {
                if !in_target(*k) && before.threads.get(k) != Some(v) {
                    prepared.threads.insert(*k, v.clone());
                }
            }
            for k in before.threads.keys() {
                if !in_target(*k) && !self.threads.contains_key(k) {
                    prepared.threads.remove(k);
                }
            }
        }
    }

    /// A sort moves authored declarations as well as cell pages. Keep concurrent
    /// declarations outside the validated rectangle, including metadata-only edits.
    pub fn rebase_reorder_changes(
        &self, before: &Self, prepared: &mut Self, (r1,c1,r2,c2): (u32,u32,u32,u32),
    ) {
        let inside = |k: CellRef| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col);
        self.rebase_row_changes(before, prepared, inside);
        if self.rich_vm != before.rich_vm {
            prepared.rich_vm.retain(|k, _| inside(*k));
            for (&k, &vm) in self.rich_vm.iter().filter(|(k, _)| !inside(**k)) {
                prepared.rich_vm.insert(k, vm);
            }
        }
        let old = &before.declared_dynamic_formulas;
        let live = &self.declared_dynamic_formulas;
        if old != live {
            for k in old.symmetric_difference(live).filter(|k| !inside(**k)) {
                prepared.set_dynamic_formula_declaration(k.row, k.col, live.contains(k));
            }
        }
        if self.hidden_rows_user != before.hidden_rows_user {
            let mut rebased = self.hidden_rows_user.clone();
            rebased.remove_range(r1, r2);
            for (lo, hi) in clipped_hidden_intervals(&prepared.hidden_rows_user, r1, r2) {
                rebased.insert_range(lo, hi);
            }
            prepared.hidden_rows_user = rebased;
        }
    }

    /// Install validated and rebased sort results. CSV and replacement use their
    /// own declaration policies and continue to install only the underlying pages.
    pub fn take_reorder_changes(&mut self, result: &mut Self) {
        self.take_row_changes(result);
        if self.rich_vm != result.rich_vm {
            std::mem::swap(&mut self.rich_vm, &mut result.rich_vm);
        }
        self.overwritten_vm.clear();
        let old = self.declared_dynamic_formulas.clone();
        let new = &result.declared_dynamic_formulas;
        if &old != new {
            for k in old.symmetric_difference(new) {
                self.set_dynamic_formula_declaration(k.row, k.col, new.contains(k));
            }
        }
        if result.layout_dirty && self.hidden_rows_user != result.hidden_rows_user {
            std::mem::swap(&mut self.hidden_rows_user, &mut result.hidden_rows_user);
            self.layout_dirty = true;
            self.bump_display_style_revision();
        }
    }

    /// Install cells written by a worker into a snapshot this sheet still matches. Everything
    /// [`Self::set`] and [`Self::set_style`] touch comes along.
    pub fn take_pasted_cells(&mut self, result: &mut Self) {
        let formulas_changed = self.formula_revision != result.formula_revision;
        self.take_reorder_changes(result);
        std::mem::swap(&mut self.overwritten_vm, &mut result.overwritten_vm);
        if self.spill_shapes != result.spill_shapes {
            std::mem::swap(&mut self.spill_shapes, &mut result.spill_shapes);
        }
        if formulas_changed {
            self.bump_formula_revision();
        }
    }

    /// Merge concurrent edits into staged replacement pages. Changed target values
    /// survive and are excluded from the undo/broadcast transaction. A whole-row
    /// format change or a large intervening edit is cheaper to restage off-thread.
    pub fn rebase_replacement(&self, before: &Sheet, result: &mut Sheet,
        targets: &[(u32, u32)], value_mode: bool, live_styles: &crate::style::StyleTable,
        old_styles: &crate::style::StyleTable) -> Option<Vec<(u32,u32)>> {
        let hit = |k: CellRef| targets.binary_search(&(k.row, k.col)).is_ok();
        let mut conflicts = Vec::new();
        if !self.rich_vm.ptr_eq(&before.rich_vm) {
            // A drag can swap two identical error values but change the
            // underlying images. Skip just those matches and preserve live data.
            for &(r, c) in targets {
                let key = CellRef::new(r, c);
                if self.rich_vm.get(&key) != before.rich_vm.get(&key) {
                    conflicts.push((r, c));
                    result.set(r, c, self.get(r, c).map(Cow::into_owned).unwrap_or_default());
                }
            }
        }
        if value_mode && self.display_style_revision != before.display_style_revision {
            if self.row_styles != before.row_styles || self.col_styles != before.col_styles { return None; }
            for k in self.styles.changed_keys(&before.styles).chain(before.styles.changed_keys(&self.styles)) {
                if hit(k) && live_styles.get(self.style_of(k.row,k.col)).format != old_styles.get(before.style_of(k.row,k.col)).format {
                    conflicts.push((k.row,k.col));
                    result.set(k.row,k.col,self.get(k.row,k.col).map(Cow::into_owned).unwrap_or_default());
                }
            }
        }
        if self.cell_version() != before.cell_version() {
            let changes = self.changed_cells(before).chain(before.changed_cells(self)
                .filter(|k| !self.contains(k.row, k.col)));
            for (n, k) in changes.enumerate() {
                if n >= 4096 { return None; }
                if hit(k) {
                    // A changed formula cache is still the same formula-mode hit. Restage
                    // to capture its new cached value in both sides of the undo record.
                    if !value_mode && self.formula_of(k.row, k.col) == before.formula_of(k.row, k.col) {
                        return None;
                    }
                    conflicts.push((k.row,k.col));
                }
                result.set(k.row, k.col, self.get(k.row, k.col).map(Cow::into_owned).unwrap_or_default());
            }
        }
        conflicts.sort_unstable();
        conflicts.dedup();
        result.spilled = self.spilled.iter().copied().filter(|k|
            !hit(*k) || conflicts.binary_search(&(k.row,k.col)).is_ok()).collect();
        // Recompute from live spill ownership after conflict filtering so a staged write
        // to a conflicted spilled cell does not leave a stale blocker flag set.
        result.spill_tail_overwritten =
            self.spill_tail_overwritten || result.spilled.len() < self.spilled.len();
        Some(conflicts)
    }

    /// Install a validated reorder and merge just the worker's new edits into
    /// the live save journals, which may have been acknowledged in the meantime.
    pub fn take_row_changes(&mut self, result: &mut Self) {
        // A snapshot starts with this sheet's revision and gets a new one with its first formula
        // edit. Whatever was derived from the old formulas, like the cells read from linked
        // workbooks, has to be worked out again.
        if self.formula_revision != result.formula_revision {
            self.bump_formula_revision();
        }
        self.spill_tail_overwritten |= result.spill_tail_overwritten;
        std::mem::swap(&mut self.cells, &mut result.cells);
        self.overwritten_vm.clear();
        if !self.rich_vm.is_empty() {
            // `result` now holds the old pages: a rewritten cell no longer shows its picture.
            let changed: Vec<CellRef> = self
                .rich_vm
                .keys()
                .copied()
                .filter(|k| self.get(k.row, k.col) != result.get(k.row, k.col))
                .collect();
            for key in changed {
                self.rich_vm.remove(&key);
            }
        }
        self.removed_spill_requires_recalc
            .merge(result.removed_spill_requires_recalc);
        std::mem::swap(&mut self.spilled, &mut result.spilled);
        if !self.cleared.is_empty() {
            if !self.cleared.rects().is_empty() || self.cells.len() < self.cleared.len() {
                // O(occupied cell pages) removal instead of scanning a whole-sheet compact rect.
                for (pi, page) in self.cells.iter_pages() {
                    for (col, slab) in page.cols.iter_entries() {
                        let mask = slab.row_mask();
                        if mask != [0; 4] {
                            self.cleared.clear_page_mask(pi, col, mask);
                        }
                    }
                }
            } else {
                self.cleared.retain(|key| !self.cells.contains(key.row, key.col));
            }
        }
        if self.cleared.is_empty() {
            self.cleared = std::mem::take(&mut result.cleared);
        } else {
            self.cleared.union_from(&result.cleared);
            result.cleared.clear();
        }
        if result.styles_dirty {
            std::mem::swap(&mut self.styles, &mut result.styles);
            self.styles_dirty = true;
            self.display_style_revision = next_sheet_identity();
            if self.style_edits.is_empty() {
                self.style_edits = std::mem::take(&mut result.style_edits);
            } else {
                self.style_edits.union_from(&result.style_edits);
                result.style_edits.clear();
            }
        }
        if result.notes_dirty {
            std::mem::swap(&mut self.notes, &mut result.notes);
            self.notes_dirty = true;
        }
        if result.rich_dirty {
            std::mem::swap(&mut self.rich, &mut result.rich);
            self.rich_dirty = true;
            self.bump_display_style_revision();
        }
        if result.hyperlinks_dirty {
            std::mem::swap(&mut self.hyperlinks, &mut result.hyperlinks);
            self.hyperlinks_dirty = true;
            self.bump_display_style_revision();
        }
        if result.threads_dirty {
            std::mem::swap(&mut self.threads, &mut result.threads);
            self.threads_dirty = true;
        }
        self.edited = true;
    }

    pub(crate) fn cf_pages(&self, rect: (u32, u32, u32, u32)) -> Vec<crate::cf::PageSlice> {
        self.cells.cf_pages(rect)
    }

    pub(crate) fn column_pages(&self, col: u32) -> Vec<(u32, std::sync::Arc<ColSlab>)> {
        self.cells.column_pages(col)
    }

    /// Install only the fields written by formula evaluation. UI metadata and
    /// save receipts belong to the live sheet even if calculation was in flight.
    pub fn take_calculation(&mut self, result: &mut Sheet) {
        if self.cell_version() != result.cell_version() {
            // Evaluation can remove old spill cells. Their deletion journal
            // belongs to the new cell version. For an unchanged version, the
            // live journal may already have been acknowledged by a save.
            std::mem::swap(&mut self.cells, &mut result.cells);
            std::mem::swap(&mut self.cleared, &mut result.cleared);
        }
        std::mem::swap(&mut self.spilled, &mut result.spilled);
        std::mem::swap(&mut self.spill_shapes, &mut result.spill_shapes);
        self.removed_spill_requires_recalc = result.removed_spill_requires_recalc;
        self.spill_tail_overwritten = result.spill_tail_overwritten;
        self.displayed_precision_rev = result.displayed_precision_rev;
    }

    pub fn iter(&self) -> impl Iterator<Item = (CellRef, Cow<'_, Cell>)> {
        self.cells.iter()
    }

    /// Occupied cells in a rectangle, ordered by row and then column.
    pub fn iter_rect(&self, rect: (u32, u32, u32, u32)) -> impl Iterator<Item = (CellRef, Cow<'_, Cell>)> {
        self.cells.iter_rect(rect)
    }

    pub fn iter_views(&self) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        self.cells.iter_views()
    }

    pub fn iter_rect_views(&self, rect: (u32, u32, u32, u32)) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        self.cells.iter_rect_views(rect)
    }

    pub fn values(&self) -> impl Iterator<Item = Cow<'_, Cell>> {
        self.cells.iter_values()
    }

    /// 抢救副本没有基准：把「已加载但没改过」的内容全部标脏，
    /// 让布局/保护/页面设置/批注/图表等补丁把它们重新写出来。
    pub fn mark_all_dirty(&mut self) {
        self.styles_dirty = true;
        self.col_styles_dirty = true;
        self.row_styles_dirty = true;
        self.merges_dirty = true;
        self.cf_dirty = true;
        self.dv_dirty = true;
        self.notes_dirty = true;
        self.threads_dirty = true;
        self.freeze_dirty = true;
        self.layout_dirty = true;
        self.scenarios_dirty = true;
        self.ignored_errors_dirty = true;
        self.outline_pr_dirty = true;
        self.filter_dirty = true;
        self.page_dirty = true;
        self.charts_dirty = true;
        self.tab_color_dirty = true;
        self.tables_dirty = true;
        self.protect_dirty = true;
        self.protected_ranges_dirty = true;
        self.hidden_dirty = true;
        self.view_dirty = true;
    }

    /// 单元格生效样式索引的唯一读接口（优先级：显式单元格样式 > 行样式 > 列样式 > 默认 0）。
    /// 与仅读显式单元格样式的 [`Self::explicit_style_of`] 成对使用。
    #[inline]
    pub fn style_of(&self, r: u32, c: u32) -> u16 {
        if let Some(&id) = self.styles.get(&CellRef::new(r, c)) {
            return id;
        }
        if !self.row_styles.is_empty()
            && let Some(&id) = self.row_styles.get(&r)
        {
            return id;
        }
        if !self.col_styles.is_empty()
            && let Some(&id) = self.col_styles.get(&c)
        {
            return id;
        }
        0
    }

    /// 显式写在单元格上的样式索引（不回退到整行/整列）
    pub fn explicit_style_of(&self, r: u32, c: u32) -> Option<u16> {
        self.styles.get(&CellRef::new(r, c)).copied()
    }

    /// An existing OOXML value cell with no s uses cellXfs[0]. An absent cell
    /// at the same address would inherit the row or column style on entry.
    pub(crate) fn apply_loaded_xf_zero(&mut self, xf_zero: u16, all_values: bool) {
        // 非常规首项也适用于没有轴样式的实际值格。不能填充根本不存在的空位置。
        if all_values {
            for (key, _) in self.cells.iter_views() {
                if self.styles.get(&key).is_none() {
                    self.styles.insert(key, xf_zero);
                }
            }
            return;
        }
        if self.row_styles.is_empty() && self.col_styles.is_empty() {
            return;
        }
        if self.row_styles.is_empty() && self.col_styles.len() <= 32 {
            let cols: Vec<u32> = self.col_styles.keys().copied().collect();
            for col in cols {
                for (key, _) in self.cells.iter_rect_views((0, col, u32::MAX, col)) {
                    if self.styles.get(&key).is_none() {
                        self.styles.insert(key, xf_zero);
                    }
                }
            }
            return;
        }
        if self.col_styles.is_empty() && self.row_styles.len() <= 256 {
            let rows: Vec<u32> = self.row_styles.keys().copied().collect();
            for row in rows {
                for (key, _) in self.cells.iter_rect_views((row, 0, row, u32::MAX)) {
                    if self.styles.get(&key).is_none() {
                        self.styles.insert(key, xf_zero);
                    }
                }
            }
            return;
        }
        for (key, _) in self.cells.iter_views() {
            if (self.row_styles.contains_key(&key.row) || self.col_styles.contains_key(&key.col))
                && self.styles.get(&key).is_none()
            {
                self.styles.insert(key, xf_zero);
            }
        }
    }

    /// A detached copy with one authored cell replaced, for staging a guarded replacement.
    pub fn with_replaced_cell(&self, r: u32, c: u32, cell: Cell, style: u16) -> Self {
        let mut staged = self.clone();
        staged.set(r, c, cell);
        staged.set_style(r, c, style);
        staged
    }

    /// 用户改样式（标记脏，保存时回写）
    pub fn set_style(&mut self, r: u32, c: u32, id: u16) {
        let explicit = (id != 0 || self.row_styles.contains_key(&r) || self.col_styles.contains_key(&c)).then_some(id);
        self.set_explicit_style(r, c, explicit);
    }

    /// None restores row/column inheritance. An explicit zero overrides those defaults.
    pub(crate) fn set_explicit_style(&mut self, r: u32, c: u32, explicit: Option<u16>) {
        if self.explicit_style_of(r, c) == explicit { return; }
        self.display_style_revision = next_sheet_identity();
        if !self.loading {
            self.edited = true;
            self.styles_dirty = true;
        }
        let key = CellRef::new(r, c);
        if let Some(id) = explicit {
            self.styles.insert(key, id);
        } else {
            self.styles.remove(&key);
        }
        self.style_edits.insert(key);
    }

    /// 从文件载入样式（不算用户修改）
    pub fn set_style_loaded(&mut self, r: u32, c: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        let key = CellRef::new(r, c);
        if id == 0 {
            if self.row_styles.contains_key(&r) || self.col_styles.contains_key(&c) {
                self.styles.insert(key, 0);
            } else {
                self.styles.remove(&key);
            }
        } else {
            self.styles.insert(key, id);
        }
    }

    /// 用户设置整列样式（区间压缩）
    pub fn set_col_style(&mut self, c: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        if !self.loading {
            self.edited = true;
            self.styles_dirty = true;
            self.col_styles_dirty = true;
        }
        self.col_styles.set(c, id);
    }

    /// 从文件载入整列样式（不算用户修改）
    pub fn set_col_style_loaded(&mut self, c: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        self.col_styles.set(c, id);
    }

    /// 用户设置整行样式（区间压缩）
    pub fn set_row_style(&mut self, r: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        if !self.loading {
            self.edited = true;
            self.styles_dirty = true;
            self.row_styles_dirty = true;
        }
        self.row_styles.set(r, id);
    }

    /// 从文件载入整行样式（不算用户修改）
    pub fn set_row_style_loaded(&mut self, r: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        self.row_styles.set(r, id);
    }

    /// 合并一个矩形区域（与区域内已有合并冲突的先拆掉）
    pub fn merge_range(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) {
        if self.merges.merge_range(r1, c1, r2, c2) {
            self.merges_dirty = true;
        }
    }

    /// 批量合并多个矩形区域（一次去冲突与排序，避免多次 O(M log M) 重排）
    pub fn merge_ranges(&mut self, rects: impl IntoIterator<Item = (u32, u32, u32, u32)>) {
        if self.merges.merge_ranges(rects) {
            self.merges_dirty = true;
        }
    }

    /// 拆掉与给定区域相交的所有合并
    pub fn unmerge_range(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) {
        if self.merges.unmerge_range(r1, c1, r2, c2) {
            self.merges_dirty = true;
        }
    }

    /// 批量拆掉与任一给定区域相交的所有合并
    pub fn unmerge_rects(&mut self, rects: &[(u32, u32, u32, u32)]) {
        if self.merges.unmerge_rects(rects) {
            self.merges_dirty = true;
        }
    }

    /// Atomically move or copy fully-contained source merges by `(dr, dc)` while clearing
    /// overwritten destination merges. Callers must pre-verify no partial merge slicing.
    pub fn transfer_drag_merges(
        &mut self,
        src_merges: &[(u32, u32, u32, u32)],
        dst_merges: &[(u32, u32, u32, u32)],
        dr: i64,
        dc: i64,
        move_src: bool,
    ) {
        if src_merges.is_empty() && dst_merges.is_empty() {
            return;
        }
        let mut to_remove: Vec<(u32, u32, u32, u32)> =
            Vec::with_capacity(dst_merges.len() + if move_src { src_merges.len() } else { 0 });
        to_remove.extend_from_slice(dst_merges);
        if move_src {
            to_remove.extend_from_slice(src_merges);
        }
        if !to_remove.is_empty() {
            self.unmerge_rects(&to_remove);
        }
        if !src_merges.is_empty() {
            let shifted = src_merges.iter().map(|&(mr1, mc1, mr2, mc2)| {
                (
                    (i64::from(mr1) + dr) as u32,
                    (i64::from(mc1) + dc) as u32,
                    (i64::from(mr2) + dr) as u32,
                    (i64::from(mc2) + dc) as u32,
                )
            });
            self.merge_ranges(shifted);
        }
    }

    pub const MAX_PAINTER_TILED_MERGES: usize = 100_000;
    pub const MAX_PAINTER_MERGE_CHECKS: usize = 200_000;

    /// Check the same candidate rectangles as the writer, without collecting them.
    /// If there are overlapping merges, only count actual additions.
    pub fn painter_merges_fit(
        &self,
        merges: &[(u32, u32, u32, u32)],
        (r1, c1, r2, c2): (u32, u32, u32, u32),
        sh: u32,
        sw: u32,
    ) -> bool {
        if merges.is_empty() {
            return true;
        }
        if sh == 0 || sw == 0 || r2 < r1 || c2 < c1 {
            return false;
        }
        let nr = ((r2 - r1) / sh + 1) as usize;
        let nc = ((c2 - c1) / sw + 1) as usize;
        let checks = nr.saturating_mul(nc).saturating_mul(merges.len());
        if checks > Self::MAX_PAINTER_MERGE_CHECKS {
            return false;
        }
        if checks <= Self::MAX_PAINTER_TILED_MERGES {
            return true;
        }
        let mut n = 0;
        for r in (r1..=r2).step_by(sh as usize) {
            for c in (c1..=c2).step_by(sw as usize) {
                for &(dr1, dc1, dr2, dc2) in merges {
                    if dr2 <= r2 - r
                        && dc2 <= c2 - c
                        && !self
                            .merges
                            .any_overlapping_rect(r + dr1, c + dc1, r + dr2, c + dc2)
                    {
                        n += 1;
                        if n > Self::MAX_PAINTER_TILED_MERGES {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Tile relative format-painter merge rects inside `target` without overlapping existing merges.
    pub fn apply_painter_merges(
        &mut self,
        merges: &[(u32, u32, u32, u32)],
        target: (u32, u32, u32, u32),
        sh: u32,
        sw: u32,
    ) {
        if merges.is_empty() || sh == 0 || sw == 0 {
            return;
        }
        let (tr1, tc1, tr2, tc2) = target;
        let mut to_add: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut checks = 0usize;
        let mut tr_off = 0u32;
        'merges_outer: while tr1.saturating_add(tr_off) <= tr2 {
            let mut tc_off = 0u32;
            while tc1.saturating_add(tc_off) <= tc2 {
                for &(dr1, dc1, dr2, dc2) in merges {
                    checks += 1;
                    if checks > Self::MAX_PAINTER_MERGE_CHECKS {
                        break 'merges_outer;
                    }
                    let nr1 = tr1 + tr_off + dr1;
                    let nc1 = tc1 + tc_off + dc1;
                    let nr2 = tr1 + tr_off + dr2;
                    let nc2 = tc1 + tc_off + dc2;
                    if nr2 <= tr2
                        && nc2 <= tc2
                        && !self.merges.any_overlapping_rect(nr1, nc1, nr2, nc2)
                    {
                        to_add.push((nr1, nc1, nr2, nc2));
                        if to_add.len() >= Self::MAX_PAINTER_TILED_MERGES {
                            break 'merges_outer;
                        }
                    }
                }
                let Some(next_c) = tc_off.checked_add(sw) else {
                    break;
                };
                tc_off = next_c;
            }
            let Some(next_r) = tr_off.checked_add(sh) else {
                break;
            };
            tr_off = next_r;
        }
        if !to_add.is_empty() {
            self.merge_ranges(to_add);
        }
    }

    /// 命中合并区域时返回该区域（含锚点）；基于惰性区间索引，查询复杂度 O(log M)
    pub fn merge_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
        self.merges.at(r, c)
    }

    #[inline]
    pub fn merges_revision(&self) -> u64 {
        self.merges.revision()
    }

    #[inline]
    pub fn max_merge_row(&self) -> Option<u32> {
        self.merges.max_row()
    }

    #[inline]
    pub fn max_merge_col(&self) -> Option<u32> {
        self.merges.max_col()
    }

    /// Spatial range overlap check against merged regions (`O(pages_hit * log M_page + |tall|)`).
    #[inline]
    pub fn any_merge_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        self.merges.any_overlapping_rect(r1, c1, r2, c2)
    }

    /// Return all merged regions overlapping `(r1, c1, r2, c2)` in merge-list order.
    pub fn merges_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<(u32, u32, u32, u32)> {
        self.merges.overlapping_rect(r1, c1, r2, c2)
    }

    /// Sparse blank-rectangle finder in `(r1, c1, r2, c2)` returning `(coalesced_rects, blank_cell_count)`.
    ///
    /// Semantics match Go To Blanks:
    /// - Formula cells (even evaluating to `""` or empty cache) and non-empty value cells are NOT blank.
    /// - Formatted empty cells (no value, no formula) ARE blank.
    /// - Merge interior cells `(r, c) != (mr1, mc1)` are NOT blank; merge anchors `(mr1, mc1)` are
    ///   blank iff the anchor cell has no value and no formula.
    /// - Returned rects are pairwise disjoint, sorted in reading order `(r1, c1, r2, c2)`, and
    ///   horizontally+vertically coalesced; empty/inverted input returns `(Vec::new(), 0)`.
    pub fn blank_rects_in_rect(
        &self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
    ) -> (Vec<(u32, u32, u32, u32)>, usize) {
        self.cells.blank_rects_in_rect(r1, c1, r2, c2, &self.merges)
    }

    /// 批量写入矩形区域样式：整页全覆盖时自动压缩为 `Uniform(id)` 共享页；
    /// `id == 0` 走页级 `remove_rect_recording`，仅对命中整行/整列样式的行列写回显式 `0`，
    /// 避免全选清除样式时遍历 1.7×10¹⁰ 个空坐标。
    pub fn set_style_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32, id: u16) {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        if id == 0 {
            self.clear_styles_in_row_runs(c1, c2, &[(r1,r2)]);
            return;
        }
        self.set_explicit_style_rect(r1, c1, r2, c2, id);
    }

    // A normalized explicit source run includes General (0), even when
    // no current row or column default would otherwise require an override.
    pub(crate) fn set_explicit_style_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32, id: u16) {
        self.display_style_revision = next_sheet_identity();
        if !self.loading { self.edited = true; self.styles_dirty = true; }
        self.styles.insert_rect(r1, c1, r2, c2, id);
        self.style_edits.insert_rect(r1, c1, r2, c2);
    }

    /// Remove explicit cell styles in `[r1..=r2, c1..=c2]` without inserting explicit `0`
    /// overrides for `row_styles`/`col_styles`, recording removed coordinates into `style_edits`.
    pub fn clear_explicit_styles_in_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        let removed = self.styles.remove_rect_recording(r1, c1, r2, c2, &mut self.style_edits);
        if removed > 0 {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
            }
        }
        removed
    }

    /// If `col_styles` consists of a single uniform non-zero style covering the entire sheet width
    /// (`0..=MAX_COLS-1`), returns that style id.
    pub fn full_uniform_col_style(&self) -> Option<u16> {
        let spans = self.col_styles.spans();
        (spans.len() == 1
            && spans[0].start == 0
            && spans[0].end >= crate::sync::MAX_COLS - 1)
            .then(|| spans[0].style_id)
    }

    /// Span-compressed whole-column range style setter (`id == 0` clears the range).
    pub fn set_col_style_range(&mut self, c1: u32, c2: u32, id: u16) -> bool {
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        let changed = self.col_styles.set_range(c1, c2, id);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.col_styles_dirty = true;
            }
        }
        changed
    }

    /// Span-compressed whole-row range style setter (`id == 0` clears the range).
    pub fn set_row_style_range(&mut self, r1: u32, r2: u32, id: u16) -> bool {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let changed = self.row_styles.set_range(r1, r2, id);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.row_styles_dirty = true;
            }
        }
        changed
    }

    /// Clear all styles across full-width row runs `[(r1, r2), ...]` (covering columns `0..=MAX_COLS-1`)
    /// without expanding `col_styles` across millions of cells into explicit `0` entries.
    /// When `col_styles` is active, pushes preserved rows into `row_styles` (for uniform full-width
    /// `col_styles`) or sparse explicit cells (when preserved rows are small) and clears `col_styles`.
    pub fn clear_full_width_row_styles(&mut self, runs: &[(u32, u32)]) {
        if runs.is_empty() {
            return;
        }
        let max_r = crate::sync::MAX_ROWS - 1;
        let max_c = crate::sync::MAX_COLS - 1;
        let mut cleared: Vec<(u32, u32)> = runs
            .iter()
            .map(|&(a, b)| (a.min(b).min(max_r), a.max(b).min(max_r)))
            .collect();
        cleared.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(cleared.len());
        for (lo, hi) in cleared {
            if let Some(last) = merged.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        // Whole sheet cleared!
        if merged.len() == 1 && merged[0] == (0, max_r) {
            let mut touched = false;
            if !self.col_styles.is_empty() {
                self.col_styles.clear();
                self.col_styles_dirty = true;
                touched = true;
            }
            if !self.row_styles.is_empty() {
                self.row_styles.clear();
                self.row_styles_dirty = true;
                touched = true;
            }
            if self.styles.remove_rect_recording(0, 0, max_r, max_c, &mut self.style_edits) > 0 {
                touched = true;
            }
            if touched {
                self.display_style_revision = next_sheet_identity();
                if !self.loading {
                    self.edited = true;
                    self.styles_dirty = true;
                }
            }
            return;
        }

        // Compute preserved row intervals = [0..=max_r] \ merged.
        let mut preserved: Vec<(u32, u32)> = Vec::new();
        let mut cur = 0u32;
        for &(lo, hi) in &merged {
            if cur < lo {
                preserved.push((cur, lo - 1));
            }
            cur = hi.saturating_add(1);
        }
        if cur <= max_r && merged.last().is_some_and(|&(_, hi)| hi < max_r) {
            preserved.push((cur, max_r));
        }

        if !self.col_styles.is_empty() {
            let col_spans: Vec<StyleSpan> = self.col_styles.spans().to_vec();
            let full_uniform_col_sid = (col_spans.len() == 1
                && col_spans[0].start == 0
                && col_spans[0].end >= max_c)
                .then_some(col_spans[0].style_id);
            let preserved_rows_count: u64 = preserved
                .iter()
                .map(|&(a, b)| u64::from(b) - u64::from(a) + 1)
                .sum();
            if let Some(col_sid) = full_uniform_col_sid {
                // O(spans) push-down: transfer uniform full-width col_styles to uncovered preserved rows in row_styles.
                let mut row_gaps: Vec<(u32, u32)> = Vec::new();
                for &(pr1, pr2) in &preserved {
                    let mut c = pr1;
                    for sp in self.row_styles.spans_in_range(pr1, pr2) {
                        if sp.start > c {
                            row_gaps.push((c, sp.start - 1));
                        }
                        if sp.end >= pr2 {
                            c = pr2.saturating_add(1);
                            break;
                        }
                        c = sp.end + 1;
                    }
                    if c <= pr2 && (row_gaps.last().is_none_or(|&(_, e)| e < pr2)) {
                        // Guard against saturating_add overflow at MAX_ROWS-1
                        let already_done = self
                            .row_styles
                            .spans_in_range(pr1, pr2)
                            .last()
                            .is_some_and(|sp| sp.end >= pr2);
                        if !already_done {
                            row_gaps.push((c, pr2));
                        }
                    }
                }
                for (g1, g2) in row_gaps {
                    self.row_styles.set_range(g1, g2, col_sid);
                    self.row_styles_dirty = true;
                }
                self.col_styles.clear();
                self.col_styles_dirty = true;
            } else if preserved_rows_count <= 4_096 {
                // Small preserved row set (e.g. `2:1048576` leaves row 0): push partial col_styles
                // onto uncovered preserved rows as sparse explicit cells and clear col_styles.
                let mut uncovered_preserved: Vec<(u32, u32)> = Vec::new();
                for &(pr1, pr2) in &preserved {
                    let mut c = pr1;
                    let mut covered_end = false;
                    for sp in self.row_styles.spans_in_range(pr1, pr2) {
                        if sp.start > c {
                            uncovered_preserved.push((c, sp.start - 1));
                        }
                        if sp.end >= pr2 {
                            covered_end = true;
                            break;
                        }
                        c = sp.end + 1;
                    }
                    if !covered_end && c <= pr2 {
                        uncovered_preserved.push((c, pr2));
                    }
                }
                for &(ur1, ur2) in &uncovered_preserved {
                    for cs in &col_spans {
                        self.styles.fill_absent_rect(
                            ur1,
                            cs.start,
                            ur2,
                            cs.end,
                            cs.style_id,
                            &mut self.style_edits,
                        );
                    }
                }
                self.col_styles.clear();
                self.col_styles_dirty = true;
            }
        }

        for &(lo, hi) in &merged {
            if self.row_styles.clear_range(lo, hi) {
                self.row_styles_dirty = true;
            }
        }
        self.clear_styles_in_row_runs(0, max_c, &merged);
    }

    /// Clear explicit formats in sorted, disjoint inclusive row runs. When a row or
    /// column supplies an inherited format, retain an explicit default in those cells.
    pub fn clear_styles_in_row_runs(&mut self, c1: u32, c2: u32, runs: &[(u32,u32)]) {
        if runs.is_empty() { return; }
        self.display_style_revision = next_sheet_identity();
        if !self.loading { self.edited = true; self.styles_dirty = true; }
        let cols: Vec<(u32, u32)> = self
            .col_styles
            .spans_in_range(c1, c2)
            .map(|s| (s.start, s.end))
            .collect();
        for &(first, last) in runs {
            self.styles.remove_rect_recording(first, c1, last, c2, &mut self.style_edits);
            if !cols.is_empty() {
                self.styles.insert_rect_col_spans(first, last, &cols, 0);
                for &(col_lo, col_hi) in &cols {
                    self.style_edits.insert_rect(first, col_lo, last, col_hi);
                }
            }
        }
        if !self.row_styles.is_empty() {
            let mut si = 0usize;
            let mut ri = 0usize;
            let row_spans = self.row_styles.spans();
            while si < row_spans.len() && ri < runs.len() {
                let sp = row_spans[si];
                let (r_lo, r_hi) = runs[ri];
                if sp.end < r_lo {
                    si += 1;
                } else if r_hi < sp.start {
                    ri += 1;
                } else {
                    let lo = sp.start.max(r_lo);
                    let hi = sp.end.min(r_hi);
                    self.styles.insert_rect(lo, c1, hi, c2, 0);
                    self.style_edits.insert_rect(lo, c1, hi, c2);
                    if sp.end <= r_hi {
                        si += 1;
                    } else {
                        ri += 1;
                    }
                }
            }
        }
    }

    /// Slab-level style remap across every cell in `(r1..=r2, c1..=c2)` combining explicit styles,
    /// `row_styles`, `col_styles`, and default `0`. Returns `true` if any cell style changed.
    pub fn remap_style_rect(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        map_id: impl FnMut(u16) -> u16,
    ) -> bool {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        let changed = self.styles.remap_rect_with_defaults(
            (r1, c1, r2, c2),
            &self.row_styles,
            &self.col_styles,
            map_id,
            &mut self.style_edits,
        );
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
            }
        }
        changed
    }

    /// Slab-level remap of existing explicit styles in `(r1..=r2, c1..=c2)`.
    /// Retains explicit `0` overrides wherever `row_styles` or `col_styles` still apply.
    pub fn remap_existing_styles_in_rect(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        map_id: impl FnMut(u16) -> u16,
    ) -> bool {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        let has_rows = !self.row_styles.is_empty();
        let changed = self.styles.remap_existing_in_rect(
            (r1, c1, r2, c2),
            map_id,
            |c| self.col_styles.contains_key(&c),
            |r| self.row_styles.contains_key(&r),
            has_rows,
            &mut self.style_edits,
        );
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
            }
        }
        changed
    }

    /// Batch-update `col_styles` with span coalescing and a single dirty/revision update.
    /// Returns `true` if any column style changed.
    pub fn set_col_styles_batch(
        &mut self,
        entries: impl IntoIterator<Item = (u32, u16)>,
        _reserve_hint: usize,
    ) -> bool {
        let changed = self.col_styles.set_batch(entries);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.col_styles_dirty = true;
            }
        }
        changed
    }

    /// Batch-update `col_styles` from sorted non-overlapping ranges `(start, end, style_id)`
    /// (`style_id == 0` clears). Returns `true` if any column style changed.
    pub fn set_col_styles_ranges(
        &mut self,
        ranges: impl IntoIterator<Item = (u32, u32, u16)>,
    ) -> bool {
        let changed = self.col_styles.set_sorted_ranges(ranges);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.col_styles_dirty = true;
            }
        }
        changed
    }

    /// Batch-update `row_styles` with span coalescing and a single dirty/revision update.
    /// Returns `true` if any row style changed.
    pub fn set_row_styles_batch(
        &mut self,
        entries: impl IntoIterator<Item = (u32, u16)>,
        _reserve_hint: usize,
    ) -> bool {
        let changed = self.row_styles.set_batch(entries);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.row_styles_dirty = true;
            }
        }
        changed
    }

    /// Batch-update `row_styles` from sorted non-overlapping ranges `(start, end, style_id)`
    /// (`style_id == 0` clears). Returns `true` if any row style changed.
    pub fn set_row_styles_ranges(
        &mut self,
        ranges: impl IntoIterator<Item = (u32, u32, u16)>,
    ) -> bool {
        let changed = self.row_styles.set_sorted_ranges(ranges);
        if changed {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.edited = true;
                self.styles_dirty = true;
                self.row_styles_dirty = true;
            }
        }
        changed
    }

    /// Clear pre-existing content hidden by a newly installed merge, before
    /// the snapshot transaction writes its incoming cells. The pre-edit sheet
    /// supplies sparse coordinates without scanning unrelated rich text or
    /// spill metadata for each merge. Keep the anchor, styles and notes.
    pub fn clear_original_merge_members(&mut self, before: &Self, rect: (u32, u32, u32, u32)) {
        for (key, cell) in before.iter_rect_views(rect) {
            if (key.row, key.col) != (rect.0, rect.1) && !cell.is_blank() {
                self.remove(key.row, key.col);
            }
        }
    }

    /// Clear only user input, even for a multi-area whole-axis selection. Removing
    /// the anchor retires its own projection. Selecting just its tail is a no-op.
    pub fn clear_inputs_in_rects(&mut self, rects: &[crate::transfer::Rect]) -> usize {
        if rects.is_empty() {
            return 0;
        }
        let keep = (!self.spilled.is_empty()).then(|| {
            let mut masks = CellJournal::default();
            for &key in self.spilled.iter() {
                masks.insert(key);
            }
            masks
        });
        rects.iter().map(|&rect| self.clear_rect_contents(rect, keep.as_ref())).sum()
    }

    /// 物理清除也会删除派生结果，供覆盖、转移和重建投影的调用方使用。
    pub fn clear_cells_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
        self.clear_rect_contents((r1, c1, r2, c2), None)
    }

    fn clear_rect_contents(
        &mut self,
        (r1, c1, r2, c2): crate::transfer::Rect,
        keep: Option<&CellJournal>,
    ) -> usize {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        let had_formulas = self.cells.has_formulas();
        let removed = match keep {
            None => self.cells.clear_rect(r1, c1, r2, c2, &mut self.cleared),
            Some(_) => self.cells.clear_rect_except((r1, c1, r2, c2), &mut self.cleared, keep),
        };
        if removed > 0 {
            if had_formulas {
                self.bump_formula_revision();
            }
            self.forget_dynamic_rect(r1, c1, r2, c2);
        }
        if !self.loading {
            if !self.rich.is_empty()
                && self
                    .rich
                    .keys()
                    .any(|&(r, c)| (r1..=r2).contains(&r) && (c1..=c2).contains(&c))
            {
                self.rich
                    .retain(|&(r, c), _| !((r1..=r2).contains(&r) && (c1..=c2).contains(&c)));
                self.rich_dirty = true;
                self.edited = true;
            }
            if !self.rich_vm.is_empty()
                && self
                    .rich_vm
                    .keys()
                    .any(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
            {
                self.rich_vm
                    .retain(|k, _| !((r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col)));
                self.edited = true;
            }
            if !self.overwritten_vm.is_empty() {
                self.overwritten_vm.retain(|k, _| {
                    !(r1..=r2).contains(&k.row) || !(c1..=c2).contains(&k.col)
                });
            }
            if keep.is_none() && !self.spilled.is_empty()
                && self
                    .spilled
                    .iter()
                    .any(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
            {
                self.spilled
                    .retain(|k| !((r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col)));
                self.spill_tail_overwritten = true;
            }
            if removed > 0 {
                self.edited = true;
            }
        }
        removed
    }

    /// 仅在 `[c1..=c2]` 列带内将 `>= at` 行的单元格与显式样式整块下移或删除上移。
    pub(crate) fn shift_col_band_rows(&mut self, c1: u32, c2: u32, at: u32, n: u32, delete: bool) {
        self.edit_col_band_rows(|cells, styles, cleared, style_edits| {
            cells.shift_col_band_rows(c1, c2, at, n, delete, cleared);
            styles.shift_col_band_rows(c1, c2, at, n, delete, style_edits);
        });
    }

    /// 按单调递增的行映射一次搬完 `[c1..=c2]` 列带内 `>= at` 的行（`None` 表示该行被删）。
    pub(crate) fn remap_col_band_rows(
        &mut self,
        c1: u32,
        c2: u32,
        at: u32,
        map_row: impl Fn(u32) -> Option<u32>,
    ) {
        self.edit_col_band_rows(|cells, styles, cleared, style_edits| {
            cells.remap_col_band_rows(c1, c2, at, &map_row, cleared);
            styles.remap_col_band_rows(c1, c2, at, &map_row, style_edits);
        });
    }

    /// Same move on a room baseline, which is never saved and needs no edit journals.
    pub(crate) fn remap_col_band_rows_no_journal(&mut self, map: &crate::band_delete::BandMap) {
        let ((c1, c2), top) = (map.cols(), map.min_row());
        let map_row = |r| map.map_row(r);
        self.bump_formula_revision();
        self.cells.remap_col_band_rows(c1, c2, top, map_row, &mut CellJournal::default());
        self.styles.remap_col_band_rows(c1, c2, top, map_row, &mut CellJournal::default());
        if !self.rich_vm.is_empty()
            && self
                .rich_vm
                .keys()
                .any(|k| k.row >= top && k.col >= c1 && k.col <= c2)
        {
            let mut next = HashMap::new();
            for (&k, &vm) in self.rich_vm.iter() {
                if k.row >= top && k.col >= c1 && k.col <= c2 {
                    if let Some(nr) = map_row(k.row) {
                        next.insert(CellRef::new(nr, k.col), vm);
                    }
                } else {
                    next.insert(k, vm);
                }
            }
            self.rich_vm = next.into();
        }
    }

    fn edit_col_band_rows(
        &mut self,
        edit: impl FnOnce(&mut Store, &mut crate::store::CellStyles, &mut CellJournal, &mut CellJournal),
    ) {
        if self.cells.has_formulas() {
            self.bump_formula_revision();
        }
        let styles_before = self.style_edits.len();
        edit(&mut self.cells, &mut self.styles, &mut self.cleared, &mut self.style_edits);
        if self.style_edits.len() != styles_before {
            self.display_style_revision = next_sheet_identity();
            if !self.loading {
                self.styles_dirty = true;
            }
        }
        if !self.loading {
            self.edited = true;
        }
    }

    #[inline]
    pub(crate) fn cells_mut(&mut self) -> &mut Store {
        self.bump_formula_revision();
        &mut self.cells
    }

    #[inline]
    pub(crate) fn cells_and_cleared_mut(&mut self) -> (&mut Store, &mut CellJournal) {
        self.bump_formula_revision();
        (&mut self.cells, &mut self.cleared)
    }

    #[inline]
    pub fn bump_display_style_revision(&mut self) {
        self.display_style_revision = next_sheet_identity();
    }

    /// 已用区域 (r1, c1, r2, c2)，0-based
    pub fn used_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        self.cells.used_bounds()
    }

    /// 视觉有效已用区域 (r1, c1, r2, c2)，0-based：
    /// 裁剪尾部/首部仅含空白字面文本（`Value::Text(s)` 且 `s.trim().is_empty()` 且无公式）的幽灵空格，
    /// 供滚动条有效边界与删空列/行回收使用；不改变 `used_bounds()` 语义。
    pub fn visual_used_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        self.cells.visual_used_bounds()
    }

    /// 单列连续访问（范围求值的快路径）
    pub fn column_span(&self, r1: u32, r2: u32, c: u32) -> Vec<Cow<'_, Cell>> {
        self.cells.column_span(r1, r2, c)
    }

    /// 单列按页零分配类型化切片迭代：返回 `(起始行号, ColSlice<'_>)`
    pub fn column_typed_slices(&self, r1: u32, r2: u32, c: u32) -> impl Iterator<Item = (u32, ColSlice<'_>)> + '_ {
        self.cells.column_typed_slices(r1, r2, c)
    }

    /// 按行列升序归并输出单元格视图与显式样式（`xlsx_fresh` 顺序写盘零拷贝零重复哈希查找）
    pub fn iter_cells_with_explicit_style(&self) -> impl Iterator<Item = (CellRef, CellView<'_>, Option<u16>)> + '_ {
        self.cells.iter_with_explicit_style(&self.styles)
    }

    /// 按行列升序并进遍历所有「非空单元格或显式样式格」
    pub fn iter_with_styles(&self) -> impl Iterator<Item = (CellRef, Option<CellView<'_>>, Option<u16>)> + '_ {
        self.cells.iter_merged_with_styles(&self.styles)
    }

    /// 稀疏行内非空边界跳跃（供 `Ctrl+←/→` 等导航跳过大段空白列，复杂度 O(字长位扫描)）
    pub fn next_occupied_in_row(&self, row: u32, from_col: u32, forward: bool) -> Option<u32> {
        self.cells.next_occupied_in_row(row, from_col, forward)
    }

    /// 稀疏列内非空边界跳跃（供 `Ctrl+↑/↓` 等导航跳过百万空行，复杂度 O(页数)）
    pub fn next_occupied_in_col(&self, col: u32, from_row: u32, forward: bool) -> Option<u32> {
        self.cells.next_occupied_in_col(col, from_row, forward)
    }

    /// 判断两张快照的指定 256 行页指针是否完全未变（供 AI 增量观测与后台缓存跳过整页）
    pub fn same_page(&self, other: &Self, page_idx: u32) -> bool {
        self.cells.same_page(&other.cells, page_idx)
    }

    /// 存储层实际占用字节（调试用）
    pub fn allocated_bytes(&self) -> usize {
        self.cells.allocated_bytes()
    }

    /// 存储层去重净有效字节（共享 `Arc` 页/列块只计一次）
    pub fn unique_payload_bytes(&self) -> usize {
        self.cells.unique_payload_bytes()
    }

    /// 诊断用：返回 `(页数, 已分配非空列块数, 槽位总容量)`
    pub fn store_stats(&self) -> (usize, usize, usize) {
        self.cells.stats()
    }
}

fn next_sheet_identity() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Default for Sheet {
    fn default() -> Self { Self::new("") }
}

/// Imported pivot definitions are replayed from this immutable baseline.
/// Keeping it independent of the last saved file makes the structural journal
/// repeatable, including undo after a successful save.
#[derive(Clone, Debug, Default)]
pub struct PivotCacheBase {
    pub definitions: Vec<(String, Vec<u8>)>,
    pub sheets: Vec<(u64, String)>,
}

/// Marks pivot attachments produced by this open document. Cloning a save or
/// undo snapshot preserves ownership; opening the file creates a new session,
/// so previously persisted attachments become imported parts.
#[derive(Clone, Debug)]
pub struct PivotSession(String);

impl PivotSession {
    pub fn token(&self) -> &str { &self.0 }
}

impl Default for PivotSession {
    fn default() -> Self {
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_nanos();
        Self(format!("{time:x}-{:x}-{:x}", std::process::id(), next_sheet_identity()))
    }
}

/// 日期体系：workbookPr/@date1904。1904 体系里序列 0 = 1904-01-01，
/// 同一日历日期比 1900 体系小 1462（且没有 1900 闰年 bug）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DateSystem {
    #[default]
    D1900,
    D1904,
}

impl DateSystem {
    pub fn is_1904(self) -> bool {
        matches!(self, DateSystem::D1904)
    }
    /// 1904 体系相对 1900 的偏移（天）
    pub const OFFSET: f64 = 1462.0;

    pub fn name(self) -> &'static str {
        match self {
            DateSystem::D1900 => "1900",
            DateSystem::D1904 => "1904",
        }
    }
}

/// 独立于用户保存目标 `Workbook::path` 的 OOXML 保真基准包来源（例如崩溃恢复副本）。
///
/// 通过 `Arc` 在主线程工作簿与后台保存/自动恢复快照之间共享；当最后一个引用释放且
/// `owned_temp` 为真时，自动清理其占用的私有临时副本与宿主临时目录。
#[derive(Debug, Clone, Copy)]
struct AsyncBaseState {
    done: bool,
    ok: bool,
    digest: Option<[u8; 32]>,
}

#[derive(Debug)]
struct AsyncBaseWrite {
    state: std::sync::Mutex<AsyncBaseState>,
    cvar: std::sync::Condvar,
    cancelled: std::sync::atomic::AtomicBool,
}

#[doc(hidden)]
pub struct BlockedRetainWrite {
    signal: std::sync::Arc<AsyncBaseWrite>,
}

#[doc(hidden)]
impl BlockedRetainWrite {
    pub fn is_cancelled(&self) -> bool {
        self.signal
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn finish(self, ok: bool) {
        let mut guard = self.signal.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = AsyncBaseState {
            done: true,
            ok,
            digest: None,
        };
        self.signal.cvar.notify_all();
    }
}

#[cfg(test)]
pub(crate) struct OpenRetainPauseGate {
    entered: std::sync::Mutex<bool>,
    entered_cvar: std::sync::Condvar,
    released: std::sync::Mutex<bool>,
    released_cvar: std::sync::Condvar,
    signal: std::sync::Mutex<Option<std::sync::Arc<AsyncBaseWrite>>>,
}

#[cfg(test)]
impl OpenRetainPauseGate {
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            entered: std::sync::Mutex::new(false),
            entered_cvar: std::sync::Condvar::new(),
            released: std::sync::Mutex::new(false),
            released_cvar: std::sync::Condvar::new(),
            signal: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn wait_entered(&self, timeout: std::time::Duration) -> bool {
        let mut guard = self.entered.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + timeout;
        while !*guard {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (g, res) = self
                .entered_cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if res.timed_out() && !*guard {
                return false;
            }
        }
        true
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|s| s.cancelled.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn release(&self) {
        let mut guard = self.released.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.released_cvar.notify_all();
    }

    fn pause_here(&self, signal: &std::sync::Arc<AsyncBaseWrite>) {
        *self.signal.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::clone(signal));
        {
            let mut guard = self.entered.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            self.entered_cvar.notify_all();
        }
        let mut guard = self.released.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            guard = self.released_cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
static OPEN_RETAIN_PAUSE_GATES: std::sync::Mutex<
    Vec<(PathBuf, std::sync::Arc<OpenRetainPauseGate>)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn install_open_retain_pause_for_test(
    path: &std::path::Path,
    gate: std::sync::Arc<OpenRetainPauseGate>,
) {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    OPEN_RETAIN_PAUSE_GATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((key, gate));
}

#[cfg(test)]
fn take_open_retain_pause_for_test(
    path: &std::path::Path,
) -> Option<std::sync::Arc<OpenRetainPauseGate>> {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut guard = OPEN_RETAIN_PAUSE_GATES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let idx = guard.iter().position(|(p, _)| *p == key)?;
    Some(guard.remove(idx).1)
}

#[derive(Debug)]
pub struct BasePackage {
    pub path: PathBuf,
    owned_temp: bool,
    pending_write: Option<std::sync::Arc<AsyncBaseWrite>>,
}

struct RetainWriteJob {
    dst: PathBuf,
    bytes: Vec<u8>,
    signal: std::sync::Arc<AsyncBaseWrite>,
}

/// Chunk size for retained-copy writes; matches `execute_retain_hashed` so a dropped
/// `BasePackage` never waits for more than one 256 KiB write after cancelling.
const RETAIN_WRITE_CHUNK: usize = 256 * 1024;

#[cfg(test)]
thread_local! {
    static RETAIN_WRITE_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RETAIN_WRITE_CANCEL_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn execute_retain_write(job: RetainWriteJob) {
    use std::io::Write;
    let RetainWriteJob { dst, bytes, signal } = job;
    let cancelled = || signal.cancelled.load(std::sync::atomic::Ordering::Acquire);
    let ok = if cancelled() {
        false
    } else {
        // The file handle is closed when this closure returns, before waiters are woken.
        let write_ok = std::fs::File::create(&dst)
            .and_then(|mut file| {
                for (_index, chunk) in bytes.chunks(RETAIN_WRITE_CHUNK).enumerate() {
                    #[cfg(test)]
                    if RETAIN_WRITE_CANCEL_AFTER.with(|c| c.get()) == Some(_index) {
                        signal.cancelled.store(true, std::sync::atomic::Ordering::Release);
                    }
                    if cancelled() {
                        return Err(std::io::Error::other("retain cancelled"));
                    }
                    file.write_all(chunk)?;
                    #[cfg(test)]
                    RETAIN_WRITE_CHUNKS.with(|c| c.set(c.get() + 1));
                }
                Ok(())
            })
            .is_ok();
        if !write_ok || cancelled() {
            let _ = std::fs::remove_file(&dst);
            false
        } else {
            true
        }
    };
    drop(bytes);
    let mut guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = AsyncBaseState {
        done: true,
        ok,
        digest: None,
    };
    signal.cvar.notify_all();
}

fn execute_retain_hashed(
    dst: PathBuf,
    source: std::sync::Arc<crate::xlsx::sheets::ArchiveBytes<'static>>,
    signal: std::sync::Arc<AsyncBaseWrite>,
    #[cfg(test)] pause_gate: Option<std::sync::Arc<OpenRetainPauseGate>>,
) {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    #[cfg(test)]
    if let Some(gate) = pause_gate {
        gate.pause_here(&signal);
    }
    let mut ok = false;
    let mut computed_digest = None;
    if !signal.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        let mut hash = Sha256::new();
        let mut out = std::fs::File::create(&dst).ok();
        let mut write_ok = out.is_some();
        let mut cancelled = false;
        for chunk in source.as_slice().chunks(256 * 1024) {
            if signal.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                cancelled = true;
                write_ok = false;
                break;
            }
            if write_ok {
                if let Some(file) = out.as_mut() {
                    if file.write_all(chunk).is_err() {
                        write_ok = false;
                        out = None;
                        let _ = std::fs::remove_file(&dst);
                    }
                }
            }
            hash.update(chunk);
        }
        drop(out);
        if !cancelled && !signal.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            computed_digest = Some(hash.finalize().into());
            if write_ok {
                ok = true;
            } else {
                let _ = std::fs::remove_file(&dst);
            }
        } else {
            let _ = std::fs::remove_file(&dst);
        }
    }
    // Drop the shared `ArchiveBytes` (releasing any Windows read-only mmap and file handle)
    // BEFORE notifying waiters so immediate overwrite/rename or early close sees zero file locks.
    drop(source);
    let mut guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = AsyncBaseState {
        done: true,
        ok,
        digest: computed_digest,
    };
    signal.cvar.notify_all();
}

fn retain_write_worker() -> Option<&'static std::sync::mpsc::Sender<RetainWriteJob>> {
    static WORKER: std::sync::OnceLock<Option<std::sync::mpsc::Sender<RetainWriteJob>>> =
        std::sync::OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<RetainWriteJob>();
            std::thread::Builder::new()
                .name("cellan-retain-io".into())
                .spawn(move || {
                    for job in rx {
                        execute_retain_write(job);
                        crate::formula::pool::invoke_worker_idle_hook();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

#[cfg(test)]
mod retain_write_tests {
    use super::*;

    fn signal() -> std::sync::Arc<AsyncBaseWrite> {
        std::sync::Arc::new(AsyncBaseWrite {
            state: std::sync::Mutex::new(AsyncBaseState { done: false, ok: false, digest: None }),
            cvar: std::sync::Condvar::new(),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[test]
    fn retain_write_is_chunked_and_stops_within_one_chunk_after_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Vec<u8> = (0..RETAIN_WRITE_CHUNK * 4 + 17).map(|i| i as u8).collect();

        // Uncancelled: every chunk lands and the copy is byte-identical.
        let full = dir.path().join("full.bin");
        let sig = signal();
        RETAIN_WRITE_CHUNKS.with(|c| c.set(0));
        execute_retain_write(RetainWriteJob { dst: full.clone(), bytes: bytes.clone(), signal: sig.clone() });
        assert_eq!(RETAIN_WRITE_CHUNKS.with(|c| c.get()), 5);
        let st = sig.state.lock().unwrap();
        assert!(st.done && st.ok);
        drop(st);
        assert_eq!(std::fs::read(&full).unwrap(), bytes);

        // Cancelled after the first chunk: no further chunk is written and the partial copy is removed.
        let part = dir.path().join("part.bin");
        let sig = signal();
        RETAIN_WRITE_CHUNKS.with(|c| c.set(0));
        RETAIN_WRITE_CANCEL_AFTER.with(|c| c.set(Some(1)));
        execute_retain_write(RetainWriteJob { dst: part.clone(), bytes, signal: sig.clone() });
        RETAIN_WRITE_CANCEL_AFTER.with(|c| c.set(None));
        assert_eq!(RETAIN_WRITE_CHUNKS.with(|c| c.get()), 1);
        let st = sig.state.lock().unwrap();
        assert!(st.done && !st.ok);
        drop(st);
        assert!(!part.exists());
    }

    #[test]
    fn workbook_reports_pending_package_retain_until_job_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new_blank();
        assert!(!wb.has_pending_package_retain());
        let (pkg, gate) = BasePackage::retained_temp_blocked_for_test(dir.path().join("base.xlsx"));
        wb.package_revision.set(Some(PackageSource::new_async(dir.path().join("a.xlsx"), true, pkg)));
        assert!(wb.has_pending_package_retain());
        gate.finish(true);
        assert!(!wb.has_pending_package_retain());
    }
}

impl BasePackage {
    pub fn retained_temp(path: PathBuf) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { path, owned_temp: true, pending_write: None })
    }

    pub(crate) fn retained_temp_async(path: PathBuf, bytes: Vec<u8>) -> std::sync::Arc<Self> {
        let signal = std::sync::Arc::new(AsyncBaseWrite {
            state: std::sync::Mutex::new(AsyncBaseState {
                done: false,
                ok: false,
                digest: None,
            }),
            cvar: std::sync::Condvar::new(),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        });
        let job = RetainWriteJob {
            dst: path.clone(),
            bytes,
            signal: std::sync::Arc::clone(&signal),
        };
        if let Some(tx) = retain_write_worker() {
            if let Err(err) = tx.send(job) {
                execute_retain_write(err.0);
            }
        } else {
            execute_retain_write(job);
        }
        std::sync::Arc::new(Self {
            path,
            owned_temp: true,
            pending_write: Some(signal),
        })
    }

    /// Retain a shared read-only `ArchiveBytes` (e.g., Windows mmap) to `%TEMP%` while computing
    /// its SHA-256 digest on a background thread without copying into a heap `Vec<u8>`.
    /// Drops `source` immediately upon completion or cancellation before waking waiters.
    pub(crate) fn retained_temp_async_hashed(
        dst: PathBuf,
        source_path: &std::path::Path,
        source: std::sync::Arc<crate::xlsx::sheets::ArchiveBytes<'static>>,
    ) -> std::sync::Arc<Self> {
        let signal = std::sync::Arc::new(AsyncBaseWrite {
            state: std::sync::Mutex::new(AsyncBaseState {
                done: false,
                ok: false,
                digest: None,
            }),
            cvar: std::sync::Condvar::new(),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        });
        #[cfg(test)]
        let pause_gate = take_open_retain_pause_for_test(source_path);
        #[cfg(not(test))]
        let _ = source_path;
        struct RetainHashedJob {
            dst: PathBuf,
            source: std::sync::Arc<crate::xlsx::sheets::ArchiveBytes<'static>>,
            signal: std::sync::Arc<AsyncBaseWrite>,
            #[cfg(test)]
            pause_gate: Option<std::sync::Arc<OpenRetainPauseGate>>,
        }
        let job = std::sync::Arc::new(std::sync::Mutex::new(Some(RetainHashedJob {
            dst: dst.clone(),
            source,
            signal: std::sync::Arc::clone(&signal),
            #[cfg(test)]
            pause_gate,
        })));
        let job_bg = std::sync::Arc::clone(&job);
        let spawned = std::thread::Builder::new()
            .name("cellan-retain-open".into())
            .spawn(move || {
                if let Some(j) = job_bg.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    execute_retain_hashed(
                        j.dst,
                        j.source,
                        j.signal,
                        #[cfg(test)]
                        j.pause_gate,
                    );
                }
            });
        if spawned.is_err() {
            if let Some(j) = job.lock().unwrap_or_else(|e| e.into_inner()).take() {
                execute_retain_hashed(
                    j.dst,
                    j.source,
                    j.signal,
                    #[cfg(test)]
                    j.pause_gate,
                );
            }
        }
        std::sync::Arc::new(Self {
            path: dst,
            owned_temp: true,
            pending_write: Some(signal),
        })
    }

    pub fn borrowed(path: PathBuf) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { path, owned_temp: false, pending_write: None })
    }

    pub(crate) fn retained_temp_blocked_for_test(
        path: PathBuf,
    ) -> (std::sync::Arc<Self>, BlockedRetainWrite) {
        let signal = std::sync::Arc::new(AsyncBaseWrite {
            state: std::sync::Mutex::new(AsyncBaseState {
                done: false,
                ok: false,
                digest: None,
            }),
            cvar: std::sync::Condvar::new(),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        });
        let pkg = std::sync::Arc::new(Self {
            path,
            owned_temp: true,
            pending_write: Some(std::sync::Arc::clone(&signal)),
        });
        (pkg, BlockedRetainWrite { signal })
    }

    /// True while a background retain write/hash for this package has not finished.
    #[inline]
    pub(crate) fn is_pending(&self) -> bool {
        self.pending_write
            .as_ref()
            .is_some_and(|signal| !signal.state.lock().unwrap_or_else(|e| e.into_inner()).done)
    }

    #[inline]
    pub(crate) fn try_digest(&self) -> Option<[u8; 32]> {
        let signal = self.pending_write.as_ref()?;
        let guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.done.then_some(guard.digest).flatten()
    }

    #[inline]
    pub(crate) fn wait_digest(&self) -> Option<[u8; 32]> {
        let signal = self.pending_write.as_ref()?;
        let mut guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.done {
            guard = signal.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.digest
    }

    #[inline]
    pub(crate) fn wait_ready(&self) -> bool {
        if let Some(signal) = &self.pending_write {
            let mut guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
            while !guard.done {
                guard = signal.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.ok
        } else {
            true
        }
    }

    #[inline]
    pub(crate) fn is_ready_nonblocking(&self) -> bool {
        match &self.pending_write {
            Some(signal) => {
                let guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.done && guard.ok
            }
            None => true,
        }
    }

    #[inline]
    pub(crate) fn ready_path(&self) -> Option<PathBuf> {
        (self.wait_ready() && self.path.is_file()).then(|| self.path.clone())
    }
}

impl Drop for BasePackage {
    fn drop(&mut self) {
        if let Some(signal) = &self.pending_write {
            signal.cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
        let _ = self.wait_ready();
        if self.owned_temp {
            let _ = std::fs::remove_file(&self.path);
            if let Some(parent) = self.path.parent() {
                if parent
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("cellan-workbook-"))
                {
                    let _ = std::fs::remove_dir_all(parent);
                }
            }
        }
    }
}

/// Both the compare-and-replace digest and the exact package used as the template
/// for Save As belong to this generation. Do not read a different editor's
/// workbook as a template after a conflict.
#[derive(Debug, Clone)]
pub(crate) struct PackageSource {
    pub path: PathBuf,
    digest: Option<[u8; 32]>,
    // The shared original may have advanced while this client was a guest.
    // Never label the retained bytes (used for rollback) with this digest.
    pub delegated: Option<std::sync::Arc<DelegatedPackage>>,
    pub ooxml_template: bool,
    pub preserved: std::sync::Arc<BasePackage>,
}

#[derive(Debug)]
pub(crate) struct DelegatedPackage {
    pub digest: [u8; 32],
    pub sheets: std::collections::HashMap<u64, (String, crate::store::CellVersion)>,
    /// True when the expected disk digest advanced without an exact covering cell/sheet
    /// receipt for the live workbook (for example, late-join snapshot `ooxml_source` or
    /// failover promotion carrying un-covered `pending_ooxml`). The next save verifies
    /// `digest` on disk, preserves unmodeled OOXML parts from `digest`, and rewrites all
    /// live sheets/metadata so no newer edits can ever be skipped.
    pub full_rewrite: bool,
    /// Every step from the retained template was a covering host save.
    /// A snapshot-only rebase never establishes native media provenance.
    native_lineage: bool,
}

fn same_path_lexically(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        let norm = |p: &std::path::Path| {
            let s = p.to_string_lossy().replace('/', "\\");
            crate::path_norm::normalize_nfc(&s).to_lowercase()
        };
        norm(a) == norm(b)
    }
    #[cfg(target_os = "macos")]
    {
        let norm = |p: &std::path::Path| {
            crate::path_norm::normalize_nfc(&p.to_string_lossy()).to_lowercase()
        };
        norm(a) == norm(b)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        crate::path_norm::normalize_path_nfc(a) == crate::path_norm::normalize_path_nfc(b)
    }
}

/// Non-blocking snapshot of a `PackageSource`'s expected digest, inspected under a single lock
/// so an async retain finishing concurrently can never race into a disk fallback capture.
#[derive(Clone, Debug)]
pub(crate) enum NonblockingDigest {
    Ready([u8; 32]),
    Pending(std::sync::Arc<BasePackage>),
}

/// Waiter for an in-flight open-time package retain digest. Holds only the
/// completion signal, never keeping the retained temporary file alive.
#[derive(Clone, Debug)]
pub struct PendingDiskDigest {
    signal: std::sync::Arc<AsyncBaseWrite>,
}

impl PendingDiskDigest {
    /// Block until the background retain finishes hashing the exact opened bytes.
    pub fn wait(&self) -> Option<[u8; 32]> {
        let mut guard = self.signal.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.done {
            guard = self.signal.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.digest
    }

    /// Non-blocking read of the retained digest once background hashing completes.
    pub fn try_get(&self) -> Option<[u8; 32]> {
        let guard = self.signal.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.done.then_some(guard.digest).flatten()
    }
}

/// Non-blocking state of the authoritative on-disk digest bound to `Workbook::path`.
#[derive(Clone, Debug)]
pub enum SharedDiskDigestState {
    Ready([u8; 32]),
    Pending(PendingDiskDigest),
}

impl PackageSource {
    pub(crate) fn new(
        path: PathBuf,
        digest: [u8; 32],
        ooxml_template: bool,
        preserved: std::sync::Arc<BasePackage>,
    ) -> Self {
        Self {
            path,
            digest: Some(digest),
            delegated: None,
            ooxml_template,
            preserved,
        }
    }

    pub(crate) fn new_async(
        path: PathBuf,
        ooxml_template: bool,
        preserved: std::sync::Arc<BasePackage>,
    ) -> Self {
        Self {
            path,
            digest: None,
            delegated: None,
            ooxml_template,
            preserved,
        }
    }

    #[inline]
    pub(crate) fn try_digest(&self) -> Option<[u8; 32]> {
        self.digest.or_else(|| self.preserved.try_digest())
    }

    #[inline]
    pub(crate) fn wait_digest(&self) -> Option<[u8; 32]> {
        self.digest.or_else(|| self.preserved.wait_digest())
    }

    /// Atomically inspect the expected digest or return the in-flight `BasePackage` under a
    /// single lock. Never signals "unknown" when a `PackageSource` exists for the path: if
    /// `done && digest.is_none()`, returns `Pending` so `SaveTarget::resolve`/`commit` fail closed.
    #[inline]
    pub(crate) fn try_expected_or_pending(&self) -> NonblockingDigest {
        if let Some(d) = &self.delegated {
            return NonblockingDigest::Ready(d.digest);
        }
        if let Some(d) = self.digest {
            return NonblockingDigest::Ready(d);
        }
        if let Some(signal) = self.preserved.pending_write.as_ref() {
            let guard = signal.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.done
                && let Some(d) = guard.digest
            {
                return NonblockingDigest::Ready(d);
            }
        }
        NonblockingDigest::Pending(std::sync::Arc::clone(&self.preserved))
    }

    #[inline]
    pub(crate) fn expected_digest(&self) -> Option<[u8; 32]> {
        self.delegated
            .as_ref()
            .map(|d| d.digest)
            .or_else(|| self.wait_digest())
    }

    fn rebind_path(&mut self, old_path: &std::path::Path, new_path: &std::path::Path) {
        if same_path_lexically(&self.path, old_path) {
            self.path = new_path.to_path_buf();
        }
        if !self.preserved.owned_temp && same_path_lexically(&self.preserved.path, old_path) {
            self.preserved = BasePackage::borrowed(new_path.to_path_buf());
        }
    }
}

/// A borrowed save advances the expected disk version. Only adopting its receipt
/// advances the template as the live model may still carry the old sheet IDs and journals.
#[derive(Debug)]
pub(crate) struct PackageRevision {
    current: std::sync::Mutex<Option<PackageSource>>,
    template: Option<PackageSource>,
    pub(crate) sheet_origins: std::sync::Arc<crate::xlsx::SheetOrigins>,
    pub(crate) xls_columns: Option<std::sync::Arc<crate::xls_layout::ColumnOrigins>>,
    crypto_keys: std::sync::Arc<crate::crypto::DerivedKeyCache>,
}

impl Default for PackageRevision {
    fn default() -> Self {
        Self {
            current: std::sync::Mutex::new(None),
            template: None,
            sheet_origins: Default::default(),
            xls_columns: None,
            crypto_keys: std::sync::Arc::new(crate::crypto::DerivedKeyCache::new()),
        }
    }
}

impl Clone for PackageRevision {
    fn clone(&self) -> Self {
        Self {
            current: std::sync::Mutex::new(self.snapshot(None)),
            template: self.template.clone(),
            sheet_origins: self.sheet_origins.clone(),
            xls_columns: self.xls_columns.clone(),
            crypto_keys: std::sync::Arc::clone(&self.crypto_keys),
        }
    }
}

impl PackageRevision {
    pub(crate) fn replace(
        &mut self,
        source: Option<PackageSource>,
    ) -> (Option<PackageSource>, Option<PackageSource>) {
        self.sheet_origins = Default::default();
        self.xls_columns = None;
        let old_template = std::mem::replace(
            &mut self.template,
            source.as_ref().filter(|source| source.ooxml_template).cloned(),
        );
        let old_current = self.advance(source);
        (old_template, old_current)
    }

    pub(crate) fn set(&mut self, source: Option<PackageSource>) {
        let _ = self.replace(source);
    }

    pub(crate) fn advance(&self, source: Option<PackageSource>) -> Option<PackageSource> {
        let mut guard = self.current.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, source)
    }

    pub(crate) fn template(&self, path: Option<&std::path::Path>) -> Option<&PackageSource> {
        self.template.as_ref().filter(|source| {
            path.is_none_or(|path| crate::xlsx::same_file(path, &source.path))
        })
    }

    pub(crate) fn snapshot(&self, path: Option<&std::path::Path>) -> Option<PackageSource> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .filter(|source| path.is_none_or(|p| crate::xlsx::same_file(p, &source.path))).cloned()
    }

    pub(crate) fn expected(&self, path: &std::path::Path) -> Option<[u8; 32]> {
        self.snapshot(Some(path))
            .and_then(|source| source.expected_digest())
    }

    /// True if any retained package behind this revision is still being written in the background.
    pub(crate) fn has_pending_retain(&self) -> bool {
        self.template.as_ref().is_some_and(|s| s.preserved.is_pending())
            || self.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                .is_some_and(|s| s.preserved.is_pending())
    }

    pub(crate) fn crypto_keys(&self) -> &crate::crypto::DerivedKeyCache {
        &self.crypto_keys
    }

    pub(crate) fn set_crypto_keys(&mut self, keys: std::sync::Arc<crate::crypto::DerivedKeyCache>) {
        self.crypto_keys = keys;
    }

    pub(crate) fn rebind_path(&mut self, old_path: &std::path::Path, new_path: &std::path::Path) {
        if let Some(template) = self.template.as_mut() {
            template.rebind_path(old_path, new_path);
        }
        if let Some(current) = self.current.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            current.rebind_path(old_path, new_path);
        }
    }
}

/// Whole-row or whole-column structural operation recorded against an active `biff8_source`
/// baseline so `biff8_native` can replay the shifts + post-structural edits in pure Rust.
///
/// Collaboration messages carry column operations in a field of their own (see
/// [`split_axis_ops`]): clients which only know rows would reject the whole message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BiffRowOp {
    InsertRows { sheet_idx: usize, at: u32, count: u32 },
    DeleteRows { sheet_idx: usize, at: u32, count: u32 },
    InsertCols { sheet_idx: usize, at: u32, count: u32 },
    DeleteCols { sheet_idx: usize, at: u32, count: u32 },
}

/// Separate the column operations, each with its position in the journal.
pub fn split_axis_ops(ops: &[BiffRowOp]) -> (Vec<BiffRowOp>, Vec<(u32, BiffRowOp)>) {
    let mut cols = Vec::new();
    let rows = ops
        .iter()
        .enumerate()
        .filter_map(|(i, op)| {
            if op.is_column() {
                cols.push((i as u32, *op));
                return None;
            }
            Some(*op)
        })
        .collect();
    (rows, cols)
}

/// Restore the journal taken apart by [`split_axis_ops`].
pub fn join_axis_ops(rows: &[BiffRowOp], cols: &[(u32, BiffRowOp)]) -> Vec<BiffRowOp> {
    let mut out = rows.to_vec();
    for &(at, op) in cols {
        out.insert((at as usize).min(out.len()), op);
    }
    out
}

/// Column operations received from another client: columns only, in journal order.
pub(crate) fn valid_col_ops(cols: &[(u32, BiffRowOp)]) -> bool {
    cols.iter().all(|(_, op)| op.is_column() && op.is_valid()) && cols.is_sorted_by(|a, b| a.0 < b.0)
}

impl BiffRowOp {
    /// `(sheet_idx, at, count)`
    #[inline]
    pub const fn span(self) -> (usize, u32, u32) {
        match self {
            Self::InsertRows { sheet_idx, at, count }
            | Self::DeleteRows { sheet_idx, at, count }
            | Self::InsertCols { sheet_idx, at, count }
            | Self::DeleteCols { sheet_idx, at, count } => (sheet_idx, at, count),
        }
    }

    #[inline]
    pub const fn is_column(self) -> bool {
        matches!(self, Self::InsertCols { .. } | Self::DeleteCols { .. })
    }

    #[inline]
    pub const fn is_delete(self) -> bool {
        matches!(self, Self::DeleteRows { .. } | Self::DeleteCols { .. })
    }

    pub(crate) fn sheet_index_mut(&mut self) -> &mut usize {
        match self {
            Self::InsertRows { sheet_idx, .. }
            | Self::DeleteRows { sheet_idx, .. }
            | Self::InsertCols { sheet_idx, .. }
            | Self::DeleteCols { sheet_idx, .. } => sheet_idx,
        }
    }

    #[inline]
    pub const fn invert(self) -> Self {
        match self {
            Self::InsertRows {
                sheet_idx,
                at,
                count,
            } => Self::DeleteRows {
                sheet_idx,
                at,
                count,
            },
            Self::DeleteRows {
                sheet_idx,
                at,
                count,
            } => Self::InsertRows {
                sheet_idx,
                at,
                count,
            },
            Self::InsertCols { sheet_idx, at, count } => Self::DeleteCols { sheet_idx, at, count },
            Self::DeleteCols { sheet_idx, at, count } => Self::InsertCols { sheet_idx, at, count },
        }
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        let (sheet_idx, at, count) = self.span();
        let limit = if self.is_column() { crate::sync::MAX_COLS } else { crate::sync::MAX_ROWS };
        sheet_idx < crate::sync::MAX_SHEET_INDEX
            && count >= 1
            && at < limit
            && (u64::from(at) + u64::from(count)) <= u64::from(limit)
    }

    #[inline]
    pub fn is_valid_for_sheets(&self, sheet_count: usize) -> bool {
        self.span().0 < sheet_count && self.is_valid()
    }
}

/// Rebase `live` BIFF8 row ops relative to a newly saved disk baseline that already
/// incorporates `committed` row ops. Returns `true` when `live` started with `committed`
/// (normal prefix drain), or `false` when live ops diverged and required inverse rebasing.
pub fn rebase_biff8_row_ops(live: &mut Vec<BiffRowOp>, committed: &[BiffRowOp]) -> bool {
    if live.starts_with(committed) {
        live.drain(..committed.len());
        true
    } else {
        let common = committed
            .iter()
            .zip(live.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rebased =
            Vec::with_capacity((committed.len() - common) + (live.len() - common));
        for op in committed[common..].iter().rev() {
            rebased.push(op.invert());
        }
        rebased.extend_from_slice(&live[common..]);
        *live = rebased;
        false
    }
}

/// Project committed BIFF8 row and column operations to their corresponding
/// `Workbook::pivot_shifts` tuples `(sheet_name, axis, at, count, is_delete)`.
pub fn biff8_row_ops_to_pivot_shifts(
    sheets: &[Sheet],
    ops: &[BiffRowOp],
) -> Vec<(String, u8, u32, u32, bool)> {
    ops.iter()
        .filter_map(|op| {
            let (sheet_idx, at, count) = op.span();
            let sh = sheets.get(sheet_idx)?;
            Some((sh.name.clone(), u8::from(op.is_column()), at, count, op.is_delete()))
        })
        .collect()
}

/// Rebase `live` `Workbook::pivot_shifts` relative to a newly saved disk baseline that
/// already incorporates `committed` shifts. Returns `true` on exact prefix drain.
pub fn rebase_pivot_shifts(
    live: &mut Vec<(String, u8, u32, u32, bool)>,
    committed: &[(String, u8, u32, u32, bool)],
) -> bool {
    if live.starts_with(committed) {
        live.drain(..committed.len());
        true
    } else {
        let common = committed
            .iter()
            .zip(live.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rebased =
            Vec::with_capacity((committed.len() - common) + (live.len() - common));
        for (sheet, axis, at, n, delete) in committed[common..].iter().rev() {
            rebased.push((sheet.clone(), *axis, *at, *n, !*delete));
        }
        rebased.extend_from_slice(&live[common..]);
        *live = rebased;
        false
    }
}

/// Row and column moves which the save template already contains, with the sheet names
/// they were recorded under.
///
/// `Workbook::pivot_shifts` keeps the whole session because rooms compare it between
/// peers. Parts without a live model must only receive the moves made since the template
/// was written, or every later save moves them again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommittedShifts {
    journal: Vec<(String, u8, u32, u32, bool)>,
    tabs: Vec<(u64, String)>,
}

impl CommittedShifts {
    pub(crate) fn capture(wb: &Workbook) -> Self {
        Self::new(wb, wb.pivot_shifts.clone())
    }

    pub(crate) fn new(wb: &Workbook, journal: Vec<(String, u8, u32, u32, bool)>) -> Self {
        let tabs = if journal.is_empty() {
            Vec::new()
        } else {
            wb.sheets.iter().map(|sh| (sh.identity, sh.name.clone())).collect()
        };
        Self { journal, tabs }
    }

    /// The committed moves under the current sheet names, without deleted sheets.
    pub(crate) fn under_live_names(&self, wb: &Workbook) -> Vec<(String, u8, u32, u32, bool)> {
        self.journal
            .iter()
            .filter_map(|(name, axis, at, n, delete)| {
                let id = self.tabs.iter().find(|(_, saved)| saved == name)?.0;
                let live = wb.sheets.iter().find(|sh| sh.identity == id)?;
                Some((live.name.clone(), *axis, *at, *n, *delete))
            })
            .collect()
    }
}

/// CoW baseline snapshot of an imported `.xlsb` workbook, keyed by `digest` (matching
/// `Workbook::xlsb_source`). Uses `Sheet`'s CoW `Arc` cell and style pages so unmodified
/// cells share storage with the live `Workbook`, avoiding a full `load_xlsb(source)` reload
/// on every native `.xlsb` save.
#[derive(Clone, Debug)]
pub struct XlsbBaseline {
    pub digest: [u8; 32],
    pub diag_clean: bool,
    pub sheets: Vec<Sheet>,
    pub names: Vec<(String, Option<usize>, String)>,
    pub sources: Vec<crate::external::Source>,
    pub links: Vec<crate::xlinks::ExternalBook>,
    pub pivots: Vec<crate::pivot_engine::PivotTableModel>,
    pub external_pivots: Vec<crate::pivot_parse::external::ExternalPivot>,
    pub date_system: DateSystem,
    pub compatibility_version: u32,
    pub precision_as_displayed: bool,
    pub calc_manual: bool,
    pub calc_iterate: bool,
    pub calc_max_iterations: u32,
    pub calc_max_change: f64,
}

impl XlsbBaseline {
    pub(crate) fn capture(wb: &Workbook, digest: [u8; 32], diag_clean: bool) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            digest,
            diag_clean,
            sheets: wb.sheets.clone(),
            names: wb.names.clone(),
            sources: wb.sources.clone(),
            links: wb.links.clone(),
            pivots: wb.pivots.clone(),
            external_pivots: wb.external_pivots.clone(),
            date_system: wb.date_system,
            compatibility_version: wb.compatibility_version,
            precision_as_displayed: wb.precision_as_displayed,
            calc_manual: wb.calc_manual,
            calc_iterate: wb.calc_iterate,
            calc_max_iterations: wb.calc_max_iterations,
            calc_max_change: wb.calc_max_change,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Workbook {
    pub cell_images: crate::cell_images::Assets,
    /// Assets supplied by the source package or explicitly added to the live workbook.
    pub cell_image_catalog: std::collections::BTreeSet<String>,
    /// Remove these undone local insertions when saving over a previously saved package.
    pub retired_cell_images: std::collections::BTreeSet<String>,
    /// Force rebuilding `xl/cellimages.xml` + `.rels` on save (e.g. after Workbook Slimmer compresses/dedups cell images).
    pub cell_images_dirty: bool,
    /// Reversible save-time `.xlsx` compaction flags set by Workbook Slimmer and cleared when save receipt applies.
    pub save_compaction: crate::workbook_slim::SaveCompactionFlags,
    /// Anchors of deleted pictures that a save took out of the package, for undo.
    pub dropped_pic_anchors: crate::pic_write::DroppedAnchors,
    /// 打开时有关键部件没读全（C14）。这类簿子不能用原文件当保存基准，
    /// 也不能就地覆盖——原文件里的东西我们根本没读到。
    pub load_incomplete: bool,
    /// 文件里是否带 VBA 宏（只保留，不执行）
    pub has_vba: bool,
    /// 自定义名称（名称管理器里的东西）：(名字, 作用表, 公式文本)
    pub names: Vec<(String, Option<usize>, String)>,
    /// 带有 OOXML `hidden="1"` 标记的自定义名称键 `(name_lowercase, local_sheet_id)`
    pub hidden_names: std::collections::BTreeSet<(String, Option<usize>)>,
    /// 外部数据源（导入的 CSV、跨表取数），刷新用
    pub sources: Vec<crate::external::Source>,
    /// 跨工作簿引用（xl/externalLinks）；`[N]` 里的 N 就是这里的 index - 1
    pub links: Vec<crate::xlinks::ExternalBook>,
    /// A link was removed; even an empty list must be reconciled with the original package.
    pub links_removed: bool,
    /// 名称被改过
    pub names_dirty: bool,
    /// 结构改动记录：保存时用来搬透视表缓存里的源区域
    /// (表名, 0=行 1=列, at, n, 是否删除)
    pub pivot_shifts: Vec<(String, u8, u32, u32, bool)>,
    /// The part of `pivot_shifts` which the save template already contains.
    pub committed_shifts: CommittedShifts,
    pub pivot_cache_base: std::sync::Arc<PivotCacheBase>,
    pub pivot_session: PivotSession,
    /// C12.4 计算字段：(工作表, 名称, 公式)，保存时写进透视缓存
    pub pivot_calc_fields: Vec<(usize, String, String)>,
    /// 现代化一等公民数据透视表对象集合（包含导入还原与会话新建，支持跨表/样式/下钻/持久化）
    pub pivots: Vec<crate::pivot_engine::PivotTableModel>,
    pub external_pivots: Vec<crate::pivot_parse::external::ExternalPivot>,
    /// Undo can reattach a removed external report only while its original
    /// package part is still present. Never send connection details to peers.
    pub retired_external_pivots: Vec<(crate::pivot_parse::external::ExternalPivot, Option<crate::pivot_sync::ExternalReportChange>)>,
    /// 被用户修改或删除的导入透视表部件路径，保存时从基准包中干净剥离
    pub pivots_removed_parts: Vec<String>,
    /// 样式表（单元格只存索引，见 Sheet.styles）
    pub styles: crate::style::StyleTable,
    pub sheets: Vec<Sheet>,
    pub path: Option<PathBuf>,
    /// 未保存新工作簿的自定义待保存名称（首次落盘绑定 `path` 后清空）
    pub draft_title: Option<String>,
    /// 独立于 `path` 的只读 OOXML 保真基准包（如文档恢复打开为未保存副本时保留原 VBA/图表/部件来源）
    pub base_package: Option<std::sync::Arc<BasePackage>>,
    /// 原文件有打开密码时：解密到临时文件的路径（保存时当基准）
    pub decrypted: Option<PathBuf>,
    /// 日期体系（workbookPr/@date1904）
    pub date_system: DateSystem,
    /// Excel workbook compatibility version. Unmarked files use version 1.
    pub compatibility_version: u32,
    /// Excel calculates with each cell’s displayed precision when fullPrecision is false.
    pub precision_as_displayed: bool,
    /// 手动计算模式（workbook.xml calcPr/@calcMode="manual"）
    pub calc_manual: bool,
    /// 迭代计算（calcPr/@iterate）：环上的格子用上一轮值反复求值
    pub calc_iterate: bool,
    /// 迭代上限（calcPr/@maxIterations，Excel 默认 100）
    pub calc_max_iterations: u32,
    /// 迭代收敛阈值（calcPr/@maxChange，Excel 默认 0.001）
    pub calc_max_change: f64,
    /// 手动模式下已有编辑但尚未重算，状态栏显示“待计算”
    pub calc_pending: bool,
    /// 手动模式下具体哪些工作表还有未算编辑；计算单表时不能误清别的表
    pub calc_pending_sheets: std::collections::BTreeSet<usize>,
    /// 最近一次完整/增量重算中运行期实际命中的循环引用单元格（跨表坐标 `(sheet_idx, row, col)`）。
    pub runtime_cycle_cells: std::collections::HashSet<(usize, u32, u32)>,
    /// `runtime_cycle_cells` 是否已与当前工作簿的公式求值状态同步。
    pub runtime_cycle_cells_valid: bool,
    /// 上次完整重算/同步缓存时各工作表的 `cell_revision`；用于保存时决定是否需要 `fullCalcOnLoad="1"`。
    pub recalc_cell_revs: Vec<(u64, u64)>,
    /// 打开密码设置；另存时继续加密
    pub encryption: Option<crate::crypto::EncryptionSettings>,
    /// Credentials for the package at `path`, independent of the next save's password.
    pub source_encryption: Option<crate::crypto::EncryptionSettings>,
    /// 受邀加入的共享工作簿，主持人那份设了打开密码。密码不随协作发送，
    /// 本机另存前据此提醒用户给副本设密码。
    pub host_has_open_password: bool,
    pub(crate) package_revision: PackageRevision,
    /// Digest of the XLSB package this open document was imported from.
    pub xlsb_source: Option<[u8;32]>,
    /// Cached CoW baseline snapshot paired with `xlsb_source` for fast in-place XLSB saves.
    pub(crate) xlsb_baseline: Option<std::sync::Arc<XlsbBaseline>>,
    /// Exact source accepted for lossless, fixed-size BIFF8 cell edits.
    pub biff8_source: Option<[u8;32]>,
    /// Whole-row structural operations accumulated since the active `biff8_source` baseline.
    pub biff8_row_ops: Vec<BiffRowOp>,
    /// Human-readable categories of BIFF8 container objects/features present in `biff8_source`
    /// that are not reconstructed in the in-memory `Workbook` model (e.g. charts, drawings,
    /// standalone chart/macro sheets, legacy binary VBA project, or native BIFF8 pivots).
    pub biff8_unmodeled_objects: Vec<String>,
    /// Baseline `FILESHARING (0x005B)` policy loaded with `biff8_source` (or committed on the last
    /// BIFF8 save) so `patch_source` can verify write-reservation parity in O(1) without disk I/O.
    pub biff8_source_file_sharing: Option<crate::file_sharing::FileSharing>,
    /// Digest of the signed file the user actually opened (ciphertext for protected files).
    pub document_signature_source: Option<[u8;32]>,
    pub office_source:Option<std::sync::Arc<crate::office_compat::Source>>,
    /// 工作簿结构/窗口保护（`<workbookProtection .../>`）
    pub protection: Option<crate::protection::WorkbookProtection>,
    pub file_sharing: Option<crate::file_sharing::FileSharing>,
    /// 工作簿保护被改过
    pub protection_dirty: bool,
    /// 工作簿修改密码与只读建议（`<fileSharing>`）被改过
    pub file_sharing_dirty: bool,
    pub dirty: bool,
    /// 用户在应用里改过图表的部件名（保存时不要按基准还原这些部件）
    pub chart_edits: Vec<String>,
    /// 内嵌防篡改审计日志状态（`Arc` 克隆零开销）
    pub audit: crate::audit::WorkbookAudit,
    /// 工作簿打开时的默认活动工作表索引（0-based，来自 OOXML `workbookView/@activeTab`、
    /// BIFF8 `WINDOW1.itabCur` 或 BIFF12 `BrtBookView.iTabCur`）。
    pub active_sheet: Option<usize>,
    /// 活动工作表相对原文件已变更，下次保存 OOXML 时同步写回 `workbookView/@activeTab` 与 `tabSelected`。
    /// 该标记本身不触发未保存提示（`dirty`）。
    pub active_sheet_dirty: bool,
    /// Monotonic workbook coordinate/sheet-layout epoch incremented whenever any
    /// coordinate transform, sheet-tab change, patch/overlay install, or
    /// coordinate-changing undo/redo executes.
    pub(crate) coord_epoch: u64,
}

impl Workbook {
    /// 用户设了打开密码。Office 默认密码不算，那种文件谁都能直接打开。
    pub fn has_open_password(&self) -> bool {
        self.encryption.as_ref().is_some_and(|e| !e.is_default())
    }

    /// 内容受打开密码保护：本机已设打开密码、磁盘原文件带密码，或受邀协作的主持人原文件带打开密码。
    pub fn password_protected(&self) -> bool {
        self.has_open_password()
            || self.source_encryption.as_ref().is_some_and(|e| !e.is_default())
            || self.host_has_open_password
    }

    /// 受邀协作的主持人原文件设有打开密码，但本机尚未给副本设置打开密码（不持有明文密码）。
    /// 此时严禁把工作簿以明文写入自动恢复、WAL、本地备份库或「我的模板」。
    pub fn lacks_local_open_password(&self) -> bool {
        self.host_has_open_password && !self.has_open_password()
    }

    /// 返回有效的打开活动工作表索引：优先 `active_sheet`（需未越界且可见），否则首张可见表，兜底 `0`。
    pub fn effective_active_sheet(&self) -> usize {
        self.visible_active_sheet().unwrap_or(0)
    }

    /// Use when a missing visible worksheet must leave the current book
    /// untouched. Some external files contain only hidden worksheets.
    pub fn visible_active_sheet(&self) -> Option<usize> {
        self.active_sheet
            .filter(|&idx| self.sheets.get(idx).is_some_and(|s| !s.is_hidden()))
            .or_else(|| self.sheets.iter().position(|s| !s.is_hidden()))
    }

    /// 保存前同步活动工作表索引（仅当目标表可见且与当前活动表不同时标记 `active_sheet_dirty`）。
    pub fn sync_active_sheet_for_save(&mut self, sheet_idx: usize) {
        if self.sheets.get(sheet_idx).is_some_and(|s| !s.hidden)
            && self.effective_active_sheet() != sheet_idx
        {
            self.active_sheet = Some(sheet_idx);
            self.active_sheet_dirty = true;
        }
    }
    /// Only after a shared save acknowledgement covers this exact workbook.
    /// A digest alone does not confirm the current tab order.
    pub fn confirm_biff8_saved_tabs(&mut self, digest: [u8; 32]) {
        if self.biff8_source == Some(digest) && !self.dirty && self.biff8_row_ops.is_empty() {
            for (i,s) in self.sheets.iter_mut().enumerate() {
                s.biff8_origin = Some((digest,i));
                if self.pivots.is_empty() { s.biff8_imports = None; }
            }
        }
    }

    /// True when this workbook carries BIFF8 container-only objects (charts, floating pictures,
    /// shapes, standalone chart/macro sheets, binary VBA project, or native BIFF8 pivots) that
    /// survive only via BIFF8 container patching and are dropped if converted/rebuilt.
    pub fn has_biff8_unmodeled_objects(&self) -> bool {
        !self.biff8_unmodeled_objects.is_empty()
    }

    /// True while the retained package copy behind this workbook's revision is still being
    /// written or hashed in the background; dropping it would wait for that job to finish.
    pub fn has_pending_package_retain(&self) -> bool {
        self.package_revision.has_pending_retain()
            || self.base_package.as_ref().is_some_and(|b| b.is_pending())
    }

    #[doc(hidden)]
    pub fn attach_blocked_package_retain_for_test(
        &mut self,
        source_path: PathBuf,
        retained_path: PathBuf,
    ) -> BlockedRetainWrite {
        let (pkg, gate) = BasePackage::retained_temp_blocked_for_test(retained_path);
        self.package_revision
            .set(Some(PackageSource::new_async(source_path, true, pkg)));
        gate
    }

    /// Document-scoped derived KDF key cache (memory-only, zeroized on drop).
    pub(crate) fn crypto_keys(&self) -> &crate::crypto::DerivedKeyCache {
        self.package_revision.crypto_keys()
    }

    #[cfg(test)]
    pub(crate) fn crypto_kdf_stats(&self) -> (usize, usize) {
        self.package_revision.crypto_keys().kdf_stats()
    }

    #[cfg(test)]
    pub(crate) fn reset_crypto_kdf_stats(&self) {
        self.package_revision.crypto_keys().reset_kdf_stats();
    }

    /// Expected digest from the loader, writer or an accepted shared save.
    /// Skip filesystem alias resolution on the UI thread. A missing or
    /// renamed source cannot serve as an incremental collaboration base.
    pub fn package_digest_for_current_path(&self) -> Option<[u8; 32]> {
        let source = self.package_revision.snapshot(None)?;
        if self.path.as_ref() == Some(&source.path) {
            source.expected_digest()
        } else {
            None
        }
    }

    /// Moves to replay over the save template. An undone move which the template already
    /// contains comes back as its inverse. Moves on different sheets are independent.
    pub(crate) fn unsaved_shifts(&self) -> Vec<(String, u8, u32, u32, bool)> {
        let committed = self.committed_shifts.under_live_names(self);
        if committed.is_empty() {
            return self.pivot_shifts.clone();
        }
        if self.pivot_shifts == committed {
            return Vec::new();
        }
        let mut out = Vec::new();
        for sheet in &self.sheets {
            let own = |journal: &[(String, u8, u32, u32, bool)]| -> Vec<_> {
                journal.iter().filter(|s| s.0 == sheet.name).cloned().collect()
            };
            let mut live = own(&self.pivot_shifts);
            rebase_pivot_shifts(&mut live, &own(&committed));
            out.append(&mut live);
        }
        out
    }

    /// True when the save template holds exactly the file version `digest`.
    pub(crate) fn template_is(&self, digest: [u8; 32]) -> bool {
        self.package_revision
            .template(self.path.as_deref())
            .and_then(PackageSource::try_digest)
            == Some(digest)
    }

    /// Native image indices refer to the retained rich-data parts. An exact
    /// host-save receipt advances the file revision without changing those parts.
    /// Bind copies to both versions. Never consult the disk on the UI thread.
    pub(crate) fn native_source_revision(&self) -> Option<([u8; 32], [u8; 32])> {
        let path = self.path.as_ref()?;
        let template = self.package_revision.template(None)?;
        let source = self.package_revision.snapshot(None)?;
        if &template.path != path || &source.path != path {
            return None;
        }
        let base = template.try_digest()?;
        if source.try_digest() != Some(base) {
            return None;
        }
        match source.delegated.as_deref() {
            None => Some((base, base)),
            Some(d) if d.native_lineage && !d.full_rewrite && source.ooxml_template => {
                Some((base, d.digest))
            }
            Some(_) => None,
        }
    }

    /// Non-blocking expected digest for the current path (safe on the UI thread).
    pub fn try_package_digest_for_current_path(&self) -> Option<[u8; 32]> {
        let source = self.package_revision.snapshot(None)?;
        if self.path.as_ref() == Some(&source.path) {
            source
                .delegated
                .as_ref()
                .map(|d| d.digest)
                .or_else(|| source.try_digest())
        } else {
            None
        }
    }

    /// Authoritative on-disk digest bound to `self.path` across OOXML, plain `.xls`,
    /// BIFF8, XLSB, Office-backed (`.xls`/`.et`/`.ett`), and signed workbooks.
    pub fn shared_disk_digest_for_current_path(&self) -> Option<[u8; 32]> {
        self.path.as_ref()?;
        // Later signed saves only move the signature digest forward.
        self.document_signature_source
            .or_else(|| self.package_digest_for_current_path())
            .or(self.biff8_source)
            .or(self.xlsb_source)
            .or_else(|| self.office_source.as_ref().map(|s| s.original_digest))
    }

    /// Non-blocking version of [`Self::shared_disk_digest_for_current_path`] (safe on the UI thread).
    pub fn try_shared_disk_digest_for_current_path(&self) -> Option<[u8; 32]> {
        self.path.as_ref()?;
        self.document_signature_source
            .or_else(|| self.try_package_digest_for_current_path())
            .or(self.biff8_source)
            .or(self.xlsb_source)
            .or_else(|| self.office_source.as_ref().map(|s| s.original_digest))
    }

    /// Non-blocking state of the authoritative on-disk digest bound to `self.path`.
    /// For async-retained OOXML opens whose SHA-256 is still computing off-thread,
    /// returns `Pending(waiter)` so open workers can await the exact opened bytes
    /// without re-opening `self.path`.
    pub fn shared_disk_digest_state_for_current_path(&self) -> Option<SharedDiskDigestState> {
        self.path.as_ref()?;
        if let Some(d) = self.document_signature_source {
            return Some(SharedDiskDigestState::Ready(d));
        }
        if let Some(source) = self.package_revision.snapshot(None)
            && self.path.as_ref() == Some(&source.path)
        {
            return match source.try_expected_or_pending() {
                NonblockingDigest::Ready(d) => Some(SharedDiskDigestState::Ready(d)),
                NonblockingDigest::Pending(pkg) => pkg.pending_write.as_ref().map(|s| {
                    SharedDiskDigestState::Pending(PendingDiskDigest {
                        signal: std::sync::Arc::clone(s),
                    })
                }),
            };
        }
        self.biff8_source
            .or(self.xlsb_source)
            .or_else(|| self.office_source.as_ref().map(|s| s.original_digest))
            .map(SharedDiskDigestState::Ready)
    }

    /// Called only for a fully acknowledged save of the same shared original.
    /// The writer will verify and retain the new bytes before using this base.
    pub fn accept_shared_ooxml_revision(&mut self, revision: crate::sync::OoxmlSaveRevision) -> bool {
        if self.path.is_none()
            || self.biff8_source.is_some()
            || self.decrypted.is_some()
        {
            return false;
        }
        if let Some(current) = self.document_signature_source {
            if current != revision.previous {
                return false;
            }
            self.document_signature_source = Some(revision.saved);
            if let Some(office) = self.office_source.as_mut()
                && office.original_digest == current
            {
                let src = std::sync::Arc::make_mut(office);
                src.original_digest = revision.saved;
                if src.has_normalized {
                    src.delegated_full_rewrite = true;
                }
            }
            if self.xlsb_source == Some(current) {
                self.xlsb_source = Some(revision.saved);
                self.xlsb_baseline = None;
            }
            return true;
        }
        if let Some(current) = self.xlsb_source {
            if current != revision.previous {
                return false;
            }
            self.xlsb_source = Some(revision.saved);
            self.xlsb_baseline = None;
            return true;
        }
        if self.load_incomplete {
            return false;
        }
        if let Some(office) = self.office_source.as_mut() {
            if office.original_digest != revision.previous {
                return false;
            }
            let src = std::sync::Arc::make_mut(office);
            src.original_digest = revision.saved;
            if src.has_normalized {
                if src.simple_biff_source && src.attachments.is_none() && !self.has_vba {
                    src.has_normalized = false;
                    src.delegated_full_rewrite = false;
                    src._directory = None;
                    if let Some(p) = self.path.as_ref() {
                        src.normalized = p.clone();
                    }
                    self.package_revision.set(None);
                } else {
                    src.delegated_full_rewrite = true;
                }
            }
            return true;
        }
        let mut guard = self.package_revision.current.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = guard.as_mut() else { return false };
        if self.path.as_ref() != Some(&source.path)
            || source.expected_digest() != Some(revision.previous)
        {
            return false;
        }
        if !source.ooxml_template {
            // Plain `.xls` without Office/BIFF8 container source: full native rewrite on next save.
            source.delegated = Some(std::sync::Arc::new(DelegatedPackage {
                digest: revision.saved,
                sheets: std::collections::HashMap::new(),
                full_rewrite: true,
                native_lineage: false,
            }));
            return true;
        }
        // Names and cell versions belong to the acknowledged snapshot. They
        // may change again (including a rename or undo) before the next save.
        source.delegated = Some(std::sync::Arc::new(DelegatedPackage {
            digest: revision.saved,
            sheets: self.sheets.iter().map(|s| {
                (s.identity, (s.name.clone(), s.cell_version().clone()))
            }).collect(),
            full_rewrite: false,
            native_lineage: source.delegated.as_ref().is_none_or(|d| d.native_lineage),
        }));
        true
    }

    /// Rebase a shared-file workbook's expected disk digest when the room's
    /// authoritative on-disk version advanced beyond the bytes originally loaded
    /// (for example, a late-joining guest receiving `CellShiftOverlay::ooxml_source`,
    /// or a guest promoting to host while holding a contiguous `pending_ooxml`).
    ///
    /// Covers OOXML (`.xlsx`/`.xlsm`), plain `.xls` (`!ooxml_template`),
    /// Office-backed (`.xls`/`.et`/`.ett`), and `.xlsb` workbooks.
    ///
    /// - When `expected_previous` is `Some(prev)`, requires the current expected
    ///   digest to match `prev` (rejecting non-contiguous/stale chains).
    /// - Returns `false` if `digest` already equals the current expected digest or
    ///   if the workbook is not an eligible unsigned shared-file source on `self.path`.
    /// - Sets `full_rewrite = true` (or invalidates stale normalized/XLSB baselines) so
    ///   the next in-place save verifies `digest` against disk and writes every live
    ///   sheet/metadata without dropping concurrent edits.
    pub fn rebase_shared_ooxml_disk_base(
        &mut self,
        digest: [u8; 32],
        expected_previous: Option<[u8; 32]>,
    ) -> bool {
        if self.path.is_none()
            || self.biff8_source.is_some()
            || self.decrypted.is_some()
        {
            return false;
        }
        if let Some(current) = self.document_signature_source {
            if current == digest {
                return false;
            }
            if let Some(prev) = expected_previous
                && current != prev
            {
                return false;
            }
            self.document_signature_source = Some(digest);
            if let Some(office) = self.office_source.as_mut()
                && office.original_digest == current
            {
                let src = std::sync::Arc::make_mut(office);
                src.original_digest = digest;
                if src.has_normalized {
                    src.delegated_full_rewrite = true;
                }
            }
            if self.xlsb_source == Some(current) {
                self.xlsb_source = Some(digest);
                self.xlsb_baseline = None;
            }
            return true;
        }
        if let Some(current) = self.xlsb_source {
            if current == digest {
                return false;
            }
            if let Some(prev) = expected_previous
                && current != prev
            {
                return false;
            }
            self.xlsb_source = Some(digest);
            self.xlsb_baseline = None;
            return true;
        }
        if self.load_incomplete {
            return false;
        }
        if let Some(office) = self.office_source.as_mut() {
            let current = office.original_digest;
            if current == digest {
                return false;
            }
            if let Some(prev) = expected_previous
                && current != prev
            {
                return false;
            }
            let src = std::sync::Arc::make_mut(office);
            src.original_digest = digest;
            if src.has_normalized {
                if src.simple_biff_source && src.attachments.is_none() && !self.has_vba {
                    src.has_normalized = false;
                    src.delegated_full_rewrite = false;
                    src._directory = None;
                    if let Some(p) = self.path.as_ref() {
                        src.normalized = p.clone();
                    }
                    self.package_revision.set(None);
                } else {
                    src.delegated_full_rewrite = true;
                }
            }
            return true;
        }
        let mut guard = self.package_revision.current.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = guard.as_mut() else { return false };
        if self.path.as_ref() != Some(&source.path) {
            return false;
        }
        let current = source.expected_digest();
        if current == Some(digest) {
            return false;
        }
        if let Some(prev) = expected_previous
            && current != Some(prev)
        {
            return false;
        }
        source.delegated = Some(std::sync::Arc::new(DelegatedPackage {
            digest,
            sheets: std::collections::HashMap::new(),
            full_rewrite: true,
            native_lineage: false,
        }));
        true
    }

    /// Start a write that will adopt its receipt. The snapshot retains the full
    /// dirty state for serialization. Future edits mark the live workbook again.
    /// Failed writes must restore the original dirty state. A standalone export
    /// uses an ordinary clone because it never adopts a receipt.
    pub fn begin_save_snapshot(&mut self) -> Self {
        let snapshot = self.clone();
        self.dirty = false;
        snapshot
    }

    /// Clear workbook and per-sheet dirty flags after installing a clean host snapshot
    /// whose on-disk digest matches `self`'s bound package revision.
    pub fn clear_clean_snapshot_dirty_flags(&mut self) {
        self.dirty = false;
        self.names_dirty = false;
        self.protection_dirty = false;
        self.file_sharing_dirty = false;
        self.active_sheet_dirty = false;
        self.cell_images_dirty = false;
        for dst in &mut self.sheets {
            dst.edited = false;
            dst.styles_dirty = false;
            dst.row_styles_dirty = false;
            dst.col_styles_dirty = false;
            dst.merges_dirty = false;
            dst.cf_dirty = false;
            dst.dv_dirty = false;
            dst.notes_dirty = false;
            dst.threads_dirty = false;
            dst.freeze_dirty = false;
            dst.layout_dirty = false;
            dst.scenarios_dirty = false;
            dst.ignored_errors_dirty = false;
            dst.outline_pr_dirty = false;
            dst.filter_dirty = false;
            dst.page_dirty = false;
            dst.charts_dirty = false;
            dst.tab_color_dirty = false;
            dst.tables_dirty = false;
            dst.protect_dirty = false;
            dst.protected_ranges_dirty = false;
            dst.rich_dirty = false;
            dst.hyperlinks_dirty = false;
            dst.sparklines_dirty = false;
            dst.textboxes_dirty = false;
            dst.foreign_anchors_dirty = false;
            dst.pictures_dirty = false;
            dst.hidden_dirty = false;
            dst.view_dirty = false;
        }
    }

    pub fn new_blank() -> Self {
        Self {
            cell_images: Default::default(),
            cell_image_catalog: Default::default(),
            retired_cell_images: Default::default(),
            cell_images_dirty: false,
            save_compaction: Default::default(),
            dropped_pic_anchors: Default::default(),
            load_incomplete: false,
            has_vba: false,
            names: Vec::new(),
            hidden_names: std::collections::BTreeSet::new(),
            sources: Vec::new(),
            links: Vec::new(),
            links_removed: false,
            pivot_shifts: Vec::new(),
            committed_shifts: Default::default(),
            pivot_cache_base: Default::default(),
            pivot_session: Default::default(),
            names_dirty: false,
            pivot_calc_fields: Vec::new(),
            pivots: Vec::new(),
            external_pivots: Vec::new(),
            retired_external_pivots: Vec::new(),
            pivots_removed_parts: Vec::new(),
            sheets: vec![Sheet::new_blank("Sheet1")],
            path: None,
            draft_title: None,
            base_package: None,
            decrypted: None,
            encryption: None,
            source_encryption: None,
            host_has_open_password: false,
            xlsb_source: None,
            xlsb_baseline: None,
            package_revision: Default::default(),
            biff8_source: None,
            biff8_row_ops: Vec::new(),
            biff8_unmodeled_objects: Vec::new(),
            biff8_source_file_sharing: None,
            document_signature_source: None,
            office_source:None,
            protection: None,
            protection_dirty: false,
            file_sharing: None,
            file_sharing_dirty: false,
            date_system: DateSystem::D1900,
            compatibility_version: 2,
            calc_manual: false,
            precision_as_displayed: false,
            calc_iterate: false,
            calc_max_iterations: 100,
            calc_max_change: 0.001,
            calc_pending: false,
            calc_pending_sheets: std::collections::BTreeSet::new(),
            runtime_cycle_cells: std::collections::HashSet::new(),
            runtime_cycle_cells_valid: false,
            recalc_cell_revs: Vec::new(),
            dirty: false,
            chart_edits: Vec::new(),
            audit: crate::audit::WorkbookAudit::default(),
            active_sheet: None,
            active_sheet_dirty: false,
            coord_epoch: 0,
            styles: crate::style::StyleTable::new(),
        }
    }

    /// Lightweight snapshot for background data validation (`find_invalid`) on `target_sheet`.
    ///
    fn clone_for_eval_scoped(
        &self,
        target_sheet: usize,
        include_other_sheets: bool,
        include_pivots: bool,
    ) -> Self {
        let mut snap = Self::new_blank();
        snap.styles = self.styles.clone();
        snap.names = self.names.clone();
        snap.links = self.links.clone();
        snap.path = self.path.clone();
        snap.cell_images = self.cell_images.clone();
        snap.date_system = self.date_system;
        snap.compatibility_version = self.compatibility_version;
        snap.precision_as_displayed = self.precision_as_displayed;
        snap.calc_manual = self.calc_manual;
        snap.calc_pending = self.calc_pending;
        snap.calc_pending_sheets = self.calc_pending_sheets.clone();
        snap.runtime_cycle_cells = self.runtime_cycle_cells.clone();
        snap.runtime_cycle_cells_valid = self.runtime_cycle_cells_valid;
        snap.calc_iterate = self.calc_iterate;
        snap.calc_max_iterations = self.calc_max_iterations;
        snap.calc_max_change = self.calc_max_change;
        snap.coord_epoch = self.coord_epoch;
        if include_pivots {
            snap.pivots = self.pivots.clone();
            snap.external_pivots = self.external_pivots.clone();
        }
        snap.sheets = self
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if i == target_sheet {
                    s.validation_snapshot(true)
                } else if include_other_sheets {
                    s.validation_snapshot(false)
                } else {
                    let mut stub = Sheet::new(&s.name);
                    stub.identity = s.identity;
                    stub
                }
            })
            .collect();
        snap
    }

    /// Lightweight snapshot for background data validation on `target_sheet`.
    /// Shares `Arc` CoW `Store` / `StyleTable` / `Merges` / `HiddenIndices` / `cell_images` in O(1)
    /// and skips heavy non-validation objects (`pivots` unless requested via
    /// [`Self::clone_for_validation_with_pivots`], `charts`, `pictures`, `textboxes`, `threads`,
    /// `cf`, `notes`, `scenarios`). When `include_other_sheets` is `false`, non-target sheets are
    /// replaced by lightweight empty name-preserving stubs so cross-sheet metadata is not cloned.
    pub fn clone_for_validation_scoped(&self, target_sheet: usize, include_other_sheets: bool) -> Self {
        self.clone_for_eval_scoped(target_sheet, include_other_sheets, false)
    }

    /// Same as [`Self::clone_for_validation_scoped`], optionally retaining `pivots` and
    /// `external_pivots` when a validation formula may invoke `GETPIVOTDATA`.
    pub fn clone_for_validation_with_pivots(
        &self,
        target_sheet: usize,
        include_other_sheets: bool,
        include_pivots: bool,
    ) -> Self {
        self.clone_for_eval_scoped(target_sheet, include_other_sheets, include_pivots)
    }

    /// Lightweight snapshot for background data validation on `target_sheet` (including all
    /// sheets' CoW cell stores for cross-sheet references, while omitting heavy non-validation objects).
    pub fn clone_for_validation(&self, target_sheet: usize) -> Self {
        self.clone_for_validation_scoped(target_sheet, true)
    }

    /// Lightweight snapshot for background formula / what-if recalculation (Goal Seek, Scenario
    /// Summary, Data Table): shares all sheets' CoW cell/style/table/image/pivot data needed by
    /// formula evaluation (`GETPIVOTDATA`, `IMAGE`/`DISPIMG`, spill recalc flags) while skipping
    /// non-calculation presentation objects (`charts`, `pictures`, `textboxes`, `threads`, `cf`,
    /// `notes`, `scenarios`, `sparklines`, `dv`).
    pub fn clone_for_calc(&self) -> Self {
        self.clone_for_eval_scoped(usize::MAX, true, true)
    }

    /// Lightweight snapshot for background recalculation (`CalculatedSnapshot` /
    /// [`Sheet::take_calculation`]): preserves all formula evaluation fields plus per-sheet
    /// `cleared` journals (O(1) `Arc` clone) and `displayed_precision_rev`, while omitting
    /// heavy non-calculation presentation metadata (`cf`, `dv`, `charts`, `pictures`,
    /// `textboxes`, `threads`, `notes`, `hyperlinks`, `rich`, `scenarios`, `sparklines`,
    /// `sources`).
    pub fn clone_for_bg_recalc(&self) -> Self {
        let mut snap = self.clone_for_calc();
        for (dst, src) in snap.sheets.iter_mut().zip(&self.sheets) {
            dst.cleared = src.cleared.clone();
            dst.displayed_precision_rev = src.displayed_precision_rev;
        }
        snap
    }

    /// Monotonic coordinate/sheet-layout epoch for cache invalidation and stale-work detection.
    #[inline]
    pub fn coord_epoch(&self) -> u64 {
        self.coord_epoch
    }

    /// Excel 规划求解（Solver）保存在工作表作用域下的隐藏定义名称（`solver_*`）。
    #[inline]
    pub fn is_solver_hidden_name(name: &str, scope: Option<usize>) -> bool {
        scope.is_some()
            && name
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("solver_"))
    }

    /// 判断定义名称是否应以 `hidden="1"` 写出并在名称管理器中隐藏。
    #[inline]
    pub fn is_name_hidden(&self, name: &str, scope: Option<usize>) -> bool {
        Self::is_solver_hidden_name(name, scope)
            || self.hidden_names.contains(&(name.to_ascii_lowercase(), scope))
    }

    /// 显式标记一个定义名称为 `hidden="1"`。
    #[inline]
    pub fn mark_name_hidden(&mut self, name: &str, scope: Option<usize>) {
        self.hidden_names.insert((name.to_ascii_lowercase(), scope));
    }

    /// Advance the monotonic coordinate/sheet-layout epoch.
    #[inline]
    pub(crate) fn bump_coord_epoch(&mut self) {
        self.coord_epoch = self.coord_epoch.wrapping_add(1);
        self.runtime_cycle_cells.clear();
        self.runtime_cycle_cells_valid = false;
    }

    /// 返回指定工作表上运行期命中的循环引用坐标（按行列排序）。
    pub fn runtime_cycles_on_sheet(&self, sheet_idx: usize) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = self
            .runtime_cycle_cells
            .iter()
            .filter_map(|&(si, r, c)| (si == sheet_idx).then_some((r, c)))
            .collect();
        out.sort_unstable();
        out
    }

    /// 从后台重算结果工作簿采纳运行期循环引用集合与有效标记。
    pub fn adopt_runtime_cycles(&mut self, from: &Workbook) {
        self.runtime_cycle_cells = from.runtime_cycle_cells.clone();
        self.runtime_cycle_cells_valid = from.runtime_cycle_cells_valid;
    }

    /// 日期序列 ↔ 日历日期都走这里，避免各处各写一套 1462
    pub fn date_to_serial(&self, y: i32, m: u32, d: u32) -> Option<f64> {
        crate::formula::date_to_serial_in(self.date_system, y, m, d)
    }
    pub fn serial_to_date(&self, serial: f64) -> Option<(i32, u32, u32)> {
        crate::formula::serial_to_date_in(self.date_system, serial)
    }

    pub fn sheet(&self, idx: usize) -> &Sheet {
        &self.sheets[idx.min(self.sheets.len() - 1)]
    }

    /// 面向用户界面的统一单元格展示文本入口（自动套用单元格数字/日期格式与工作簿日期体系）。
    pub fn display_cell(&self, sheet_idx: usize, row: u32, col: u32) -> String {
        let Some(sh) = self.sheets.get(sheet_idx) else {
            return String::new();
        };
        crate::style::format_cell_display(sh, &self.styles, self.date_system, row, col)
    }

    /// 工作表受保护且单元格样式标记为隐藏公式时返回 `true`。
    #[inline]
    pub fn is_formula_hidden(&self, sheet_idx: usize, row: u32, col: u32) -> bool {
        self.sheets
            .get(sheet_idx)
            .is_some_and(|sh| sh.is_formula_hidden(&self.styles, row, col))
    }

    pub fn sheet_mut(&mut self, idx: usize) -> &mut Sheet {
        let i = idx.min(self.sheets.len() - 1);
        &mut self.sheets[i]
    }

    pub fn take_reorder_changes(&mut self, idx: usize, result: &mut Sheet) {
        self.sheet_mut(idx).take_reorder_changes(result);
    }

    /// 原子替换指定工作表的形状/文本框列表，并标记 `textboxes_dirty`，返回替换前的快照。
    pub fn replace_sheet_textboxes(
        &mut self,
        idx: usize,
        next: Vec<crate::textbox::TextBox>,
    ) -> Option<Vec<crate::textbox::TextBox>> {
        let sh = self.sheets.get_mut(idx)?;
        if sh.textboxes == next {
            return None;
        }
        let before = std::mem::replace(&mut sh.textboxes, next);
        sh.textboxes_dirty = true;
        Some(before)
    }

    /// 拖拽/滑块交互期间原地预览形状列表（标记 `textboxes_dirty`，松手时再统一入撤销栈）。
    pub fn preview_sheet_textboxes(&mut self, idx: usize, next: Vec<crate::textbox::TextBox>) {
        if let Some(sh) = self.sheets.get_mut(idx) {
            if sh.textboxes != next {
                sh.textboxes = next;
                sh.textboxes_dirty = true;
            }
        }
    }

    /// 协作房间拖拽/滑块实时预览形状列表：仅更新内存几何，不置 `textboxes_dirty`/`wb.dirty`；
    /// 松手时先恢复拖动前快照再提交权威房间事务，保证拒绝/取消零脏标副作用。
    pub fn preview_sheet_textboxes_transient(
        &mut self,
        idx: usize,
        next: Vec<crate::textbox::TextBox>,
    ) {
        if let Some(sh) = self.sheets.get_mut(idx)
            && sh.textboxes != next
        {
            sh.textboxes = next;
        }
    }

    /// 协作房间拖拽/缩放/旋转实时预览图表列表：仅更新内存几何，不置 `charts_dirty`/`wb.dirty`。
    pub fn preview_sheet_charts(&mut self, idx: usize, next: SharedList<crate::charts::Chart>) {
        if let Some(sh) = self.sheets.get_mut(idx)
            && sh.charts != next
        {
            sh.charts = next;
        }
    }

    /// 替换指定工作表的图表列表并标记 `charts_dirty`（供本地图表事务提交路径复用）。
    pub fn apply_sheet_charts(&mut self, idx: usize, next: SharedList<crate::charts::Chart>) {
        if let Some(sh) = self.sheets.get_mut(idx) {
            sh.charts = next;
            sh.charts_dirty = true;
        }
    }

    /// 协作房间拖拽/缩放/旋转实时预览浮动图片列表：仅更新内存几何，不置 `pictures_dirty`/`wb.dirty`。
    pub fn preview_sheet_pictures(&mut self, idx: usize, next: Vec<crate::pic::Picture>) {
        if let Some(sh) = self.sheets.get_mut(idx)
            && sh.pictures != next
        {
            sh.pictures = next;
        }
    }

    /// 批量应用行高及自动行高归属变更（供自动换行、自适应行高、列宽联动与手动调高复用），
    /// 同步维护 `rows`、`auto_row_heights`、`layout_dirty` 与 `display_style_revision`，
    /// 返回可接入 `UndoStack::attach_row_heights` 或 `MetaEdit` 的有序变更记录。
    pub fn apply_row_height_changes(
        &mut self,
        sheet: usize,
        updates: &[(u32, f32, bool)],
    ) -> Vec<crate::undo::RowHeightChange> {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return Vec::new();
        };
        if updates.is_empty() {
            return Vec::new();
        }
        let def = sh.rows.default_size();
        let mut out = Vec::with_capacity(updates.len());
        let mut height_batch: Vec<(u32, f32)> = Vec::with_capacity(updates.len());
        let mut seen = std::collections::HashSet::with_capacity(updates.len());
        for &(r, target_h, target_auto) in updates {
            if r >= crate::sync::MAX_ROWS || !seen.insert(r) {
                continue;
            }
            let before_opt = sh.rows.custom_size_at(r);
            let before_h = before_opt.unwrap_or(def);
            let before_auto = sh.auto_row_heights.contains(&r);
            let h = target_h.clamp(4.0, 409.0);
            let after_is_def = (h - def).abs() < 0.01;
            let after_opt = (!after_is_def).then_some(h);
            let after_auto = target_auto && after_opt.is_some();
            if (h - before_h).abs() <= 0.01 && before_auto == after_auto {
                continue;
            }
            height_batch.push((r, if after_is_def { def } else { h }));
            if after_auto {
                sh.auto_row_heights.insert(r);
            } else {
                sh.auto_row_heights.remove(&r);
            }
            out.push(crate::undo::RowHeightChange {
                row: r,
                before: before_opt,
                after: after_opt,
                before_auto,
                after_auto,
            });
        }
        if !height_batch.is_empty() {
            sh.rows.set_many(height_batch);
        }
        if !out.is_empty() {
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
        }
        out
    }

    /// 批量设置指定行的自动行高归属标记，返回 `(row, before_auto, after_auto)` 变更列表以供 `MetaEdit::row_height_auto` 撤销/重做。
    pub fn set_rows_auto_height(
        &mut self,
        sheet: usize,
        rows: impl IntoIterator<Item = u32>,
        auto: bool,
    ) -> Vec<(u32, bool, bool)> {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for r in rows {
            if r >= crate::sync::MAX_ROWS {
                continue;
            }
            let before = sh.auto_row_heights.contains(&r);
            let after = auto && sh.rows.custom_size_at(r).is_some();
            if before == after {
                continue;
            }
            if after {
                sh.auto_row_heights.insert(r);
            } else {
                sh.auto_row_heights.remove(&r);
            }
            out.push((r, before, after));
        }
        out
    }

    /// 清除指定闭区间内所有行的自动行高标记（供“行高”对话框等大范围手动设定复用），
    /// 仅返回实际从自动变为手动的行（在 `record_limit` 内记录撤销差异，避免整表百万行爆内存）。
    pub fn clear_auto_row_heights_in_ranges(
        &mut self,
        sheet: usize,
        ranges: &[(u32, u32)],
        record_limit: usize,
    ) -> Vec<(u32, bool, bool)> {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return Vec::new();
        };
        if sh.auto_row_heights.is_empty() {
            return Vec::new();
        }
        let mut diffs = Vec::new();
        for &(lo, hi) in ranges {
            if lo > hi {
                continue;
            }
            if diffs.len() < record_limit {
                for &(a, b) in sh.auto_row_heights.intervals() {
                    if b < lo {
                        continue;
                    }
                    if a > hi {
                        break;
                    }
                    for r in a.max(lo)..=b.min(hi) {
                        diffs.push((r, true, false));
                        if diffs.len() >= record_limit {
                            break;
                        }
                    }
                    if diffs.len() >= record_limit {
                        break;
                    }
                }
            }
            sh.auto_row_heights.remove_range(lo, hi);
        }
        diffs
    }

    /// Lightweight COW snapshot for background AutoFilter metadata/cascading workers when
    /// conditional-formatting rules require formula evaluation (including cross-sheet refs,
    /// defined names, and structured table references). Shares cell/style pages via `Arc`.
    pub fn filter_cf_snapshot(&self, sheet_idx: usize) -> Self {
        let mut wb = Self::new_blank();
        wb.date_system = self.date_system;
        wb.styles = self.styles.clone();
        wb.names = self.names.clone();
        wb.sheets = self
            .sheets
            .iter()
            .enumerate()
            .map(|(i, sh)| {
                let mut snap = sh.search_snapshot();
                if !sh.tables.is_empty() {
                    snap.tables = sh.tables.clone();
                }
                if i == sheet_idx {
                    snap.cf = sh.cf.clone();
                    snap.hidden_rows = sh.hidden_rows.clone();
                    snap.in_place_advanced_filter = sh.in_place_advanced_filter;
                    snap.hidden_rows_user = sh.hidden_rows_user.clone();
                    if !sh.merges.is_empty() {
                        snap.merges = sh.merges.clone();
                    }
                }
                snap
            })
            .collect();
        wb
    }
}

/// Descriptor of the on-disk OOXML package backing a `Workbook`'s lazy media parts,
/// safe to pass to background host media workers without cloning the `Workbook`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPackageSource {
    pub path: PathBuf,
    pub enc_password: Option<String>,
}

/// The packages a workbook's unloaded parts can be read from, in the order they are tried.
/// Independent of the `Workbook`, so opening them can happen on a worker.
#[derive(Clone)]
pub struct MediaPackages {
    office: Option<std::sync::Arc<crate::office_compat::Source>>,
    decrypted: Option<PathBuf>,
    path: Option<PathBuf>,
    base: Option<std::sync::Arc<BasePackage>>,
    password: Option<String>,
    /// The version of `path` this workbook was read from.
    opened: Option<PackageSource>,
}

/// Tells whether two [`MediaPackages`] name the same files, without keeping temporary ones alive.
#[derive(Clone)]
pub struct MediaPackagesId {
    office: std::sync::Weak<crate::office_compat::Source>,
    decrypted: Option<PathBuf>,
    path: Option<PathBuf>,
    base: std::sync::Weak<BasePackage>,
    password: Option<String>,
    opened: std::sync::Weak<BasePackage>,
}

impl PartialEq for MediaPackagesId {
    fn eq(&self, other: &Self) -> bool {
        self.office.ptr_eq(&other.office)
            && self.base.ptr_eq(&other.base)
            && self.opened.ptr_eq(&other.opened)
            && self.decrypted == other.decrypted
            && self.path == other.path
            && self.password == other.password
    }
}

impl MediaPackages {
    pub fn id(&self) -> MediaPackagesId {
        MediaPackagesId {
            office: self.office.as_ref().map(std::sync::Arc::downgrade).unwrap_or_default(),
            decrypted: self.decrypted.clone(),
            path: self.path.clone(),
            base: self.base.as_ref().map(std::sync::Arc::downgrade).unwrap_or_default(),
            password: self.password.clone(),
            opened: self.opened.as_ref().map(|s| std::sync::Arc::downgrade(&s.preserved)).unwrap_or_default(),
        }
    }

    /// Whether there is no package at all, as in a workbook that was never saved.
    pub fn is_empty(&self) -> bool {
        self.office.is_none()
            && self.decrypted.is_none()
            && self.path.is_none()
            && self.base.is_none()
    }

    /// Open the first readable package. Reads the disk, and may decrypt or wait for a copy
    /// that is still being written.
    pub fn open(&self) -> Option<crate::pic::MediaZipSource> {
        use crate::pic::MediaZipSource;
        // Part names only mean something in the version they were read from. Another program may
        // have replaced the file at `path` since, reusing the same names for other pictures.
        let opened = self.opened.as_ref().map(|source| {
            source.preserved.ready_path().or_else(|| {
                let now = crate::xlsx::SaveTarget::capture(&source.path).ok()?.expected_digest();
                (now.is_some() && now == source.wait_digest()).then(|| source.path.clone())
            })
        });
        let path = match &opened {
            Some(version) => version.as_deref(),
            None => self.path.as_deref(),
        };
        let plain = [
            self.office.as_ref().and_then(|s| s.normalized_path()),
            self.decrypted.as_deref(),
            path,
        ];
        if let Some(src) = plain.into_iter().flatten().find_map(MediaZipSource::open_file) {
            return Some(src);
        }
        let password = self.password.as_deref();
        if let Some(path) = self.base.as_ref().and_then(|b| b.ready_path())
            && let Some(src) = MediaZipSource::open_path_with_optional_password(&path, password)
        {
            return Some(src);
        }
        MediaZipSource::open_encrypted_ole(path?, password?)
    }

    /// Look for `parts` in the package. The drawings are read only for names it does not contain.
    pub fn find_pictures(&self, parts: &std::collections::BTreeSet<String>) -> PackagePictures {
        let Some(mut src) = self.open() else {
            return PackagePictures { opened: false, stored: Default::default(), linked: None };
        };
        let stored = src.part_names();
        let linked = parts.iter().any(|part| !stored.contains(part)).then(|| {
            let mut linked = std::collections::HashSet::new();
            for rels in &stored {
                let Some(drawing) = rels
                    .strip_prefix("xl/drawings/_rels/")
                    .and_then(|name| name.strip_suffix(".rels"))
                else {
                    continue;
                };
                let xml = src
                    .read_part(rels, 16 << 20)
                    .and_then(|b| Some(crate::xlsx::patch_xml_text(&b, rels).ok()?.into_owned()));
                if let Some(xml) = xml {
                    let drawing = format!("xl/drawings/{drawing}");
                    linked.extend(crate::pic_write::image_parts(&xml, &drawing).into_values());
                }
            }
            linked
        });
        PackagePictures { opened: true, stored, linked }
    }
}

/// What [`MediaPackages::find_pictures`] saw, able to answer for other pictures later.
pub struct PackagePictures {
    opened: bool,
    stored: std::collections::HashSet<String>,
    /// Names the drawings link to, whether or not the package contains them. Read on demand.
    linked: Option<std::collections::HashSet<String>>,
}

impl PackagePictures {
    pub fn package_opened(&self) -> bool {
        self.opened
    }

    /// Whether saving can take this picture from the package. `None` when the drawings, not read
    /// so far, have to tell.
    pub fn holds(&self, part: &str) -> Option<bool> {
        if !self.opened {
            return Some(false);
        }
        if self.stored.contains(part) {
            return Some(true);
        }
        self.linked.as_ref().map(|linked| linked.contains(part))
    }
}

/// Read-only snapshot of all picture and `cell_images` media references in a `Workbook`
/// for populating a host-side room media whitelist without mutating `Workbook`.
#[derive(Clone, Debug, Default)]
pub struct WorkbookMediaRefs {
    /// In-memory picture and `cell_images` payloads keyed by content SHA-256 digest (`Arc`-shared).
    pub in_memory: std::collections::BTreeMap<[u8; 32], std::sync::Arc<Vec<u8>>>,
    /// Unique disk-backed picture part names (`pic.data.is_none()`).
    pub disk_picture_parts: std::collections::BTreeSet<String>,
    /// Backing on-disk package source for `disk_picture_parts`, if any.
    pub package_source: Option<MediaPackageSource>,
}

impl Workbook {
    /// The package version at `path` that unloaded parts refer to. A room save made elsewhere
    /// moves the file on without this workbook's own copy, so the path stays in charge there.
    fn opened_package(&self) -> Option<&PackageSource> {
        self.package_revision
            .template(Some(self.path.as_deref()?))
            .filter(|source| source.delegated.is_none())
    }

    /// Resolve the on-disk OOXML archive backing lazy media parts in save-precedence order:
    /// `office_source.normalized_path` → `decrypted` → `path` → `base_package`.
    ///
    /// Strictly zero filesystem `stat()` / `exists()` I/O so callers on the UI thread (such as
    /// [`Self::collect_media_refs`] and [`CellShiftOverlay::apply_to`]) never block on SMB paths;
    /// background workers handle missing/unreadable files when opening [`MediaZipSource`].
    pub fn media_package_source(&self) -> Option<MediaPackageSource> {
        if let Some(path) = self
            .office_source
            .as_ref()
            .and_then(|s| s.normalized_path())
        {
            return Some(MediaPackageSource {
                path: path.to_path_buf(),
                enc_password: None,
            });
        }
        if let Some(path) = self.decrypted.as_ref() {
            return Some(MediaPackageSource {
                path: path.clone(),
                enc_password: None,
            });
        }
        let enc_password = self
            .source_encryption
            .as_ref()
            .or(self.encryption.as_ref())
            .map(|e| e.password.clone());
        if let Some(path) = self.path.as_ref() {
            let opened = self.opened_package().filter(|s| s.preserved.is_ready_nonblocking());
            return Some(MediaPackageSource {
                path: opened.map_or_else(|| path.clone(), |s| s.preserved.path.clone()),
                enc_password,
            });
        }
        self.base_package
            .as_ref()
            .filter(|b| b.is_ready_nonblocking())
            .map(|b| MediaPackageSource {
                path: b.path.clone(),
                enc_password,
            })
    }

    /// Open a reusable single-open `MediaZipSource` for batch-indexing or batch-reading media parts
    /// (plain ZIP, `decrypted`, `office_source`, `base_package`, or once-decrypted encrypted OLE).
    pub fn open_media_zip_source(&self) -> Option<crate::pic::MediaZipSource> {
        self.media_packages().open()
    }

    /// The packages holding this workbook's unloaded parts, for a worker to open. Reads nothing.
    pub fn media_packages(&self) -> MediaPackages {
        MediaPackages {
            office: self.office_source.clone(),
            decrypted: self.decrypted.clone(),
            path: self.path.clone(),
            base: self.base_package.clone(),
            opened: self.opened_package().cloned(),
            password: self
                .source_encryption
                .as_ref()
                .or(self.encryption.as_ref())
                .map(|e| e.password.clone()),
        }
    }

    /// Part names of the floating pictures whose bytes are not in memory. Reads nothing.
    pub fn unloaded_picture_parts(&self) -> impl Iterator<Item = &str> {
        self.sheets
            .iter()
            .flat_map(|sh| &sh.pictures)
            .filter(|pic| pic.data.is_none())
            .map(|pic| pic.part.as_str())
    }

    /// 读取浮动图片的原始字节：优先内存 `pic.data`，其次普通 `.xlsx`/解密缓存/基准包 ZIP，最后尝试使用当前打开密码解密加密 OLE 容器。
    pub fn read_picture_bytes(&self, pic: &crate::pic::Picture) -> Option<Vec<u8>> {
        if let Some(data) = &pic.data {
            return Some(data.as_ref().clone());
        }
        const LOCAL_READ_LIMIT: usize = 256 * 1024 * 1024;
        let mut src = self.open_media_zip_source()?;
        src.read_part(&pic.part, LOCAL_READ_LIMIT)
    }

    /// Compute SHA-256 digests and byte lengths for all floating picture parts in this workbook
    /// using at most one ZIP open / one OLE decryption (O(1) streaming RAM for disk parts).
    pub fn index_picture_media_digests(
        &self,
    ) -> std::collections::BTreeMap<String, crate::pic::MediaDigest> {
        let max_bytes = crate::sync::MAX_MEDIA_ASSET_BYTES;
        let mut digests = std::collections::BTreeMap::new();
        let mut disk_parts = std::collections::BTreeSet::new();
        for sh in &self.sheets {
            for pic in &sh.pictures {
                if !crate::pic::valid_media_part(&pic.part) {
                    continue;
                }
                if let Some(data) = &pic.data {
                    if !data.is_empty() && (data.len() as u64) <= max_bytes {
                        digests
                            .entry(pic.part.clone())
                            .or_insert_with(|| crate::pic::MediaDigest::of_bytes(data));
                    }
                } else {
                    disk_parts.insert(pic.part.clone());
                }
            }
        }
        disk_parts.retain(|p| !digests.contains_key(p));
        if !disk_parts.is_empty()
            && let Some(mut src) = self.open_media_zip_source()
        {
            digests.extend(src.index_parts(&disk_parts, max_bytes));
        }
        digests
    }

    /// Collect all in-memory picture & `cell_images` blobs plus disk-backed picture part names
    /// in zero disk I/O for seeding a host-side room media catalog.
    pub fn collect_media_refs(&self) -> WorkbookMediaRefs {
        let max_bytes = crate::sync::MAX_MEDIA_ASSET_BYTES;
        let mut out = WorkbookMediaRefs::default();
        for sh in &self.sheets {
            for pic in &sh.pictures {
                if let Some(data) = &pic.data {
                    if !data.is_empty() && (data.len() as u64) <= max_bytes {
                        let d = crate::pic::MediaDigest::of_bytes(data);
                        out.in_memory
                            .entry(d.sha256)
                            .or_insert_with(|| std::sync::Arc::clone(data));
                    }
                } else if crate::pic::valid_media_part(&pic.part) {
                    out.disk_picture_parts.insert(pic.part.clone());
                }
            }
        }
        for img in self.cell_images.values() {
            if !img.data.is_empty() && (img.data.len() as u64) <= max_bytes {
                let d = crate::pic::MediaDigest::of_bytes(&img.data);
                out.in_memory
                    .entry(d.sha256)
                    .or_insert_with(|| std::sync::Arc::clone(&img.data));
            }
        }
        if !out.disk_picture_parts.is_empty() {
            out.package_source = self.media_package_source();
        }
        out
    }

    /// Attach downloaded media bytes (`Arc`-shared) to all floating pictures matching any part in `parts`.
    /// Returns the number of `Picture` instances hydrated or updated.
    pub fn hydrate_picture_parts(
        &mut self,
        parts: &[String],
        bytes: std::sync::Arc<Vec<u8>>,
    ) -> usize {
        if parts.is_empty() || bytes.is_empty() {
            return 0;
        }
        let mut hydrated = 0usize;
        for sh in &mut self.sheets {
            let mut sheet_touched = false;
            for pic in &mut sh.pictures {
                if parts.iter().any(|p| p == &pic.part) {
                    let already_same = pic
                        .data
                        .as_ref()
                        .is_some_and(|cur| std::sync::Arc::ptr_eq(cur, &bytes) || **cur == *bytes);
                    if !already_same {
                        pic.data = Some(std::sync::Arc::clone(&bytes));
                        sheet_touched = true;
                        hydrated += 1;
                    }
                }
            }
            if sheet_touched {
                sh.pictures_dirty = true;
            }
        }
        hydrated
    }

    /// Insert or update a downloaded WPS `DISPIMG` cell image asset into this workbook.
    /// Returns `true` if `wb.cell_images` or `wb.cell_image_catalog` changed.
    pub fn hydrate_cell_image(
        &mut self,
        id: String,
        img: crate::cell_images::CellImage,
    ) -> bool {
        if !crate::cell_images::valid_asset(&id, &img) {
            return false;
        }
        self.retired_cell_images.remove(&id);
        let cat_added = self.cell_image_catalog.insert(id.clone());
        let changed = self.cell_images.get(&id).is_none_or(|cur| *cur != img);
        if changed {
            self.cell_images.insert(id, img);
        }
        changed || cat_added
    }

    /// Return deduplicated floating picture part names that currently lack both in-memory bytes
    /// and a local backing entry in the workbook's on-disk OOXML package.
    /// Pictures the opened package itself names without containing them (Excel leaves such links
    /// behind) are not missing: nobody can send them, and saving keeps the link as it is.
    pub fn unhydrated_picture_parts(&self) -> Vec<String> {
        let mut parts: std::collections::BTreeSet<String> =
            self.unloaded_picture_parts().map(str::to_owned).collect();
        if !parts.is_empty() {
            let found = self.media_packages().find_pictures(&parts);
            parts.retain(|part| found.holds(part) != Some(true));
        }
        parts.into_iter().collect()
    }

    /// Remove any floating pictures that lack both in-memory bytes and a local backing package part
    /// (used for explicit fail-closed takeover when a disconnected host leaves unreachable media),
    /// adjusting coupled `chart.picture_depth` indices so z-order invariants stay intact.
    pub fn strip_unhydrated_remote_pictures(&mut self) -> usize {
        let missing: std::collections::HashSet<String> =
            self.unhydrated_picture_parts().into_iter().collect();
        self.strip_unloaded_picture_parts(&missing)
    }

    /// Apply the same omissions to a save snapshot and its matching live document without
    /// reading the package a second time. An image that has since received its bytes is kept.
    pub fn strip_unloaded_picture_parts(&mut self, missing: &std::collections::HashSet<String>) -> usize {
        if missing.is_empty() {
            return 0;
        }
        let mut stripped = 0usize;
        for sh in &mut self.sheets {
            let mut keep_indices = Vec::with_capacity(sh.pictures.len());
            let mut next_pics = Vec::with_capacity(sh.pictures.len());
            for (idx, pic) in sh.pictures.iter().enumerate() {
                if pic.data.is_none() && missing.contains(&pic.part) {
                    stripped += 1;
                } else {
                    keep_indices.push(idx);
                    next_pics.push(pic.clone());
                }
            }
            if next_pics.len() != sh.pictures.len() {
                // Remap `chart.picture_depth` so charts keep their relative z-order above surviving pictures.
                let mut charts_touched = false;
                let mut charts = sh.charts.to_vec();
                for ch in &mut charts {
                    if ch.picture_depth != usize::MAX {
                        let new_depth = keep_indices
                            .iter()
                            .take_while(|&&old_idx| old_idx < ch.picture_depth)
                            .count();
                        if new_depth != ch.picture_depth {
                            ch.picture_depth = new_depth;
                            charts_touched = true;
                        }
                    }
                }
                if charts_touched {
                    sh.charts = charts.into();
                    sh.charts_dirty = true;
                }
                sh.pictures = next_pics;
                sh.pictures_dirty = true;
            }
        }
        stripped
    }
}

impl Workbook {

    /// 应用宿主委托保存广播的 OOXML 图表保存回执：
    /// 仅为当前 `part.is_empty()` 的新建图表回填 `(part, drawing)` 并清理已落盘的 `deleted_charts`，
    /// 按工作表名定位且永不覆盖已有 `part`。
    /// 仅当 `clear_content_dirty == true`（本次保存水位完全覆盖本地修改）时才清除 `ch.content_dirty`；
    /// 若存在保存发起后的并发图表内容编辑，保留 `ch.content_dirty = true` 以免成员接管保存时静默丢失内容修改。
    pub fn apply_ooxml_chart_save_receipt(
        &mut self,
        receipt: &crate::sync::OoxmlChartSaveReceipt,
        clear_content_dirty: bool,
    ) -> bool {
        if !receipt.is_valid() || receipt.is_empty() {
            return false;
        }
        let mut changed = false;
        for (sheet_name, chart_index, part, drawing) in &receipt.assigned_parts {
            let Some(sh) = self.sheets.iter_mut().find(|s| s.name == *sheet_name) else {
                continue;
            };
            if sh.charts.iter().any(|c| c.part == *part) {
                continue;
            }
            if sh
                .charts
                .get(*chart_index)
                .is_some_and(|ch| ch.part.is_empty())
            {
                if let Some(ch) = sh.charts.get_mut(*chart_index)
                    && ch.part.is_empty()
                {
                    ch.part.clone_from(part);
                    ch.drawing.clone_from(drawing);
                    if clear_content_dirty {
                        ch.content_dirty = false;
                    }
                    changed = true;
                }
            }
        }
        for (sheet_name, drawing, part) in &receipt.cleared_deleted {
            let Some(sh) = self.sheets.iter_mut().find(|s| s.name == *sheet_name) else {
                continue;
            };
            let before_len = sh.deleted_charts.len();
            sh.deleted_charts
                .retain(|(d, p)| !(d == drawing && p == part));
            if sh.deleted_charts.len() != before_len {
                changed = true;
            }
        }
        changed
    }

    /// Number of worksheets in the workbook.
    #[inline]
    pub fn sheet_count(&self) -> usize {
        self.sheets.len()
    }

    /// Checked read-only worksheet accessor.
    #[inline]
    pub fn sheet_opt(&self, idx: usize) -> Option<&Sheet> {
        self.sheets.get(idx)
    }

    /// Read-only view of workbook defined names `(name, scope_sheet_idx, formula)`.
    #[inline]
    pub fn defined_names(&self) -> &[(String, Option<usize>, String)] {
        &self.names
    }

    /// Read-only view of workbook external/internal data source bindings.
    #[inline]
    pub fn external_sources(&self) -> &[crate::external::Source] {
        &self.sources
    }

    /// External definitions which are still in the shared OOXML package.
    pub(crate) fn source_external_pivots(&self) -> impl Iterator<Item=&crate::pivot_parse::external::ExternalPivot> {
        self.external_pivots.iter().chain(self.retired_external_pivots.iter()
            .filter(|(p,_)| self.pivots_removed_parts.contains(&p.part))
            .map(|(p,_)| p))
    }

    /// Read-only view of first-class pivot table models.
    #[inline]
    pub fn pivot_tables(&self) -> &[crate::pivot_engine::PivotTableModel] {
        &self.pivots
    }

    pub fn title(&self) -> String {
        if let Some(name) = self
            .path
            .as_deref()
            .and_then(crate::path_norm::file_name_lossy_nfc)
        {
            return name;
        }
        if let Some(draft) = self
            .draft_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let draft_nfc = crate::path_norm::normalize_nfc(draft);
            let lower = draft_nfc.to_ascii_lowercase();
            if lower.ends_with(".xlsx")
                || lower.ends_with(".xlsm")
                || lower.ends_with(".xls")
                || lower.ends_with(".xlsb")
            {
                return draft_nfc.into_owned();
            }
            let ext = if self.has_vba { "xlsm" } else { "xlsx" };
            return format!("{draft_nfc}.{ext}");
        }
        "未命名.xlsx".to_string()
    }

    /// 供「保存 / 另存为」默认文件名使用的基础名（不含扩展名）。
    pub fn save_file_stem(&self) -> &str {
        if let Some(stem) = self
            .path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
        {
            return stem;
        }
        if let Some(draft) = self
            .draft_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for suffix in [".xlsx", ".xlsm", ".xls", ".xlsb", ".et", ".ett"] {
                if draft.len() > suffix.len() {
                    let cut = draft.len() - suffix.len();
                    if draft.is_char_boundary(cut)
                        && draft[cut..].eq_ignore_ascii_case(suffix)
                    {
                        let stem = &draft[..cut];
                        if !stem.is_empty() {
                            return stem;
                        }
                    }
                }
            }
            return draft;
        }
        "未命名"
    }

    /// 同目录磁盘重命名成功后，同步重绑工作簿路径、OOXML 增量基准修订和只读借用包路径。
    pub fn rebind_renamed_path(
        &mut self,
        old_path: &std::path::Path,
        new_path: &std::path::Path,
    ) {
        self.path = Some(new_path.to_path_buf());
        self.draft_title = None;
        self.package_revision.rebind_path(old_path, new_path);
        if let Some(base) = self.base_package.as_ref()
            && !base.owned_temp
            && same_path_lexically(&base.path, old_path)
        {
            self.base_package = Some(BasePackage::borrowed(new_path.to_path_buf()));
        }
        crate::xlsx::invalidate_decrypted_cache_for_path(old_path);
    }

    /// 标记所有公式缓存与当前单元格修订号一致（重算完成后调用），避免保存时多余写出 `fullCalcOnLoad="1"`。
    pub fn mark_recalc_synced(&mut self) {
        if !self.precision_as_displayed {
            // These results keep every digit. Enabling the mode later starts from scratch.
            self.discard_displayed_precision_baseline();
        }
        if !self.calc_manual && !self.calc_pending {
            self.recalc_cell_revs = self.sheets.iter().map(|s| (s.cell_revision(), s.display_style_revision())).collect();
        }
    }

    /// The next displayed-precision calculation must visit the whole workbook. Needed when
    /// calculated results are adopted without the inputs which were rounded for them.
    pub fn discard_displayed_precision_baseline(&mut self) {
        for sheet in &mut self.sheets {
            sheet.displayed_precision_rev = None;
        }
    }

    /// Called after a full calculation, which rounds each input as well as each result.
    pub(crate) fn mark_displayed_precision_synced(&mut self) {
        let displayed = self.precision_as_displayed;
        for sheet in &mut self.sheets {
            sheet.displayed_precision_rev = displayed.then_some(sheet.display_style_revision);
        }
    }

    /// Whether an edit in displayed-precision mode only has to recompute its dependents.
    /// Values read from a file do not qualify until this application has rounded them.
    pub(crate) fn displayed_precision_synced(&self) -> bool {
        self.precision_as_displayed
            && self.sheets.iter().all(|s| s.displayed_precision_rev == Some(s.display_style_revision))
    }

    /// 仅在公式缓存可能过期/缺失时要求 Excel 打开全量重算；若重算已完成且缓存有效则返回 `false`。
    pub fn needs_full_calc_on_load(&self) -> bool {
        if self.calc_manual || !self.sheets.iter().any(|s| s.has_formulas()) {
            return false;
        }
        if self.calc_pending || self.load_incomplete || self.names_dirty {
            return true;
        }
        if self.recalc_cell_revs.len() == self.sheets.len()
            && self
                .sheets
                .iter()
                .zip(&self.recalc_cell_revs)
                .all(|(s, &(cells, styles))| s.cell_revision() == cells
                    && (!self.precision_as_displayed || s.display_style_revision() == styles))
        {
            return false;
        }
        true
    }

    /// Slab-level style remap across every cell in `rect` on `sheet_idx` using `cache` so each
    /// unique `old_style_id` is transformed & interned at most once. Preserves `(locked, hidden)`
    /// bits automatically when the target sheet is protected.
    pub fn remap_sheet_style_rect_cached(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        cache: &mut StyleRemapCache,
        f: &mut impl FnMut(&mut crate::style::CellStyle),
    ) -> bool {
        let preserve_bits = self.sheets[sheet_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];
        sheet.remap_style_rect(rect.0, rect.1, rect.2, rect.3, |old_id| {
            cache.map_preserving_protection(styles, old_id, preserve_bits, f)
        })
    }

    /// Apply an XY edit to normalized disjoint rectangles with a bounded scratch buffer.
    /// Do not use this offline helper when wire entries are needed.
    pub fn apply_disjoint_style_rects_xy(
        &mut self,
        sheet_idx: usize,
        rects: &[crate::transfer::Rect],
        f: &dyn Fn(&mut crate::style::CellStyle, u32, u32),
    ) {
        let mut keys = Vec::with_capacity(4096);
        for &(r1, c1, r2, c2) in rects {
            for r in r1..=r2 {
                for c in c1..=c2 {
                    keys.push((r, c));
                    if keys.len() == 4096 {
                        self.apply_style_coords_xy(sheet_idx, &keys, false, f);
                        keys.clear();
                    }
                }
            }
        }
        if !keys.is_empty() {
            self.apply_style_coords_xy(sheet_idx, &keys, false, f);
        }
    }

    /// Coordinate-aware cell style update across explicit `keys` on `sheet_idx`, returning
    /// `(row, col, before_style, after_style)` wire items when `collect_wire` is true.
    /// Preserves `(locked, hidden)` bits automatically when the target sheet is protected.
    pub fn apply_style_coords_xy(
        &mut self,
        sheet_idx: usize,
        keys: &[(u32, u32)],
        collect_wire: bool,
        mut f: impl FnMut(&mut crate::style::CellStyle, u32, u32),
    ) -> Vec<(u32, u32, crate::style::CellStyle, crate::style::CellStyle)> {
        let preserve_bits = self.sheets[sheet_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];
        let mut wire = if collect_wire {
            Vec::with_capacity(keys.len())
        } else {
            Vec::new()
        };
        for &(r, c) in keys {
            let old = sheet.style_of(r, c);
            let before_st = styles.get(old).clone();
            let mut st = before_st.clone();
            f(&mut st, r, c);
            if preserve_bits {
                (st.locked, st.hidden) = (before_st.locked, before_st.hidden);
            }
            let id = styles.intern_derived(old, st);
            if id == old {
                continue;
            }
            sheet.set_style(r, c, id);
            if collect_wire {
                let after_st = styles.get(id).clone();
                wire.push((r, c, before_st, after_st));
            }
        }
        wire
    }

    /// Clear a cut-source cell's authored value and visual style on a protected sheet while
    /// preserving its original `(locked, hidden)` flags.
    pub fn clear_cell_preserving_protection(
        &mut self,
        sheet_idx: usize,
        row: u32,
        col: u32,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        let old_sid = self.sheets[sheet_idx].style_of(row, col);
        let clear_sid = self.protected_format_id(old_sid, 0, prot_cache);
        let sheet = &mut self.sheets[sheet_idx];
        sheet.set(row, col, Cell::default());
        sheet.set_style(row, col, clear_sid);
    }

    /// Set `(row, col)` to `src_sid` on an already-borrowed `(Sheet, StyleTable)` while
    /// preserving the destination cell's `(locked, hidden)` flags when `protected` is true.
    pub fn apply_cell_style_preserving_protection_on(
        sheet: &mut Sheet,
        styles: &mut crate::style::StyleTable,
        row: u32,
        col: u32,
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) -> u16 {
        let old_sid = sheet.style_of(row, col);
        let eff_sid = styles.protected_format_id(old_sid, src_sid, prot_cache);
        if old_sid != eff_sid {
            sheet.set_style(row, col, eff_sid);
        }
        eff_sid
    }

    /// Slab-level remap of every cell in `rect` to `src_sid` while preserving each destination
    /// cell's original `(locked, hidden)` flags, operating on an already-borrowed `(Sheet, StyleTable)`.
    pub fn apply_style_id_rect_preserving_protection_on(
        sheet: &mut Sheet,
        styles: &mut crate::style::StyleTable,
        rect: (u32, u32, u32, u32),
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        sheet.remap_style_rect(rect.0, rect.1, rect.2, rect.3, |old_id| {
            let old_st = styles.get(old_id);
            crate::transfer::intern_protected_format_id(
                styles,
                old_st.locked,
                old_st.hidden,
                src_sid,
                prot_cache,
            )
        });
    }

    /// Slab-level remap of every cell in `rect` to `src_sid` while preserving each destination
    /// cell's original `(locked, hidden)` flags.
    pub fn apply_style_id_rect_preserving_protection(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        Self::apply_style_id_rect_preserving_protection_on(
            &mut self.sheets[sheet_idx],
            &mut self.styles,
            rect,
            src_sid,
            prot_cache,
        );
    }

    /// Apply uniform style `src_sid` across full-width rows `[r1..=r2]` on an already-borrowed
    /// protected `(Sheet, StyleTable)` while preserving `(locked, hidden)` flags in O(spans + pages).
    pub fn apply_style_id_full_rows_preserving_protection_on(
        sheet: &mut Sheet,
        styles: &mut crate::style::StyleTable,
        r1: u32,
        r2: u32,
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        let max_c = crate::sync::MAX_COLS - 1;
        apply_style_id_full_rows_preserving_protection_inner(
            styles, sheet, r1, r2, max_c, src_sid, prot_cache,
        );
    }

    /// Apply uniform style `src_sid` across full-width rows `[r1..=r2]` on a protected sheet
    /// while preserving every cell's original `(locked, hidden)` flags in O(spans + pages).
    pub fn apply_style_id_full_rows_preserving_protection(
        &mut self,
        sheet_idx: usize,
        r1: u32,
        r2: u32,
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        Self::apply_style_id_full_rows_preserving_protection_on(
            &mut self.sheets[sheet_idx],
            &mut self.styles,
            r1,
            r2,
            src_sid,
            prot_cache,
        );
    }

    /// Apply column-uniform style `col_src(col)` across full-height columns `[c1..=c2]` on an
    /// already-borrowed protected `(Sheet, StyleTable)` while preserving `(locked, hidden)` flags.
    pub fn apply_style_id_full_cols_preserving_protection_on(
        sheet: &mut Sheet,
        styles: &mut crate::style::StyleTable,
        c1: u32,
        c2: u32,
        mut col_src: impl FnMut(u32) -> u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        let max_r = crate::sync::MAX_ROWS - 1;
        apply_style_id_full_cols_preserving_protection_inner(
            styles,
            sheet,
            c1,
            c2,
            max_r,
            &mut col_src,
            prot_cache,
        );
    }

    /// Apply column-uniform style `col_src(col)` across full-height columns `[c1..=c2]` on a
    /// protected sheet while preserving every cell's original `(locked, hidden)` flags in
    /// O(spans + pages).
    pub fn apply_style_id_full_cols_preserving_protection(
        &mut self,
        sheet_idx: usize,
        c1: u32,
        c2: u32,
        col_src: impl FnMut(u32) -> u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        Self::apply_style_id_full_cols_preserving_protection_on(
            &mut self.sheets[sheet_idx],
            &mut self.styles,
            c1,
            c2,
            col_src,
            prot_cache,
        );
    }

    /// Apply uniform style `src_sid` across an entire protected `(Sheet, StyleTable)` while
    /// preserving every cell's original `(locked, hidden)` flags in O(spans + pages).
    pub fn apply_style_id_full_sheet_preserving_protection_on(
        sheet: &mut Sheet,
        styles: &mut crate::style::StyleTable,
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        let max_r = crate::sync::MAX_ROWS - 1;
        let max_c = crate::sync::MAX_COLS - 1;
        apply_style_id_full_sheet_preserving_protection_inner(
            styles, sheet, max_r, max_c, src_sid, prot_cache,
        );
    }

    /// Apply uniform style `src_sid` across an entire protected sheet while preserving every
    /// cell's original `(locked, hidden)` flags in O(spans + pages).
    pub fn apply_style_id_full_sheet_preserving_protection(
        &mut self,
        sheet_idx: usize,
        src_sid: u16,
        prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) {
        Self::apply_style_id_full_sheet_preserving_protection_on(
            &mut self.sheets[sheet_idx],
            &mut self.styles,
            src_sid,
            prot_cache,
        );
    }

    /// Apply one preflighted merge to the selected rectangle. Only remove
    /// authored cells listed by the confirmation. Notes and threads retain
    /// their own coordinates, including when the merge is later undone.
    pub fn apply_confirmed_merge(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        removed: &[(u32, u32)],
    ) {
        let (r1, c1, r2, c2) = rect;
        let sheet = &mut self.sheets[sheet_idx];
        for &(r, c) in removed {
            if (r, c) != (r1, c1) && (r1..=r2).contains(&r) && (c1..=c2).contains(&c) {
                sheet.set(r, c, Cell::default());
            }
        }
        sheet.merge_range(r1, c1, r2, c2);
    }

    /// Bulk-unmerge the specified rects on `sheet_idx`.
    pub fn unmerge_sheet_rects(&mut self, sheet_idx: usize, rects: &[(u32, u32, u32, u32)]) {
        self.sheets[sheet_idx].unmerge_rects(rects);
    }

    /// Apply Merge Across over visible row bands `(vr1, c1, vr2, c2)` on `sheet_idx`,
    /// clearing non-leftmost cells and creating one horizontal merge per visible row.
    /// Returns the coordinates of non-blank cells cleared.
    pub fn apply_merge_across_visible_rects(
        &mut self,
        sheet_idx: usize,
        vis_rects: &[(u32, u32, u32, u32)],
    ) -> Vec<(u32, u32)> {
        let sheet = &mut self.sheets[sheet_idx];
        let mut cleared_keys = Vec::new();
        let mut new_merges = Vec::new();
        for &(vr1, c1, vr2, c2) in vis_rects {
            sheet.unmerge_range(vr1, c1, vr2, c2);
            if c1 < c2 {
                let prev_len = cleared_keys.len();
                cleared_keys.extend(
                    sheet
                        .iter_rect_views((vr1, c1 + 1, vr2, c2))
                        .filter(|(_, cell)| !cell.is_blank())
                        .map(|(k, _)| (k.row, k.col)),
                );
                if cleared_keys.len() > prev_len {
                    sheet.clear_cells_rect(vr1, c1 + 1, vr2, c2);
                }
                for r in vr1..=vr2 {
                    new_merges.push((r, c1, r, c2));
                }
            }
        }
        if !new_merges.is_empty() {
            sheet.merge_ranges(new_merges);
        }
        cleared_keys
    }

    /// Large-selection CoW format painter application across one or more visible target rects.
    /// Applies styles, optional tiled merges, and optional tiled CF in one pass; returns
    /// `true` if any periodic pattern was clamped to the used-data budget.
    pub fn apply_format_painter_cow_rects(
        &mut self,
        sheet_idx: usize,
        pattern: &[Vec<u16>],
        merges: &[(u32, u32, u32, u32)],
        targets: &[((u32, u32, u32, u32), bool)],
        apply_cf: impl FnMut(&mut crate::cf::CfSheet, &str, (u32, u32, u32, u32)) -> bool,
    ) -> bool {
        let projected: Vec<_> = targets
            .iter()
            .map(|&(rect, allow)| (rect, (rect.0, rect.1), allow))
            .collect();
        self.apply_format_painter_cow_projected(sheet_idx, pattern, merges, &projected, apply_cf)
    }

    /// visible span, phase origin from the original selection, merge permission.
    pub fn apply_format_painter_cow_projected(
        &mut self,
        sheet_idx: usize,
        pattern: &[Vec<u16>],
        merges: &[(u32, u32, u32, u32)],
        targets: &[((u32, u32, u32, u32), (u32, u32), bool)],
        mut apply_cf: impl FnMut(&mut crate::cf::CfSheet, &str, (u32, u32, u32, u32)) -> bool,
    ) -> bool {
        let sh = pattern.len() as u32;
        let sw = pattern.first().map_or(0, Vec::len) as u32;
        if sh == 0 || sw == 0 {
            return false;
        }
        let max_r = crate::sync::MAX_ROWS - 1;
        let max_c = crate::sync::MAX_COLS - 1;
        let row_uniform = (1..sh as usize).all(|r| pattern[r] == pattern[0]);
        let col_uniform = pattern.iter().all(|row| row.iter().all(|&sid| sid == row[0]));
        let all_uniform = row_uniform && col_uniform;
        let preserve_bits = self.sheets[sheet_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];
        let sheet_name = sheet.name.clone();
        let mut clamped_note = false;
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();

        let effective_max_row = |s: &Sheet| -> Option<u32> {
            s.used_bounds()
                .map(|b| b.2)
                .into_iter()
                .chain(s.styles.max_coords().map(|c| c.0))
                .chain(s.row_styles.max_index())
                .max()
        };

        for &((tr1, tc1, tr2, tc2), (orig_r, orig_c), allow_merges) in targets {
            if tr1 > tr2 || tc1 > tc2 {
                continue;
            }
            let full_cols = crate::transfer::covers_all_rows(tr1, tr2);
            let full_rows = crate::transfer::covers_all_columns(tc1, tc2);
            let full_sheet = full_cols && full_rows;
            let mut eff_target = (tr1, tc1, tr2, tc2);
            if preserve_bits {
                if full_sheet && all_uniform && sheet.hidden_rows.is_empty() {
                    apply_style_id_full_sheet_preserving_protection_inner(
                        styles,
                        sheet,
                        max_r,
                        max_c,
                        pattern[0][0],
                        &mut prot_cache,
                    );
                } else if full_cols && row_uniform && sheet.hidden_rows.is_empty() {
                    apply_style_id_full_cols_preserving_protection_inner(
                        styles,
                        sheet,
                        tc1,
                        tc2,
                        max_r,
                        &mut |c| pattern[0][((c.saturating_sub(orig_c)) % sw) as usize],
                        &mut prot_cache,
                    );
                } else if full_rows && !full_cols && all_uniform {
                    apply_style_id_full_rows_preserving_protection_inner(
                        styles,
                        sheet,
                        tr1,
                        tr2,
                        max_c,
                        pattern[0][0],
                        &mut prot_cache,
                    );
                } else if all_uniform {
                    let src_sid = pattern[0][0];
                    sheet.remap_style_rect(tr1, tc1, tr2, tc2, |old_id| {
                        let old_st = styles.get(old_id);
                        crate::transfer::intern_protected_format_id(
                            styles,
                            old_st.locked,
                            old_st.hidden,
                            src_sid,
                            &mut prot_cache,
                        )
                    });
                } else if row_uniform {
                    let eff_c2 = if full_rows {
                        let used_c = sheet
                            .used_bounds()
                            .map(|b| b.3)
                            .unwrap_or(0)
                            .max(sheet.styles.max_coords().map(|c| c.1).unwrap_or(0))
                            .max(tc1.saturating_add(sw.saturating_sub(1)));
                        used_c.min(tc2)
                    } else {
                        tc2
                    };
                    eff_target.3 = eff_c2;
                    for col in tc1..=eff_c2 {
                        let src_sid = pattern[0][((col.saturating_sub(orig_c)) % sw) as usize];
                        sheet.remap_style_rect(tr1, col, tr2, col, |old_id| {
                            let old_st = styles.get(old_id);
                            crate::transfer::intern_protected_format_id(
                                styles,
                                old_st.locked,
                                old_st.hidden,
                                src_sid,
                                &mut prot_cache,
                            )
                        });
                    }
                } else {
                    const MAX_PAINTER_PERIODIC_CELLS: u64 = 2_000_000;
                    let mut eff_r2 = tr2;
                    let mut eff_c2 = tc2;
                    if full_cols {
                        let max_used_r = effective_max_row(sheet)
                            .unwrap_or(0)
                            .max(tr1.saturating_add(sh.saturating_sub(1)));
                        eff_r2 = eff_r2.min(max_used_r);
                    }
                    if full_rows {
                        let max_used_c = sheet
                            .used_bounds()
                            .map(|b| b.3)
                            .unwrap_or(0)
                            .max(sheet.styles.max_coords().map(|c| c.1).unwrap_or(0))
                            .max(tc1.saturating_add(sw.saturating_sub(1)));
                        eff_c2 = eff_c2.min(max_used_c);
                    }
                    let cols_w = u64::from(eff_c2.saturating_sub(tc1) + 1);
                    if u64::from(eff_r2.saturating_sub(tr1) + 1).saturating_mul(cols_w)
                        > MAX_PAINTER_PERIODIC_CELLS
                    {
                        let max_rows_allowed = (MAX_PAINTER_PERIODIC_CELLS / cols_w.max(1)).max(1);
                        eff_r2 = tr1
                            .saturating_add((max_rows_allowed as u32).saturating_sub(1))
                            .min(eff_r2);
                        clamped_note = true;
                    }
                    eff_target = (tr1, tc1, eff_r2, eff_c2);
                    for col in tc1..=eff_c2 {
                        let pat_c = ((col.saturating_sub(orig_c)) % sw) as usize;
                        let first_sid = pattern[0][pat_c];
                        if (1..sh as usize).all(|pr| pattern[pr][pat_c] == first_sid) {
                            sheet.remap_style_rect(tr1, col, eff_r2, col, |old_id| {
                                let old_st = styles.get(old_id);
                                crate::transfer::intern_protected_format_id(
                                    styles,
                                    old_st.locked,
                                    old_st.hidden,
                                    first_sid,
                                    &mut prot_cache,
                                )
                            });
                        } else {
                            let mut row = tr1;
                            while row <= eff_r2 {
                                let src_sid =
                                    pattern[((row.saturating_sub(orig_r)) % sh) as usize][pat_c];
                                let mut run_end = row;
                                while run_end < eff_r2
                                    && pattern
                                        [(((run_end + 1).saturating_sub(orig_r)) % sh) as usize]
                                        [pat_c]
                                        == src_sid
                                {
                                    run_end += 1;
                                }
                                sheet.remap_style_rect(row, col, run_end, col, |old_id| {
                                    let old_st = styles.get(old_id);
                                    crate::transfer::intern_protected_format_id(
                                        styles,
                                        old_st.locked,
                                        old_st.hidden,
                                        src_sid,
                                        &mut prot_cache,
                                    )
                                });
                                row = run_end + 1;
                            }
                        }
                    }
                }
                if allow_merges && !merges.is_empty() {
                    sheet.apply_painter_merges(merges, eff_target, sh, sw);
                }
                if apply_cf(&mut sheet.cf, &sheet_name, eff_target) {
                    sheet.cf_dirty = true;
                    sheet.bump_display_style_revision();
                }
                continue;
            }
            let can_preserve_full_sheet_hidden = sheet.hidden_rows.is_empty()
                || sheet.full_uniform_col_style().is_some()
                || (sheet.col_styles.is_empty() && pattern[0].iter().all(|&sid| sid == 0));
            if full_sheet && row_uniform && can_preserve_full_sheet_hidden {
                if sheet.hidden_rows.is_empty() {
                    if !sheet.row_styles.is_empty() {
                        sheet.row_styles.clear();
                        sheet.row_styles_dirty = true;
                    }
                    sheet.clear_explicit_styles_in_rect(0, 0, max_r, max_c);
                    if all_uniform {
                        sheet.set_col_style_range(0, max_c, pattern[0][0]);
                    } else {
                        sheet.set_col_styles_batch(
                            (0..=max_c).map(|c| (c, pattern[0][(c % sw) as usize])),
                            (max_c + 1) as usize,
                        );
                    }
                } else {
                    // Preserve every filter-hidden row's exact pre-edit style while propagating
                    // the painted style across all visible rows (including the unbounded tail)
                    // via `col_styles` with zero explicit tail materialization.
                    let hidden_intervals: Vec<(u32, u32)> =
                        sheet.hidden_rows.intervals().to_vec();
                    let mut vis_rows: Vec<(u32, u32)> = Vec::with_capacity(hidden_intervals.len() + 1);
                    let mut cur_r = 0u32;
                    for &(h1, h2) in &hidden_intervals {
                        if h1 > cur_r {
                            vis_rows.push((cur_r, h1 - 1));
                        }
                        if h2 >= max_r {
                            cur_r = max_r.saturating_add(1);
                            break;
                        }
                        cur_r = h2 + 1;
                    }
                    if cur_r <= max_r {
                        vis_rows.push((cur_r, max_r));
                    }
                    if vis_rows.is_empty() {
                        continue;
                    }
                    // 1) Clear existing row_styles on visible rows (leaving hidden row_styles intact).
                    if let Some(max_rs) = sheet.row_styles.max_index() {
                        for &(v1, v2) in &vis_rows {
                            if v1 > max_rs {
                                break;
                            }
                            sheet.set_row_style_range(v1, v2.min(max_rs), 0);
                        }
                    }
                    // 2) Push uniform pre-edit col_styles down to uncovered hidden rows so changing
                    //    col_styles never mutates any filter-hidden row's effective style.
                    if let Some(old_col_sid) = sheet.full_uniform_col_style()
                        && !(all_uniform && pattern[0][0] == old_col_sid)
                    {
                        let mut row_gaps: Vec<(u32, u32)> = Vec::new();
                        for &(h1, h2) in &hidden_intervals {
                            let mut c = h1;
                            for sp in sheet.row_styles.spans_in_range(h1, h2) {
                                if sp.start > c {
                                    row_gaps.push((c, sp.start - 1));
                                }
                                if sp.end >= h2 {
                                    c = h2.saturating_add(1);
                                    break;
                                }
                                c = sp.end + 1;
                            }
                            if c <= h2 {
                                row_gaps.push((c, h2));
                            }
                        }
                        for (g1, g2) in row_gaps {
                            sheet.set_row_style_range(g1, g2, old_col_sid);
                        }
                    }
                    // 3) Clear explicit styles on visible rows (leaving hidden explicit styles intact).
                    if let Some((max_sr, _)) = sheet.styles.max_coords() {
                        for &(v1, v2) in &vis_rows {
                            if v1 > max_sr {
                                break;
                            }
                            sheet.clear_explicit_styles_in_rect(v1, 0, v2.min(max_sr), max_c);
                        }
                    }
                    // 4) Update col_styles for the entire sheet width.
                    if all_uniform {
                        sheet.set_col_style_range(0, max_c, pattern[0][0]);
                    } else {
                        sheet.set_col_styles_batch(
                            (0..=max_c).map(|c| (c, pattern[0][(c % sw) as usize])),
                            (max_c + 1) as usize,
                        );
                    }
                    // 5) Apply optional merges / CF only on clamped visible row slices (never on
                    //    hidden rows or unbounded empty tail).
                    let eff_mr = effective_max_row(sheet);
                    for &(v1, v2) in &vis_rows {
                        let clamped_v2 = if v1 > 0 && v2 >= 1_000_000 {
                            match eff_mr {
                                Some(mr) if mr >= v1 => v2.min(mr),
                                _ => continue,
                            }
                        } else {
                            v2
                        };
                        let vis_rect = (v1, tc1, clamped_v2, tc2);
                        if allow_merges && !merges.is_empty() {
                            sheet.apply_painter_merges(merges, vis_rect, sh, sw);
                        }
                        if apply_cf(&mut sheet.cf, &sheet_name, vis_rect) {
                            sheet.cf_dirty = true;
                            sheet.bump_display_style_revision();
                        }
                    }
                    continue;
                }
            } else if full_cols && !full_rows && row_uniform {
                sheet.clear_explicit_styles_in_rect(0, tc1, max_r, tc2);
                if all_uniform {
                    sheet.set_col_style_range(tc1, tc2, pattern[0][0]);
                } else {
                    sheet.set_col_styles_batch(
                        (tc1..=tc2)
                            .map(|c| (c, pattern[0][((c.saturating_sub(orig_c)) % sw) as usize])),
                        (tc2 - tc1 + 1) as usize,
                    );
                }
                if !sheet.row_styles.is_empty() {
                    let row_spans: Vec<crate::StyleSpan> = sheet.row_styles.spans().to_vec();
                    for sp in row_spans {
                        if all_uniform {
                            if sp.style_id != pattern[0][0] {
                                sheet.set_style_rect(sp.start, tc1, sp.end, tc2, pattern[0][0]);
                            }
                        } else {
                            for c in tc1..=tc2 {
                                let sid = pattern[0][((c.saturating_sub(orig_c)) % sw) as usize];
                                if sp.style_id != sid {
                                    sheet.set_style_rect(sp.start, c, sp.end, c, sid);
                                }
                            }
                        }
                    }
                }
            } else if full_rows && !full_cols && all_uniform {
                let sid = pattern[0][0];
                if sid == 0 {
                    sheet.clear_full_width_row_styles(&[(tr1, tr2)]);
                } else {
                    sheet.clear_explicit_styles_in_rect(tr1, 0, tr2, max_c);
                    sheet.set_row_style_range(tr1, tr2, sid);
                }
            } else if all_uniform {
                sheet.set_style_rect(tr1, tc1, tr2, tc2, pattern[0][0]);
            } else if row_uniform {
                let eff_c2 = if full_rows {
                    let used_c = sheet
                        .used_bounds()
                        .map(|b| b.3)
                        .unwrap_or(0)
                        .max(sheet.styles.max_coords().map(|c| c.1).unwrap_or(0))
                        .max(tc1.saturating_add(sw.saturating_sub(1)));
                    used_c.min(tc2)
                } else {
                    tc2
                };
                eff_target.3 = eff_c2;
                for col in tc1..=eff_c2 {
                    let sid = pattern[0][((col.saturating_sub(orig_c)) % sw) as usize];
                    sheet.set_style_rect(tr1, col, tr2, col, sid);
                }
            } else if full_rows
                && col_uniform
                && (tr2 - tr1) < 65_536
                && pattern.iter().all(|r| r[0] != 0)
            {
                sheet.clear_explicit_styles_in_rect(tr1, 0, tr2, max_c);
                sheet.set_row_styles_batch(
                    (tr1..=tr2)
                        .map(|r| (r, pattern[((r.saturating_sub(orig_r)) % sh) as usize][0])),
                    (tr2 - tr1 + 1) as usize,
                );
            } else {
                const MAX_PAINTER_PERIODIC_CELLS: u64 = 2_000_000;
                let mut eff_r2 = tr2;
                let mut eff_c2 = tc2;
                if full_cols {
                    let max_used_r = effective_max_row(sheet)
                        .unwrap_or(0)
                        .max(tr1.saturating_add(sh.saturating_sub(1)));
                    eff_r2 = eff_r2.min(max_used_r);
                }
                if full_rows {
                    let max_used_c = sheet
                        .used_bounds()
                        .map(|b| b.3)
                        .unwrap_or(0)
                        .max(sheet.styles.max_coords().map(|c| c.1).unwrap_or(0))
                        .max(tc1.saturating_add(sw.saturating_sub(1)));
                    eff_c2 = eff_c2.min(max_used_c);
                }
                let cols_w = u64::from(eff_c2.saturating_sub(tc1) + 1);
                if u64::from(eff_r2.saturating_sub(tr1) + 1).saturating_mul(cols_w)
                    > MAX_PAINTER_PERIODIC_CELLS
                {
                    let max_rows_allowed = (MAX_PAINTER_PERIODIC_CELLS / cols_w.max(1)).max(1);
                    eff_r2 = tr1
                        .saturating_add((max_rows_allowed as u32).saturating_sub(1))
                        .min(eff_r2);
                    clamped_note = true;
                }
                eff_target = (tr1, tc1, eff_r2, eff_c2);
                for col in tc1..=eff_c2 {
                    let pat_c = ((col.saturating_sub(orig_c)) % sw) as usize;
                    let first_sid = pattern[0][pat_c];
                    if (1..sh as usize).all(|pr| pattern[pr][pat_c] == first_sid) {
                        sheet.set_style_rect(tr1, col, eff_r2, col, first_sid);
                    } else {
                        let mut row = tr1;
                        while row <= eff_r2 {
                            let sid = pattern[((row.saturating_sub(orig_r)) % sh) as usize][pat_c];
                            let mut run_end = row;
                            while run_end < eff_r2
                                && pattern[(((run_end + 1).saturating_sub(orig_r)) % sh) as usize]
                                    [pat_c]
                                    == sid
                            {
                                run_end += 1;
                            }
                            sheet.set_style_rect(row, col, run_end, col, sid);
                            row = run_end + 1;
                        }
                    }
                }
            }
            if allow_merges && !merges.is_empty() {
                sheet.apply_painter_merges(merges, eff_target, sh, sw);
            }
            if apply_cf(&mut sheet.cf, &sheet_name, eff_target) {
                sheet.cf_dirty = true;
                sheet.bump_display_style_revision();
            }
        }
        clamped_note
    }

    /// Standard-size format painter application across one or more visible target rects
    /// (`(vis_rect, tile_origin, allow_merges)`), returning cell deltas, collab style wire
    /// records, before/after merges, and whether CF changed.
    #[allow(clippy::type_complexity)]
    pub fn apply_format_painter_deltas(
        &mut self,
        sheet_idx: usize,
        pattern: &[Vec<u16>],
        merges: &[(u32, u32, u32, u32)],
        targets: &[((u32, u32, u32, u32), (u32, u32), bool)],
        collect_wire: bool,
        mut apply_cf: impl FnMut(&mut crate::cf::CfSheet, &str, (u32, u32, u32, u32)) -> bool,
    ) -> (
        Vec<crate::undo::CellDelta>,
        Vec<(u32, u32, crate::style::CellStyle, crate::style::CellStyle)>,
        Vec<(u32, u32, u32, u32)>,
        Vec<(u32, u32, u32, u32)>,
        bool,
    ) {
        let sh = pattern.len() as u32;
        let sw = pattern.first().map_or(0, Vec::len) as u32;
        let preserve_bits = self.sheets[sheet_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];
        let before_merges = sheet.merges.to_vec();
        let sheet_name = sheet.name.clone();
        let mut changes = Vec::new();
        let mut wire = Vec::new();
        let mut seen = (targets.len() > 1).then(std::collections::HashSet::new);
        let mut cf_changed = false;
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();

        if sh > 0 && sw > 0 {
            for &((vr1, vc1, vr2, vc2), (orig_r, orig_c), allow_merges) in targets {
                if vr1 > vr2 || vc1 > vc2 {
                    continue;
                }
                for row in vr1..=vr2 {
                    for col in vc1..=vc2 {
                        if let Some(set) = seen.as_mut()
                            && !set.insert((row, col))
                        {
                            continue;
                        }
                        let pat_r = (row.saturating_sub(orig_r) % sh) as usize;
                        let pat_c = (col.saturating_sub(orig_c) % sw) as usize;
                        let sid = pattern[pat_r][pat_c];
                        let before_style = sheet.style_of(row, col);
                        let eff_sid = if preserve_bits {
                            let old_st = styles.get(before_style);
                            crate::transfer::intern_protected_format_id(
                                styles,
                                old_st.locked,
                                old_st.hidden,
                                sid,
                                &mut prot_cache,
                            )
                        } else {
                            sid
                        };
                        if before_style == eff_sid {
                            continue;
                        }
                        // A style delta owns the authored input only. A spill tail's
                        // displayed cache can change as soon as the format is applied.
                        let value = sheet
                            .authored_input(row, col)
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        changes.push(crate::undo::CellDelta {
                            dynamic: None,
                            sheet: sheet_idx,
                            row,
                            col,
                            before: value.clone(),
                            after: value,
                            before_style,
                            after_style: eff_sid,
                        });
                        sheet.set_style(row, col, eff_sid);
                        if collect_wire {
                            wire.push((
                                row,
                                col,
                                styles.get(before_style).clone(),
                                styles.get(eff_sid).clone(),
                            ));
                        }
                    }
                }
                if allow_merges && !merges.is_empty() {
                    sheet.apply_painter_merges(merges, (vr1, vc1, vr2, vc2), sh, sw);
                }
                if apply_cf(&mut sheet.cf, &sheet_name, (vr1, vc1, vr2, vc2)) {
                    sheet.cf_dirty = true;
                    sheet.bump_display_style_revision();
                    cf_changed = true;
                }
            }
        }
        let after_merges = sheet.merges.to_vec();
        (changes, wire, before_merges, after_merges, cf_changed)
    }

    /// Slab-level remap of existing explicit styles in `rect` on `sheet_idx` using `cache`.
    pub fn remap_sheet_existing_styles_cached(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        preserve_protection_bits: bool,
        cache: &mut StyleRemapCache,
        f: &mut impl FnMut(&mut crate::style::CellStyle),
    ) -> bool {
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];
        sheet.remap_existing_styles_in_rect(rect.0, rect.1, rect.2, rect.3, |old_id| {
            cache.map_preserving_protection(styles, old_id, preserve_protection_bits, f)
        })
    }

    /// Copy a complete column span from a clipboard snapshot. Replace column defaults
    /// directly, then layer only differing row intersections and explicit cell runs.
    /// Clearing a partial range to style zero here would mask the new column defaults.
    pub fn copy_full_column_styles_from(
        &mut self,
        sheet_idx: usize,
        dest: u32,
        source: &Sheet,
        source_styles: &crate::style::StyleTable,
        first: u32,
        last: u32,
    ) {
        use crate::sync::{MAX_COLS, MAX_ROWS};
        assert!(first <= last && last < MAX_COLS && dest < MAX_COLS && last - first < MAX_COLS - dest);
        let end = dest + (last - first);
        let target = &mut self.sheets[sheet_idx];
        let styles = &mut self.styles;
        let mut mapped = HashMap::new();
        let mut map = |id: u16| -> u16 {
            *mapped.entry(id).or_insert_with(|| styles.import_sparse_style(source_styles, id))
        };

        // Remove only actual overrides. Do not synthesize 1,048,576 explicit defaults.
        let removed = target.styles.remove_rect_recording(
            0, dest, MAX_ROWS - 1, end, &mut target.style_edits,
        );
        let defaults: Vec<_> = (first..=last)
            .map(|c| map(source.col_styles.get(&c).copied().unwrap_or(0)))
            .collect();
        target.set_col_styles_batch((dest..=end).zip(defaults.iter().copied()), defaults.len());

        // A whole-sheet paste can swap row defaults as well. A single styled
        // row must not turn into 16,384 individual overrides in that case.
        if dest == 0 && end == MAX_COLS - 1 {
            let next_rows = AxisStyles::from_spans(source.row_styles.spans().iter().filter_map(|s| {
                let id = map(s.style_id);
                (id != 0).then_some(StyleSpan::new(s.start, s.end, id))
            }));
            if target.row_styles != next_rows {
                target.row_styles = next_rows;
                target.display_style_revision = next_sheet_identity();
                if !target.loading {
                    target.edited = true;
                    target.styles_dirty = true;
                    target.row_styles_dirty = true;
                }
            }
        }

        let mut wrote = false;
        let mut put = |r1, c1, r2, c2, id| {
            target.styles.insert_rect(r1, c1, r2, c2, id);
            target.style_edits.insert_rect(r1, c1, r2, c2);
            wrote = true;
        };
        // A row default also affects cells outside the pasted columns. Keep it
        // untouched and materialize just the intersections that must differ.
        for s in source.row_styles.spans() {
            let id = map(s.style_id);
            target.row_styles.visit_range_segments(s.start, s.end, |lo, hi, tgt| {
                if tgt != Some(id) {
                    put(lo, dest, hi, end, id);
                }
            });
        }
        for s in target.row_styles.spans() {
            let old = s.style_id;
            source.row_styles.visit_range_segments(s.start, s.end, |lo, hi, src| {
                if src.is_none() {
                    let mut run_start: Option<(u32, u16)> = None;
                    for (col, &id) in (dest..=end).zip(&defaults) {
                        if id != old {
                            match run_start {
                                Some((_cs, cid)) if cid == id => {}
                                Some((cs, cid)) => {
                                    put(lo, cs, hi, col - 1, cid);
                                    run_start = Some((col, id));
                                }
                                None => run_start = Some((col, id)),
                            }
                        } else if let Some((cs, cid)) = run_start.take() {
                            put(lo, cs, hi, col - 1, cid);
                        }
                    }
                    if let Some((cs, cid)) = run_start {
                        put(lo, cs, hi, end, cid);
                    }
                }
            });
        }
        // An explicit zero is a real override of a row or column style.
        source.styles.visit_rect_style_runs((0, first, MAX_ROWS - 1, last), |col, r1, r2, id| {
            let col = dest + (col - first);
            put(r1, col, r2, col, map(id));
            std::ops::ControlFlow::Continue(())
        });
        if removed != 0 || wrote {
            target.display_style_revision = next_sheet_identity();
            if !target.loading {
                target.edited = true;
                target.styles_dirty = true;
            }
        }
    }

    /// Apply pre-resolved XMLSS `<Column ss:StyleID="..."/>` styles to `sheet_idx`:
    /// for full-column pastes, clears optional cell contents + explicit overrides and replaces
    /// `col_styles` in batch (materializing differing `row_styles` intersections); for partial
    /// ranges, writes `set_style_rect` across each visible row run.
    pub fn apply_xmlss_col_styles(
        &mut self,
        sheet_idx: usize,
        c0: u32,
        cols: u32,
        full_columns: bool,
        clear_cells_rect: Option<(u32, u32, u32, u32)>,
        runs: &[(u32, u32)],
        col_styles: &[(u32, u16)],
    ) {
        if cols == 0 {
            return;
        }
        let end_c = c0 + cols - 1;
        let dst_protected = self.sheets[sheet_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        if dst_protected {
            let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
                std::collections::HashMap::new();
            if full_columns {
                if let Some((r1, cr1, r2, cr2)) = clear_cells_rect {
                    self.sheets[sheet_idx].clear_cells_rect(r1, cr1, r2, cr2);
                }
                let mut defaults = vec![0u16; cols as usize];
                for &(rel_c, sid) in col_styles {
                    if let Some(slot) = defaults.get_mut(rel_c as usize) {
                        *slot = sid;
                    }
                }
                self.apply_style_id_full_cols_preserving_protection(
                    sheet_idx,
                    c0,
                    end_c,
                    |cc| defaults[(cc - c0) as usize],
                    &mut prot_cache,
                );
                return;
            }
            for &(rel_c, col_sid) in col_styles {
                if rel_c >= cols || col_sid == 0 {
                    continue;
                }
                let cc = c0 + rel_c;
                for &(r1, r2) in runs {
                    self.apply_style_id_rect_preserving_protection(
                        sheet_idx,
                        (r1, cc, r2, cc),
                        col_sid,
                        &mut prot_cache,
                    );
                }
            }
            return;
        }
        let target = &mut self.sheets[sheet_idx];
        if full_columns {
            if let Some((r1, cr1, r2, cr2)) = clear_cells_rect {
                target.clear_cells_rect(r1, cr1, r2, cr2);
            }
            let removed = target.styles.remove_rect_recording(
                0,
                c0,
                crate::sync::MAX_ROWS - 1,
                end_c,
                &mut target.style_edits,
            );
            let mut defaults = vec![0u16; cols as usize];
            for &(rel_c, sid) in col_styles {
                if let Some(slot) = defaults.get_mut(rel_c as usize) {
                    *slot = sid;
                }
            }
            target.set_col_styles_batch(
                (c0..=end_c).zip(defaults.iter().copied()),
                defaults.len(),
            );
            let mut wrote_row_fixes = false;
            if !target.row_styles.is_empty() {
                let row_spans: Vec<StyleSpan> = target.row_styles.spans().to_vec();
                let mut diff_cols: Vec<(u32, u16)> = Vec::with_capacity(defaults.len());
                for sp in row_spans {
                    diff_cols.clear();
                    let mut run: Option<(u32, u32)> = None;
                    for (rel_c, &id) in defaults.iter().enumerate() {
                        if id == sp.style_id {
                            if let Some((rc1, rc2)) = run.take() {
                                target.style_edits.insert_rect(sp.start, rc1, sp.end, rc2);
                            }
                            continue;
                        }
                        let col = c0 + rel_c as u32;
                        diff_cols.push((col, id));
                        match &mut run {
                            Some((_, rc2)) => *rc2 = col,
                            None => run = Some((col, col)),
                        }
                    }
                    if let Some((rc1, rc2)) = run {
                        target.style_edits.insert_rect(sp.start, rc1, sp.end, rc2);
                    }
                    if !diff_cols.is_empty() {
                        target.styles.insert_rect_col_ids(sp.start, sp.end, &diff_cols);
                        wrote_row_fixes = true;
                    }
                }
            }
            if removed != 0 || wrote_row_fixes {
                target.display_style_revision = next_sheet_identity();
                if !target.loading {
                    target.edited = true;
                    target.styles_dirty = true;
                }
            }
            return;
        }
        for &(rel_c, col_sid) in col_styles {
            if rel_c >= cols || col_sid == 0 {
                continue;
            }
            let cc = c0 + rel_c;
            for &(r1, r2) in runs {
                target.set_style_rect(r1, cc, r2, cc, col_sid);
            }
        }
    }

    /// Swap a sheet's `col_styles` map in place (used to preserve pre-update column styles
    /// while materializing protected row-column intersections).
    pub fn swap_sheet_col_styles(
        &mut self,
        sheet_idx: usize,
        cols: &mut AxisStyles,
    ) {
        std::mem::swap(&mut self.sheets[sheet_idx].col_styles, cols);
    }

    /// Apply a coordinate-independent style transform across axis rects (`full_sheet`,
    /// sorted/merged `full_cols`, sorted/merged `full_rows`, and mixed `other_rects`) using
    /// `StyleRemapCache`, batched `row_styles`/`col_styles`, and slab-level explicit style remap.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_axis_style_uniform_to_sheet<F: FnMut(&mut crate::style::CellStyle)>(
        &mut self,
        sheet_idx: usize,
        full_sheet: bool,
        full_cols: &[(u32, u32)],
        full_rows: &[(u32, u32)],
        other_rects: &[(u32, u32, u32, u32)],
        preserve_bits: bool,
        protect_rows: bool,
        collect_wire: bool,
        mut f: F,
    ) -> AxisStyleApplyResult {
        let mut res = AxisStyleApplyResult::default();
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];

        let mut cache = StyleRemapCache::new(styles);
        let default_new = cache.map_preserving_protection(styles, 0, preserve_bits, &mut f);

        let owned_rows: Vec<(u32, u32)>;
        let owned_cols: Vec<(u32, u32)>;
        let (eff_rows, eff_cols): (&[(u32, u32)], &[(u32, u32)]) = if full_sheet {
            owned_rows = sheet.row_styles.spans().iter().map(|s| (s.start, s.end)).collect();
            owned_cols = vec![(0, crate::sync::MAX_COLS - 1)];
            (&owned_rows, &owned_cols)
        } else {
            (full_rows, full_cols)
        };

        // 1) Update `row_styles` in span batches (recording intersection candidates when `protect_rows`).
        if !eff_rows.is_empty() {
            let mut row_ranges: Vec<(u32, u32, u16)> = Vec::new();
            for &(r1, r2) in eff_rows {
                sheet.row_styles.visit_range_segments(r1, r2, |lo, hi, old_opt| {
                    let old = old_opt.unwrap_or(0);
                    let id = if old == 0 {
                        default_new
                    } else {
                        cache.map_preserving_protection(styles, old, preserve_bits, &mut f)
                    };
                    if id != old {
                        row_ranges.push((lo, hi, id));
                        if protect_rows && (old == 0) != (id == 0) {
                            res.pending_intersections.reserve((hi - lo) as usize + 1);
                            for r in lo..=hi {
                                res.pending_intersections.push((r, old, id));
                            }
                        }
                        if collect_wire {
                            let wire_style = (id != 0).then(|| styles.get(id).clone());
                            res.axis_patch.rows.reserve((hi - lo) as usize + 1);
                            for r in lo..=hi {
                                res.axis_patch.rows.push((r, wire_style.clone()));
                            }
                        }
                    }
                });
            }
            if !row_ranges.is_empty() {
                sheet.set_row_styles_ranges(row_ranges);
            }
        }

        // Snapshot `col_styles` prior to column updates if protected row-col intersections need it.
        if protect_rows && !res.pending_intersections.is_empty() && !eff_cols.is_empty() {
            res.col_styles_before = Some(sheet.col_styles.clone());
        }

        // 2) Update `col_styles` in span batches.
        if !eff_cols.is_empty() {
            let mut col_ranges: Vec<(u32, u32, u16)> = Vec::new();
            for &(c1, c2) in eff_cols {
                sheet.col_styles.visit_range_segments(c1, c2, |lo, hi, old_opt| {
                    let old = old_opt.unwrap_or(0);
                    let id = if old == 0 {
                        default_new
                    } else {
                        cache.map_preserving_protection(styles, old, preserve_bits, &mut f)
                    };
                    if id != old {
                        col_ranges.push((lo, hi, id));
                        if collect_wire {
                            let wire_style = (id != 0).then(|| styles.get(id).clone());
                            res.axis_patch.cols.reserve((hi - lo) as usize + 1);
                            for c in lo..=hi {
                                res.axis_patch.cols.push((c, wire_style.clone()));
                            }
                        }
                    }
                });
            }
            if !col_ranges.is_empty() {
                sheet.set_col_styles_ranges(col_ranges);
            }
        }

        // 3) Remap pre-existing explicit cell styles in affected rects (before intersection inserts).
        let explicit_rects = disjoint_axis_explicit_rects(full_sheet, eff_cols, eff_rows);
        if !collect_wire {
            for rect in explicit_rects {
                sheet.remap_existing_styles_in_rect(rect.0, rect.1, rect.2, rect.3, |old_id| {
                    cache.map_preserving_protection(styles, old_id, preserve_bits, &mut f)
                });
            }
        } else {
            let mut explicit_changes: Vec<(u32, u32, u16)> = Vec::new();
            for rect in explicit_rects {
                for (k, old_id) in sheet.styles.iter_rect(rect) {
                    let new_id =
                        cache.map_preserving_protection(styles, old_id, preserve_bits, &mut f);
                    if new_id != old_id
                        || (new_id == 0
                            && !sheet.row_styles.contains_key(&k.row)
                            && !sheet.col_styles.contains_key(&k.col))
                    {
                        explicit_changes.push((k.row, k.col, new_id));
                    }
                }
            }
            res.sparse_wire.reserve(explicit_changes.len());
            for (r, c, new_id) in explicit_changes {
                sheet.set_style(r, c, new_id);
                res.sparse_wire.push((r, c, styles.get(new_id).clone()));
            }
        }

        // 4) Mixed selection: non-axis rects alongside axis rects (excluding already covered coords).
        if !full_sheet && !other_rects.is_empty() {
            let mut seen: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
            for &(r1, c1, r2, c2) in other_rects {
                if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) > 200_000 {
                    continue;
                }
                for r in r1..=r2 {
                    if intervals_contain(eff_rows, r) {
                        continue;
                    }
                    for c in c1..=c2 {
                        if intervals_contain(eff_cols, c) || !seen.insert((r, c)) {
                            continue;
                        }
                        let old = sheet.style_of(r, c);
                        let id =
                            cache.map_preserving_protection(styles, old, preserve_bits, &mut f);
                        if id != old {
                            sheet.set_style(r, c, id);
                            if collect_wire {
                                res.sparse_wire.push((r, c, styles.get(id).clone()));
                            }
                        }
                    }
                }
            }
        }

        res
    }

    /// 在原来依赖轴默认样式的交点上，只变更本次要求的属性。已有显式样式已由常规映射处理。
    pub fn remap_axis_crossings(
        &mut self,
        sheet_idx: usize,
        prior: &Sheet,
        rows: &[(u32, u32)],
        cols: &[(u32, u32)],
        protected: bool,
        collect_wire: bool,
        mut f: impl FnMut(&mut crate::style::CellStyle, u32, u32),
    ) -> Vec<(u32, u32, crate::style::CellStyle)> {
        let sheet = &mut self.sheets[sheet_idx];
        let mut changes = Vec::new();
        let mut apply = |r: u32, c: u32| {
            if prior.explicit_style_of(r, c).is_some() {
                return;
            }
            let old = prior.style_of(r, c);
            let mut next = self.styles.get(old).clone();
            let bits = (next.locked, next.hidden);
            f(&mut next, r, c);
            if protected {
                (next.locked, next.hidden) = bits;
            }
            let new = self.styles.intern_derived(old, next);
            if sheet.style_of(r, c) != new {
                sheet.set_style(r, c, new);
                if collect_wire {
                    changes.push((r, c, self.styles.get(new).clone()));
                }
            }
        };
        if !prior.col_styles.is_empty() {
            for &(lo, hi) in rows {
                for r in lo..=hi {
                    for &c in prior.col_styles.keys() {
                        apply(r, c);
                    }
                }
            }
        }
        if !prior.row_styles.is_empty() {
            for &(lo, hi) in cols {
                for c in lo..=hi {
                    for &r in prior.row_styles.keys() {
                        if !intervals_contain(rows, r) || !prior.col_styles.contains_key(&c) {
                            apply(r, c);
                        }
                    }
                }
            }
        }
        changes
    }

    /// Apply a coordinate-dependent style transform across axis rects (`full_sheet`,
    /// sorted/merged `full_cols`, sorted/merged `full_rows`, and mixed `other_rects`).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_axis_style_xy_to_sheet<F: FnMut(&mut crate::style::CellStyle, u32, u32)>(
        &mut self,
        sheet_idx: usize,
        full_sheet: bool,
        full_cols: &[(u32, u32)],
        full_rows: &[(u32, u32)],
        other_rects: &[(u32, u32, u32, u32)],
        preserve_bits: bool,
        protect_rows: bool,
        collect_wire: bool,
        mut f: F,
    ) -> AxisStyleApplyResult {
        let mut res = AxisStyleApplyResult::default();
        let styles = &mut self.styles;
        let sheet = &mut self.sheets[sheet_idx];

        let mut format = |style: &mut crate::style::CellStyle, r: u32, c: u32| {
            let bits = (style.locked, style.hidden);
            f(style, r, c);
            if preserve_bits {
                (style.locked, style.hidden) = bits;
            }
        };

        let owned_rows: Vec<(u32, u32)>;
        let owned_cols: Vec<(u32, u32)>;
        let (eff_rows, eff_cols): (&[(u32, u32)], &[(u32, u32)]) = if full_sheet {
            owned_rows = sheet.row_styles.spans().iter().map(|s| (s.start, s.end)).collect();
            owned_cols = vec![(0, crate::sync::MAX_COLS - 1)];
            (&owned_rows, &owned_cols)
        } else {
            (full_rows, full_cols)
        };

        // 1) Update `row_styles` in batch.
        if !eff_rows.is_empty() {
            let row_count: usize = eff_rows.iter().map(|&(a, b)| (b - a + 1) as usize).sum();
            let mut row_updates: Vec<(u32, u16)> = Vec::with_capacity(row_count);
            let mut inserted = 0usize;
            for &(r1, r2) in eff_rows {
                for r in r1..=r2 {
                    let old = sheet.row_styles.get(&r).copied().unwrap_or(0);
                    let mut st = styles.get(old).clone();
                    format(&mut st, r, 0);
                    let id = if collect_wire {
                        let id = styles.intern_derived(old, st.clone());
                        if id != old {
                            res.axis_patch.rows.push((r, (id != 0).then(|| styles.get(id).clone())));
                        }
                        id
                    } else {
                        styles.intern_derived(old, st)
                    };
                    if id != old {
                        row_updates.push((r, id));
                        if id != 0 {
                            inserted += 1;
                        }
                        if protect_rows && (old == 0) != (id == 0) {
                            res.pending_intersections.push((r, old, id));
                        }
                    }
                }
            }
            if !row_updates.is_empty() {
                sheet.set_row_styles_batch(row_updates, inserted);
            }
        }

        // Snapshot `col_styles` prior to column updates if protected row-col intersections need it.
        if protect_rows && !res.pending_intersections.is_empty() && !eff_cols.is_empty() {
            res.col_styles_before = Some(sheet.col_styles.clone());
        }

        // 2) Update `col_styles` in batch.
        if !eff_cols.is_empty() {
            let col_count: usize = eff_cols.iter().map(|&(a, b)| (b - a + 1) as usize).sum();
            let mut col_updates: Vec<(u32, u16)> = Vec::with_capacity(col_count);
            let mut inserted = 0usize;
            for &(c1, c2) in eff_cols {
                for c in c1..=c2 {
                    let old = sheet.col_styles.get(&c).copied().unwrap_or(0);
                    let mut st = styles.get(old).clone();
                    format(&mut st, 0, c);
                    let id = if collect_wire {
                        let id = styles.intern_derived(old, st.clone());
                        if id != old {
                            res.axis_patch.cols.push((c, (id != 0).then(|| styles.get(id).clone())));
                        }
                        id
                    } else {
                        styles.intern_derived(old, st)
                    };
                    if id != old {
                        col_updates.push((c, id));
                        if id != 0 {
                            inserted += 1;
                        }
                    }
                }
            }
            if !col_updates.is_empty() {
                sheet.set_col_styles_batch(col_updates, inserted);
            }
        }

        // 3) Remap pre-existing explicit cell styles in affected rects.
        let explicit_rects = disjoint_axis_explicit_rects(full_sheet, eff_cols, eff_rows);
        let mut explicit_updates: Vec<(u32, u32, u16)> = Vec::new();
        for rect in explicit_rects {
            for (k, old) in sheet.styles.iter_rect(rect) {
                let mut st = styles.get(old).clone();
                format(&mut st, k.row, k.col);
                let id = styles.intern_derived(old, st);
                if id != old
                    || (id == 0
                        && !sheet.row_styles.contains_key(&k.row)
                        && !sheet.col_styles.contains_key(&k.col))
                {
                    explicit_updates.push((k.row, k.col, id));
                }
            }
        }
        if collect_wire {
            res.sparse_wire.reserve(explicit_updates.len());
        }
        for (r, c, id) in explicit_updates {
            sheet.set_style(r, c, id);
            if collect_wire {
                res.sparse_wire.push((r, c, styles.get(id).clone()));
            }
        }

        // 4) Mixed selection: non-axis rects alongside axis rects.
        if !full_sheet && !other_rects.is_empty() {
            let mut seen: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
            for &(r1, c1, r2, c2) in other_rects {
                if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) > 200_000 {
                    continue;
                }
                for r in r1..=r2 {
                    if intervals_contain(eff_rows, r) {
                        continue;
                    }
                    for c in c1..=c2 {
                        if intervals_contain(eff_cols, c) || !seen.insert((r, c)) {
                            continue;
                        }
                        let old = sheet.style_of(r, c);
                        let mut st = styles.get(old).clone();
                        format(&mut st, r, c);
                        let id = styles.intern_derived(old, st.clone());
                        if id != old {
                            sheet.set_style(r, c, id);
                            if collect_wire {
                                res.sparse_wire.push((r, c, styles.get(id).clone()));
                            }
                        }
                    }
                }
            }
        }

        res
    }
}

/// Output of applying an axis-style edit onto a single sheet.
#[derive(Default)]
pub struct AxisStyleApplyResult {
    pub axis_patch: crate::sync::AxisStylePatch,
    pub sparse_wire: Vec<(u32, u32, crate::style::CellStyle)>,
    /// `(row, old_row_style_id, new_row_style_id)` rows whose `row_styles` presence toggled while
    /// sheet protection required row-column intersection preservation.
    pub pending_intersections: Vec<(u32, u16, u16)>,
    /// Snapshot of `col_styles` prior to column updates when protected row-column intersections
    /// must be computed against pre-update column defaults.
    pub col_styles_before: Option<AxisStyles>,
}

fn intervals_contain(sorted_merged: &[(u32, u32)], v: u32) -> bool {
    let idx = sorted_merged.partition_point(|&(lo, _)| lo <= v);
    idx > 0 && v <= sorted_merged[idx - 1].1
}

fn complement_intervals(lo: u32, hi: u32, excluded: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut cur = lo;
    for &(ex_lo, ex_hi) in excluded {
        if ex_hi < cur {
            continue;
        }
        if ex_lo > hi {
            break;
        }
        if ex_lo > cur {
            out.push((cur, ex_lo - 1));
        }
        if ex_hi >= hi {
            return out;
        }
        cur = ex_hi + 1;
    }
    if cur <= hi {
        out.push((cur, hi));
    }
    out
}

fn disjoint_axis_explicit_rects(
    full_sheet: bool,
    full_cols: &[(u32, u32)],
    full_rows: &[(u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    let max_r = crate::sync::MAX_ROWS - 1;
    let max_c = crate::sync::MAX_COLS - 1;
    let mut explicit_rects = Vec::new();
    if full_sheet {
        explicit_rects.push((0, 0, max_r, max_c));
    } else {
        for &(c1, c2) in full_cols {
            explicit_rects.push((0, c1, max_r, c2));
        }
        if full_cols.is_empty() {
            for &(r1, r2) in full_rows {
                explicit_rects.push((r1, 0, r2, max_c));
            }
        } else if !full_rows.is_empty() {
            let col_segs = complement_intervals(0, max_c, full_cols);
            for &(r1, r2) in full_rows {
                for &(sc1, sc2) in &col_segs {
                    explicit_rects.push((r1, sc1, r2, sc2));
                }
            }
        }
    }
    explicit_rects
}

/// Fast direct-indexed `old_style_id -> new_style_id` cache for bulk coordinate-independent
/// formatting (avoids hashing and repeated `CellStyle::clone` + `StyleTable::intern_derived`).
pub struct StyleRemapCache {
    map: Vec<u32>,
}

impl StyleRemapCache {
    pub fn new(styles: &crate::style::StyleTable) -> Self {
        Self {
            map: vec![u32::MAX; styles.len()],
        }
    }

    #[inline]
    pub fn map(
        &mut self,
        styles: &mut crate::style::StyleTable,
        old_id: u16,
        f: &mut impl FnMut(&mut crate::style::CellStyle),
    ) -> u16 {
        self.map_preserving_protection(styles, old_id, false, f)
    }

    #[inline]
    pub fn map_preserving_protection(
        &mut self,
        styles: &mut crate::style::StyleTable,
        old_id: u16,
        preserve_bits: bool,
        f: &mut impl FnMut(&mut crate::style::CellStyle),
    ) -> u16 {
        let idx = old_id as usize;
        if let Some(&cached) = self.map.get(idx)
            && cached != u32::MAX
        {
            return cached as u16;
        }
        let mut st = styles.get(old_id).clone();
        let bits = (st.locked, st.hidden);
        f(&mut st);
        if preserve_bits {
            (st.locked, st.hidden) = bits;
        }
        let new_id = styles.intern_derived(old_id, st);
        if idx >= self.map.len() {
            self.map.resize(idx + 1, u32::MAX);
        }
        self.map[idx] = u32::from(new_id);
        new_id
    }
}

fn apply_style_id_full_rows_preserving_protection_inner(
    styles: &mut crate::style::StyleTable,
    sheet: &mut Sheet,
    r1: u32,
    r2: u32,
    max_c: u32,
    src_sid: u16,
    prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
) {
    let col_spans: Vec<StyleSpan> = sheet.col_styles.spans().to_vec();
    let mut row_segments: Vec<(u32, u32, Option<u16>)> = Vec::new();
    sheet
        .row_styles
        .visit_range_segments(r1, r2, |lo, hi, old_opt| {
            row_segments.push((lo, hi, old_opt));
        });
    let mut row_updates: Vec<(u32, u32, u16)> = Vec::with_capacity(row_segments.len());
    for &(lo, hi, old_opt) in &row_segments {
        let old = old_opt.unwrap_or(0);
        let new_row = {
            let old_st = styles.get(old);
            crate::transfer::intern_protected_format_id(
                styles,
                old_st.locked,
                old_st.hidden,
                src_sid,
                prot_cache,
            )
        };
        if !col_spans.is_empty() && (old_opt.is_none() || new_row == 0) {
            for sp in &col_spans {
                if sp.style_id == 0 {
                    continue;
                }
                let need_remap = if old_opt.is_none() {
                    let col_new = {
                        let cst = styles.get(sp.style_id);
                        crate::transfer::intern_protected_format_id(
                            styles,
                            cst.locked,
                            cst.hidden,
                            src_sid,
                            prot_cache,
                        )
                    };
                    col_new != new_row
                } else {
                    true
                };
                if need_remap {
                    sheet.remap_style_rect(lo, sp.start, hi, sp.end, |old_id| {
                        let old_st = styles.get(old_id);
                        crate::transfer::intern_protected_format_id(
                            styles,
                            old_st.locked,
                            old_st.hidden,
                            src_sid,
                            prot_cache,
                        )
                    });
                }
            }
        }
        if new_row != old {
            row_updates.push((lo, hi, new_row));
        }
    }
    if !row_updates.is_empty() {
        sheet.set_row_styles_ranges(row_updates);
    }
    sheet.remap_existing_styles_in_rect(r1, 0, r2, max_c, |old_id| {
        let old_st = styles.get(old_id);
        crate::transfer::intern_protected_format_id(
            styles,
            old_st.locked,
            old_st.hidden,
            src_sid,
            prot_cache,
        )
    });
}

fn apply_style_id_full_cols_preserving_protection_inner(
    styles: &mut crate::style::StyleTable,
    sheet: &mut Sheet,
    c1: u32,
    c2: u32,
    max_r: u32,
    col_src: &mut impl FnMut(u32) -> u16,
    prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
) {
    let row_spans: Vec<StyleSpan> = sheet.row_styles.spans().to_vec();
    let mut non_row_intervals: Vec<(u32, u32)> = Vec::with_capacity(row_spans.len() + 1);
    let mut cur_r = 0u32;
    for sp in &row_spans {
        if sp.start > cur_r {
            non_row_intervals.push((cur_r, sp.start - 1));
        }
        if sp.end >= max_r {
            cur_r = max_r.saturating_add(1);
            break;
        }
        cur_r = sp.end + 1;
    }
    if cur_r <= max_r {
        non_row_intervals.push((cur_r, max_r));
    }
    let first_src = col_src(c1);
    let mut uniform_src = true;
    let mut per_col_src: Vec<u16> = Vec::new();
    if c2 > c1 {
        per_col_src.reserve((c2 - c1 + 1) as usize);
        per_col_src.push(first_src);
        for c in (c1 + 1)..=c2 {
            let s = col_src(c);
            if s != first_src {
                uniform_src = false;
            }
            per_col_src.push(s);
        }
    }
    let mut col_updates: Vec<(u32, u32, u16)> = Vec::new();
    sheet
        .col_styles
        .visit_range_segments(c1, c2, |lo, hi, old_opt| {
            let old = old_opt.unwrap_or(0);
            if uniform_src {
                let new_id = {
                    let old_st = styles.get(old);
                    crate::transfer::intern_protected_format_id(
                        styles,
                        old_st.locked,
                        old_st.hidden,
                        first_src,
                        prot_cache,
                    )
                };
                if new_id != old {
                    col_updates.push((lo, hi, new_id));
                }
            } else {
                for c in lo..=hi {
                    let s = per_col_src[(c - c1) as usize];
                    let new_id = {
                        let old_st = styles.get(old);
                        crate::transfer::intern_protected_format_id(
                            styles,
                            old_st.locked,
                            old_st.hidden,
                            s,
                            prot_cache,
                        )
                    };
                    if new_id != old {
                        if let Some(last) = col_updates.last_mut()
                            && last.2 == new_id
                            && last.1.checked_add(1) == Some(c)
                        {
                            last.1 = c;
                        } else {
                            col_updates.push((c, c, new_id));
                        }
                    }
                }
            }
        });
    if !col_updates.is_empty() {
        sheet.set_col_styles_ranges(col_updates);
    }
    if uniform_src {
        for sp in &row_spans {
            sheet.remap_style_rect(sp.start, c1, sp.end, c2, |old_id| {
                let old_st = styles.get(old_id);
                crate::transfer::intern_protected_format_id(
                    styles,
                    old_st.locked,
                    old_st.hidden,
                    first_src,
                    prot_cache,
                )
            });
        }
        for &(r_lo, r_hi) in &non_row_intervals {
            sheet.remap_existing_styles_in_rect(r_lo, c1, r_hi, c2, |old_id| {
                let old_st = styles.get(old_id);
                crate::transfer::intern_protected_format_id(
                    styles,
                    old_st.locked,
                    old_st.hidden,
                    first_src,
                    prot_cache,
                )
            });
        }
    } else {
        for c in c1..=c2 {
            let s = per_col_src[(c - c1) as usize];
            for sp in &row_spans {
                sheet.remap_style_rect(sp.start, c, sp.end, c, |old_id| {
                    let old_st = styles.get(old_id);
                    crate::transfer::intern_protected_format_id(
                        styles,
                        old_st.locked,
                        old_st.hidden,
                        s,
                        prot_cache,
                    )
                });
            }
            for &(r_lo, r_hi) in &non_row_intervals {
                sheet.remap_existing_styles_in_rect(r_lo, c, r_hi, c, |old_id| {
                    let old_st = styles.get(old_id);
                    crate::transfer::intern_protected_format_id(
                        styles,
                        old_st.locked,
                        old_st.hidden,
                        s,
                        prot_cache,
                    )
                });
            }
        }
    }
}

fn apply_style_id_full_sheet_preserving_protection_inner(
    styles: &mut crate::style::StyleTable,
    sheet: &mut Sheet,
    max_r: u32,
    max_c: u32,
    src_sid: u16,
    prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
) {
    let row_spans: Vec<StyleSpan> = sheet.row_styles.spans().to_vec();
    let mut col_updates: Vec<(u32, u32, u16)> = Vec::new();
    let mut nonzero_new_cols: Vec<(u32, u32)> = Vec::new();
    sheet
        .col_styles
        .visit_range_segments(0, max_c, |lo, hi, old_opt| {
            let old = old_opt.unwrap_or(0);
            let new_id = {
                let old_st = styles.get(old);
                crate::transfer::intern_protected_format_id(
                    styles,
                    old_st.locked,
                    old_st.hidden,
                    src_sid,
                    prot_cache,
                )
            };
            if new_id != 0 {
                nonzero_new_cols.push((lo, hi));
            }
            if new_id != old {
                col_updates.push((lo, hi, new_id));
            }
        });
    let mut row_updates: Vec<(u32, u32, u16)> = Vec::new();
    for sp in &row_spans {
        let new_row = {
            let old_st = styles.get(sp.style_id);
            crate::transfer::intern_protected_format_id(
                styles,
                old_st.locked,
                old_st.hidden,
                src_sid,
                prot_cache,
            )
        };
        if new_row == 0 && !nonzero_new_cols.is_empty() {
            for &(c_lo, c_hi) in &nonzero_new_cols {
                sheet.remap_style_rect(sp.start, c_lo, sp.end, c_hi, |old_id| {
                    let old_st = styles.get(old_id);
                    crate::transfer::intern_protected_format_id(
                        styles,
                        old_st.locked,
                        old_st.hidden,
                        src_sid,
                        prot_cache,
                    )
                });
            }
        }
        if new_row != sp.style_id {
            row_updates.push((sp.start, sp.end, new_row));
        }
    }
    if !col_updates.is_empty() {
        sheet.set_col_styles_ranges(col_updates);
    }
    if !row_updates.is_empty() {
        sheet.set_row_styles_ranges(row_updates);
    }
    sheet.remap_existing_styles_in_rect(0, 0, max_r, max_c, |old_id| {
        let old_st = styles.get(old_id);
        crate::transfer::intern_protected_format_id(
            styles,
            old_st.locked,
            old_st.hidden,
            src_sid,
            prot_cache,
        )
    });
}

/// 0 -> A, 25 -> Z, 26 -> AA
pub fn col_label(mut col: u32) -> String {
    let mut out = String::new();
    loop {
        out.insert(0, (b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out
}

/// "A1" 风格地址
pub fn cell_name(row: u32, col: u32) -> String {
    format!("{}{}", col_label(col), row + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_style_comparison_clips_partial_pages_and_detects_removed_columns() {
        let mut sh = Sheet::new("Data");
        let rect = (250, 1, 520, 300);
        sh.set_style_rect(0, 1, 255, 1, 2);
        sh.set_style(300, 300, 3);
        let original = sh.styles.clone();
        assert!(sh.same_explicit_styles_in(&original, rect));
        // Change a uniform slab to sparse, the last partial page, and both sides.
        for (r, c) in [(249, 1), (521, 300), (300, 0), (300, 301)] {
            sh.set_style(r, c, 4);
        }
        assert!(sh.same_explicit_styles_in(&original, rect));
        sh.set_style(250, 1, 4);
        assert!(!sh.same_explicit_styles_in(&original, rect));
        sh.set_style(250, 1, 2);
        sh.set_style(520, 300, 4);
        assert!(!sh.same_explicit_styles_in(&original, rect));
        sh.set_style(520, 300, 0);
        assert!(sh.same_explicit_styles_in(&original, rect));
        sh.set_style(300, 300, 0);
        assert!(!sh.same_explicit_styles_in(&original, rect));
        sh.clear_explicit_styles_in_rect(256, 0, 511, 301);
        assert!(!sh.same_explicit_styles_in(&original, rect), "old page disappeared");
    }

    #[test]
    fn sort_region_checks_sparse_picture_bindings_in_both_directions() {
        let mut live = Sheet::new("Pictures");
        let rect = (0, 0, 999_999, 3);
        let inside = CellRef::new(rect.2, rect.3);
        let outside = CellRef::new(rect.2, rect.3 + 1);
        let picture = Cell { value: Value::Error(crate::formula::ErrKind::Value), formula: None };
        live.set(inside.row, inside.col, picture.clone());
        live.set(outside.row, outside.col, picture);
        let empty = live.reorder_snapshot();
        assert!(live.rich_vm.ptr_eq(&empty.rich_vm));
        assert!(live.same_sort_region(&empty, rect));
        live.rich_vm.insert(inside, 1);
        assert!(!live.same_sort_region(&empty, rect));
        assert!(!empty.same_sort_region(&live, rect));
        let before = live.reorder_snapshot();
        live.rich_vm.insert(outside, 2);
        assert!(live.same_sort_region(&before, rect));
        let both = live.reorder_snapshot();
        live.rich_vm.insert(inside, 2);
        live.rich_vm.insert(outside, 1);
        assert_eq!(live.cell_version(), both.cell_version());
        assert!(!live.same_sort_region(&both, rect));
        live.rich_vm.remove(&inside);
        assert!(!live.same_sort_region(&both, rect));
    }

    #[test]
    fn labels() {
        assert_eq!(col_label(0), "A");
        assert_eq!(col_label(25), "Z");
        assert_eq!(col_label(26), "AA");
        assert_eq!(col_label(701), "ZZ");
        assert_eq!(col_label(702), "AAA");
        assert_eq!(cell_name(0, 0), "A1");
        assert_eq!(cell_name(9, 27), "AB10");
    }

    #[test]
    fn parse() {
        assert_eq!(Value::parse_input("42"), Value::Number(42.0));
        assert_eq!(Value::parse_input(" 3.5 "), Value::text(" 3.5 "));
        assert_eq!(Value::parse_input("abc"), Value::Text("abc".into()));
        assert_eq!(Value::parse_input(""), Value::Empty);
        assert_eq!(Value::parse_input("TRUE"), Value::Bool(true));
    }

    #[test]
    fn display_numbers() {
        assert_eq!(Value::Number(42.0).display(), "42");
        assert_eq!(Value::Number(3.5).display(), "3.5");
        assert_eq!(Value::Number(0.1 + 0.2).display(), "0.3");
    }

    #[test]
    fn cell_set_remove_if_present_preserves_cow_when_absent() {
        let mut sh = Sheet::new("SpillCow");
        for r in 0..16u32 {
            sh.spilled.insert(CellRef::new(r, 1));
        }
        let snap = sh.clone();
        assert!(sh.spilled.ptr_eq(&snap.spilled));

        // Writing outside `spilled` must NOT break CoW sharing of `spilled`.
        sh.set(100, 0, Cell { value: Value::Number(42.0), formula: None });
        assert!(sh.spilled.ptr_eq(&snap.spilled));
        assert!(!sh.spilled.remove_if_present(&CellRef::new(999, 9)));
        assert!(sh.spilled.ptr_eq(&snap.spilled));

        // Writing onto a spilled cell must detach and remove that entry.
        sh.set(5, 1, Cell { value: Value::Number(7.0), formula: None });
        assert!(!sh.spilled.ptr_eq(&snap.spilled));
        assert!(!sh.spilled.contains(&CellRef::new(5, 1)));
        assert!(snap.spilled.contains(&CellRef::new(5, 1)));
    }

    #[test]
    fn m41_rebase_keeps_conflicting_and_untargeted_spills_owned() {
        let mut sh = Sheet::new("Rebase");
        let mut styles = crate::style::StyleTable::new();
        for row in 1..=3 {
            sh.set(row, 0, Cell { value: Value::Number(2.0), formula: None });
        }
        sh.spilled.insert(CellRef::new(1, 0));
        sh.spilled.insert(CellRef::new(2, 0));
        let before = sh.search_snapshot();
        let mut result = before.search_snapshot();
        let targets = [(1, 0), (3, 0)];
        for &(row, col) in &targets {
            result.set(row, col, Cell { value: Value::Number(77.0), formula: None });
        }
        let old_styles = styles.clone();
        let mut style = styles.get(0).clone();
        style.format = "#,##0.00".into();
        sh.set_style(1, 0, styles.intern(style));
        let conflicts = sh.rebase_replacement(
            &before, &mut result, &targets, true, &styles, &old_styles,
        ).unwrap();
        assert_eq!(conflicts, vec![(1, 0)]);
        sh.take_row_changes(&mut result);
        assert!(!sh.spill_tail_overwritten);
        for row in 1..=2 {
            assert!(sh.spilled.contains(&CellRef::new(row, 0)));
            assert_eq!(sh.value(row, 0), Value::Number(2.0));
        }
        assert_eq!(sh.value(3, 0), Value::Number(77.0));
    }

    #[test]
    fn controlled_loader_formulas_preserve_caches_and_never_mark_edited() {
        let mut sh = Sheet::new("Load");
        sh.loading = true;
        sh.set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(99.0), formula: None });
        sh.loading = false;
        assert!(!sh.edited);

        let rev0 = sh.formula_revision();
        sh.load_shared_formula(0, 0, "=B1*2".into());
        assert!(!sh.edited);
        assert_ne!(sh.formula_revision(), rev0);
        assert_eq!(sh.value(0, 0), Value::Number(42.0));
        assert_eq!(sh.formula_of(0, 0), Some("=B1*2"));

        // Missing cached cell inserts Value::Empty + formula without marking `edited`.
        let rev1 = sh.formula_revision();
        sh.load_shared_formula(0, 1, "=C1+1".into());
        assert!(!sh.edited);
        assert_ne!(sh.formula_revision(), rev1);
        assert_eq!(sh.value(0, 1), Value::Empty);
        assert_eq!(sh.formula_of(0, 1), Some("=C1+1"));

        // Array formula load preserves cached value and never marks `edited`.
        let rev2 = sh.formula_revision();
        sh.load_array_formula(1, 0, "=A1:A2*3".into());
        assert!(!sh.edited);
        assert_ne!(sh.formula_revision(), rev2);
        assert_eq!(sh.value(1, 0), Value::Number(99.0));
        assert_eq!(sh.formula_of(1, 0), Some("=A1:A2*3"));
        assert!(sh.cleared.is_empty());
    }

    #[test]
    fn set_formula_cache_only_updates_formula_cells_without_edit_side_effects() {
        let mut sh = Sheet::new("Cache");
        sh.set_with_dynamic_declaration(
            0,
            0,
            Cell { value: Value::Number(1.0), formula: Some("=1+0".into()) },
            true,
        );
        sh.set(1, 0, Cell { value: Value::Text("keep".into()), formula: None });
        sh.rich.insert((1, 0), vec![crate::richtext::RichRun::plain("keep")]);
        sh.spilled.insert(CellRef::new(1, 0));
        sh.edited = false;
        sh.rich_dirty = false;
        sh.spill_tail_overwritten = false;
        let rev = sh.formula_revision();

        // Updating a formula cell's cached result leaves edit/formula metadata intact.
        sh.set_formula_cache(0, 0, Value::Number(10.0));
        assert_eq!(sh.value(0, 0), Value::Number(10.0));
        assert_eq!(sh.formula_of(0, 0), Some("=1+0"));
        assert!(!sh.edited);
        assert_eq!(sh.formula_revision(), rev);
        assert!(sh.is_declared_dynamic_formula(0, 0));

        // Non-formula cells must ignore `set_formula_cache` so metadata cannot be bypassed.
        sh.set_formula_cache(1, 0, Value::Text("changed".into()));
        assert_eq!(sh.value(1, 0), Value::Text("keep".into()));
        assert!(!sh.edited);
        assert!(!sh.rich_dirty);
        assert!(!sh.spill_tail_overwritten);
        assert!(sh.spilled.contains(&CellRef::new(1, 0)));
        assert!(sh.rich.contains_key(&(1, 0)));
    }

    #[test]
    fn clear_merge_members_only_clears_covered_content_across_pages() {
        for (bottom, right) in [(3, 4), (3, 8), (1024, 4), (1024, 8)] {
            let mut sh = Sheet::new("Paste");
            let rect = (3, 4, bottom, right);
            let samples = [(3, 4), (3, 8), (1024, 4), (1024, 8), (3, 9), (1025, 4), (2, 5)];
            for (row, col) in samples {
                sh.set(row, col, Cell { value: Value::Text("keep".into()), formula: None });
                sh.rich.insert((row, col), vec![crate::richtext::RichRun::plain("keep")]);
                sh.set_style(row, col, 5);
            }
            let before = sh.clone();
            sh.clear_original_merge_members(&before, rect);
            for (r, c) in samples {
                let covered = (r, c) != (3, 4) && (3..=bottom).contains(&r) && (4..=right).contains(&c);
                assert_eq!(before.value(r, c), Value::Text("keep".into()));
                assert!(before.rich.contains_key(&(r, c)));
                assert_eq!(sh.value(r, c), if covered { Value::Empty } else { before.value(r, c) });
                assert_eq!(sh.rich.contains_key(&(r, c)), !covered);
                assert_eq!(sh.style_of(r, c), 5);
            }
        }
    }

    #[test]
    fn delete_rect_clear_history_and_collab_writes_maintain_immediate_metadata() {
        let mut sh = Sheet::new("Meta");
        sh.set_with_dynamic_declaration(
            0,
            0,
            Cell { value: Value::Number(1.0), formula: Some("=SEQUENCE(2)".into()) },
            true,
        );
        sh.spill_shapes.insert(CellRef::new(0, 0), (2, 1));
        sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        sh.spilled.insert(CellRef::new(1, 0));
        sh.set(2, 0, Cell { value: Value::Text("富文本".into()), formula: None });
        sh.rich.insert((2, 0), vec![crate::richtext::RichRun::plain("富文本")]);
        sh.set(5, 5, Cell { value: Value::Text("保留".into()), formula: None });
        sh.rich.insert((5, 5), vec![crate::richtext::RichRun::plain("保留")]);

        // Clearing an unrelated rectangle preserves CoW sharing for `rich` and `spilled`.
        let snap = sh.clone();
        assert_eq!(sh.clear_cells_rect(10, 10, 12, 12), 0);
        assert!(sh.rich.ptr_eq(&snap.rich));
        assert!(sh.spilled.ptr_eq(&snap.spilled));

        // Clearing a rectangle removes intersecting rich runs, spilled markers, and dynamic declarations.
        sh.rich_dirty = false;
        assert_eq!(sh.clear_cells_rect(2, 0, 2, 0), 1);
        assert!(!sh.rich.contains_key(&(2, 0)));
        assert!(sh.rich.contains_key(&(5, 5)));
        assert!(sh.rich_dirty);
        assert!(sh.cleared.contains(&CellRef::new(2, 0)));

        // Deleting a spilled cell via `remove` clears both cell storage and spill ownership.
        assert!(sh.remove(1, 0).is_some());
        assert!(!sh.spilled.contains(&CellRef::new(1, 0)));
        assert!(sh.cleared.contains(&CellRef::new(1, 0)));

        // Collaboration replay claiming a spilled cell immediately updates spill ownership & save flag.
        sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        sh.spilled.insert(CellRef::new(1, 0));
        sh.spill_tail_overwritten = false;
        sh.edited = false;
        sh.apply_collab_cell(1, 0, Cell { value: Value::Number(2.0), formula: None });
        assert!(!sh.spilled.contains(&CellRef::new(1, 0)));
        assert!(sh.spill_tail_overwritten);
        assert!(sh.edited);

        // History restore handles undo + same-value redo cleanly.
        sh.edited = false;
        sh.spill_tail_overwritten = false;
        sh.restore_cell_from_history(1, 0, None, Some(true));
        assert!(sh.spilled.contains(&CellRef::new(1, 0)));
        assert!(sh.edited);

        sh.edited = false;
        sh.restore_cell_from_history(1, 0, None, Some(false));
        assert!(!sh.spilled.contains(&CellRef::new(1, 0)));
        assert!(sh.spill_tail_overwritten);
        assert!(sh.edited);
    }

    /// Reference brute-force oracle matching `wps_menus.rs:3536-3597` cell-for-cell & rect-for-rect.
    fn brute_force_blank_rects(
        sh: &Sheet,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
    ) -> (Vec<(u32, u32, u32, u32)>, usize) {
        if r1 > r2 || c1 > c2 {
            return (Vec::new(), 0);
        }
        let has_merges = !sh.merges.is_empty();
        let mut count = 0usize;
        let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
        for r in r1..=r2 {
            let mut run_start: Option<u32> = None;
            for c in c1..=c2 {
                let is_merge_interior = has_merges
                    && sh
                        .merges
                        .at(r, c)
                        .is_some_and(|(mr1, mc1, _, _)| (r, c) != (mr1, mc1));
                let hit = if is_merge_interior {
                    false
                } else {
                    sh.get(r, c)
                        .is_none_or(|x| x.formula.is_none() && matches!(x.value, Value::Empty))
                };
                if hit {
                    count += 1;
                    if run_start.is_none() {
                        run_start = Some(c);
                    }
                } else if let Some(cs) = run_start.take() {
                    rects.push((r, cs, r, c - 1));
                }
            }
            if let Some(cs) = run_start {
                rects.push((r, cs, r, c2));
            }
        }
        rects.sort_unstable_by_key(|&(a, b, c, d)| (b, d, a, c));
        let mut merged: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
        for rect in rects {
            if let Some(last) = merged.last_mut()
                && last.1 == rect.1
                && last.3 == rect.3
                && last.2.saturating_add(1) >= rect.0
            {
                last.2 = last.2.max(rect.2);
                continue;
            }
            merged.push(rect);
        }
        merged.sort_unstable_by_key(|&(a, b, c, d)| (a, b, c, d));
        (merged, count)
    }

    #[test]
    fn blank_rects_semantics_formulas_styles_merges_and_dirty_mut() {
        let mut sh = Sheet::new("S");
        // Non-blank: value, formula returning "", formula with empty cache, literal "".
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sh.set(1, 0, Cell { value: Value::text(""), formula: Some("=IF(1,\"\",\"x\")".into()) });
        sh.set(2, 0, Cell { value: Value::Empty, formula: Some("=A99".into()) });
        sh.set(3, 0, Cell { value: Value::text(""), formula: None });
        // Formatted empty cell at (4, 0) + row style + col style -> MUST remain blank!
        sh.set_style(4, 0, 7);
        sh.set_row_style(5, 8);
        sh.set_col_style(1, 9);

        // Merges:
        // (1) Empty anchor at (1, 1) covering B2:C4 -> anchor (1,1) IS blank; interiors NOT blank.
        sh.merge_range(1, 1, 3, 2);
        // (2) Non-empty anchor at (4, 1) covering B5:C5 -> neither anchor nor interior is blank.
        sh.merge_range(4, 1, 4, 2);
        sh.set(4, 1, Cell { value: Value::text("hdr"), formula: None });
        // (3) Horizontal merge A7:C7 with empty anchor -> (6,0) blank, (6,1..=2) interior blocked.
        sh.merge_range(6, 0, 6, 2);
        // (4) Vertical merge D1:D3 with empty anchor -> (0,3) blank, (1..=2,3) interior blocked.
        sh.merge_range(0, 3, 2, 3);

        // Single-col checks across all 4 columns + sub-ranges clipping merge anchors out.
        for c in 0..=3 {
            for (ra, rb) in [(0, 7), (1, 6), (2, 5), (4, 4)] {
                assert_eq!(
                    sh.blank_rects_in_rect(ra, c, rb, c),
                    brute_force_blank_rects(&sh, ra, c, rb, c),
                    "single-col mismatch col={c} rows={ra}..={rb}"
                );
            }
        }
        // Multi-col checks including partial clips excluding merge anchors.
        for rect in [
            (0, 0, 7, 3),
            (1, 1, 4, 2),
            (2, 1, 4, 2), // clips out anchor (1,1)
            (1, 2, 4, 3), // clips out anchor (1,1)
            (0, 0, 0, 3),
            (6, 0, 6, 3),
            (5, 2, 4, 3), // inverted r1 > r2
            (0, 3, 5, 2), // inverted c1 > c2
        ] {
            let got = sh.blank_rects_in_rect(rect.0, rect.1, rect.2, rect.3);
            let want = brute_force_blank_rects(&sh, rect.0, rect.1, rect.2, rect.3);
            assert_eq!(got, want, "multi-col mismatch rect={rect:?}");
        }

        // Verify `cells.get_mut` turning a cell blank (dirty_mut path without finish_cell_edit).
        if let Some(cell) = sh.cells.get_mut(0, 0) {
            cell.value = Value::Empty;
            cell.formula = None;
        }
        assert_eq!(
            sh.blank_rects_in_rect(0, 0, 7, 0),
            brute_force_blank_rects(&sh, 0, 0, 7, 0)
        );
        assert_eq!(
            sh.blank_rects_in_rect(0, 0, 7, 3),
            brute_force_blank_rects(&sh, 0, 0, 7, 3)
        );
    }

    #[test]
    fn blank_rects_sparse_11738_col_full_column_and_perf() {
        // 1) Alternating blanks in 11,738-row single column (K = 5,869 disjoint 1x1 rects).
        let mut sh = Sheet::new("Perf11738");
        for r in (0..11_738u32).step_by(2) {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let t0 = std::time::Instant::now();
        let (rects, count) = sh.blank_rects_in_rect(0, 0, 11_737, 0);
        let elapsed = t0.elapsed();
        assert_eq!(count, 5_869);
        assert_eq!(rects.len(), 5_869);
        assert_eq!(rects[0], (1, 0, 1, 0));
        assert_eq!(rects[5_868], (11_737, 0, 11_737, 0));
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "11,738-row alternating blank scan should be sub-millisecond, took {elapsed:?}"
        );

        // 2) Full-column 1,048,576-row range (sparse pages) — must never touch empty pages!
        let mut sparse = Sheet::new("FullCol");
        sparse.set(0, 0, Cell { value: Value::text("hdr"), formula: None });
        sparse.set(500_000, 0, Cell { value: Value::Number(1.0), formula: None });
        sparse.merge_range(10, 0, 6_000, 2); // tall merge spanning >16 pages (empty anchor at (10,0))
        let t1 = std::time::Instant::now();
        let (col0_rects, col0_cnt) = sparse.blank_rects_in_rect(0, 0, 1_048_575, 0);
        let (wide_rects, wide_cnt) = sparse.blank_rects_in_rect(0, 0, 1_048_575, 5);
        let full_elapsed = t1.elapsed();
        // Col 0: row 0 occupied, rows 1..=10 blank (including empty anchor 10),
        // rows 11..=6000 merge interior blocked (5990 cells), row 500_000 occupied.
        assert_eq!(
            col0_rects,
            vec![(1, 0, 10, 0), (6_001, 0, 499_999, 0), (500_001, 0, 1_048_575, 0)]
        );
        assert_eq!(col0_cnt, 1_048_576 - 2 - 5_990);
        // Multi-col 0..=5: 6 * 1,048,576 cells - 2 occupied - (5991 * 3 - 1) merge interiors.
        let merge_interiors = (6_000 - 10 + 1) * 3 - 1;
        assert_eq!(wide_cnt, 6 * 1_048_576 - 2 - merge_interiors);
        assert!(!wide_rects.is_empty());
        // Verify pairwise disjointness, reading order, and exact sum of areas.
        let area_sum: usize = wide_rects
            .iter()
            .map(|&(a, b, c, d)| (c - a + 1) as usize * (d - b + 1) as usize)
            .sum();
        assert_eq!(area_sum, wide_cnt);
        assert!(wide_rects.windows(2).all(|w| w[0] < w[1]));
        assert!(
            full_elapsed < std::time::Duration::from_millis(200),
            "full-column sparse blank scan took {full_elapsed:?}"
        );
    }

    #[test]
    fn blank_rects_wide_csr_far_pages_and_overlapping_merges_match_oracle() {
        // Exercise >32 occupied columns on a page (CSR scatter path) + far column (>256 Sparse PageCols)
        // + page boundaries (255/256) + malformed overlapping merges.
        let mut sh = Sheet::new("Wide");
        for c in 0..40u32 {
            sh.set(c * 7 % 300, c, Cell { value: Value::Number(c as f64), formula: None });
            if c % 3 == 0 {
                sh.set(255, c, Cell { value: Value::text("b"), formula: None });
                sh.set(256, c, Cell { value: Value::Bool(true), formula: None });
            }
        }
        // Add a cell in sparse far column (col 300) and a merge spanning page 0..1.
        sh.set(10, 300, Cell { value: Value::Number(9.0), formula: None });
        sh.merges = crate::merges::Merges::from(vec![
            (5, 2, 8, 5),     // earlier overlapping merge (wins at (6,3))
            (6, 3, 10, 6),    // overlaps previous
            (254, 0, 258, 2), // crosses 256-row page boundary
            (20, 1, 22, 3),   // earlier anchor wins at (20,1)
            (19, 0, 21, 2),   // later merge overlaps earlier anchor (20,1)
        ]);
        // Compare against brute-force oracle on the 0..=300 x 0..=45 slice + single cols.
        assert_eq!(
            sh.blank_rects_in_rect(0, 0, 300, 45),
            brute_force_blank_rects(&sh, 0, 0, 300, 45)
        );
        for c in [0u32, 1, 2, 3, 5, 6, 39] {
            assert_eq!(
                sh.blank_rects_in_rect(0, c, 300, c),
                brute_force_blank_rects(&sh, 0, c, 300, c),
                "overlapping-merge single-col mismatch c={c}"
            );
        }
        // Check far sparse column (0..=20 x 295..=305) matches brute force too.
        assert_eq!(
            sh.blank_rects_in_rect(0, 295, 20, 305),
            brute_force_blank_rects(&sh, 0, 295, 20, 305)
        );
    }

    #[test]
    fn workbook_draft_title_save_stem_and_rebind_renamed_path_roundtrip() {
        let mut wb = Workbook::new_blank();
        assert_eq!(wb.title(), "未命名.xlsx");
        assert_eq!(wb.save_file_stem(), "未命名");

        wb.draft_title = Some("2026银行日记账".into());
        assert_eq!(wb.title(), "2026银行日记账.xlsx");
        assert_eq!(wb.save_file_stem(), "2026银行日记账");

        wb.draft_title = Some("2026银行日记账.xlsx".into());
        assert_eq!(wb.title(), "2026银行日记账.xlsx");
        assert_eq!(wb.save_file_stem(), "2026银行日记账");

        wb.has_vba = true;
        wb.draft_title = Some("宏台账".into());
        assert_eq!(wb.title(), "宏台账.xlsm");
        assert_eq!(wb.save_file_stem(), "宏台账");
        wb.has_vba = false;

        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("orig_book.xlsx");
        let new_path = dir.path().join("2026.03_renamed.xlsx");
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("初始值".into()), formula: None });
        crate::xlsx::save_atomic(&old_path, &wb).unwrap();

        let mut loaded = crate::xlsx::load(&old_path).unwrap();
        let digest_before = loaded
            .package_digest_for_current_path()
            .expect("loaded xlsx must track package digest");

        std::fs::rename(&old_path, &new_path).unwrap();
        loaded.rebind_renamed_path(&old_path, &new_path);
        assert_eq!(loaded.path.as_deref(), Some(new_path.as_path()));
        assert_eq!(loaded.draft_title, None);
        assert_eq!(
            loaded.package_digest_for_current_path(),
            Some(digest_before),
            "rebound path must retain original OOXML digest for subsequent incremental save"
        );

        loaded
            .sheet_mut(0)
            .set(0, 1, Cell { value: Value::Number(888.5), formula: None });
        let receipt = crate::xlsx::save_atomic_with_receipt(&new_path, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &new_path, true);

        let reopened = crate::xlsx::load(&new_path).unwrap();
        assert_eq!(reopened.sheet(0).value(0, 0), Value::Text("初始值".into()));
        assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(888.5));
    }

    #[test]
    fn h3_xml_escape_strips_illegal_xml10_control_chars_and_preserves_valid_cjk_whitespace() {
        let raw = "财务\x00\x01\x07\x08\x0B\x0C\x0E\x1F\u{FFFE}\u{FFFF}\t\n\r&<>\"'报表";
        let escaped = xml_escape(raw);
        assert_eq!(escaped, "财务&#9;&#10;&#13;&amp;&lt;&gt;&quot;&apos;报表");
        let doc = format!("<item v=\"{escaped}\">{escaped}</item>");
        let parsed = roxmltree::Document::parse(&doc).expect("escaped XML must parse cleanly");
        assert_eq!(parsed.root_element().text(), Some("财务\t\n\r&<>\"'报表"));
    }
}

/// Returns `true` if `ch` is forbidden by the XML 1.0 `Char` production
/// (control chars `< 0x20` other than `\t`, `\n`, `\r`, plus noncharacters `U+FFFE`/`U+FFFF`).
#[inline]
pub(crate) fn is_illegal_xml_char(ch: char) -> bool {
    (ch < ' ' && !matches!(ch, '\t' | '\n' | '\r')) || matches!(ch, '\u{fffe}' | '\u{ffff}')
}

/// XML 属性/文本转义（同时剥离 XML 1.0 非法控制字符与 U+FFFE/U+FFFF）
pub fn xml_escape(s: &str) -> String {
    crate::xml_text::attr_any_quote(s)
}

/// XML 属性/文本里的实体还原（够用即可）
pub fn xml_unescape(s: &str) -> String {
    crate::xml_text::unescape(s)
}

/// 解析 XML 实体引用（quick-xml 把 &amp; 单独发成 GeneralRef 事件）
pub fn resolve_entity(name: &str) -> String {
    match name {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        _ => {
            if let Some(num) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                if let Ok(v) = u32::from_str_radix(num, 16) {
                    return char::from_u32(v).map(|c| c.to_string()).unwrap_or_default();
                }
            }
            if let Some(num) = name.strip_prefix('#') {
                if let Ok(v) = num.parse::<u32>() {
                    return char::from_u32(v).map(|c| c.to_string()).unwrap_or_default();
                }
            }
            String::new()
        }
    }
}

impl Workbook {
    /// Remap all style IDs on `sheet` from `src_styles` into `self.styles` without clobbering
    /// any styles concurrently added to `self.styles`.
    pub fn remap_sheet_styles_from(
        &mut self,
        sheet: &mut Sheet,
        src_styles: &crate::style::StyleTable,
    ) {
        crate::wps_data::remap_sheet_styles_into(sheet, src_styles, &mut self.styles);
    }

    /// Mark the workbook clean after an internal rollback restores the exact pre-edit state.
    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    /// Apply pre-validated note and threaded-comment diffs to `sheet` and bump its
    /// dirty/display revisions.
    pub fn apply_comment_diffs(
        &mut self,
        sheet: usize,
        note_diffs: &[((u32, u32), Option<crate::notes::Note>, Option<crate::notes::Note>)],
        thread_diffs: &[(
            (u32, u32),
            Option<crate::notes::ThreadedComment>,
            Option<crate::notes::ThreadedComment>,
        )],
    ) {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return;
        };
        for &((r, c), _, ref new_n) in note_diffs {
            let key = CellRef::new(r, c);
            match new_n {
                Some(n) => {
                    sh.notes.insert(key, n.clone());
                }
                None => {
                    sh.notes.remove(&key);
                }
            }
        }
        for &((r, c), _, ref new_t) in thread_diffs {
            let key = CellRef::new(r, c);
            match new_t {
                Some(tc) => {
                    sh.threads.insert(key, tc.clone());
                }
                None => {
                    sh.threads.remove(&key);
                }
            }
        }
        if !note_diffs.is_empty() {
            sh.notes_dirty = true;
        }
        if !thread_diffs.is_empty() {
            sh.threads_dirty = true;
        }
        if !note_diffs.is_empty() || !thread_diffs.is_empty() {
            sh.bump_display_style_revision();
        }
    }

    /// Clear destination cells and/or reset explicit styles to their inherited axis style
    /// across sparse target coordinates before writing a paste payload.
    pub fn clear_paste_targets(
        &mut self,
        si: usize,
        coords: &std::collections::BTreeSet<(u32, u32)>,
        clear_cells: bool,
        clear_styles: bool,
    ) {
        if (!clear_cells && !clear_styles) || si >= self.sheets.len() {
            return;
        }
        let sh = &mut self.sheets[si];
        for &(rr, cc) in coords {
            if clear_cells {
                sh.set(rr, cc, Cell::default());
            }
            if clear_styles {
                sh.set_explicit_style(rr, cc, None);
            }
        }
    }

    /// Apply a pre-planned Advanced Filter copy-to-location result directly on `self.sheets[sheet]`.
    pub fn apply_advanced_filter_copy(
        &mut self,
        sheet: usize,
        plan: &crate::sort_filter::AdvancedFilterCopyPlan,
    ) -> crate::sort_filter::AdvFilterReport {
        crate::sort_filter::apply_advanced_filter_copy(&mut self.sheets[sheet], plan)
    }

    /// Stream column-major explicit style runs from `src_sh` inside `src_rect` into `self.sheets[dst_si]`,
    /// interning styles via `intern_with_quote` (preserves `StyleColumn::Uniform` slabs, zero per-cell allocs).
    #[allow(clippy::too_many_arguments)]
    pub fn paste_deferred_style_runs_from<F>(
        &mut self,
        dst_si: usize,
        src_sh: &Sheet,
        src_styles: &crate::style::StyleTable,
        src_rect: (u32, u32, u32, u32),
        dst_r: u32,
        dst_c: u32,
        unfiltered_contiguous: bool,
        vis_rows: Option<&[u32]>,
        mut map_dst_row: F,
        style_map: &mut Vec<u16>,
    ) where
        F: FnMut(u32) -> Option<u32>,
    {
        if src_sh.styles.is_empty() || dst_si >= self.sheets.len() {
            return;
        }
        let (sr1, sc1, _, _) = src_rect;
        let styles = &mut self.styles;
        let dst_sh = &mut self.sheets[dst_si];
        let mut map_sid = |src_sid: u16| -> u16 {
            let idx = src_sid as usize;
            if idx < style_map.len() {
                let cached = style_map[idx];
                if cached != u16::MAX {
                    return cached;
                }
                let mapped = styles.intern_with_quote(
                    src_styles.get(src_sid).clone(),
                    src_styles.quote_of(src_sid),
                );
                style_map[idx] = mapped;
                mapped
            } else {
                styles.intern_with_quote(
                    src_styles.get(src_sid).clone(),
                    src_styles.quote_of(src_sid),
                )
            }
        };
        let mut pending: Option<(u32, u32, u32, u16)> = None;
        src_sh.styles.visit_rect_style_runs(src_rect, |src_col, r_lo, r_hi, csid| {
            // An explicit General overrides an inherited style. Let set_style_rect
            // remove any earlier materialized defaults and mask the destination axes.
            let mapped = if csid == 0 { 0 } else { map_sid(csid) };
            let cc = dst_c + (src_col - sc1);
            if unfiltered_contiguous {
                let dr1 = dst_r + (r_lo - sr1);
                let dr2 = dst_r + (r_hi - sr1);
                if let Some((pc, pr1, pr2, psid)) = pending {
                    if pc == cc && psid == mapped && pr2.checked_add(1) == Some(dr1) {
                        pending = Some((pc, pr1, dr2, psid));
                        return std::ops::ControlFlow::Continue(());
                    }
                    dst_sh.set_style_rect(pr1, pc, pr2, pc, psid);
                }
                pending = Some((cc, dr1, dr2, mapped));
            } else if let Some(vrows) = vis_rows {
                let lo_idx = vrows.partition_point(|&vr| vr < r_lo);
                let hi_idx = vrows.partition_point(|&vr| vr <= r_hi);
                for &vr in &vrows[lo_idx..hi_idx] {
                    let Some(rr) = map_dst_row(vr) else {
                        continue;
                    };
                    if let Some((pc, pr1, pr2, psid)) = pending {
                        if pc == cc && psid == mapped && pr2.checked_add(1) == Some(rr) {
                            pending = Some((pc, pr1, rr, psid));
                            continue;
                        }
                        dst_sh.set_style_rect(pr1, pc, pr2, pc, psid);
                    }
                    pending = Some((cc, rr, rr, mapped));
                }
            } else {
                for src_r in r_lo..=r_hi {
                    let Some(rr) = map_dst_row(src_r) else {
                        continue;
                    };
                    if let Some((pc, pr1, pr2, psid)) = pending {
                        if pc == cc && psid == mapped && pr2.checked_add(1) == Some(rr) {
                            pending = Some((pc, pr1, rr, psid));
                            continue;
                        }
                        dst_sh.set_style_rect(pr1, pc, pr2, pc, psid);
                    }
                    pending = Some((cc, rr, rr, mapped));
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        if let Some((pc, pr1, pr2, psid)) = pending {
            dst_sh.set_style_rect(pr1, pc, pr2, pc, psid);
        }
    }
}

#[cfg(test)]
mod store_edit_perf_regression_tests {
    use super::*;
    use crate::style::CellStyle;

    #[test]
    fn cell_journal_whole_sheet_rect_stays_compact_and_exact() {
        let mut j = CellJournal::default();
        j.insert_rect(0, 0, 1_048_575, 16_383);
        assert!(j.payload_bytes() < 4_096, "expected O(1) compact rect, got {} bytes", j.payload_bytes());
        assert_eq!(j.len(), 1_048_576usize * 16_384usize);
        assert!(!j.is_empty());
        assert!(j.contains(&CellRef::new(0, 0)));
        assert!(j.contains(&CellRef::new(500_000, 8_000)));
        assert!(j.contains(&CellRef::new(1_048_575, 16_383)));

        // Removing a single cell splits the compact rect cleanly and remains exact.
        assert!(j.remove(&CellRef::new(10, 5)));
        assert!(!j.contains(&CellRef::new(10, 5)));
        assert!(j.contains(&CellRef::new(10, 4)));
        assert!(j.contains(&CellRef::new(10, 6)));
        assert_eq!(j.len(), 1_048_576usize * 16_384usize - 1);

        // Subtracting another compact journal restores exact emptiness.
        let mut sub = CellJournal::default();
        sub.insert_rect(0, 0, 1_048_575, 16_383);
        j.subtract(&sub);
        assert!(j.is_empty());
        assert_eq!(j.len(), 0);
    }

    #[test]
    fn cell_styles_remap_ids_preserves_uniform_and_sheet_remove_rect_drops_slabs() {
        let mut sh = Sheet::new("S1");
        sh.set_style_rect(0, 2, 10_239, 2, 3);
        assert_eq!(sh.styles.len(), 10_240);
        sh.styles.remap_ids(|sid| if sid == 3 { 7 } else { sid });
        assert_eq!(sh.styles.get(&CellRef::new(0, 2)).copied(), Some(7));
        assert_eq!(sh.styles.get(&CellRef::new(10_239, 2)).copied(), Some(7));
        assert_eq!(sh.styles.len(), 10_240);

        for r in 0..1024u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let rev0 = sh.outline_revision();
        sh.set(0, 1, Cell { value: Value::Number(42.0), formula: None });
        assert_eq!(sh.outline_revision(), rev0, "cell edit must not bump outline_revision");
        sh.row_levels.insert(1, 1);
        assert_ne!(sh.outline_revision(), rev0, "row_levels change must bump outline_revision");

        let removed = sh.remove_rect(256, 0, 767, 0);
        assert_eq!(removed, 512);
        assert_eq!(sh.value(255, 0), Value::Number(255.0));
        assert_eq!(sh.value(256, 0), Value::Empty);
        assert_eq!(sh.value(768, 0), Value::Number(768.0));
    }

    #[test]
    fn fill_formula_column_uses_shared_slabs_and_exact_formulas() {
        let mut sh = Sheet::new("Calc");
        sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=A2+B2".into()) });
        let written = sh.fill_formula_column(2, 1, 500, 1, 1, "=A2+B2", false);
        assert_eq!(written, 499);
        assert_eq!(sh.formula_of(1, 2), Some("=A2+B2"));
        assert_eq!(sh.formula_of(2, 2), Some("=A3+B3"));
        assert_eq!(sh.formula_of(500, 2), Some("=A501+B501"));

        sh.set(1, 3, Cell { value: Value::Empty, formula: Some("=[@A]*[@B]".into()) });
        let inv = sh.fill_formula_column(3, 1, 500, 1, 1, "=[@A]*[@B]", true);
        assert_eq!(inv, 499);
        assert_eq!(sh.formula_of(250, 3), Some("=[@A]*[@B]"));
    }

    #[test]
    fn insert_overflow_preflight_on_uniform_1m_column_is_slab_fast_and_exact() {
        let mut wb = Workbook::new_blank();
        let red = wb.styles.intern(CellStyle { fill: Some([255, 0, 0]), ..Default::default() });
        wb.sheets[0].col_styles.set(0, red);
        // Explicitly mirror col_style across all 1M rows as Uniform pages: inserting rows must NOT overflow.
        wb.sheets[0].set_style_rect(0, 0, 1_048_575, 0, red);
        let t0 = std::time::Instant::now();
        let insert_intent = crate::tx::TxIntent::from_structural(
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 1 },
        );
        assert!(crate::tx::WorkbookTx::preflight(&wb, &insert_intent).is_ok());
        assert!(!crate::cells::insert_would_overflow(
            &wb.sheets[0],
            (0, 0, 10, 0),
            crate::cells::Shift::Vertical,
            1,
        ));
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));

        // Now set a non-default style at the last row -> must detect overflow!
        let blue = wb.styles.intern(CellStyle { fill: Some([0, 0, 255]), ..Default::default() });
        wb.sheets[0].set_style(1_048_575, 0, blue);
        assert!(crate::tx::WorkbookTx::preflight(&wb, &insert_intent).is_err());
        assert!(crate::cells::insert_would_overflow(
            &wb.sheets[0],
            (0, 0, 10, 0),
            crate::cells::Shift::Vertical,
            1,
        ));
    }

    #[test]
    fn advanced_filter_clamps_whole_column_and_dedups_zero_alloc() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("City".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
        for (i, (city, amt)) in [("BJ", 10.0), ("SH", 20.0), ("BJ", 10.0), ("SZ", 30.0)].into_iter().enumerate() {
            sh.set(i as u32 + 1, 0, Cell { value: Value::Text(city.into()), formula: None });
            sh.set(i as u32 + 1, 1, Cell { value: Value::Number(amt), formula: None });
        }
        // Criteria: Amt >= 10 -> all 4 rows match, unique_only collapses duplicate (BJ, 10).
        sh.set(0, 4, Cell { value: Value::Text("Amt".into()), formula: None });
        sh.set(1, 4, Cell { value: Value::Text(">=10".into()), formula: None });

        let plan = crate::sort_filter::plan_advanced_filter_copy(
            &wb.sheets[0],
            (0, 0, 1_048_575, 1),
            Some((0, 4, 1, 4)),
            (0, 6),
            true,
        )
        .unwrap();
        assert_eq!(plan.matched_rows.len(), 3);
        assert_eq!(plan.output_rect, (0, 6, 3, 7));
        let copied = crate::sort_filter::apply_advanced_filter_copy(&mut wb.sheets[0], &plan);
        assert_eq!(copied.matched, 3);
        assert_eq!(wb.sheets[0].value(1, 6), Value::Text("BJ".into()));
        assert_eq!(wb.sheets[0].value(2, 6), Value::Text("SH".into()));
        assert_eq!(wb.sheets[0].value(3, 6), Value::Text("SZ".into()));
    }

    #[test]
    fn search_styled_blanks_caps_uniform_1m_fill_and_wps_split_caps_groups() {
        let mut wb = Workbook::new_blank();
        let yellow = wb.styles.intern(CellStyle { fill: Some([255, 255, 0]), ..Default::default() });
        wb.sheets[0].set_style_rect(0, 0, 200_000, 0, yellow);
        let opts = crate::search::SearchOpts {
            match_fill: Some(Some([255, 255, 0])),
            ..Default::default()
        };
        let compiled = crate::search::CompiledSearch::new(&wb, Some(0), &[], "", &opts);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let hits = compiled.scoped_hits(&wb, crate::search::SearchOrder::RowMajor, &cancel);
        assert_eq!(hits.len(), crate::search::MAX_STYLED_BLANK_SEARCH_HITS);

        // Splitting rejects more than MAX_GROUPS distinct groups early.
        let mut sh = Sheet::new("BigSplit");
        sh.set(0, 0, Cell { value: Value::Text("ID".into()), formula: None });
        for r in 1..=(crate::sheet_split::MAX_GROUPS as u32 + 5) {
            sh.set(r, 0, Cell { value: Value::Text(format!("G{r}").into()), formula: None });
        }
        use crate::sheet_split::{BlankKeys, DatePart, SplitBy, SplitKey, SplitRequest};
        let request = SplitRequest {
            layout: crate::sheet_split::detect_layout(&sh, (0, 0)).unwrap(),
            by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
            blanks: BlankKeys::Separate,
            skip_totals: true,
            visible_only: false,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: true,
        };
        let err = crate::sheet_split::plan_split(
            &sh,
            &wb.styles,
            wb.date_system,
            &request,
            &Default::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("上限"), "{err}");
    }

    #[test]
    fn flashfill_wide_long_text_dag_remains_fast_and_accurate() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        let noise = "lorem-ipsum-padding-segment-".repeat(12);
        for r in 0..5u32 {
            for c in 0..40u32 {
                sh.set(r, c, Cell { value: Value::Text(format!("{noise}{c}-{r}").into()), formula: None });
            }
            sh.set(r, 39, Cell { value: Value::Text(format!("EMP-2026-{:03}-ZHANG", r + 1).into()), formula: None });
        }
        sh.set(0, 40, Cell { value: Value::Text("001".into()), formula: None });
        sh.set(1, 40, Cell { value: Value::Text("002".into()), formula: None });
        let t0 = std::time::Instant::now();
        let (ff, written) = crate::flashfill::auto_flash_fill(&mut wb.sheets[0], 40, 0).unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert!(ff.filled >= 3 && !written.is_empty());
        assert_eq!(wb.sheets[0].value(4, 40), Value::Text("005".into()));
    }

    #[test]
    fn take_row_changes_with_whole_sheet_cleared_rect_and_multispan_col_styles_clear_stay_fast() {
        // 1) Whole-sheet compact `cleared` rect in `take_row_changes` must stay O(occupied pages).
        let mut live = Sheet::new("Live");
        live.cleared.insert_rect(0, 0, 1_048_575, 16_383);
        let mut worker = Sheet::new("Live");
        worker.set(5, 2, Cell { value: Value::Number(99.0), formula: None });
        worker.set(1000, 3, Cell { value: Value::Text("ok".into()), formula: None });
        let t0 = std::time::Instant::now();
        live.take_row_changes(&mut worker);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert!(!live.cleared.contains(&CellRef::new(5, 2)));
        assert!(!live.cleared.contains(&CellRef::new(1000, 3)));
        assert!(live.cleared.contains(&CellRef::new(5, 3)));
        assert!(live.cleared.contains(&CellRef::new(500_000, 8_000)));
        assert!(live.cleared.payload_bytes() < 64_000);

        // 2) `clear_full_width_row_styles` on `5000:1048576` with multi-span `col_styles` (including gap)
        //    must share one template `StylePage` across full pages and stay fast & exact.
        let mut sh = Sheet::new("MultiSpan");
        sh.set_col_style_range(0, 0, 1);
        sh.set_col_style_range(2, 16_383, 2);
        let t1 = std::time::Instant::now();
        sh.clear_full_width_row_styles(&[(5_000, 1_048_575)]);
        assert!(t1.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(sh.style_of(0, 0), 1);
        assert_eq!(sh.style_of(4_999, 0), 1);
        assert_eq!(sh.style_of(4_999, 1), 0);
        assert_eq!(sh.style_of(4_999, 500), 2);
        assert_eq!(sh.style_of(5_000, 0), 0);
        assert_eq!(sh.style_of(5_000, 500), 0);
        assert_eq!(sh.style_of(1_048_575, 16_383), 0);
        // Full pages after row 5120 should share the same Arc<StylePage> template!
        let p_a = sh.styles.page(30).expect("page 30");
        let p_b = sh.styles.page(3000).expect("page 3000");
        assert!(std::sync::Arc::ptr_eq(p_a, p_b));
    }

    #[test]
    fn clone_for_bg_recalc_shares_pages_preserves_calc_state_and_omits_presentation_meta() {
        let mut wb = Workbook::new_blank();
        wb.names.push(("Rate".into(), None, "Sheet1!$A$1".into()));
        wb.precision_as_displayed = true;
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=Rate*2".into()) });
            sh.cleared.insert(CellRef::new(9, 0));
            sh.displayed_precision_rev = Some(sh.display_style_revision);
            sh.notes.insert(
                CellRef::new(0, 0),
                crate::notes::Note { r: 0, c: 0, author: "a".into(), text: "note".into() },
            );
            sh.dv.push(crate::dv::DataValidation {
                ranges: vec![(0, 0, 10, 0)],
                kind: crate::dv::DvKind::Whole,
                op: crate::dv::DvOp::Between,
                f1: "1".into(),
                f2: "100".into(),
                allow_blank: true,
                show_dropdown: true,
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
                error_style: crate::dv::DvStyle::Stop,
                show_error: true,
                show_prompt: false,
                error_title: String::new(),
                error_msg: String::new(),
                prompt_title: String::new(),
                prompt_msg: String::new(),
            });
        }
        let snap = wb.clone_for_bg_recalc();
        assert!(snap.sheets[0].cells.same_page(&wb.sheets[0].cells, 0));
        assert!(snap.sheets[0].cleared.contains(&CellRef::new(9, 0)));
        assert_eq!(snap.sheets[0].displayed_precision_rev, wb.sheets[0].displayed_precision_rev);
        assert_eq!(snap.names, wb.names);
        assert!(snap.sheets[0].notes.is_empty(), "bg recalc clone must omit notes");
        assert!(snap.sheets[0].dv.is_empty(), "bg recalc clone must omit dv rules");
    }

    #[test]
    fn h3b_in_session_dynamic_spill_retires_tails_on_anchor_change_or_remove() {
        let f = |s: &str| Cell {
            value: Value::Empty,
            formula: Some(s.into()),
        };

        // 1) Changing in-session dynamic formula retires spill_shapes & owned spilled tails,
        //    while keeping user-overwritten tail values untouched.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, f("=SEQUENCE(3)"));
        crate::formula::recalc_all_force(&mut wb);
        let anchor = CellRef::new(0, 0);
        assert!(wb.sheets[0].declared_dynamic_formulas.is_empty());
        assert_eq!(wb.sheets[0].spill_shapes.get(&anchor), Some(&(3, 1)));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));

        // User overwrites A2 (loses spilled ownership), then changes A1 formula.
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(99.0), formula: None });
        wb.sheets[0].set(0, 0, f("=2+3"));
        assert!(!wb.sheets[0].spill_shapes.contains_key(&anchor));
        assert!(wb.sheets[0].spilled.is_empty());
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(99.0));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
        assert!(wb.sheets[0].removed_spill_requires_recalc.any());

        // 2) Replacing in-session dynamic anchor with a literal retires spill_shapes & tails.
        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0].set(0, 0, f("=SEQUENCE(3)"));
        crate::formula::recalc_all_force(&mut wb2);
        wb2.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        assert!(!wb2.sheets[0].spill_shapes.contains_key(&anchor));
        assert!(wb2.sheets[0].spilled.is_empty());
        assert_eq!(wb2.sheets[0].value(1, 0), Value::Empty);
        assert_eq!(wb2.sheets[0].value(2, 0), Value::Empty);

        // 3) Removing in-session dynamic anchor via `remove`, `remove_rect`, and `clear_cells_rect`
        //    retires spill_shapes & tails immediately.
        for mode in 0..3 {
            let mut w = Workbook::new_blank();
            w.sheets[0].set(0, 0, f("=SEQUENCE(3)"));
            crate::formula::recalc_all_force(&mut w);
            assert_eq!(w.sheets[0].spilled.len(), 2);
            match mode {
                0 => { w.sheets[0].remove(0, 0); }
                1 => { w.sheets[0].remove_rect(0, 0, 0, 0); }
                _ => { w.sheets[0].clear_cells_rect(0, 0, 0, 0); }
            }
            assert!(!w.sheets[0].spill_shapes.contains_key(&anchor), "mode={mode}");
            assert!(w.sheets[0].spilled.is_empty(), "mode={mode}");
            assert_eq!(w.sheets[0].value(1, 0), Value::Empty, "mode={mode}");
            assert_eq!(w.sheets[0].value(2, 0), Value::Empty, "mode={mode}");
        }

        // 4) Manual calc + styled spill tail containing modern #CALC! error: removing the
        //    anchor and immediately saving must succeed cleanly without rich-error crash.
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("h3_manual_spill_err_save.xlsx");
        let mut wb3 = Workbook::new_blank();
        wb3.calc_manual = true;
        let bold_sid = wb3.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb3.sheets[0].set_style(1, 0, bold_sid);
        wb3.sheets[0].set(0, 0, f("=SEQUENCE(2)"));
        crate::formula::recalc_all_force(&mut wb3);
        // Simulate a modern error cached inside the styled spill tail before anchor removal.
        wb3.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Error(crate::formula::ErrKind::Calc),
                formula: None,
            },
        );
        wb3.sheets[0].spilled.insert(CellRef::new(1, 0));
        wb3.sheets[0].remove(0, 0);
        crate::xlsx::save_atomic(&out, &wb3).unwrap();
        let (reopened, diag) = crate::xlsx::load_diag(&out).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Empty);
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Empty);

        // 5) Incremental recalc_dirty after replacing an in-session spill anchor still updates
        //    downstream formulas reading a cleared tail cell (e.g. `=A3+10`).
        let mut wb4 = Workbook::new_blank();
        wb4.sheets[0].set(0, 0, f("=SEQUENCE(3)"));
        wb4.sheets[0].set(0, 2, f("=A3+10"));
        crate::formula::recalc_all_force(&mut wb4);
        assert_eq!(wb4.sheets[0].value(0, 2), Value::Number(13.0));
        let mut deps = crate::formula::deps::Deps::build_after_recalc(&wb4);
        wb4.sheets[0].set(0, 0, f("=2+3"));
        deps.update_cell(&wb4, (0, 0, 0));
        crate::formula::recalc_dirty(&mut wb4, &deps, &[(0, 0, 0)]);
        assert_eq!(wb4.sheets[0].value(0, 0), Value::Number(5.0));
        assert_eq!(wb4.sheets[0].value(2, 0), Value::Empty);
        assert_eq!(wb4.sheets[0].value(0, 2), Value::Number(10.0));
        assert!(!wb4.sheets[0].removed_spill_requires_recalc.any());
    }

    #[test]
    fn c4_core_style_helpers_preserve_locked_and_hidden_on_protected_sheet() {
        let mut wb = Workbook::new_blank();
        let flags = [
            (false, false),
            (false, true),
            (true, false),
            (true, true),
        ];
        for (i, &(locked, hidden)) in flags.iter().enumerate() {
            let sid = wb.styles.intern(CellStyle {
                locked,
                hidden,
                ..Default::default()
            });
            wb.sheets[0].set_style(0, i as u32, sid);
            wb.sheets[0].set_style(2, i as u32, sid);
        }
        let mut prot = crate::protection::SheetProtection::default();
        prot.perms.format_cells = true;
        wb.sheets[0].protection = Some(prot);

        let check_flags = |wb: &Workbook, row: u32, ctx: &str| {
            for (i, &(locked, hidden)) in flags.iter().enumerate() {
                let st = wb.styles.get(wb.sheets[0].style_of(row, i as u32));
                assert_eq!(
                    (st.locked, st.hidden),
                    (locked, hidden),
                    "{ctx} col {i} must preserve (locked, hidden)"
                );
            }
        };

        // 1) remap_sheet_style_rect_cached attempting to flip locked & hidden must preserve both.
        let mut cache = StyleRemapCache::new(&wb.styles);
        wb.remap_sheet_style_rect_cached(0, (0, 0, 0, 3), &mut cache, &mut |st: &mut CellStyle| {
            st.bold = true;
            st.locked = !st.locked;
            st.hidden = !st.hidden;
        });
        check_flags(&wb, 0, "remap_sheet_style_rect_cached");
        for i in 0..4u32 {
            assert!(wb.styles.get(wb.sheets[0].style_of(0, i)).bold);
        }

        // 2) apply_style_coords_xy attempting to overwrite locked & hidden must preserve both.
        let coords = vec![(0, 0), (0, 1), (0, 2), (0, 3)];
        let _ = wb.apply_style_coords_xy(0, &coords, true, |st: &mut CellStyle, _, _| {
            st.italic = true;
            st.locked = false;
            st.hidden = false;
        });
        check_flags(&wb, 0, "apply_style_coords_xy");
        for i in 0..4u32 {
            assert!(wb.styles.get(wb.sheets[0].style_of(0, i)).italic);
        }

        // 3) apply_format_painter_deltas & apply_format_painter_cow_rects from locked=true,hidden=false
        //    source onto mixed destination cells must preserve every destination cell's (locked, hidden).
        let src_sid = wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([10, 20, 30]),
            locked: true,
            hidden: false,
            ..Default::default()
        });
        let paint_styles = vec![vec![src_sid]];
        let _ = wb.apply_format_painter_deltas(
            0,
            &paint_styles,
            &[],
            &[((2, 0, 2, 3), (2, 0), false)],
            false,
            |_, _, _| false,
        );
        check_flags(&wb, 2, "apply_format_painter_deltas");
        for i in 0..4u32 {
            assert_eq!(wb.styles.get(wb.sheets[0].style_of(2, i)).fill, Some([10, 20, 30]));
        }

        let src_sid2 = wb.styles.intern(CellStyle {
            underline: true,
            locked: false,
            hidden: true,
            ..Default::default()
        });
        let _ = wb.apply_format_painter_cow_rects(
            0,
            &[vec![src_sid2]],
            &[],
            &[((2, 0, 2, 3), false)],
            |_, _, _| false,
        );
        check_flags(&wb, 2, "apply_format_painter_cow_rects");
        for i in 0..4u32 {
            assert!(wb.styles.get(wb.sheets[0].style_of(2, i)).underline);
        }

        // 4) apply_style_id_rect_preserving_protection + full_rows/full_cols/full_sheet + clear_cell_preserving_protection
        let mut prot_cache = std::collections::HashMap::new();
        wb.apply_style_id_rect_preserving_protection(0, (0, 0, 0, 3), 0, &mut prot_cache);
        check_flags(&wb, 0, "apply_style_id_rect_preserving_protection");
        for i in 0..4u32 {
            assert!(!wb.styles.get(wb.sheets[0].style_of(0, i)).bold);
        }
        wb.apply_style_id_full_rows_preserving_protection(0, 2, 2, src_sid, &mut prot_cache);
        check_flags(&wb, 2, "apply_style_id_full_rows_preserving_protection");
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(42.0), formula: None });
        wb.clear_cell_preserving_protection(0, 2, 1, &mut prot_cache);
        assert_eq!(wb.sheets[0].value(2, 1), Value::Empty);
        check_flags(&wb, 2, "clear_cell_preserving_protection");
    }

    #[test]
    fn m16_search_snapshot_preserves_spilled_markers_for_sort_and_authored_input() {
        let mut sh = Sheet::new("SpillSort");
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=SEQUENCE(3)".into()),
            },
        );
        sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(3.0), formula: None });
        sh.spilled.insert(CellRef::new(1, 0));
        sh.spilled.insert(CellRef::new(2, 0));

        let snap = sh.search_snapshot();
        assert!(!snap.spilled.is_empty(), "search_snapshot must preserve spilled markers");
        assert!(snap.spilled.contains(&CellRef::new(1, 0)));
        assert!(snap.spilled.contains(&CellRef::new(2, 0)));
        assert!(snap.authored_input(0, 0).is_some(), "spill anchor remains authored");
        assert!(snap.authored_input(1, 0).is_none(), "spilled tail must not appear authored");
        assert!(snap.authored_input(2, 0).is_none(), "spilled tail must not appear authored");
    }
}
