//! 协作内核：基于「每格最后写入者胜出」的操作同步。
//!
//! 设计取舍：表格的最小冲突单位是单元格，同一格并发写入时 Excel 也只保留一个结果。
//! 因此不需要通用 CRDT（Yjs 那类字符级结构），用 (Lamport 时间戳, 站点号) 决定胜负即可，
//! 收敛性可证：全序唯一，所有副本合并同样的集合得到同样结果。
//!
//! 拓扑：星形。谁开文档谁当宿主，其余人连他；宿主收到操作后转发给其他连接。

use crate::cell_writers::CellWriters;
use crate::model::{Cell, Sheet, Value};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

mod delta;
pub use delta::{DeltaBase, PreparedDelta};

mod arc_str_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(v: &Arc<str>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Arc::from(s))
    }
}

mod opt_arc_str_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(v: &Option<Arc<str>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(text) => s.serialize_some(&**text),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Arc<str>>, D::Error> {
        let opt = Option::<String>::deserialize(d)?;
        Ok(opt.map(Arc::from))
    }
}

/// Strict 64-char ASCII hex serializer/deserializer for 32-byte SHA-256 digests in JSON payloads.
pub(crate) mod hex32_serde {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn encode_hex32(bytes: &[u8; 32]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(64);
        for &b in bytes {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0f) as usize] as char);
        }
        s
    }

    pub fn decode_hex32(s: &str) -> Option<[u8; 32]> {
        let b = s.as_bytes();
        if b.len() != 64 {
            return None;
        }
        let nibble = |c: u8| -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            }
        };
        let mut out = [0u8; 32];
        for i in 0..32 {
            let hi = nibble(b[i * 2])?;
            let lo = nibble(b[i * 2 + 1])?;
            out[i] = (hi << 4) | lo;
        }
        Some(out)
    }

    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode_hex32(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let text = std::borrow::Cow::<'de, str>::deserialize(d)?;
        decode_hex32(&text).ok_or_else(|| D::Error::custom("expected 64-character hex SHA-256 digest"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum ValueWire {
    Empty,
    Number(f64),
    Text(crate::model::CellText),
    Bool(bool),
    /// 错误值单独一类：不能被当成文本同步过去
    Error(#[serde(with = "arc_str_serde")] Arc<str>),
}

impl ValueWire {
    pub fn text_payload_len(&self) -> usize {
        match self {
            Self::Text(s) => s.unpaired_units().map_or_else(|| s.len(), std::mem::size_of_val),
            Self::Error(s) => s.len(),
            _ => 0,
        }
    }
}

// Legacy JSON peers read the usual Text field and ignore the optional exact
// code units. The compact protocol already supports these same JSON messages.
pub(crate) mod value_fields {
    use super::ValueWire;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Fields<'a> {
        value: &'a ValueWire,
        #[serde(skip_serializing_if = "Option::is_none")]
        utf16: Option<&'a [u16]>,
    }

    pub fn serialize<S: Serializer>(value: &ValueWire, serializer: S) -> Result<S::Ok, S::Error> {
        if let ValueWire::Text(s) = value && let Some(units) = s.unpaired_units() {
            let display = ValueWire::Text(std::sync::Arc::clone(s).into());
            return Fields { value: &display, utf16: Some(units) }.serialize(serializer);
        }
        Fields { value, utf16: None }.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ValueWire, D::Error> {
        #[derive(Deserialize)]
        struct Fields { value: ValueWire, utf16: Option<Vec<u16>> }
        let Fields { value, utf16 } = Fields::deserialize(deserializer)?;
        if let Some(units) = utf16 {
            if units.len() > super::MAX_COMPACT_TEXT_BYTES / 2 {
                return Err(serde::de::Error::custom("UTF-16 text exceeds the cell payload limit"));
            }
            let exact = crate::model::CellText::from_utf16(units);
            if !matches!(value, ValueWire::Text(ref s) if s.as_ref() == exact.as_ref()) {
                return Err(serde::de::Error::custom("UTF-16 text disagrees with its display value"));
            }
            return Ok(ValueWire::Text(exact));
        }
        Ok(value)
    }
}

impl From<&Value> for ValueWire {
    fn from(v: &Value) -> Self {
        match v {
            Value::Empty => ValueWire::Empty,
            Value::Number(n) => ValueWire::Number(*n),
            Value::Text(s) => ValueWire::Text(s.clone()),
            Value::Bool(b) => ValueWire::Bool(*b),
            Value::Error(e) => ValueWire::Error(Arc::from(e.text())),
        }
    }
}

impl From<&ValueWire> for Value {
    fn from(v: &ValueWire) -> Self {
        match v {
            ValueWire::Empty => Value::Empty,
            ValueWire::Number(n) => Value::Number(*n),
            ValueWire::Text(s) => Value::Text(s.clone()),
            ValueWire::Bool(b) => Value::Bool(*b),
            ValueWire::Error(t) => crate::formula::ErrKind::from_text(t)
                .map(Value::Error)
                .unwrap_or_else(|| Value::text(Arc::clone(t))),
        }
    }
}

/// 一次单元格写入
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Op {
    /// 工作表下标（0 起）。老版本没有这个字段，反序列化默认 0
    #[serde(default)]
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    #[serde(flatten, with = "value_fields")]
    pub value: ValueWire,
    #[serde(default, with = "opt_arc_str_serde")]
    pub formula: Option<Arc<str>>,
    pub ts: u64,
    pub site: u32,
}

impl Op {
    fn needs_utf16_text(&self) -> bool {
        matches!(self.value, ValueWire::Text(ref s) if s.unpaired_units().is_some())
    }

    /// True if this cell's text/error/formula lengths fit within the `compact_v3` binary
    /// decoder caps (`MAX_COMPACT_TEXT_BYTES` / `MAX_SHORT_TEXT`). Oversize ops must fall
    /// back to `COMPACT_TAG_JSON` instead of emitting undecodable compact binary frames.
    pub fn fits_compact_encoding(&self) -> bool {
        let value_ok = match &self.value {
            ValueWire::Empty | ValueWire::Number(_) | ValueWire::Bool(_) => true,
            ValueWire::Text(s) => match s.unpaired_units() {
                Some(units) => units.len() <= MAX_COMPACT_TEXT_BYTES / 2,
                None => s.len() <= MAX_COMPACT_TEXT_BYTES,
            },
            ValueWire::Error(s) => s.len() <= MAX_SHORT_TEXT,
        };
        value_ok
            && self
                .formula
                .as_deref()
                .is_none_or(|f| f.len() <= MAX_COMPACT_TEXT_BYTES)
    }

    #[inline]
    fn needs_compact_json_fallback(&self, allow_utf16_tag: bool) -> bool {
        (!allow_utf16_tag && self.needs_utf16_text()) || !self.fits_compact_encoding()
    }

    /// 全序比较：(ts, site)
    fn newer_than(&self, other: &Op) -> bool {
        (self.ts, self.site) > (other.ts, other.site)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cursor {
    pub site: u32,
    pub name: String,
    pub color: u8,
    #[serde(default)]
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    /// 多格选区终点（可选，兼容旧版单格光标）
    #[serde(default)]
    pub end_row: Option<u32>,
    #[serde(default)]
    pub end_col: Option<u32>,
}

/// 协同工作表标签结构同步
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SheetTabSync {
    Add { name: String },
    Rename { index: usize, name: String },
    Delete { index: usize },
    Move { from: usize, to: usize },
    Visibility { name: String, hidden: bool, very_hidden: bool },
}

/// Portable worksheet outline state (row/col grouping levels + summary/symbol settings).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_levels: Vec<(u32, u8)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_levels: Vec<(u32, u8)>,
    pub summary_below: bool,
    pub summary_right: bool,
    pub symbols: bool,
}

impl Default for OutlineState {
    fn default() -> Self {
        Self {
            row_levels: Vec::new(),
            col_levels: Vec::new(),
            summary_below: true,
            summary_right: true,
            symbols: true,
        }
    }
}

impl OutlineState {
    pub fn capture(sh: &Sheet) -> Self {
        let mut row_levels: Vec<(u32, u8)> = sh
            .row_levels
            .iter()
            .filter(|&(&r, &lv)| r < MAX_ROWS && lv > 0 && lv <= 7)
            .map(|(&r, &lv)| (r, lv))
            .collect();
        row_levels.sort_unstable_by_key(|&(r, _)| r);
        let mut col_levels: Vec<(u32, u8)> = sh
            .col_levels
            .iter()
            .filter(|&(&c, &lv)| c < MAX_COLS && lv > 0 && lv <= 7)
            .map(|(&c, &lv)| (c, lv))
            .collect();
        col_levels.sort_unstable_by_key(|&(c, _)| c);
        Self {
            row_levels,
            col_levels,
            summary_below: sh.outline_summary_below,
            summary_right: sh.outline_summary_right,
            symbols: sh.outline_symbols,
        }
    }

    pub fn canonical(&self) -> Self {
        let mut rows: BTreeMap<u32, u8> = BTreeMap::new();
        for &(r, lv) in &self.row_levels {
            if r < MAX_ROWS && lv > 0 && lv <= 7 {
                rows.insert(r, lv);
            }
        }
        let mut cols: BTreeMap<u32, u8> = BTreeMap::new();
        for &(c, lv) in &self.col_levels {
            if c < MAX_COLS && lv > 0 && lv <= 7 {
                cols.insert(c, lv);
            }
        }
        Self {
            row_levels: rows.into_iter().collect(),
            col_levels: cols.into_iter().collect(),
            summary_below: self.summary_below,
            summary_right: self.summary_right,
            symbols: self.symbols,
        }
    }

    pub fn valid(&self) -> bool {
        self.row_levels.len() <= 100_000
            && self.col_levels.len() <= MAX_COLS as usize
            && self.row_levels.iter().all(|&(r, lv)| r < MAX_ROWS && lv <= 7)
            && self.col_levels.iter().all(|&(c, lv)| c < MAX_COLS && lv <= 7)
    }
}

/// Portable worksheet scenario manager state (`scenarios` + `scenario_settings`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<crate::cell_shift_patch::PortableScenario>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqref: Option<String>,
}

impl ScenarioState {
    pub fn capture(sh: &Sheet) -> Self {
        Self::from_parts(&sh.scenarios, &sh.scenario_settings)
    }

    pub fn from_parts(
        scenarios: &[crate::scenarios::Scenario],
        settings: &crate::scenarios::ScenarioSettings,
    ) -> Self {
        Self {
            scenarios: scenarios
                .iter()
                .map(crate::cell_shift_patch::PortableScenario::capture)
                .collect(),
            current: settings.current,
            show: settings.show,
            sqref: settings.sqref.clone(),
        }
    }

    pub fn valid(&self) -> bool {
        self.scenarios.len() <= 1_024
            && self
                .scenarios
                .iter()
                .map(crate::cell_shift_patch::PortableScenario::item_count)
                .fold(0usize, usize::saturating_add)
                <= MAX_BATCH_ITEMS
            && self
                .scenarios
                .iter()
                .all(crate::cell_shift_patch::PortableScenario::valid)
            && self.current.is_none_or(|i| i < 10_000)
            && self.show.is_none_or(|i| i < 10_000)
            && self
                .sqref
                .as_ref()
                .is_none_or(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
    }
}

/// Portable workbook-level calculation & date-system settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalcSettings {
    pub calc_manual: bool,
    pub calc_iterate: bool,
    pub calc_max_iterations: u32,
    pub calc_max_change: f64,
    pub precision_as_displayed: bool,
    pub date_1904: bool,
}

impl CalcSettings {
    pub fn capture(wb: &crate::model::Workbook) -> Self {
        Self {
            calc_manual: wb.calc_manual,
            calc_iterate: wb.calc_iterate,
            calc_max_iterations: wb.calc_max_iterations,
            calc_max_change: if wb.calc_max_change == 0.0 {
                0.0
            } else {
                wb.calc_max_change
            },
            precision_as_displayed: wb.precision_as_displayed,
            date_1904: wb.date_system == crate::model::DateSystem::D1904,
        }
    }

    pub fn valid(&self) -> bool {
        (1..=10_000).contains(&self.calc_max_iterations)
            && self.calc_max_change.is_finite()
            && self.calc_max_change >= 0.0
    }
}

/// Only table edits that interact with a sheet-wide advanced filter carry this snapshot.
/// Ordinary table filters remain independent of concurrent edits in other tables.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TableFilterVisibility {
    pub before_adv: bool,
    pub before_rows: Vec<(u32, u32)>,
    pub after_adv: bool,
    pub after_rows: Vec<(u32, u32)>,
}

/// 高频非单元格元数据同步载荷（避免访客修改列宽/隐藏/批注/筛选/CF/DV/标签后被锁死保存）
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SheetMetaKind {
    ColWidths(Vec<(u32, f32)>),
    RowHeights(Vec<(u32, f32)>),
    /// Row heights carrying explicit manual-vs-auto ownership (`(row, height_px, is_auto)`).
    /// Negotiated via `row_height_wire_version >= 1`; downgraded to `RowHeights` for legacy peers.
    RowHeightsAuto(Vec<(u32, f32, bool)>),
    HiddenRows(Vec<(u32, bool)>),
    HiddenCols(Vec<(u32, bool)>),
    Freeze(Option<(u32, u32)>),
    Note {
        row: u32,
        col: u32,
        text: Option<String>,
        author: String,
    },
    Thread {
        row: u32,
        col: u32,
        thread: Option<crate::notes::ThreadedComment>,
    },
    /// 向单元格批注线程追加单条回复（宿主按权威状态幂等合并后再全员广播最终 `Thread` 快照）
    ThreadReply {
        row: u32,
        col: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed_root: Option<Box<crate::notes::ThreadEntry>>,
        entry: Box<crate::notes::ThreadEntry>,
    },
    /// 单独切换批注线程的已解决/未解决状态（不覆盖并发追加的回复）
    ThreadResolve {
        row: u32,
        col: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed_root: Option<Box<crate::notes::ThreadEntry>>,
        resolved: bool,
    },
    Hyperlink {
        row: u32,
        col: u32,
        target: Option<String>,
        tooltip: String,
    },
    AutoFilter {
        range: Option<(u32, u32, u32, u32)>,
    },
    /// Compare-and-set one table's criteria. Never ship the sheet-wide hidden-row
    /// cache: it depends on every other active filter on the receiving sheet.
    TableFilter {
        name: String,
        range: (u32, u32, u32, u32),
        before: Option<Box<crate::cell_shift_patch::OverlayFilter>>,
        after: Option<Box<crate::cell_shift_patch::OverlayFilter>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visibility: Option<Box<TableFilterVisibility>>,
    },
    /// Compare-and-set the ordinary worksheet AutoFilter (`sh.filter`, excluding any
    /// ListObject filter) and/or explicit filter-hidden row intervals (for in-place
    /// Advanced Filter, Reapply Filter, or clearing an in-place Advanced Filter).
    ///
    /// - Ordinary AutoFilter edits leave `before_hidden`/`after_hidden` as `None`;
    ///   peers recompute `hidden_rows` deterministically from active worksheet and
    ///   table filters while preserving `hidden_rows_user`.
    /// - Explicit filter-hidden edits (in-place Advanced Filter / Reapply / Clear)
    ///   set both `before_hidden: Some(...)` and `after_hidden: Some(...)`.
    /// - Authoritative host rollback corrections (`site == 0`) set `before: None`
    ///   and `before_hidden: None`, carrying `after_hidden: Some(...)` whenever the
    ///   host has explicit filter-hidden rows diverging from `filtered_rows()`.
    SheetFilter {
        before: Option<Box<crate::cell_shift_patch::OverlayFilter>>,
        after: Option<Box<crate::cell_shift_patch::OverlayFilter>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_hidden: Option<Vec<(u32, u32)>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_hidden: Option<Vec<(u32, u32)>>,
        /// Whether `after_hidden` belongs to an in-place Advanced Filter. Row positions
        /// cannot tell when a filtered table occupies the same rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_adv: Option<bool>,
    },
    SheetTab(SheetTabSync),
    /// Conditional edit, including the traditional note restored on demotion.
    ThreadChange {
        row: u32,
        col: u32,
        before: Option<Box<crate::notes::ThreadedComment>>,
        after: Option<Box<crate::notes::ThreadedComment>>,
        before_note: Option<Box<crate::notes::Note>>,
        legacy_note: Option<Box<crate::notes::Note>>,
    },
    /// Gen 6 CAS worksheet page setup (margins, orientation, print area, headers/footers, watermark, manual page breaks).
    PageSetup {
        before: Box<crate::page::PageSetup>,
        after: Box<crate::page::PageSetup>,
    },
    /// Gen 6 CAS worksheet outline grouping levels and summary/symbol settings.
    Outline {
        before: Box<OutlineState>,
        after: Box<OutlineState>,
    },
    /// Gen 6 CAS worksheet sparklines (canonical `(c, r)` order).
    Sparklines {
        before: Vec<crate::sparkline::Sparkline>,
        after: Vec<crate::sparkline::Sparkline>,
    },
    /// Gen 6 CAS worksheet tab color.
    TabColor {
        before: Option<[u8; 3]>,
        after: Option<[u8; 3]>,
    },
    /// Gen 6 CAS worksheet Scenario Manager state.
    Scenarios {
        before: Box<ScenarioState>,
        after: Box<ScenarioState>,
    },
    /// Gen 6 per-cell ignored-error delta `(row, col, ignored)`.
    IgnoredErrors(Vec<(u32, u32, bool)>),
    /// Gen 6 shared worksheet view flags (`zoom_scale` stays strictly local and never crosses the wire).
    SheetView {
        show_gridlines: bool,
        show_headings: bool,
    },
    /// Gen 6 host-arbitrated CAS worksheet protection & allowed-edit ranges.
    /// `password` is validated on the host and stripped via `redacted()` before relaying to peers.
    SheetProtection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Box<crate::protection::SheetProtection>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Box<crate::protection::SheetProtection>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        before_ranges: Vec<crate::protection::ProtectedRange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after_ranges: Vec<crate::protection::ProtectedRange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    /// Gen 6 host-arbitrated CAS workbook structure/window protection (`sheet == 0`).
    /// `password` is validated on the host and stripped via `redacted()` before relaying to peers.
    WorkbookProtection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Box<crate::protection::WorkbookProtection>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Box<crate::protection::WorkbookProtection>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    /// Gen 6 host-arbitrated request to clear the workbook open password (`sheet == 0`).
    /// `password` is verified against `wb.encryption.password` on the host and stripped via `redacted()` before relay.
    ClearOpenPassword {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        password: String,
    },
    /// Gen 6 CAS workbook calculation & date-system settings (`sheet == 0`).
    CalcSettings {
        before: Box<CalcSettings>,
        after: Box<CalcSettings>,
    },
    /// Gen 6 CAS workbook external links & removal state (`sheet == 0`).
    ExternalLinks {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        before: Vec<crate::xlinks::ExternalBook>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<crate::xlinks::ExternalBook>,
        #[serde(default)]
        removed_before: bool,
        #[serde(default)]
        removed_after: bool,
    },
    /// Gen 6 CAS workbook external CSV / internal data sources (`sheet == 0`).
    ExternalSources {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        before: Vec<crate::external::Source>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<crate::external::Source>,
    },
    /// Gen 6 CAS legacy CSE array formula region registry (`sh.arrays`).
    LegacyArrays {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        before: Vec<(crate::model::CellRef, (u32, u32, u32, u32))>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<(crate::model::CellRef, (u32, u32, u32, u32))>,
    },
}

/// A canonical snapshot and its surrounding encrypted JSON envelope must fit in one wire frame.
pub fn thread_snapshots_fit<'a>(threads: impl Iterator<Item = &'a crate::notes::ThreadedComment> + Clone) -> bool {
    // Leave room for envelope fields and two traditional notes (64 KiB each, JSON-escaped).
    const BUDGET: usize = 47 * 1024 * 1024;
    let max_encoded = threads.clone().map(|tc| 96 + tc.entries.iter().map(|e|
        72 + 6 * (e.id.len() + e.author.len() + e.timestamp.len() + e.text.len())).sum::<usize>()).sum::<usize>();
    if max_encoded <= BUDGET { return true; }
    let mut bytes = 0usize;
    for thread in threads {
        bytes += 96;
        for e in &thread.entries {
            bytes += 72;
            for s in [&e.id, &e.author, &e.timestamp, &e.text] {
                bytes += s.bytes().map(|b| match b {
                        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
                        0..=31 => 6,
                        _ => 1,
                }).sum::<usize>();
            }
            if bytes > BUDGET { return false; }
        }
    }
    true
}

impl SheetMetaKind {
    /// Downgrade `RowHeightsAuto` to legacy `RowHeights` when targeting a peer that has not
    /// negotiated `row_height_wire_version >= 1`.
    pub fn downgrade_for_legacy_row_height(&self) -> Option<Self> {
        match self {
            Self::RowHeightsAuto(items) => Some(Self::RowHeights(
                items.iter().map(|&(r, h, _)| (r, h)).collect(),
            )),
            _ => None,
        }
    }

    pub fn adapt_for_row_height_cap(self, supports_auto: bool) -> Self {
        if supports_auto {
            self
        } else if let Self::RowHeightsAuto(items) = self {
            Self::RowHeights(items.into_iter().map(|(r, h, _)| (r, h)).collect())
        } else {
            self
        }
    }

    pub fn table_filter(
        name: &str,
        range: (u32, u32, u32, u32),
        before: Option<&crate::sort_filter::Filter>,
        after: Option<&crate::sort_filter::Filter>,
    ) -> Self {
        use crate::cell_shift_patch::OverlayFilter;
        Self::TableFilter {
            name: name.to_owned(),
            range,
            before: before.map(OverlayFilter::capture).map(Box::new),
            after: after.map(OverlayFilter::capture).map(Box::new),
            visibility: None,
        }
    }

    pub fn with_table_visibility(
        mut self,
        before_adv: bool,
        before: &crate::layout::HiddenIndices,
        after_adv: bool,
        after: &crate::layout::HiddenIndices,
    ) -> Self {
        if (before_adv || after_adv) && let Self::TableFilter { visibility, .. } = &mut self {
            *visibility = Some(Box::new(TableFilterVisibility {
                before_adv,
                before_rows: before.intervals().to_vec(),
                after_adv,
                after_rows: after.intervals().to_vec(),
            }));
        }
        self
    }

    pub fn sheet_filter(
        before: Option<&crate::sort_filter::Filter>,
        after: Option<&crate::sort_filter::Filter>,
    ) -> Self {
        Self::sheet_filter_with_hidden(before, after, None, None)
    }

    pub fn sheet_filter_with_hidden(
        before: Option<&crate::sort_filter::Filter>,
        after: Option<&crate::sort_filter::Filter>,
        before_hidden: Option<&crate::layout::HiddenIndices>,
        after_hidden: Option<&crate::layout::HiddenIndices>,
    ) -> Self {
        use crate::cell_shift_patch::OverlayFilter;
        Self::SheetFilter {
            before: before.map(OverlayFilter::capture).map(Box::new),
            after: after.map(OverlayFilter::capture).map(Box::new),
            before_hidden: before_hidden.map(|h| h.intervals().to_vec()),
            after_hidden: after_hidden.map(|h| h.intervals().to_vec()),
            after_adv: None,
        }
    }

    /// State explicitly whether the carried hidden rows are an in-place Advanced Filter.
    pub fn with_after_adv(mut self, adv: Option<bool>) -> Self {
        if let Self::SheetFilter { after_hidden: Some(_), after_adv, .. } = &mut self {
            *after_adv = adv;
        }
        self
    }

    pub fn needs_extended_layout(&self) -> bool {
        matches!(self, Self::PageSetup { before, after }
            if !before.print_area_union.is_empty() || !after.print_area_union.is_empty())
    }

    pub fn needs_filter_time(&self) -> bool {
        match self {
            Self::SheetFilter { before, after, .. } | Self::TableFilter { before, after, .. } => {
                before.iter().chain(after).any(|f| f.uses_filter_time())
            }
            _ => false,
        }
    }

    #[inline]
    pub fn is_host_arbitrated_filter(&self) -> bool {
        matches!(self, Self::TableFilter { .. } | Self::SheetFilter { .. })
    }

    /// Pure CSE removals must arrive before the replacement inputs. Otherwise
    /// an intervening recalc can treat an ordinary new formula as an array
    /// anchor and erase the other writes. Additions still follow their inputs.
    pub fn retires_arrays_before_cells(&self) -> bool {
        let Self::LegacyArrays { before, after } = self else { return false };
        // Outbound registries are canonical (row, column, rectangle).
        before.len() > after.len() && after.iter().all(|&(anchor, rect)| {
            before.binary_search_by_key(&(anchor.row, anchor.col, rect), |&(key, span)| {
                (key.row, key.col, span)
            }).is_ok()
        })
    }

    /// True for all Gen 6 peer-equality metadata variants (`PageSetup` through `LegacyArrays`).
    #[inline]
    pub fn is_peer_eq_meta(&self) -> bool {
        matches!(
            self,
            Self::PageSetup { .. }
                | Self::Outline { .. }
                | Self::Sparklines { .. }
                | Self::TabColor { .. }
                | Self::Scenarios { .. }
                | Self::IgnoredErrors(_)
                | Self::SheetView { .. }
                | Self::SheetProtection { .. }
                | Self::WorkbookProtection { .. }
                | Self::ClearOpenPassword { .. }
                | Self::CalcSettings { .. }
                | Self::ExternalLinks { .. }
                | Self::ExternalSources { .. }
                | Self::LegacyArrays { .. }
        )
    }

    /// True for Gen 6 metadata variants arbitrated on the host (kept out of generic `meta_log`
    /// so Gen 5 peers never choke on them and host enforces CAS, `ProtOp`, and password rules).
    #[inline]
    pub fn is_host_arbitrated_meta(&self) -> bool {
        self.is_peer_eq_meta()
    }

    /// True for any `SheetMetaKind` variant introduced in Gen 6 (`SheetFilter` + peer-equality meta).
    #[inline]
    pub fn requires_gen6_sync(&self) -> bool {
        matches!(self, Self::SheetFilter { .. }) || self.is_peer_eq_meta()
    }

    /// True for workbook-scoped variants that require `sheet == 0`.
    #[inline]
    pub fn is_workbook_level(&self) -> bool {
        matches!(
            self,
            Self::WorkbookProtection { .. }
                | Self::ClearOpenPassword { .. }
                | Self::CalcSettings { .. }
                | Self::ExternalLinks { .. }
                | Self::ExternalSources { .. }
        )
    }

    /// Strip plaintext passwords before broadcasting a host-approved protection frame or storing history.
    pub fn redacted(&self) -> Self {
        match self {
            Self::SheetProtection {
                before,
                after,
                before_ranges,
                after_ranges,
                ..
            } => Self::SheetProtection {
                before: before.clone(),
                after: after.clone(),
                before_ranges: before_ranges.clone(),
                after_ranges: after_ranges.clone(),
                password: None,
            },
            Self::WorkbookProtection { before, after, .. } => Self::WorkbookProtection {
                before: before.clone(),
                after: after.clone(),
                password: None,
            },
            Self::ClearOpenPassword { .. } => Self::ClearOpenPassword {
                password: String::new(),
            },
            other => other.clone(),
        }
    }

    /// Swap `before` and `after` (or flip booleans) for undo replay of reversible Gen 6 metadata edits.
    /// Returns `None` for non-undoable or non-invertible variants (protection, clear open password, LWW view/freeze).
    pub fn inverted(&self) -> Option<Self> {
        match self {
            Self::PageSetup { before, after } => Some(Self::PageSetup {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::Outline { before, after } => Some(Self::Outline {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::Sparklines { before, after } => Some(Self::Sparklines {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::TabColor { before, after } => Some(Self::TabColor {
                before: *after,
                after: *before,
            }),
            Self::Scenarios { before, after } => Some(Self::Scenarios {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::IgnoredErrors(items) => Some(Self::IgnoredErrors(
                items.iter().map(|&(r, c, v)| (r, c, !v)).collect(),
            )),
            Self::CalcSettings { before, after } => Some(Self::CalcSettings {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::ExternalSources { before, after } => Some(Self::ExternalSources {
                before: after.clone(),
                after: before.clone(),
            }),
            Self::LegacyArrays { before, after } => Some(Self::LegacyArrays {
                before: after.clone(),
                after: before.clone(),
            }),
            _ => None,
        }
    }

    pub fn valid(&self, sheet: usize) -> bool {
        if sheet >= MAX_SHEET_INDEX {
            return false;
        }
        match self {
            SheetMetaKind::ColWidths(v) => {
                v.len() <= MAX_COLS as usize
                    && v.iter().all(|&(c, w)| c < MAX_COLS && w.is_finite() && w >= 0.0 && w <= 4096.0)
            }
            SheetMetaKind::RowHeights(v) => {
                v.len() <= 100_000
                    && v.iter().all(|&(r, h)| r < MAX_ROWS && h.is_finite() && h >= 0.0 && h <= 4096.0)
            }
            SheetMetaKind::RowHeightsAuto(v) => {
                v.len() <= 100_000
                    && v.iter().all(|&(r, h, _)| r < MAX_ROWS && h.is_finite() && h >= 0.0 && h <= 4096.0)
            }
            SheetMetaKind::HiddenRows(v) => {
                v.len() <= 100_000 && v.iter().all(|&(r, _)| r < MAX_ROWS)
            }
            SheetMetaKind::HiddenCols(v) => {
                v.len() <= MAX_COLS as usize && v.iter().all(|&(c, _)| c < MAX_COLS)
            }
            SheetMetaKind::Freeze(f) => f.is_none_or(|(r, c)| r < MAX_ROWS && c < MAX_COLS),
            SheetMetaKind::Note { row, col, text, author } => {
                cell_in_bounds(sheet, *row, *col)
                    && author.len() <= MAX_SHORT_TEXT
                    && text.as_ref().is_none_or(|t| t.len() <= 64 * 1024)
            }
            SheetMetaKind::Thread { row, col, thread } => {
                cell_in_bounds(sheet, *row, *col) && thread_snapshots_fit(thread.iter())
                    && thread.as_ref().is_none_or(|tc| {
                        tc.r == *row
                            && tc.c == *col
                            && tc.entries.len() <= MAX_THREAD_ENTRIES
                            && tc.entries.iter().all(thread_entry_valid)
                    })
            }
            SheetMetaKind::ThreadChange { row, col, before, after, before_note, legacy_note } => {
                cell_in_bounds(sheet, *row, *col)
                    && thread_snapshots_fit(before.as_deref().into_iter().chain(after.as_deref()))
                    && before.as_deref().into_iter().chain(after.as_deref()).all(|tc| tc.r == *row && tc.c == *col
                        && tc.entries.len() <= MAX_THREAD_ENTRIES && tc.entries.iter().all(thread_entry_valid))
                    && before_note.as_deref().is_none_or(|n| before.is_none() && n.r == *row && n.c == *col
                        && n.author.len() <= MAX_SHORT_TEXT && n.text.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
                    && legacy_note.as_deref().is_none_or(|n| after.is_none() && n.r == *row && n.c == *col
                        && n.author.len() <= MAX_SHORT_TEXT && n.text.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            }
            SheetMetaKind::ThreadReply { row, col, seed_root, entry } => {
                cell_in_bounds(sheet, *row, *col)
                    && !entry.id.is_empty()
                    && thread_entry_valid(entry)
                    && seed_root.as_deref().is_none_or(|r| !r.id.is_empty() && thread_entry_valid(r))
            }
            SheetMetaKind::ThreadResolve { row, col, seed_root, .. } => {
                cell_in_bounds(sheet, *row, *col)
                    && seed_root.as_deref().is_none_or(|r| !r.id.is_empty() && thread_entry_valid(r))
            }
            SheetMetaKind::Hyperlink { row, col, target, tooltip } => {
                cell_in_bounds(sheet, *row, *col)
                    && tooltip.len() <= 1024
                    && target.as_ref().is_none_or(|t| t.len() <= 4096)
            }
            SheetMetaKind::AutoFilter { range } => range.is_none_or(|(r1, c1, r2, c2)| {
                cell_in_bounds(sheet, r1, c1)
                    && cell_in_bounds(sheet, r2, c2)
                    && r1 <= r2
                    && c1 <= c2
            }),
            SheetMetaKind::TableFilter { name, range, before, after, visibility } => {
                !name.is_empty() && name.chars().count() <= 255
                    && cell_in_bounds(sheet, range.0, range.1)
                    && cell_in_bounds(sheet, range.2, range.3)
                    && range.0 <= range.2 && range.1 <= range.3
                    && before.iter().chain(after).all(|f| f.valid_for_table(*range))
                    && visibility.as_deref().is_none_or(|v| {
                        (v.before_adv || v.after_adv)
                            && crate::cell_shift_patch::valid_row_intervals(&v.before_rows)
                            && crate::cell_shift_patch::valid_row_intervals(&v.after_rows)
                            && (!v.before_adv || !v.before_rows.is_empty())
                            && (!v.after_adv || !v.after_rows.is_empty())
                    })
                    && before.iter().chain(after).map(|f| f.item_count()).sum::<usize>()
                        .saturating_add(visibility.as_deref().map_or(0, |v| v.before_rows.len() + v.after_rows.len()))
                        <= MAX_BATCH_ITEMS
            }
            SheetMetaKind::SheetFilter { before, after, before_hidden, after_hidden, after_adv } => {
                before.iter().chain(after).all(|f| f.valid_for_sheet())
                    && (after_adv.is_none() || after_hidden.is_some())
                    && (before_hidden.is_none() || after_hidden.is_some())
                    && before_hidden
                        .as_deref()
                        .is_none_or(crate::cell_shift_patch::valid_row_intervals)
                    && after_hidden
                        .as_deref()
                        .is_none_or(crate::cell_shift_patch::valid_row_intervals)
                    && before
                        .iter()
                        .chain(after)
                        .map(|f| f.item_count())
                        .sum::<usize>()
                        .saturating_add(before_hidden.as_ref().map_or(0, Vec::len))
                        .saturating_add(after_hidden.as_ref().map_or(0, Vec::len))
                        <= MAX_BATCH_ITEMS
            }
            SheetMetaKind::SheetTab(tab) => match tab {
                SheetTabSync::Add { name } => !name.is_empty() && name.len() <= MAX_SHORT_TEXT,
                SheetTabSync::Rename { index, name } => {
                    *index < MAX_SHEET_INDEX && !name.is_empty() && name.len() <= MAX_SHORT_TEXT
                }
                SheetTabSync::Delete { index } => *index < MAX_SHEET_INDEX,
                SheetTabSync::Move { from, to } => *from < MAX_SHEET_INDEX && *to < MAX_SHEET_INDEX,
                SheetTabSync::Visibility { name, .. } => name.len() <= 256,
            },
            SheetMetaKind::PageSetup { before, after } => {
                crate::cell_shift_patch::valid_page_setup(before)
                    && crate::cell_shift_patch::valid_page_setup(after)
            }
            SheetMetaKind::Outline { before, after } => before.valid() && after.valid(),
            SheetMetaKind::Sparklines { before, after } => {
                before.len() <= 10_000
                    && after.len() <= 10_000
                    && before
                        .iter()
                        .chain(after)
                        .all(crate::cell_shift_patch::valid_sparkline)
            }
            SheetMetaKind::TabColor { .. } => true,
            SheetMetaKind::Scenarios { before, after } => before.valid() && after.valid(),
            SheetMetaKind::IgnoredErrors(v) => {
                v.len() <= 100_000
                    && v.iter().all(|&(r, c, _)| cell_in_bounds(sheet, r, c))
            }
            SheetMetaKind::SheetView { .. } => true,
            SheetMetaKind::SheetProtection {
                before,
                after,
                before_ranges,
                after_ranges,
                password,
            } => {
                before
                    .as_deref()
                    .is_none_or(crate::cell_shift_patch::valid_sheet_protection)
                    && after
                        .as_deref()
                        .is_none_or(crate::cell_shift_patch::valid_sheet_protection)
                    && before_ranges.len() <= 1_024
                    && after_ranges.len() <= 1_024
                    && before_ranges
                        .iter()
                        .chain(after_ranges)
                        .all(crate::cell_shift_patch::valid_protected_range)
                    && before_ranges
                        .iter()
                        .chain(after_ranges)
                        .map(|r| r.sqref.len())
                        .fold(0usize, usize::saturating_add)
                        <= 10_000
                    && password.as_ref().is_none_or(|p| p.len() <= MAX_SHORT_TEXT)
            }
            SheetMetaKind::WorkbookProtection {
                before,
                after,
                password,
            } => {
                sheet == 0
                    && before
                        .as_deref()
                        .is_none_or(crate::cell_shift_patch::valid_workbook_protection)
                    && after
                        .as_deref()
                        .is_none_or(crate::cell_shift_patch::valid_workbook_protection)
                    && password.as_ref().is_none_or(|p| p.len() <= MAX_SHORT_TEXT)
            }
            SheetMetaKind::ClearOpenPassword { password } => {
                sheet == 0 && open_password_length_ok(password)
            }
            SheetMetaKind::CalcSettings { before, after } => {
                sheet == 0 && before.valid() && after.valid()
            }
            SheetMetaKind::ExternalLinks { before, after, .. } => {
                sheet == 0
                    && crate::peer_meta::valid_external_links_list(before)
                    && crate::peer_meta::valid_external_links_list(after)
                    && crate::peer_meta::external_links_cache_budget_ok(
                        before.iter().chain(after.iter()),
                    )
            }
            SheetMetaKind::ExternalSources { before, after } => {
                sheet == 0
                    && crate::peer_meta::valid_external_sources_list(before)
                    && crate::peer_meta::valid_external_sources_list(after)
            }
            SheetMetaKind::LegacyArrays { before, after } => {
                crate::peer_meta::valid_legacy_arrays_list(before, false)
                    && crate::peer_meta::valid_legacy_arrays_list(after, true)
            }
        }
    }
}

/// 默认单元格编辑租约时长（毫秒）
pub const DEFAULT_LEASE_TTL_MS: u64 = 20_000;

/// 按行列增删重算单元格坐标；落入被删除行/列或被推出 Excel 表格边界的坐标返回 `None`。
pub fn shift_structural_coord(
    r: u32,
    c: u32,
    op: &crate::structural::Structural,
) -> Option<(u32, u32)> {
    use crate::structural::Structural as S;
    let axis = |v: u32, at: u32, n: u32, del: bool, limit: u32| -> Option<u32> {
        if del {
            if v < at {
                Some(v)
            } else if v < at.saturating_add(n) {
                None
            } else {
                Some(v - n)
            }
        } else if v >= at {
            v.checked_add(n).filter(|&nv| nv < limit)
        } else {
            (v < limit).then_some(v)
        }
    };
    match op {
        S::InsertRows { at, n } => axis(r, *at, *n, false, MAX_ROWS).map(|nr| (nr, c)),
        S::DeleteRows { at, n } => axis(r, *at, *n, true, MAX_ROWS).map(|nr| (nr, c)),
        S::InsertCols { at, n } => axis(c, *at, *n, false, MAX_COLS).map(|nc| (r, nc)),
        S::DeleteCols { at, n } => axis(c, *at, *n, true, MAX_COLS).map(|nc| (r, nc)),
    }
}

/// 按行列增删重算合并区域坐标；若被完全删除、缩退为单格或越出边界则返回 `None`。
pub fn shift_structural_merge_rect(
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    op: &crate::structural::Structural,
) -> Option<(u32, u32, u32, u32)> {
    use crate::structural::Structural as S;
    let shift = op.reference_shift();
    let mapped = crate::refs::MappedShift { shift: &shift, insertions: &[] };
    match *op {
        S::InsertRows { at, n } => {
            let nr1 = if r1 >= at { r1.checked_add(n)? } else { r1 };
            let nr2 = if r2 >= at { r2.checked_add(n)? } else { r2 };
            (nr1 < MAX_ROWS && nr2 < MAX_ROWS && (nr2 > nr1 || c2 > c1)).then_some((nr1, c1, nr2, c2))
        }
        S::DeleteRows { .. } => {
            let (a, b) = mapped.map_range(r1, r2)?;
            (b > a || c2 > c1).then_some((a, c1, b, c2))
        }
        S::InsertCols { at, n } => {
            let nc1 = if c1 >= at { c1.checked_add(n)? } else { c1 };
            let nc2 = if c2 >= at { c2.checked_add(n)? } else { c2 };
            (nc1 < MAX_COLS && nc2 < MAX_COLS && (r2 > r1 || nc2 > nc1)).then_some((r1, nc1, r2, nc2))
        }
        S::DeleteCols { .. } => {
            let (a, b) = mapped.map_range(c1, c2)?;
            (r2 > r1 || b > a).then_some((r1, a, r2, b))
        }
    }
}

/// 按整行/整列块移动（`AxisPermute`：`[from, from+n) -> [at, at+n)`）重算单元格坐标。
pub fn permute_axis_coord(
    r: u32,
    c: u32,
    axis: crate::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) -> Option<(u32, u32)> {
    if r >= MAX_ROWS || c >= MAX_COLS || n == 0 {
        return None;
    }
    let limit = match axis {
        crate::refs::Axis::Row => MAX_ROWS,
        crate::refs::Axis::Col => MAX_COLS,
    };
    if from.checked_add(n).is_none_or(|e| e > limit) || at.checked_add(n).is_none_or(|e| e > limit) {
        return None;
    }
    if from == at {
        return Some((r, c));
    }
    match axis {
        crate::refs::Axis::Row => Some((crate::refs::permute_index(r, from, n, at), c)),
        crate::refs::Axis::Col => Some((r, crate::refs::permute_index(c, from, n, at))),
    }
}

/// 按整行/整列块移动重算合并区域坐标（与 `Sheet::move_axis_inner` 保持一致）。
pub fn permute_axis_merge_rect(
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    axis: crate::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) -> Option<(u32, u32, u32, u32)> {
    if r1 > r2 || c1 > c2 || r2 >= MAX_ROWS || c2 >= MAX_COLS {
        return None;
    }
    let tx = crate::transform::CoordTransform::from_axis_permute(0, axis, from, n, at)?;
    if let Some(nm) = tx.map_rect((r1, c1, r2, c2)) {
        return (nm.2 > nm.0 || nm.3 > nm.1).then_some(nm);
    }
    use crate::structural::Structural as S;
    let rows = axis == crate::refs::Axis::Row;
    let del_sh = (if rows {
        S::DeleteRows { at: from, n }
    } else {
        S::DeleteCols { at: from, n }
    })
    .reference_shift();
    let ins_sh = (if rows {
        S::InsertRows { at, n }
    } else {
        S::InsertCols { at, n }
    })
    .reference_shift();
    let del_ms = crate::refs::MappedShift {
        shift: &del_sh,
        insertions: &[],
    };
    let ins_ms = crate::refs::MappedShift {
        shift: &ins_sh,
        insertions: &[],
    };
    if rows {
        let (a, b) = del_ms
            .map_range(r1, r2)
            .and_then(|(x, y)| ins_ms.map_range(x, y))?;
        (b < MAX_ROWS && (b > a || c2 > c1)).then_some((a, c1, b, c2))
    } else {
        let (a, b) = del_ms
            .map_range(c1, c2)
            .and_then(|(x, y)| ins_ms.map_range(x, y))?;
        (b < MAX_COLS && (r2 > r1 || b > a)).then_some((r1, a, r2, b))
    }
}

/// 单元格编辑租约：同一格同一时刻只允许一个站点在编辑。
///
/// 时间用毫秒（调用方传单调时钟），过期由宿主清理——断线/崩溃的人不会把格子永久锁死。
#[derive(Clone, Debug)]
pub struct LockTable {
    map: HashMap<(usize, u32, u32), Holder>,
    /// 租约时长（毫秒）
    pub ttl_ms: u64,
}

impl Default for LockTable {
    fn default() -> Self {
        Self::new(DEFAULT_LEASE_TTL_MS)
    }
}

#[derive(Clone, Debug)]
pub struct Holder {
    pub site: u32,
    pub name: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LockOutcome {
    /// 拿到了
    Granted,
    /// 原本就是自己，续期
    Refreshed,
    /// 被别人占着
    Denied { holder: u32, name: String },
}

impl LockTable {
    pub fn new(ttl_ms: u64) -> Self {
        Self { map: HashMap::new(), ttl_ms }
    }

    pub fn request(
        &mut self,
        sheet: usize,
        row: u32,
        col: u32,
        site: u32,
        name: &str,
        now_ms: u64,
    ) -> LockOutcome {
        let key = (sheet, row, col);
        match self.map.get_mut(&key) {
            Some(h) if h.site == site => {
                h.at_ms = now_ms;
                LockOutcome::Refreshed
            }
            Some(h) if now_ms.saturating_sub(h.at_ms) < self.ttl_ms => LockOutcome::Denied {
                holder: h.site,
                name: h.name.clone(),
            },
            // 过期：直接顶掉
            _ => {
                self.map.insert(
                    key,
                    Holder { site, name: name.to_string(), at_ms: now_ms },
                );
                LockOutcome::Granted
            }
        }
    }

    pub fn release(&mut self, sheet: usize, row: u32, col: u32, site: u32) -> bool {
        let key = (sheet, row, col);
        if self.map.get(&key).map(|h| h.site) == Some(site) {
            self.map.remove(&key);
            true
        } else {
            false
        }
    }

    /// 清掉过期租约，返回被清掉的格子
    pub fn expire(&mut self, now_ms: u64) -> Vec<(usize, u32, u32, u32)> {
        let ttl = self.ttl_ms;
        let dead: Vec<((usize, u32, u32), u32)> = self
            .map
            .iter()
            .filter(|(_, h)| now_ms.saturating_sub(h.at_ms) >= ttl)
            .map(|(k, h)| (*k, h.site))
            .collect();
        for (k, _) in &dead {
            self.map.remove(k);
        }
        dead.into_iter().map(|((s, r, c), site)| (s, r, c, site)).collect()
    }

    pub fn holder(&self, sheet: usize, row: u32, col: u32) -> Option<&Holder> {
        self.map.get(&(sheet, row, col))
    }

    /// 若该格当前由其他站点持有未过期租约，返回持有者信息
    pub fn holder_other(
        &self,
        sheet: usize,
        row: u32,
        col: u32,
        site: u32,
        now_ms: u64,
    ) -> Option<&Holder> {
        self.map.get(&(sheet, row, col)).filter(|h| {
            h.site != site && now_ms.saturating_sub(h.at_ms) < self.ttl_ms
        })
    }

    pub fn is_locked_by_other(&self, sheet: usize, row: u32, col: u32, site: u32) -> bool {
        self.map.get(&(sheet, row, col)).map(|h| h.site != site).unwrap_or(false)
    }

    /// 检查矩形区域内是否存在其他站点的未过期编辑租约（复杂度仅与活跃锁数相关）
    pub fn conflicts_rect(
        &self,
        sheet: usize,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        let (ra, rb) = (r1.min(r2), r1.max(r2));
        let (ca, cb) = (c1.min(c2), c1.max(c2));
        self.map
            .iter()
            .find(|((sh, r, c), h)| {
                *sh == sheet
                    && *r >= ra
                    && *r <= rb
                    && *c >= ca
                    && *c <= cb
                    && h.site != site
                    && now_ms.saturating_sub(h.at_ms) < self.ttl_ms
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 检查结构性增删行列是否会删除或平移其他站点正持有的活跃编辑租约
    pub fn conflicts_structural(
        &self,
        sheet: usize,
        op: &crate::structural::Structural,
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        use crate::structural::Structural as S;
        self.map
            .iter()
            .find(|((sh, r, c), h)| {
                if *sh != sheet
                    || h.site == site
                    || now_ms.saturating_sub(h.at_ms) >= self.ttl_ms
                {
                    return false;
                }
                match op {
                    S::InsertRows { at, .. } | S::DeleteRows { at, .. } => *r >= *at,
                    S::InsertCols { at, .. } | S::DeleteCols { at, .. } => *c >= *at,
                }
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 结构性增删行列后同步平移租约表坐标；被删行/列上的租约一并移除
    pub fn shift_structural(&mut self, sheet: usize, op: &crate::structural::Structural) {
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh == sheet {
                if let Some((nr, nc)) = shift_structural_coord(r, c, op) {
                    self.map.insert((sh, nr, nc), h);
                }
            } else {
                self.map.insert((sh, r, c), h);
            }
        }
    }

    /// 检查批量删除不连续行区间是否会删除或平移其他站点正持有的活跃编辑租约（任何 `row >= min_start_row` 均冲突）
    pub fn conflicts_delete_row_intervals(
        &self,
        sheet: usize,
        intervals: &[(u32, u32)],
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        let min_row = intervals.iter().map(|&(lo, _)| lo).min()?;
        self.map
            .iter()
            .find(|((sh, r, _), h)| {
                *sh == sheet
                    && *r >= min_row
                    && h.site != site
                    && now_ms.saturating_sub(h.at_ms) < self.ttl_ms
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 检查列带批量删除（或其撤销）是否会删除或平移其他站点正持有的活跃编辑租约
    pub fn conflicts_band_rows(
        &self,
        sheet: usize,
        bands: &[crate::band_delete::BandRowIntervals],
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        self.map
            .iter()
            .find(|((sh, r, c), h)| {
                *sh == sheet
                    && h.site != site
                    && now_ms.saturating_sub(h.at_ms) < self.ttl_ms
                    && bands
                        .iter()
                        .any(|b| (b.cols.0..=b.cols.1).contains(c) && *r >= b.first_row())
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 批量删除不连续行区间后单遍同步平移租约表坐标；被删行上的租约一并移除
    pub fn shift_delete_row_intervals(&mut self, sheet: usize, intervals: &[(u32, u32)]) {
        if self.map.is_empty() {
            return;
        }
        let Some(del) = crate::structural::RowDeleteMap::from_intervals(intervals) else {
            return;
        };
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh == sheet {
                if let Some(nr) = del.map(r) {
                    self.map.insert((sh, nr, c), h);
                }
            } else {
                self.map.insert((sh, r, c), h);
            }
        }
    }

    /// 单遍按 `StructuralBatch` 同步平移租约表坐标；被删行/列或越界租约一并移除。
    pub fn shift_structural_batch(&mut self, sheet: usize, batch: &StructuralBatch) {
        if self.map.is_empty() || batch.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh == sheet {
                if let Some((nr, nc)) = batch.map_coord(r, c) {
                    self.map.insert((sh, nr, nc), h);
                }
            } else {
                self.map.insert((sh, r, c), h);
            }
        }
    }

    /// 工作表插入后同步平移租约表中的表索引
    pub fn shift_sheets_insert(&mut self, at: usize, count: usize) {
        if count == 0 || self.map.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh >= at {
                if let Some(nsh) = sh.checked_add(count).filter(|&s| s < MAX_SHEET_INDEX) {
                    self.map.insert((nsh, r, c), h);
                }
            } else {
                self.map.insert((sh, r, c), h);
            }
        }
    }

    /// 工作表删除后同步平移租约表中的表索引；被删工作表上的租约一并移除
    pub fn shift_sheets_delete(&mut self, at: usize, count: usize) {
        if count == 0 || self.map.is_empty() {
            return;
        }
        let end = at.saturating_add(count);
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh < at {
                self.map.insert((sh, r, c), h);
            } else if sh >= end {
                self.map.insert((sh - count, r, c), h);
            }
        }
    }

    /// 检查指定工作表上是否存在其他站点持有的未过期编辑租约（供删表前租约冲突检查）
    pub fn conflicts_sheet(
        &self,
        sheet: usize,
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        self.map
            .iter()
            .find(|((sh, _, _), h)| {
                *sh == sheet && h.site != site && now_ms.saturating_sub(h.at_ms) < self.ttl_ms
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 工作表重排（`reorder_sheet(from, to)`）后同步置换租约表中的表索引
    pub fn reorder_sheet(&mut self, from: usize, to: usize) {
        if from == to || self.map.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            let nsh = remap_sheet_index_reorder(sh, from, to);
            self.map.insert((nsh, r, c), h);
        }
    }

    /// 检查整行/整列块移动是否会触及置换带 `[lo, hi)` 内其他站点持有的活跃编辑租约
    pub fn conflicts_axis_permute(
        &self,
        sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
        site: u32,
        now_ms: u64,
    ) -> Option<((u32, u32), &Holder)> {
        if n == 0 || from == at {
            return None;
        }
        let lo = from.min(at);
        let hi = from.saturating_add(n).max(at.saturating_add(n));
        self.map
            .iter()
            .find(|((sh, r, c), h)| {
                if *sh != sheet
                    || h.site == site
                    || now_ms.saturating_sub(h.at_ms) >= self.ttl_ms
                {
                    return false;
                }
                let coord = match axis {
                    crate::refs::Axis::Row => *r,
                    crate::refs::Axis::Col => *c,
                };
                coord >= lo && coord < hi
            })
            .map(|((_, r, c), h)| ((*r, *c), h))
    }

    /// 整行/整列块移动后同步双射置换租约表坐标
    pub fn permute_axis(
        &mut self,
        sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) {
        if n == 0 || from == at {
            return;
        }
        let old = std::mem::take(&mut self.map);
        for ((sh, r, c), h) in old {
            if sh == sheet {
                if let Some((nr, nc)) = permute_axis_coord(r, c, axis, from, n, at) {
                    self.map.insert((sh, nr, nc), h);
                }
            } else {
                self.map.insert((sh, r, c), h);
            }
        }
    }

    /// 释放同一站点除 `keep` 外的其余租约，防止单成员遗留或批量占满整表锁
    pub fn release_all_except(
        &mut self,
        site: u32,
        keep: (usize, u32, u32),
    ) -> Vec<(usize, u32, u32)> {
        let victims: Vec<(usize, u32, u32)> = self
            .map
            .iter()
            .filter(|(k, h)| h.site == site && **k != keep)
            .map(|(k, _)| *k)
            .collect();
        for k in &victims {
            self.map.remove(k);
        }
        victims
    }

    /// 更新指定站点持有租约的显示名称（不重置续期时间戳）
    pub fn rename_site(&mut self, site: u32, name: &str) {
        for h in self.map.values_mut() {
            if h.site == site {
                h.name = name.to_string();
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = ((usize, u32, u32), &Holder)> {
        self.map.iter().map(|(k, h)| (*k, h))
    }
}

/// A checked destination-to-source permutation. Its digest covers the exact
/// LWW operations and style changes the sender would otherwise transmit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SortPermutation {
    pub structural_revision: usize,
    pub sheet: usize,
    pub name: String,
    pub region: (u32, u32, u32, u32),
    pub horizontal: bool,
    pub order: Vec<u32>,
    pub first_ts: u64,
    pub site: u32,
    pub digest: [u8; 32],
}

impl SortPermutation {
    pub fn valid(&self) -> bool {
        let (r1, c1, r2, c2) = self.region;
        if !cell_in_bounds(self.sheet, r2, c2) || r1 > r2 || c1 > c2
            || self.name.len() > 1024 || self.first_ts == 0 || !ts_ok(self.first_ts) {
            return false;
        }
        // Bound candidate reconstruction even for a syntactically valid sparse rectangle.
        let area = u64::from(r2-r1+1) * u64::from(c2-c1+1);
        let (first, last) = if self.horizontal { (c1, c2) } else { (r1, r2) };
        if area > MAX_SORT_CELLS || self.order.len() != (last-first+1) as usize { return false; }
        let mut seen = vec![false; self.order.len()];
        self.order.iter().all(|&line| (first..=last).contains(&line)
            && !std::mem::replace(&mut seen[(line-first) as usize], true))
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SortResponse {
    Accepted,
    NeedCells,
    Locked { structural_revision: usize },
}

/// Only the rejected writer receives these corrections. A correction applies
/// if the optimistic sort still owns that coordinate at the given timestamp.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SortRepair {
    pub rejected_ts: u64,
    pub row: u32,
    pub col: u32,
    pub cell: Option<Op>,
    pub style: Option<(crate::style::CellStyle, Option<crate::style::CellStyle>)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AxisStylePatch {
    #[serde(default)]
    pub rows: Vec<(u32, Option<crate::style::CellStyle>)>,
    #[serde(default)]
    pub cols: Vec<(u32, Option<crate::style::CellStyle>)>,
}

impl AxisStylePatch {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cols.is_empty()
    }

    pub fn is_within_limits(&self) -> bool {
        self.rows.len() <= MAX_BATCH_ITEMS
            && self.cols.len() <= MAX_BATCH_ITEMS
            && self.rows.iter().all(|(r, _)| *r < MAX_ROWS)
            && self.cols.iter().all(|(c, _)| *c < MAX_COLS)
    }
}

/// Span+palette compressed representation of row/column default styles.
/// Eliminates per-index expansion of `AxisStyles` across `Ctrl+A` / 150k+ styled rows.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AxisStyleSpanPatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub palette: Vec<crate::style::CellStyle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<(u32, u32, Option<u16>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cols: Vec<(u32, u32, Option<u16>)>,
}

impl AxisStyleSpanPatch {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cols.is_empty()
    }

    pub fn is_within_limits(&self) -> bool {
        self.palette.len() <= u16::MAX as usize + 1
            && self.rows.len() <= MAX_BATCH_ITEMS
            && self.cols.len() <= MAX_BATCH_ITEMS
            && self.rows.iter().all(|&(lo, hi, idx)| {
                lo <= hi && hi < MAX_ROWS && idx.is_none_or(|i| (i as usize) < self.palette.len())
            })
            && self.cols.iter().all(|&(lo, hi, idx)| {
                lo <= hi && hi < MAX_COLS && idx.is_none_or(|i| (i as usize) < self.palette.len())
            })
    }

    pub fn contains_row(&self, row: u32) -> bool {
        self.rows.iter().any(|&(lo, hi, _)| row >= lo && row <= hi)
    }

    pub fn contains_col(&self, col: u32) -> bool {
        self.cols.iter().any(|&(lo, hi, _)| col >= lo && col <= hi)
    }

    pub fn first_anchor(&self) -> (u32, u32) {
        self.rows
            .first()
            .map(|&(lo, _, _)| (lo, 0))
            .or_else(|| self.cols.first().map(|&(lo, _, _)| (0, lo)))
            .unwrap_or_default()
    }

    pub fn total_indices(&self) -> usize {
        let row_n: usize = self
            .rows
            .iter()
            .map(|&(lo, hi, _)| (hi.saturating_sub(lo) as usize).saturating_add(1))
            .fold(0usize, usize::saturating_add);
        let col_n: usize = self
            .cols
            .iter()
            .map(|&(lo, hi, _)| (hi.saturating_sub(lo) as usize).saturating_add(1))
            .fold(0usize, usize::saturating_add);
        row_n.saturating_add(col_n)
    }

    /// Compress an expanded legacy [`AxisStylePatch`] into a deduped palette + coalesced spans.
    /// Returns `None` if distinct styles exceed `u16::MAX + 1` (65,536), never mapping palette
    /// overflow into the `None` "clear axis style" sentinel.
    pub fn try_from_legacy(patch: &AxisStylePatch) -> Option<Self> {
        let mut palette: Vec<crate::style::CellStyle> = Vec::new();
        let mut by_hash: HashMap<u64, Vec<u16>> = HashMap::new();
        let mut intern = |st: &crate::style::CellStyle| -> Option<u16> {
            let h = cell_style_hash(st);
            if let Some(bucket) = by_hash.get(&h) {
                for &idx in bucket {
                    if &palette[idx as usize] == st {
                        return Some(idx);
                    }
                }
            }
            let idx = u16::try_from(palette.len()).ok()?;
            palette.push(st.clone());
            by_hash.entry(h).or_default().push(idx);
            Some(idx)
        };
        let mut compress_axis = |items: &[(u32, Option<crate::style::CellStyle>)]| -> Option<Vec<(u32, u32, Option<u16>)>> {
            if items.is_empty() {
                return Some(Vec::new());
            }
            let mut spans: Vec<(u32, u32, Option<u16>)> = Vec::new();
            let mut push_span = |pos: u32, idx: Option<u16>| {
                if let Some(last) = spans.last_mut()
                    && last.2 == idx
                    && last.1.checked_add(1) == Some(pos)
                {
                    last.1 = pos;
                } else {
                    spans.push((pos, pos, idx));
                }
            };
            if items.windows(2).all(|w| w[0].0 < w[1].0) {
                for (pos, st_opt) in items {
                    let idx = match st_opt {
                        Some(st) => Some(intern(st)?),
                        None => None,
                    };
                    push_span(*pos, idx);
                }
            } else {
                // Keep last write per duplicate index in sorted order before interning so
                // overwritten entries do not needlessly consume palette slots.
                let mut dedup: BTreeMap<u32, Option<&crate::style::CellStyle>> = BTreeMap::new();
                for (pos, st_opt) in items {
                    dedup.insert(*pos, st_opt.as_ref());
                }
                for (pos, st_opt) in dedup {
                    let idx = match st_opt {
                        Some(st) => Some(intern(st)?),
                        None => None,
                    };
                    push_span(pos, idx);
                }
            }
            Some(spans)
        };
        let rows = compress_axis(&patch.rows)?;
        let cols = compress_axis(&patch.cols)?;
        Some(Self { palette, rows, cols })
    }

    /// Compress an expanded legacy [`AxisStylePatch`] into one or more [`AxisStyleSpanPatch`]
    /// chunks so inputs with > 65,536 distinct styles split losslessly without palette aliasing
    /// or clearing styles.
    pub fn from_legacy_chunks(patch: &AxisStylePatch) -> Vec<Self> {
        if patch.is_empty() {
            return Vec::new();
        }
        if let Some(single) = Self::try_from_legacy(patch) {
            return vec![single];
        }
        fn dedup_axis<'a>(
            items: &'a [(u32, Option<crate::style::CellStyle>)],
        ) -> Vec<(u32, Option<&'a crate::style::CellStyle>)> {
            if items.windows(2).all(|w| w[0].0 < w[1].0) {
                items.iter().map(|(p, s)| (*p, s.as_ref())).collect()
            } else {
                let mut dedup: BTreeMap<u32, Option<&'a crate::style::CellStyle>> = BTreeMap::new();
                for (pos, st_opt) in items {
                    dedup.insert(*pos, st_opt.as_ref());
                }
                dedup.into_iter().collect()
            }
        }
        let push_span = |spans: &mut Vec<(u32, u32, Option<u16>)>, pos: u32, idx: Option<u16>| {
            if let Some(last) = spans.last_mut()
                && last.2 == idx
                && last.1.checked_add(1) == Some(pos)
            {
                last.1 = pos;
            } else {
                spans.push((pos, pos, idx));
            }
        };
        let mut chunks: Vec<Self> = Vec::new();
        let mut palette: Vec<crate::style::CellStyle> = Vec::new();
        let mut by_hash: HashMap<u64, Vec<u16>> = HashMap::new();
        let mut rows: Vec<(u32, u32, Option<u16>)> = Vec::new();
        let mut cols: Vec<(u32, u32, Option<u16>)> = Vec::new();
        let flush = |chunks: &mut Vec<Self>,
                     palette: &mut Vec<crate::style::CellStyle>,
                     by_hash: &mut HashMap<u64, Vec<u16>>,
                     rows: &mut Vec<(u32, u32, Option<u16>)>,
                     cols: &mut Vec<(u32, u32, Option<u16>)>| {
            if !rows.is_empty() || !cols.is_empty() {
                chunks.push(Self {
                    palette: std::mem::take(palette),
                    rows: std::mem::take(rows),
                    cols: std::mem::take(cols),
                });
                by_hash.clear();
            }
        };
        for (is_row, entries) in [
            (true, dedup_axis(&patch.rows)),
            (false, dedup_axis(&patch.cols)),
        ] {
            for (pos, st_opt) in entries {
                let idx = match st_opt {
                    None => None,
                    Some(st) => match intern_palette_style(&mut palette, &mut by_hash, st) {
                        Some(id) => Some(id),
                        None => {
                            flush(&mut chunks, &mut palette, &mut by_hash, &mut rows, &mut cols);
                            let id = intern_palette_style(&mut palette, &mut by_hash, st)
                                .expect("empty palette always accepts first style");
                            Some(id)
                        }
                    },
                };
                if is_row {
                    push_span(&mut rows, pos, idx);
                } else {
                    push_span(&mut cols, pos, idx);
                }
            }
        }
        flush(&mut chunks, &mut palette, &mut by_hash, &mut rows, &mut cols);
        chunks
    }

    /// Compress an expanded legacy [`AxisStylePatch`] into a deduped palette + coalesced spans.
    /// Panics if distinct styles exceed 65,536; production callers handling unbounded inputs
    /// must use [`Self::try_from_legacy`] or [`Self::from_legacy_chunks`].
    pub fn from_legacy(patch: &AxisStylePatch) -> Self {
        Self::try_from_legacy(patch).expect(
            "AxisStyleSpanPatch palette overflow (> 65536 distinct styles): use try_from_legacy or from_legacy_chunks",
        )
    }

    /// Stream bounded legacy [`AxisStylePatch`] chunks for Gen 8 / legacy peers without
    /// expanding all spans into memory at once. Returns early if `f` returns `false`.
    pub fn for_each_legacy_chunk(
        &self,
        max_entries_per_chunk: usize,
        mut f: impl FnMut(AxisStylePatch) -> bool,
    ) {
        let cap = max_entries_per_chunk.max(1);
        let mut cur_rows = Vec::with_capacity(cap.min(256));
        for &(lo, hi, idx) in &self.rows {
            let st = idx.and_then(|i| self.palette.get(i as usize).cloned());
            for r in lo..=hi {
                cur_rows.push((r, st.clone()));
                if cur_rows.len() >= cap {
                    if !f(AxisStylePatch {
                        rows: std::mem::take(&mut cur_rows),
                        cols: Vec::new(),
                    }) {
                        return;
                    }
                }
            }
        }
        if !cur_rows.is_empty()
            && !f(AxisStylePatch {
                rows: cur_rows,
                cols: Vec::new(),
            })
        {
            return;
        }
        let mut cur_cols = Vec::with_capacity(cap.min(256));
        for &(lo, hi, idx) in &self.cols {
            let st = idx.and_then(|i| self.palette.get(i as usize).cloned());
            for c in lo..=hi {
                cur_cols.push((c, st.clone()));
                if cur_cols.len() >= cap {
                    if !f(AxisStylePatch {
                        rows: Vec::new(),
                        cols: std::mem::take(&mut cur_cols),
                    }) {
                        return;
                    }
                }
            }
        }
        if !cur_cols.is_empty() {
            let _ = f(AxisStylePatch {
                rows: Vec::new(),
                cols: cur_cols,
            });
        }
    }
}

/// 零深拷贝序列化快照分片（直接借用 `&Op` 引用避免 `Arc::unwrap_or_clone` 复制百万节点）
#[derive(Serialize)]
pub struct SnapshotRef<'a> {
    pub t: &'static str,
    pub ops: &'a [&'a Op],
}

#[derive(Serialize)]
pub struct SnapshotChunkRef<'a> {
    pub t: &'static str,
    pub ops: &'a [&'a Op],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub last: bool,
}

// ---------------------------------------------------------------------------
// 三层兼容模型与协作协议代际治理（M3c）
//
// 1. 产品版本号（`app::update::VERSION`，如 `1.99`）：仅用于 UI 展示与内网自更新，
//    与实时协作线缆协议解耦。
// 2. 协作协议代际（`PROTOCOL_GEN_CURRENT` / `PROTOCOL_GEN_MIN_SUPPORTED`）：
//    严格维护 `[N - 1, N]` 两代互操作窗口，低于最低代际的旧端在握手期即清晰拒绝，
//    避免半套同步破坏数据一致性，同时保护本地未保存编辑与独立自动更新通道。
// 3. 用户文件格式（XLS / XLSX / 自动恢复快照 / 审计日志）：长期向后兼容，
//    严禁随协作协议代际升级受损。
// ---------------------------------------------------------------------------

/// 将工作表下标按 `sheet_ops::reorder_sheet(from, to)` 同构映射。
#[inline]
pub const fn remap_sheet_index_reorder(sheet: usize, from: usize, to: usize) -> usize {
    if from == to {
        sheet
    } else if sheet == from {
        to
    } else if from < to && sheet > from && sheet <= to {
        sheet - 1
    } else if to < from && sheet >= to && sheet < from {
        sheet + 1
    } else {
        sheet
    }
}

/// 当前协作协议代际（代际 `N`，与产品版本号解耦）。
/// - Gen 0：早期明文 / 无 `room_salt` 挑战（已淘汰）；
/// - Gen 1：加密 v2，尚无整笔记录事务 `reorder_tx`（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 2：v1.99 过渡代际（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 3：v2.0–v2.3 代际，含全部 12 项基线能力，尚无全员工作表协同事务（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 4：全员工作表协同事务代际（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 5：全员画布对象协同事务代际（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 6：全员工作表筛选、平权元数据及可撤销结构事务（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 7：整笔协作事务同步显式动态数组声明（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 8：v3 LZ4 线缆压缩、二进制覆盖分片/样式调色板/批量合并快照、紧凑 UTF-16 代理对编码（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）；
/// - Gen 9（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）：独立低优先级二进制分片媒体通道（内容寻址 SHA-256 按需拉取 + 后台回填，取代快照内联 Base64 图片）。
///   整行、整列的样式编码由每次连接的 `Hello` 和 `Welcome` 单独协商。
///   客户端声明最高 `style_wire_version`，宿主回复双方支持的最高版本。
///   缺少该字段的 Gen 9 使用逐项分片。双方都支持 v1 时才发送区间和调色板。
///   `axis_structural_version` 独立协商行列事务载荷。未声明该字段的 Gen 9 使用原插入行为。
///   全员支持 v1 时，主持人可提交含插入区边框的事务；该会话的后加入成员也须支持 v1。
/// - Gen 10（v2.15 及更早，`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）：多段单元格删除并上移（`RoomTxPatch::DeleteBandRows`）。旧端解不出该事务，
///   房间内还有 Gen 9 成员时整笔拒绝，不会退化成逐段位移或整行删除。
/// - Gen 11（`< PROTOCOL_GEN_MIN_SUPPORTED`，已淘汰）：从未发布。
/// - Gen 12（v2.16，`< PROTOCOL_GEN_MIN_SUPPORTED`）：统一引用改写。改名、插删行列等操作由各端本地重放，新版会同步改写计算列、
///   内部超链接、条件格式和数据验证的锚点及翻转区域的 `$`，单元格位移与粘贴补丁也携带这些变化。
///   Gen 10 端按旧规则重放并忽略新字段，两边会静默分歧，所以入房时直接要求升级。
/// - Gen 13：粘贴补丁携带被整体替换的数组公式区域，以及断开的外部链接。旧端会忽略这两项而静默
///   分歧，所以房间内还有 Gen 12 成员时整笔拒绝。主持人也从这一代起接受受保护表上只跟随剪切的规则文本。
///   `cell_float_version` 独立协商单元格图片转为浮动图片并清空原格。v2.17.3 及更早的 Gen 13 未声明该字段，
///   会忽略清空部分，所以房间内有这类成员时整笔拒绝。
/// - Gen 14（`N - 1`）：位移、重排、带状删除回放和整包快照共享原生图片绑定，
///   同步手动计算下保留的结果和原址声明。筛选支持小时、分钟和秒级条件。
///   多区域打印和条件格式的开区间阈值、等于平均值及标准差条件也从本代开始保留。
/// - Gen 15（N）：外链与引用改动同一条件事务。Gen 14 仍可参加普通编辑，
///   但会忽略该事务的来源字段，故须在发送和主持人仲裁前整笔拒绝。
///   已验证身份的主持人可向 Gen 15 成员同步超过 1 MiB 的审计日志，仍受审计帧上限约束。
///   对无法接收该大小的 Gen 14 成员只发送提示。
pub const PROTOCOL_GEN_CURRENT: u16 = 15;

/// 最低允许互操作的协作协议代际（严格维持 `N - 1` 互操作窗口）。
pub const PROTOCOL_GEN_MIN_SUPPORTED: u16 = 14;

/// ConditionalPaste carrying the external book list and its formula consumers.
pub const PROTOCOL_GEN_ATOMIC_XLINKS: u16 = 15;
/// PivotSyncPatch preserves explicit dynamic declarations, including on undo.
pub const PROTOCOL_GEN_PIVOT_DYNAMIC: u16 = 15;

/// 保证支持 255 Unicode 字符表格/保护区名称快照校验（`overlay_unicode_labels`）的最低协议代际。
pub const PROTOCOL_GEN_OVERLAY_UNICODE_LABELS: u16 = 3;

/// 引入全员工作表协同事务（`RoomTxPatch::SheetTab`）的协议代际。
pub const PROTOCOL_GEN_SHEET_TAB_TX: u16 = 4;

/// 引入全员画布对象协同事务（`RoomTxPatch::CanvasObjects`）的协议代际。
pub const PROTOCOL_GEN_CANVAS_OBJECT_TX: u16 = 5;

/// 引入全员工作表自动筛选与原地高级筛选同步（`SheetMetaKind::SheetFilter`）的协议代际。
pub const PROTOCOL_GEN_SHEET_FILTER_SYNC: u16 = 6;

/// Hour/minute/second DateGroupItem fields would be silently read as an entire day
/// by earlier peers. Date-only filters continue to use their existing generation.
pub const PROTOCOL_GEN_FILTER_TIME: u16 = 14;

/// Protocol 13 silently reduces print unions to their first area and
/// discards non-default threshold/average semantics in CF snapshots.
pub const PROTOCOL_GEN_EXTENDED_LAYOUT: u16 = 14;

// These are distinct capabilities introduced by the same generation.
const _: () = assert!(
    PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_FILTER_TIME
        && PROTOCOL_GEN_FILTER_TIME == PROTOCOL_GEN_NATIVE_SHIFT
        && PROTOCOL_GEN_FILTER_TIME == PROTOCOL_GEN_EXTENDED_LAYOUT
);

pub(crate) fn extended_cf_block(block: &crate::cf::CfBlock) -> bool {
    use crate::cf::CfKind;
    block.rules.iter().any(|rule| match &rule.kind {
        CfKind::Avg { equal, std_dev, .. } => *equal || *std_dev != 0,
        CfKind::IconSet { thresholds, .. } => thresholds.iter().any(|v| v.exclusive),
        CfKind::Scale { points } => points.iter().any(|(v, _)| v.exclusive),
        CfKind::Bar { min, max, .. } => min.exclusive || max.exclusive,
        _ => false,
    })
}

pub(crate) fn extended_cf(cf: &crate::cf::CfSheet) -> bool {
    cf.blocks.iter().any(extended_cf_block)
}

/// 引入全员平权元数据实时同步（页面设置、分级显示、保护、迷你图、标签颜色、方案、忽略错误、视图、计算设置及审计模式请求）的协议代际。
pub const PROTOCOL_GEN_PEER_EQ_META: u16 = 6;

/// A Gen 15 guest accepts an authenticated host audit image up to the audit frame budget.
pub const PROTOCOL_GEN_LARGE_AUDIT_SYNC: u16 = 15;

/// 引入动态数组声明随协作事务同步和回放的协议代际。
pub const PROTOCOL_GEN_DYNAMIC_ARRAY_TX: u16 = 7;

/// 引入 v8 高性能紧凑二进制帧（`0x0A..=0x0E`、UTF-16 `value_tag = 6`）、v3 LZ4 线缆压缩与批量合并快照的协议代际。
pub const PROTOCOL_GEN_COMPACT_PERF_V8: u16 = 8;

/// 引入独立低优先级二进制分片媒体通道（`Msg::MediaGet`/`MediaChunk`/`MediaError`/`MediaCancel`、`0x0F..=0x12`）与轻量级图片/单元格图片摘要清单的协议代际。
pub const PROTOCOL_GEN_MEDIA_CHANNEL: u16 = 9;

/// 引入多段单元格删除协作事务（`RoomTxPatch::DeleteBandRows`）的协议代际。
pub const PROTOCOL_GEN_BAND_DELETE: u16 = 10;

/// 引入数组公式区域、断开外部链接随粘贴事务同步，受保护表引用跟随剪切，以及规则跟随透视表移动的协议代际。
pub const PROTOCOL_GEN_PASTE_ARRAYS_LINKS: u16 = 13;

/// First generation with portable cell identities and authoritative native-image overlays.
pub const PROTOCOL_GEN_NATIVE_SHIFT: u16 = 14;

/// 首次支持可选样式编码协商的协议代际。早期 Gen 9 只支持逐项编码。
pub const PROTOCOL_GEN_STYLE_WIRE: u16 = 9;
/// 本端支持的最高样式编码版本。版本 0 为原有逐项编码，版本 1 增加区间和调色板。
pub const STYLE_WIRE_VERSION: u16 = 2;
/// Version 2 can bind a default-style removal to the same conditional cell transaction.
pub const PROTOCOL_GEN_CONDITIONAL_AXIS_STYLES: u16 = 15;
pub const CONDITIONAL_AXIS_STYLES_VERSION: u16 = 2;

/// Gen 9 peers explicitly negotiate inserted-border axis patches. Missing version means legacy shifts.
pub const PROTOCOL_GEN_BORDER_INSERT: u16 = 9;
// Same Hello / Welcome field. v0 = legacy inserts, v1 = inserted borders.
// v2 = inverse repairs for otherwise lossy axis moves. No generation bump.
pub const PROTOCOL_GEN_AXIS_INVERSE: u16 = 14;
pub const AXIS_INVERSE_VERSION: u16 = 2;
pub const AXIS_STRUCTURAL_VERSION: u16 = AXIS_INVERSE_VERSION;

/// Gen 10 peers explicitly negotiate `auto_row_heights` ownership on row-height sync.
/// Missing version (`0`) falls back to legacy `SheetMetaKind::RowHeights`.
pub const PROTOCOL_GEN_ROW_HEIGHT_AUTO: u16 = 10;
pub const ROW_HEIGHT_WIRE_VERSION: u16 = 1;

/// Gen 10 peers explicitly negotiate chart-filter sync (`hidden_categories`, `series_name_mode`,
/// `cat_name_mode` on `PortableChart` and `ChartRefsSnapshot`). Missing version (0) means an older
/// peer that would silently drop chart filter fields on wire.
pub const PROTOCOL_GEN_CHART_FILTER: u16 = 10;
pub const CHART_FILTER_WIRE_VERSION: u16 = 1;

/// Gen 13 peers explicitly negotiate `CanvasObjectsPatch::cell_release`, which turns cell pictures
/// into floating ones and empties their cells. Missing version (0) means an earlier Gen 13 or a
/// Gen 12 peer, which would add the pictures but leave the cells filled.
pub const PROTOCOL_GEN_CELL_FLOAT: u16 = 13;
pub const CELL_FLOAT_WIRE_VERSION: u16 = 1;
/// Gen 15 extensions require explicit versions on both Hello and Welcome.
/// Pivot v1 adds dynamic declarations, v2 also restores removed external pivots.
pub const PIVOT_WIRE_VERSION: u16 = 2;
/// 房间自动保存由主持人统一维护。早期 Gen 15 未声明该扩展，不能向其发送开关消息。
pub const PROTOCOL_GEN_ROOM_AUTOSAVE: u16 = 15;
pub const ROOM_AUTOSAVE_VERSION: u16 = 1;

/// Registry for numeric, backward-compatible Hello and Welcome extensions.
/// These are top-level wire fields like cell_float_version. Keeping their
/// definitions together lets the existing plain Msg API continue representing
/// unextended peers. Boolean capabilities remain exclusively in Msg::Hello.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct HandshakeVersions {
    #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
    pub pivot_wire_version: u16,
    #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
    pub room_autosave_version: u16,
}

impl HandshakeVersions {
    pub const CURRENT: Self = Self {
        pivot_wire_version: PIVOT_WIRE_VERSION,
        room_autosave_version: ROOM_AUTOSAVE_VERSION,
    };

    pub fn encode(self, msg: &Msg) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct Introduction<'a> {
            #[serde(flatten)]
            message: &'a Msg,
            #[serde(flatten)]
            versions: HandshakeVersions,
        }
        if matches!(msg, Msg::Hello { .. } | Msg::Welcome { .. }) {
            serde_json::to_string(&Introduction { message: msg, versions: self })
        } else {
            serde_json::to_string(msg)
        }
    }

    /// Apply the same frame and tag caps first. The extension is only
    /// decoded on the two small introduction frames.
    pub fn decode(&mut self, bytes: &[u8]) -> Option<Msg> {
        let message = decode_msg_json_bounded(bytes)?;
        if matches!(message, Msg::Hello { .. } | Msg::Welcome { .. }) {
            *self = serde_json::from_slice(bytes).ok()?;
        }
        Some(message)
    }
}

const fn negotiated_axis_version(generation: u16, version: u16) -> u16 {
    if generation >= PROTOCOL_GEN_AXIS_INVERSE && version >= AXIS_INVERSE_VERSION {
        AXIS_INVERSE_VERSION
    } else if generation >= PROTOCOL_GEN_BORDER_INSERT && version >= 1 {
        1
    } else {
        0
    }
}

const fn negotiated_row_height_wire_version(generation: u16, version: u16) -> u16 {
    if generation >= PROTOCOL_GEN_ROW_HEIGHT_AUTO && version >= 1 {
        ROW_HEIGHT_WIRE_VERSION
    } else {
        0
    }
}

const fn negotiated_chart_filter_version(generation: u16, version: u16) -> u16 {
    if generation >= PROTOCOL_GEN_CHART_FILTER && version >= 1 {
        CHART_FILTER_WIRE_VERSION
    } else {
        0
    }
}

const fn negotiated_cell_float_version(generation: u16, version: u16) -> u16 {
    if generation >= PROTOCOL_GEN_CELL_FLOAT && version >= 1 {
        CELL_FLOAT_WIRE_VERSION
    } else {
        0
    }
}

const fn negotiated_style_wire_version(protocol_gen: u16, peer_version: u16) -> u16 {
    if protocol_gen < PROTOCOL_GEN_STYLE_WIRE {
        0
    } else if protocol_gen < PROTOCOL_GEN_CONDITIONAL_AXIS_STYLES && peer_version > 1 {
        1
    } else if peer_version < STYLE_WIRE_VERSION {
        peer_version
    } else {
        STYLE_WIRE_VERSION
    }
}

fn is_legacy_wire_version(version: &u16) -> bool {
    *version == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// 未携带 `protocol_gen` 字段的 v1.99 过渡客户端（已宣告 `reorder_tx: true`）映射到的代际号。
pub const PROTOCOL_GEN_LEGACY_TRANSITION: u16 = 2;

/// 未携带 `protocol_gen` 字段且不具备 `reorder_tx` 的旧版加密客户端映射到的代际号（低于最低支持代际）。
pub const PROTOCOL_GEN_LEGACY_PRE_REORDER: u16 = 1;

/// 无加密或缺失 `room_salt` 的早期协议代际号（低于最低支持代际）。
pub const PROTOCOL_GEN_LEGACY_UNENCRYPTED: u16 = 0;

/// `Msg::Hello` 布尔能力开关的架构分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelloFlagKind {
    /// 由指定协议代际起全面保证的基线能力。
    /// 保留 wire 布尔字段仅用于与 `N - 1` 客户端/宿主互通；
    /// 待后续将 `PROTOCOL_GEN_MIN_SUPPORTED` 推进至 `retire_in_min_gen` 后即可整体安全退役。
    Baseline {
        guaranteed_since_gen: u16,
        retire_in_min_gen: u16,
    },
    /// 真正的可选传输/帧编码协商能力（即使同代客户端也可显式选择降级，如回退 v2 文本帧）。
    OptionalTransport,
}

/// `Msg::Hello` 布尔开关的分类登记条目。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelloCapabilitySpec {
    pub field_name: &'static str,
    pub wire_name: &'static str,
    pub kind: HelloFlagKind,
}

/// `Msg::Hello` 全部布尔开关的唯一权威分类登记表。
///
/// 架构守卫 `sync_hello_bool_flag_governance_ratchet` 会强制校验 `Msg::Hello` 中所有 `bool` 字段
/// 与本登记表 1:1 精确对齐且总数只减不增，防止后续再随手叠加无代际归属的临时布尔开关。
pub const HELLO_CAPABILITY_REGISTRY: &[HelloCapabilitySpec] = &[
    // --- 12 项基线能力（Gen 3 代际号本身即保证全部具备；仅保留 wire 投影兼容 N-1） ---
    HelloCapabilitySpec {
        field_name: "reorder_tx",
        wire_name: "reorder_tx",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 2,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "cell_shifts",
        wire_name: "cell_shifts_v2",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "sort_permutation",
        wire_name: "sort_permutation",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "palette_styles",
        wire_name: "palette_styles",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "room_tx",
        wire_name: "room_tx",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "full_tx_overlay",
        wire_name: "full_tx_overlay",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "conditional_paste",
        wire_name: "conditional_paste",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "table_image_sync",
        wire_name: "table_image_sync",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "overlay_unicode_labels",
        wire_name: "overlay_unicode_labels",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "pivot_sync",
        wire_name: "pivot_sync",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "validation_sync",
        wire_name: "validation_sync",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    HelloCapabilitySpec {
        field_name: "table_filter_sync",
        wire_name: "table_filter_sync",
        kind: HelloFlagKind::Baseline {
            guaranteed_since_gen: 3,
            retire_in_min_gen: 3,
        },
    },
    // --- 2 项真正的可选传输/帧编码协商能力（不受代际号强制覆盖） ---
    HelloCapabilitySpec {
        field_name: "binary_v3",
        wire_name: "binary_v3",
        kind: HelloFlagKind::OptionalTransport,
    },
    HelloCapabilitySpec {
        field_name: "compact_v3",
        wire_name: "compact_v3",
        kind: HelloFlagKind::OptionalTransport,
    },
];

/// 协作协商时本端所处角色（用于生成精准的中文升级引导文案）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolRole {
    Host,
    Guest,
}

/// 协作协议代际协商结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolNegotiation {
    /// 双方处于同一协议代际（`N ↔ N`），全能力直通。
    Compatible {
        local_gen: u16,
        peer_gen: u16,
    },
    /// 双方处于允许互操作的相邻代际（如 `N ↔ N-1` 或 `N ↔ N+1`），允许协作并给出升级引导。
    UpgradeRecommended {
        local_gen: u16,
        peer_gen: u16,
        min_required: u16,
    },
    /// 有一方代际低于对端最低支持代际（`< N-1` 或本端低于远端 `min_protocol_gen`），必须拒绝协作。
    RejectedTooOld {
        local_gen: u16,
        peer_gen: u16,
        min_required: u16,
    },
}

/// 统一的代际协商评估器（同时校验「对端不低于本端最低要求」与「本端不低于对端最低要求」）。
pub const fn negotiate_protocol(
    local_gen: u16,
    local_min: u16,
    peer_gen: u16,
    peer_min: u16,
) -> ProtocolNegotiation {
    if peer_gen < local_min {
        return ProtocolNegotiation::RejectedTooOld {
            local_gen,
            peer_gen,
            min_required: local_min,
        };
    }
    if peer_min > local_gen {
        return ProtocolNegotiation::RejectedTooOld {
            local_gen,
            peer_gen,
            min_required: peer_min,
        };
    }
    if peer_gen == local_gen {
        ProtocolNegotiation::Compatible {
            local_gen,
            peer_gen,
        }
    } else {
        let min_required = if local_min >= peer_min {
            local_min
        } else {
            peer_min
        };
        ProtocolNegotiation::UpgradeRecommended {
            local_gen,
            peer_gen,
            min_required,
        }
    }
}

/// 使用当前进程内置代际 `(PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED)` 评估对端代际。
pub const fn negotiate_with_current(peer_gen: u16, peer_min: u16) -> ProtocolNegotiation {
    negotiate_protocol(
        PROTOCOL_GEN_CURRENT,
        PROTOCOL_GEN_MIN_SUPPORTED,
        peer_gen,
        peer_min,
    )
}

impl ProtocolNegotiation {
    pub const fn is_compatible(&self) -> bool {
        matches!(self, Self::Compatible { .. })
    }

    pub const fn is_upgrade_recommended(&self) -> bool {
        matches!(self, Self::UpgradeRecommended { .. })
    }

    pub const fn is_rejected(&self) -> bool {
        matches!(self, Self::RejectedTooOld { .. })
    }

    pub const fn is_allowed(&self) -> bool {
        !self.is_rejected()
    }

    pub const fn peer_gen(&self) -> u16 {
        match *self {
            Self::Compatible { peer_gen, .. }
            | Self::UpgradeRecommended { peer_gen, .. }
            | Self::RejectedTooOld { peer_gen, .. } => peer_gen,
        }
    }

    /// 拒绝协作时面向用户的中文升级引导文案（区分需升级客户端或升级宿主）。
    pub fn denial_message(&self, local_role: ProtocolRole) -> Option<String> {
        let Self::RejectedTooOld {
            local_gen,
            peer_gen,
            min_required,
        } = *self
        else {
            return None;
        };
        let peer_is_too_old = min_required <= local_gen;
        Some(match (local_role, peer_is_too_old) {
            (ProtocolRole::Host, true) => format!(
                "此协作房间要求最低第 {min_required} 代协作协议（当前客户端为第 {peer_gen} 代），请升级客户端后加入"
            ),
            (ProtocolRole::Guest, true) => format!(
                "协作宿主协议代际过旧（宿主为第 {peer_gen} 代，最低要求第 {min_required} 代），请升级宿主后加入"
            ),
            (ProtocolRole::Host, false) => format!(
                "当前宿主协作协议代际（第 {local_gen} 代）低于对方最低要求（第 {min_required} 代），请升级宿主后重新共享"
            ),
            (ProtocolRole::Guest, false) => format!(
                "当前客户端协作协议代际（第 {local_gen} 代）低于房间最低要求（第 {min_required} 代），请升级客户端后加入"
            ),
        })
    }

    /// 相邻代际（`N ↔ N-1` / `N ↔ N+1`）互通时的非阻塞中文升级建议文案。
    pub fn upgrade_notice(&self, local_role: ProtocolRole, peer_name: Option<&str>) -> Option<String> {
        let Self::UpgradeRecommended {
            local_gen,
            peer_gen,
            ..
        } = *self
        else {
            return None;
        };
        let peer_is_older = peer_gen < local_gen;
        Some(match (local_role, peer_is_older) {
            (ProtocolRole::Host, true) => {
                let who = peer_name.filter(|s| !s.is_empty()).unwrap_or("协作成员");
                format!(
                    "{who} 正在使用过渡版协作协议（第 {peer_gen} 代，当前为第 {local_gen} 代）；当前保持兼容互通，建议提醒对方升级以避免后续代际淘汰。"
                )
            }
            (ProtocolRole::Guest, true) => format!(
                "协作宿主正在使用过渡版协作协议（第 {peer_gen} 代，当前为第 {local_gen} 代）；当前保持兼容互通，建议提醒宿主尽快升级。"
            ),
            (ProtocolRole::Host, false) => {
                let who = peer_name.filter(|s| !s.is_empty()).unwrap_or("协作成员");
                format!(
                    "{who} 已使用新版协作协议（第 {peer_gen} 代，本机为第 {local_gen} 代）；当前保持兼容互通，建议尽快升级本机 CELLAN。"
                )
            }
            (ProtocolRole::Guest, false) => format!(
                "协作宿主已使用新版协作协议（第 {peer_gen} 代，本机为第 {local_gen} 代）；当前保持兼容互通，建议尽快升级本机 CELLAN。"
            ),
        })
    }
}

/// 判断一条拒绝或提示文案是否属于协作协议代际/版本升级引导。
pub fn is_protocol_upgrade_message(msg: &str) -> bool {
    msg.contains("协作协议")
        || msg.contains("升级客户端")
        || msg.contains("升级宿主")
        || msg.contains("版本过旧")
        || msg.contains("协议不兼容")
        || msg.contains("协议代际")
        || msg.contains("完整元数据快照")
        || msg.contains("整笔移动记录")
}

/// 由协议代际与可选传输协商字段推导出的统一有效能力集合。
///
/// - 当对端处于当前代际（`protocol_gen >= PROTOCOL_GEN_CURRENT`）时，全部 12 项基线能力
///   与 3 项宿主 Welcome 基线能力均由代际本身保证为 `true`（即使 wire 未逐一展开）；
/// - 当对端处于过渡代际 `N - 1` 时，`reorder_tx` 由最低代际保证为 `true`，
///   其余历史过渡字段按对端实际宣告保留精确兼容；
/// - 可选传输能力（`binary_v3` / `compact_v3`）始终严格尊重双边协商结果，绝不被代际号强行覆盖。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtocolCapabilities {
    pub protocol_gen: u16,
    pub style_wire_version: u16,
    pub axis_structural_version: u16,
    pub row_height_wire_version: u16,
    pub chart_filter_version: u16,
    pub cell_float_version: u16,
    pub pivot_wire_version: u16,
    pub room_autosave_version: u16,
    // --- Baseline capabilities (guaranteed true in Gen 3+) ---
    pub reorder_tx: bool,
    pub cell_shifts: bool,
    pub sort_permutation: bool,
    pub palette_styles: bool,
    pub room_tx: bool,
    pub full_tx_overlay: bool,
    pub conditional_paste: bool,
    pub table_image_sync: bool,
    pub overlay_unicode_labels: bool,
    pub pivot_sync: bool,
    pub validation_sync: bool,
    pub table_filter_sync: bool,
    // --- Host Welcome baseline capabilities (guaranteed true in Gen 3+) ---
    pub batch_ops: bool,
    pub structural_ack: bool,
    pub thread_changes: bool,
    // --- Optional transport negotiation capabilities ---
    pub binary_v3: bool,
    pub compact_v3: bool,
}

impl ProtocolCapabilities {
    /// 构造当前代际 `N`（Gen 3）在指定可选帧编码下的有效能力集合。
    pub const fn current_with_transport(binary_v3: bool, compact_v3: bool) -> Self {
        Self {
            protocol_gen: PROTOCOL_GEN_CURRENT,
            style_wire_version: STYLE_WIRE_VERSION,
            axis_structural_version: AXIS_STRUCTURAL_VERSION,
            row_height_wire_version: ROW_HEIGHT_WIRE_VERSION,
            chart_filter_version: CHART_FILTER_WIRE_VERSION,
            cell_float_version: CELL_FLOAT_WIRE_VERSION,
            pivot_wire_version: PIVOT_WIRE_VERSION,
            room_autosave_version: ROOM_AUTOSAVE_VERSION,
            reorder_tx: true,
            cell_shifts: true,
            sort_permutation: true,
            palette_styles: true,
            room_tx: true,
            full_tx_overlay: true,
            conditional_paste: true,
            table_image_sync: true,
            overlay_unicode_labels: true,
            pivot_sync: true,
            validation_sync: true,
            table_filter_sync: true,
            batch_ops: true,
            structural_ack: true,
            thread_changes: true,
            binary_v3,
            compact_v3: binary_v3 && compact_v3,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub const fn from_hello_fields(
        protocol_gen: u16,
        style_wire_version: u16,
        axis_structural_version: u16,
        row_height_wire_version: u16,
        chart_filter_version: u16,
        cell_float_version: u16,
        reorder_tx: bool,
        cell_shifts: bool,
        sort_permutation: bool,
        palette_styles: bool,
        room_tx: bool,
        full_tx_overlay: bool,
        conditional_paste: bool,
        table_image_sync: bool,
        overlay_unicode_labels: bool,
        pivot_sync: bool,
        validation_sync: bool,
        table_filter_sync: bool,
        binary_v3: bool,
        compact_v3: bool,
    ) -> Self {
        let eff_gen = infer_legacy_protocol_gen(protocol_gen, reorder_tx);
        let compact = binary_v3 && compact_v3;
        if eff_gen >= PROTOCOL_GEN_CURRENT {
            Self {
                protocol_gen: eff_gen,
                style_wire_version: negotiated_style_wire_version(eff_gen, style_wire_version),
                axis_structural_version: negotiated_axis_version(eff_gen, axis_structural_version),
                row_height_wire_version: negotiated_row_height_wire_version(
                    eff_gen,
                    row_height_wire_version,
                ),
                chart_filter_version: negotiated_chart_filter_version(eff_gen, chart_filter_version),
                cell_float_version: negotiated_cell_float_version(eff_gen, cell_float_version),
                pivot_wire_version: 0,
                room_autosave_version: 0,
                ..Self::current_with_transport(binary_v3, compact)
            }
        } else {
            Self {
                protocol_gen: eff_gen,
                style_wire_version: negotiated_style_wire_version(eff_gen, style_wire_version),
                axis_structural_version: negotiated_axis_version(eff_gen, axis_structural_version),
                row_height_wire_version: negotiated_row_height_wire_version(
                    eff_gen,
                    row_height_wire_version,
                ),
                chart_filter_version: negotiated_chart_filter_version(eff_gen, chart_filter_version),
                cell_float_version: negotiated_cell_float_version(eff_gen, cell_float_version),
                pivot_wire_version: 0,
                room_autosave_version: 0,
                reorder_tx: reorder_tx || eff_gen >= PROTOCOL_GEN_MIN_SUPPORTED,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                overlay_unicode_labels,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                batch_ops: true,
                structural_ack: true,
                thread_changes: true,
                binary_v3,
                compact_v3: compact,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub const fn from_welcome_fields(
        protocol_gen: u16,
        style_wire_version: u16,
        axis_structural_version: u16,
        row_height_wire_version: u16,
        chart_filter_version: u16,
        cell_float_version: u16,
        reorder_tx: bool,
        cell_shifts: bool,
        sort_permutation: bool,
        palette_styles: bool,
        room_tx: bool,
        full_tx_overlay: bool,
        conditional_paste: bool,
        table_image_sync: bool,
        pivot_sync: bool,
        validation_sync: bool,
        table_filter_sync: bool,
        batch_ops: bool,
        structural_ack: bool,
        thread_changes: bool,
        binary_v3: bool,
        compact_v3: bool,
    ) -> Self {
        let eff_gen = infer_legacy_protocol_gen(protocol_gen, reorder_tx);
        let compact = binary_v3 && compact_v3;
        if eff_gen >= PROTOCOL_GEN_CURRENT {
            Self {
                protocol_gen: eff_gen,
                style_wire_version: negotiated_style_wire_version(eff_gen, style_wire_version),
                axis_structural_version: negotiated_axis_version(eff_gen, axis_structural_version),
                row_height_wire_version: negotiated_row_height_wire_version(
                    eff_gen,
                    row_height_wire_version,
                ),
                chart_filter_version: negotiated_chart_filter_version(eff_gen, chart_filter_version),
                cell_float_version: negotiated_cell_float_version(eff_gen, cell_float_version),
                pivot_wire_version: 0,
                room_autosave_version: 0,
                ..Self::current_with_transport(binary_v3, compact)
            }
        } else {
            Self {
                protocol_gen: eff_gen,
                style_wire_version: negotiated_style_wire_version(eff_gen, style_wire_version),
                axis_structural_version: negotiated_axis_version(eff_gen, axis_structural_version),
                row_height_wire_version: negotiated_row_height_wire_version(
                    eff_gen,
                    row_height_wire_version,
                ),
                chart_filter_version: negotiated_chart_filter_version(eff_gen, chart_filter_version),
                cell_float_version: negotiated_cell_float_version(eff_gen, cell_float_version),
                pivot_wire_version: 0,
                room_autosave_version: 0,
                reorder_tx: reorder_tx || eff_gen >= PROTOCOL_GEN_MIN_SUPPORTED,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                overlay_unicode_labels: eff_gen >= PROTOCOL_GEN_OVERLAY_UNICODE_LABELS,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                batch_ops,
                structural_ack,
                thread_changes,
                binary_v3,
                compact_v3: compact,
            }
        }
    }

    #[inline]
    pub const fn supports_conditional_paste_bundle(&self) -> bool {
        self.conditional_paste && self.full_tx_overlay && self.cell_shifts && self.room_tx
    }

    #[inline]
    pub const fn supports_full_reorder_tx(&self) -> bool {
        self.reorder_tx && self.supports_conditional_paste_bundle()
    }

    #[inline]
    pub const fn supports_table_image_bundle(&self) -> bool {
        self.table_image_sync && self.supports_conditional_paste_bundle()
    }

    #[inline]
    pub const fn supports_validation_bundle(&self) -> bool {
        self.validation_sync && self.supports_conditional_paste_bundle()
    }

    #[inline]
    pub const fn supports_table_filter_bundle(&self) -> bool {
        self.table_filter_sync && self.cell_shifts && self.full_tx_overlay
    }

    #[inline]
    pub const fn supports_current_overlay(&self) -> bool {
        self.cell_shifts && self.overlay_unicode_labels
    }

    #[inline]
    pub const fn supports_sheet_tab_tx(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_SHEET_TAB_TX
    }

    #[inline]
    pub const fn supports_canvas_object_tx(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_CANVAS_OBJECT_TX
    }

    #[inline]
    pub const fn supports_extended_layout(&self) -> bool {
        PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_EXTENDED_LAYOUT
            && self.protocol_gen >= PROTOCOL_GEN_EXTENDED_LAYOUT
    }

    pub fn with_handshake_versions(mut self, offer: HandshakeVersions) -> Self {
        self.room_autosave_version = if self.protocol_gen >= PROTOCOL_GEN_ROOM_AUTOSAVE {
            offer.room_autosave_version.min(ROOM_AUTOSAVE_VERSION)
        } else {
            0
        };
        self.pivot_wire_version = if self.protocol_gen >= PROTOCOL_GEN_PIVOT_DYNAMIC && self.pivot_sync {
            offer.pivot_wire_version.min(PIVOT_WIRE_VERSION)
        } else {
            0
        };
        self
    }

    pub fn handshake_versions(&self) -> HandshakeVersions {
        HandshakeVersions {
            pivot_wire_version: self.pivot_wire_version,
            room_autosave_version: self.room_autosave_version,
        }
    }

    pub const fn supports_room_autosave(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_ROOM_AUTOSAVE && self.room_autosave_version >= 1
    }

    #[inline]
    pub const fn supports_pivot_dynamic(&self) -> bool {
        PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_PIVOT_DYNAMIC
            && self.protocol_gen >= PROTOCOL_GEN_PIVOT_DYNAMIC
            && self.pivot_sync
            && self.pivot_wire_version >= 1
    }

    #[inline]
    pub const fn supports_atomic_xlinks(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_ATOMIC_XLINKS && self.supports_conditional_paste_bundle()
    }

    #[inline]
    pub const fn supports_filter_time(&self) -> bool {
        PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_FILTER_TIME
            && self.protocol_gen >= PROTOCOL_GEN_FILTER_TIME
            && self.supports_sheet_filter_sync()
    }

    #[inline]
    pub const fn supports_sheet_filter_sync(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_SHEET_FILTER_SYNC && self.supports_table_filter_bundle()
    }

    #[inline]
    pub const fn supports_peer_eq_meta(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_PEER_EQ_META && self.room_tx
    }

    #[inline]
    pub const fn supports_large_audit_sync(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_LARGE_AUDIT_SYNC
    }

    #[inline]
    pub const fn supports_dynamic_array_tx(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_DYNAMIC_ARRAY_TX
    }

    #[inline]
    pub const fn supports_band_delete_tx(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_BAND_DELETE
    }

    #[inline]
    pub const fn supports_paste_arrays_links(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_PASTE_ARRAYS_LINKS
    }

    #[inline]
    pub const fn supports_native_shift(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_NATIVE_SHIFT
            && self.full_tx_overlay
            && self.room_tx
            && self.supports_current_overlay()
    }

    #[inline]
    pub const fn supports_compact_perf_v8(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_COMPACT_PERF_V8 && self.uses_compact_v3()
    }

    #[inline]
    pub const fn supports_lz4_v3(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_COMPACT_PERF_V8 && self.binary_v3
    }

    #[inline]
    pub const fn supports_merge_snapshot(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_COMPACT_PERF_V8
    }

    #[inline]
    pub const fn supports_media_channel(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_MEDIA_CHANNEL
    }

    #[inline]
    pub const fn supports_axis_version(&self, required: u16) -> bool {
        negotiated_axis_version(self.protocol_gen, self.axis_structural_version) >= required
    }

    #[inline]
    pub const fn supports_inserted_borders(&self) -> bool {
        self.supports_axis_version(1)
    }

    #[inline]
    pub const fn supports_auto_row_heights(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_ROW_HEIGHT_AUTO && self.row_height_wire_version >= 1
    }

    #[inline]
    pub const fn supports_chart_filter_sync(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_CHART_FILTER && self.chart_filter_version >= 1
    }

    #[inline]
    pub const fn supports_cell_float(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_CELL_FLOAT && self.cell_float_version >= 1
    }

    pub const fn supports_conditional_axis_styles(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_CONDITIONAL_AXIS_STYLES
            && self.style_wire_version >= CONDITIONAL_AXIS_STYLES_VERSION
            && self.supports_conditional_paste_bundle()
    }

    pub const fn supports_axis_spans(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_STYLE_WIRE && self.style_wire_version >= 1
    }

    #[inline]
    pub const fn supports_compact_media_v9(&self) -> bool {
        self.protocol_gen >= PROTOCOL_GEN_MEDIA_CHANNEL && self.uses_compact_v3()
    }

    #[inline]
    pub const fn uses_compact_v3(&self) -> bool {
        self.binary_v3 && self.compact_v3
    }
}

/// 对未发送显式 `protocol_gen` 字段的既有握手帧推导其有效代际：
/// - 显式携带 `protocol_gen > 0`：直接采用该代际号；
/// - 未携带（0）且宣告 `reorder_tx == true`：映射为历史过渡代际 Gen 2；
/// - 未携带（0）且未宣告 `reorder_tx`：映射为历史淘汰代际 Gen 1（`< N - 1`）。
#[inline]
pub const fn infer_legacy_protocol_gen(raw_protocol_gen: u16, reorder_tx: bool) -> u16 {
    if raw_protocol_gen > 0 {
        raw_protocol_gen
    } else if reorder_tx {
        PROTOCOL_GEN_LEGACY_TRANSITION
    } else {
        PROTOCOL_GEN_LEGACY_PRE_REORDER
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellShiftPhase { #[default] Forward, Undo, Redo }

/// Authoritative BIFF8 in-place save receipt carried on `Msg::Saved` so shared-file peers
/// stay aligned with the host's updated on-disk `.xls` digest and rebase committed row ops
/// without discarding concurrent post-save edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Biff8SaveReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_source: Option<[u8; 32]>,
    pub new_source: [u8; 32],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_row_ops: Vec<crate::model::BiffRowOp>,
    /// Column operations with their place among `committed_row_ops`. Clients which only know
    /// row operations skip this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_col_ops: Vec<(u32, crate::model::BiffRowOp)>,
}

impl Biff8SaveReceipt {
    pub fn new(prev_source: Option<[u8; 32]>, new_source: [u8; 32], ops: &[crate::model::BiffRowOp]) -> Self {
        let (committed_row_ops, committed_col_ops) = crate::model::split_axis_ops(ops);
        Self { prev_source, new_source, committed_row_ops, committed_col_ops }
    }

    /// Row and column operations in the order in which they were made.
    pub fn committed_ops(&self) -> Vec<crate::model::BiffRowOp> {
        crate::model::join_axis_ops(&self.committed_row_ops, &self.committed_col_ops)
    }

    pub fn is_valid(&self) -> bool {
        self.committed_row_ops.len().saturating_add(self.committed_col_ops.len()) <= MAX_BATCH_ITEMS
            && self
                .committed_row_ops
                .iter()
                .all(|op| op.is_valid() && !op.is_column())
            && crate::model::valid_col_ops(&self.committed_col_ops)
    }
}

/// Whole-file SHA-256 digests bracketing an in-place OOXML save.
/// Shared-file peers can advance only from the matching previous revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OoxmlSaveRevision {
    pub previous: [u8; 32],
    pub saved: [u8; 32],
}

/// Authoritative OOXML chart save receipt carried on `Msg::Saved` so peers adopt
/// newly assigned `(part, drawing)` identities and purge committed `deleted_charts`
/// without duplicating charts on failover or breaking post-save Undo/Redo.
///
/// Keyed by `sheet_name` (not bare sheet index) so concurrent `SheetTab` reorders
/// cannot misassign parts across worksheets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OoxmlChartSaveReceipt {
    /// `(sheet_name, chart_index, part, drawing)` for newly persisted charts that
    /// previously had `part.is_empty()`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assigned_parts: Vec<(String, usize, String, String)>,
    /// Committed `deleted_charts` entries `(sheet_name, drawing, part)` purged from disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleared_deleted: Vec<(String, String, String)>,
}

impl OoxmlChartSaveReceipt {
    pub const MAX_ENTRIES: usize = 4_096;

    pub fn is_empty(&self) -> bool {
        self.assigned_parts.is_empty() && self.cleared_deleted.is_empty()
    }

    pub fn is_valid(&self) -> bool {
        self.assigned_parts.len() <= Self::MAX_ENTRIES
            && self.cleared_deleted.len() <= Self::MAX_ENTRIES
            && self.assigned_parts.iter().all(|(sheet, idx, part, drawing)| {
                !sheet.is_empty()
                    && sheet.len() <= MAX_SHORT_TEXT
                    && *idx < Self::MAX_ENTRIES
                    && !part.is_empty()
                    && part.len() <= MAX_SHORT_TEXT
                    && !drawing.is_empty()
                    && drawing.len() <= MAX_SHORT_TEXT
            })
            && self
                .cleared_deleted
                .iter()
                .all(|(sheet, drawing, part)| {
                    !sheet.is_empty()
                        && sheet.len() <= MAX_SHORT_TEXT
                        && !drawing.is_empty()
                        && drawing.len() <= MAX_SHORT_TEXT
                        && !part.is_empty()
                        && part.len() <= MAX_SHORT_TEXT
                })
    }
}

/// 宿主对媒体分片请求（`Msg::MediaGet`）的结构化错误码。
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaErrorCode {
    /// 请求摘要不在当前协作房间的有效媒体白名单中（越权/未知摘要拒绝）
    Unauthorized = 1,
    /// 白名单已登记，但底层源文件或媒体部件已缺失
    NotFound = 2,
    /// 媒体资源体积超过单图硬上限（`MAX_MEDIA_ASSET_BYTES`）
    TooLarge = 3,
    /// 宿主当前媒体服务并发繁忙，客户端可退避重试
    Busy = 4,
    /// 宿主读取磁盘或解密加密容器时发生 I/O 错误
    IoError = 5,
}

impl MediaErrorCode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Unauthorized),
            2 => Some(Self::NotFound),
            3 => Some(Self::TooLarge),
            4 => Some(Self::Busy),
            5 => Some(Self::IoError),
            _ => None,
        }
    }

    /// True for transient host errors (`Busy`, `IoError`) that a guest scheduler may retry with backoff.
    #[inline]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Busy | Self::IoError)
    }
}

/// Per-pull reply mode for the existing Gen 12/13 update transfer.
/// An older receiver omits this field, and an older host drops it when
/// reserializing a forwarded pull. Neither route gets tagged compact bytes.
/// A receiver can accept untagged data only on the first pull for this
/// (connection, source, version); subsequent pulls require an exact echo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateSliceMode {
    #[default]
    Legacy,
    PreferId,
    RequireId,
}

impl UpdateSliceMode {
    fn is_legacy(&self) -> bool {
        *self == Self::Legacy
    }

    pub fn reply_id(self, req_id: u64) -> u64 {
        if self == Self::Legacy { 0 } else { req_id }
    }

    pub fn accepts(self, req_id: u64, reply_id: u64) -> bool {
        if reply_id == 0 {
            self != Self::RequireId
        } else {
            self != Self::Legacy && req_id == reply_id
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Msg {
    /// Gen 0 历史明文挑战哨兵：仅保留反序列化以识别远古旧宿主并给出明确升级提示，绝不再发出。
    Challenge { nonce: u64 },
    /// 带 salt 的挑战：`salt` 是本连接的随机 salt，`room_salt` 是本次开房的随机 salt。
    /// 客户端先用 `room_salt` 把口令拉伸成房间密钥（PBKDF2），再与 `salt` 派生连接密钥。
    /// `protocol_gen` / `min_protocol_gen` 声明宿主协议代际（默认 0 表示 v1.99 及更早旧宿主）。
    ChallengeSalt {
        nonce: u64,
        salt: String,
        #[serde(default)]
        room_salt: String,
        #[serde(default)]
        protocol_gen: u16,
        #[serde(default)]
        min_protocol_gen: u16,
        /// 房间身份标记（v2.17.1 起）。访客据此识别被其他房间重用的端口。旧宿主不携带，旧访客忽略。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        room_tag: String,
    },
    Denied { reason: String },
    // Optional numeric extensions are registered in HandshakeVersions.
    Hello {
        site: u32,
        name: String,
        doc: String,
        proof: String,
        #[serde(default)]
        auth: String,
        #[serde(default)]
        base_hash: String,
        /// 客户端协作协议代际（0 表示未携带代际字段的既有旧客户端，由 `effective_protocol_gen` 推导）。
        #[serde(default)]
        protocol_gen: u16,
        /// 客户端要求的最低协作协议代际（0 表示未携带代际字段的既有旧客户端）。
        #[serde(default)]
        min_protocol_gen: u16,
        /// Maximum supported style encoding. Absent on unextended Gen 9 and Gen 8.
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        style_wire_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        axis_structural_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        row_height_wire_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        chart_filter_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        cell_float_version: u16,
        // === Baseline wire-compat flags（当前代际由协议保证，N-1 按实际宣告协商） ===
        // Older peers cannot replay defined-name changes in cell-shift history.
        #[serde(default, rename = "cell_shifts_v2")]
        cell_shifts: bool,
        #[serde(default)]
        sort_permutation: bool,
        #[serde(default)]
        palette_styles: bool,
        #[serde(default)]
        resume_room: String,
        #[serde(default)]
        resume_watermark: u64,
        #[serde(default)]
        resume_struct_rev: usize,
        // === Optional transport negotiation flags（可选帧编码，允许 N/N-1 按需回退 v2 文本帧） ===
        #[serde(default)]
        binary_v3: bool,
        #[serde(default)]
        compact_v3: bool,
        // === Baseline wire-compat flags（续：Gen 3 起由协议代际保证；`reorder_tx` 自 Gen 2 起为入房最低基线） ===
        #[serde(default)]
        room_tx: bool,
        #[serde(default)]
        full_tx_overlay: bool,
        #[serde(default)]
        conditional_paste: bool,
        #[serde(default)]
        reorder_tx: bool,
        #[serde(default)]
        table_image_sync: bool,
        /// 客户端是否支持 255 Unicode 字符表格/保护区名称的快照校验（1.90 旧客户端为 false）
        #[serde(default)]
        overlay_unicode_labels: bool,
        /// 客户端是否支持完整透视表实时同步协议（`PivotSync*` 与 `CellShiftOverlay::pivot_models`）
        #[serde(default)]
        pivot_sync: bool,
        /// 客户端是否支持协作事务同步数据验证（`PasteSheet::validations`）
        #[serde(default)]
        validation_sync: bool,
        #[serde(default)]
        table_filter_sync: bool,
    },
    /// 本机显示名变更（不改变 site；宿主转发给其他参与者）
    Rename { site: u32, name: String },
    Welcome {
        site: u32,
        doc: String,
        peers: Vec<(u32, String, u8)>,
        #[serde(default)]
        protocol_gen: u16,
        #[serde(default)]
        min_protocol_gen: u16,
        /// Encoding selected from the client offer and the host capability.
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        style_wire_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        axis_structural_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        row_height_wire_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        chart_filter_version: u16,
        #[serde(default, skip_serializing_if = "is_legacy_wire_version")]
        cell_float_version: u16,
        #[serde(default)]
        delta_sync: bool,
        #[serde(default)]
        batch_ops: bool,
        // Older peers cannot replay defined-name changes in cell-shift history.
        #[serde(default, rename = "cell_shifts_v2")]
        cell_shifts: bool,
        #[serde(default)]
        sort_permutation: bool,
        #[serde(default)]
        structural_ack: bool,
        #[serde(default)]
        thread_changes: bool,
        #[serde(default)]
        clock: u64,
        #[serde(default)]
        palette_styles: bool,
        #[serde(default)]
        room_id: String,
        #[serde(default)]
        watermark: u64,
        #[serde(default)]
        structure_revision: usize,
        #[serde(default)]
        binary_v3: bool,
        #[serde(default)]
        compact_v3: bool,
        /// 宿主已为该站点提交的最大单元格操作逻辑时间戳（重连时防止已确认的旧 op 在结构变更后被错位重放）
        #[serde(default)]
        acked_op_ts: u64,
        #[serde(default)]
        room_tx: bool,
        #[serde(default)]
        full_tx_overlay: bool,
        #[serde(default)]
        conditional_paste: bool,
        #[serde(default)]
        reorder_tx: bool,
        #[serde(default)]
        table_image_sync: bool,
        #[serde(default)]
        pivot_sync: bool,
        #[serde(default)]
        validation_sync: bool,
        #[serde(default)]
        table_filter_sync: bool,
    },
    Snapshot { ops: Vec<Op> },
    /// 大文件分片下发（last=1 表示这是最后一片）
    SnapshotChunk { ops: Vec<Op>, #[serde(default)] last: bool },
    Op(Op),
    Ops { ops: Vec<Op> },
    SortPermutation(SortPermutation),
    SortData { first_ts: u64, items: Vec<(Op,Option<crate::style::CellStyle>)> },
    SortCommitted { first_ts: u64 },
    SortRepairDone { first_ts: u64 },
    SortReply { first_ts: u64, outcome: SortResponse },
    SortRepairRequest { sheet: usize, first_ts: u64, structural_revision: usize, keys: Vec<(u32,u32,Option<crate::style::CellStyle>)> },
    SortRepairs { sheet: usize, first_ts: u64, items: Vec<SortRepair> },
    CursorMsg(Cursor),
    /// 格式变更（一批格子 + 每个格子的样式内容）
    StyleOp {
        site: u32,
        sheet: usize,
        ts: u64,
        items: Vec<(u32, u32, crate::style::CellStyle)>,
    },
    /// 字典去重格式变更（避免 20 万格重复序列化相同 CellStyle）
    StylePaletteOp {
        site: u32,
        sheet: usize,
        ts: u64,
        palette: Vec<crate::style::CellStyle>,
        items: Vec<(u32, u32, u16)>,
    },
    /// 整行 / 整列默认样式变更
    AxisStyleOp {
        site: u32,
        sheet: usize,
        ts: u64,
        patch: AxisStylePatch,
    },
    /// Span+palette compressed row/column default style change (style wire v1).
    AxisStyleSpanOp {
        site: u32,
        sheet: usize,
        ts: u64,
        patch: AxisStyleSpanPatch,
    },
    /// 合并 / 取消合并
    MergeOp {
        site: u32,
        sheet: usize,
        ts: u64,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        on: bool,
    },
    /// 工作表高频非单元格元数据同步（列宽/行高/隐藏行列/冻结/批注/超链接/筛选/工作表标签）
    SheetMetaOp {
        site: u32,
        sheet: usize,
        ts: u64,
        kind: SheetMetaKind,
    },
    /// 入房/重连时下发的元数据历史快照
    SheetMetaSnapshot {
        items: Vec<(usize, SheetMetaKind)>,
    },
    /// 加入后补一份现有样式（key: (sheet,row,col)）
    StyleSnapshot {
        items: Vec<(usize, u32, u32, crate::style::CellStyle)>,
    },
    /// 字典去重样式快照分片
    StylePaletteSnapshot {
        palette: Vec<crate::style::CellStyle>,
        items: Vec<(usize, u32, u32, u16)>,
    },
    /// Gen 8 跨分片共享样式调色板增量定义（按出现顺序追加，客户端整个快照只驻留一次）
    StylePaletteDef {
        styles: Vec<crate::style::CellStyle>,
    },
    /// Gen 8 样式调色板引用分片（引用本轮快照已下发的 `StylePaletteDef` 下标，零重复样式字节）
    StylePaletteRefs {
        items: Vec<(usize, u32, u32, u16)>,
    },
    /// Gen 8 批量合并区域快照（取代逐条 `Msg::MergeOp` 帧）
    MergeSnapshot {
        items: Vec<(usize, u32, u32, u32, u32, bool)>,
    },
    /// 加入或重连时同步整行/整列样式
    AxisStyleSnapshot {
        sheet: usize,
        patch: AxisStylePatch,
    },
    /// Span+palette compressed row/column default style snapshot (style wire v1).
    AxisStyleSpanSnapshot {
        sheet: usize,
        patch: AxisStyleSpanPatch,
    },
    /// 宿主单调进度水位（供客户端闪断重连增量恢复；可选携带刚确认的站点与最大逻辑时间戳）
    Watermark {
        seq: u64,
        #[serde(default)]
        structure_revision: usize,
        #[serde(default)]
        ack_site: u32,
        #[serde(default)]
        ack_ts: u64,
    },
    /// 新加入的人先收到结构改动历史，把本地表格挪到位再收快照
    StructuralLog { items: Vec<(usize, crate::structural::Structural)> },
    /// 插行/删行/插列/删列
    Structural {
        site: u32,
        sheet: usize,
        op: crate::structural::Structural,
    },
    /// Guests keep their original coordinate system until the host echoes Structural.
    StructuralRequest { site: u32, sheet: usize, revision: usize, op: crate::structural::Structural },
    StructuralRejected { reason: String },
    StructureRevision { revision: usize },
    /// 请求编辑某格（同一格同时只允许一个人）
    LockReq { site: u32, name: String, sheet: usize, row: u32, col: u32 },
    /// 宿主批准（广播）
    LockOk { site: u32, name: String, sheet: usize, row: u32, col: u32 },
    /// 宿主拒绝（只回请求者）
    LockDeny { site: u32, sheet: usize, row: u32, col: u32, holder: u32, holder_name: String },
    /// 宿主因他人持有编辑租约拒绝写入/格式/合并/结构改动，并附带权威状态回滚
    WriteDeny {
        holder: u32,
        holder_name: String,
        sheet: usize,
        row: u32,
        col: u32,
        #[serde(default)]
        revert_ops: Vec<(u32, u32, Option<Op>)>,
        #[serde(default)]
        revert_styles: Vec<(u32, u32, Option<crate::style::CellStyle>)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revert_axis_styles: Option<Box<AxisStylePatch>>,
        #[serde(default)]
        revert_merge: Option<(u32, u32, u32, u32, bool)>,
        /// 宿主因格式/整行整列样式被拒而发回的回滚通知（即使改由分片 `AxisStyleSpanSnapshot` 下发回滚）。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        style_denied: bool,
        /// Newest cell timestamp the refusal covers. What the author entered after that is still
        /// on its way, so the refusal must not take it back. Older hosts send nothing.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        denied_ts: u64,
    },
    /// 释放（编辑结束/取消/断线）
    LockRelease { site: u32, sheet: usize, row: u32, col: u32 },
    /// 协作者请求宿主将权威合并状态及时写回共享原文件（避免多机同时写同一 SMB 文件冲突）
    SaveReq { site: u32 },
    /// 访客设置原件自动保存。绝对值请求不触发保存，也不产生落盘回执。
    RoomAutosaveReq { site: u32, enabled: bool },
    /// 主持人向已协商的成员发布当前值，包括首次入房和断线重连。
    RoomAutosave { enabled: bool },
    /// 宿主已将权威状态保存到共享原文件，通知全员清除未保存标记
    Saved {
        site: u32,
        #[serde(default)]
        clock: u64,
        /// 本次保存快照覆盖的宿主权威房间水位（含列宽/行高/样式/合并等非单元格元数据）；`None` 兼容旧版宿主。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watermark_seq: Option<u64>,
        /// 宿主原位写回 BIFF8 `.xls` 后的新文件摘要与已落盘整行结构记录；非 BIFF8 或旧版宿主省略。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        biff8: Option<Box<Biff8SaveReceipt>>,
        /// 宿主保存 OOXML `.xlsx`/`.xlsm` 后为新建图表分配的 `(part, drawing)` 及已清理的 `deleted_charts`；非 OOXML、无图表变动或旧版宿主省略。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ooxml_charts: Option<Box<OoxmlChartSaveReceipt>>,
        /// 原位保存 OOXML 前后的整文件摘要。无快照水位或旧版宿主省略。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ooxml_revision: Option<Box<OoxmlSaveRevision>>,
    },
    /// Gen 6 宿主拒绝访客的远程保存请求（例如宿主工作簿尚未命名或写盘失败），仅发给请求者以即时清除等待态。
    SaveRejected {
        reason: String,
    },
    /// 协作成员宣告自己持有经过官方公钥签名的新版可执行文件（供房间内旧版成员无感接力更新）
    UpdateAnnounce {
        site: u32,
        version: String,
        size: u64,
        sha256: String,
        sig: String,
        #[serde(default)]
        notes: String,
    },
    /// 旧版本成员向房间内持有新版签名包的指定站点请求拉取二进制分片
    UpdatePull {
        from_site: u32,
        to_site: u32,
        version: String,
        #[serde(default, skip_serializing_if = "UpdateSliceMode::is_legacy")]
        slice_mode: UpdateSliceMode,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        req_id: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        window_bytes: u64,
    },
    /// 取消正在进行或排队中的新版安装包拉取/供种
    UpdateCancel {
        from_site: u32,
        to_site: u32,
        version: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        req_id: u64,
    },
    /// 接收方向供种方上报已接收偏移与信用窗口（端到端 P2P 供种流控）
    UpdateCredit {
        from_site: u32,
        to_site: u32,
        version: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        req_id: u64,
        acked_offset: u64,
        window_bytes: u64,
    },
    /// 定向转发的新版二进制分片（宿主按 `to_site` 单播路由，不向无关成员广播）
    UpdateSlice {
        from_site: u32,
        to_site: u32,
        version: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        req_id: u64,
        offset: u64,
        total: u64,
        #[serde(default)]
        data_b64: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        raw_data: Vec<u8>,
        done: bool,
    },
    /// 成员宣告并签名自己的防篡改审计身份（Windows账户/机器名/ECDSA P-256 公钥 + 签名证明）
    AuditIdentity {
        site: u32,
        name: String,
        #[serde(default)]
        os_user: String,
        #[serde(default)]
        machine: String,
        pubkey_hex: String,
        sig_hex: String,
    },
    /// 协作者对自己本轮变更摘要的独立 ECDSA P-256 联署证明（供宿主写入多人协作提交）
    AuditAttest {
        site: u32,
        doc_id: String,
        base_seq: u64,
        changes_digest: String,
        pubkey_hex: String,
        sig_hex: String,
    },
    /// 宿主向全员同步最新的内嵌防篡改审计日志（用于访客查看完整审计链与刷新本机防回滚水印）
    AuditSync {
        doc_id: String,
        head_seq: u64,
        payload_b64: String,
    },
    /// Gen 6 访客请求宿主开启编辑审计（`strict == false`）或开启/升级严格防篡改审计（`strict == true`）。
    /// 宿主校验状态并生效后通过 `AuditSync` 向全员同步。
    AuditModeReq {
        site: u32,
        strict: bool,
    },
    /// Gen 6 宿主拒绝访客的审计模式变更请求（如非 `.xlsx` 文件、文档处于高危异常状态等），仅发给请求者。
    AuditModeRejected {
        reason: String,
    },
    /// Gen 6 访客向宿主请求解锁受密码保护的可编辑区域（宿主校验密码后按站点记录授权并回执 `RangeUnlockResult`）。
    RangeUnlockReq {
        site: u32,
        sheet: usize,
        title: String,
        password: String,
    },
    /// Gen 6 宿主回执访客的受保护区域解锁结果（仅发给请求者）。
    RangeUnlockResult {
        sheet: usize,
        title: String,
        granted: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
    Bye { site: u32 },
    /// 宿主主动优雅关闭房间前的退场通知（向后兼容：旧版客户端在 `got_welcome` 后自动跳过未知消息，
    /// 新版客户端立即停止对旧宿主退避重连并触发无感顺延）。
    HostClosing {
        #[serde(default)]
        site: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session: String,
    },
    CellShiftRequest { site: u32, id: u64, phase: CellShiftPhase, revision: usize,
        patch: Arc<crate::cell_shift_patch::CellShiftPatch> },
    CellShiftCommitted { site: u32, id: u64, phase: CellShiftPhase, first_ts: u64, seq: u64,
        patch: Arc<crate::cell_shift_patch::CellShiftPatch> },
    CellShiftOverlayPart {
        seq: u64,
        index: u32,
        last: bool,
        #[serde(default)]
        data: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        raw_data: Vec<u8>,
    },
    CellShiftReceipt { site: u32, id: u64, phase: CellShiftPhase, first_ts: u64, seq: u64,
        patch: Arc<crate::cell_shift_patch::CellShiftPatch> },
    CellShiftAck { site: u32, seq: u64 },
    CellShiftResync,
    CellShiftRejected {id:u64,phase:CellShiftPhase,reason:String},
    /// Generalized host-sequenced room transaction (`DefinedNames`, `AxisPermute`, `CellShift`).
    RoomTxRequest {
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<crate::tx::RoomTxPatch>,
    },
    RoomTxCommitted {
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        first_ts: u64,
        seq: u64,
        patch: Arc<crate::tx::RoomTxPatch>,
    },
    RoomTxRejected {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        phase: CellShiftPhase,
        reason: String,
    },
    RoomTxAck {
        site: u32,
        seq: u64,
    },
    RoomTxReceipt {
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        first_ts: u64,
        seq: u64,
        patch: Arc<crate::tx::RoomTxPatch>,
    },
    /// Authoritative pivot table operation request (guest -> host).
    PivotSyncRequest {
        site: u32,
        id: u64,
        revision: usize,
        patch: Arc<crate::pivot_sync::PivotSyncPatch>,
    },
    /// Host-committed pivot table sync broadcast (host -> peers).
    PivotSyncCommitted {
        site: u32,
        id: u64,
        first_ts: u64,
        seq: u64,
        patch: Arc<crate::pivot_sync::PivotSyncPatch>,
    },
    /// Host rejection of a pivot sync request (e.g. stale revision).
    PivotSyncRejected {
        #[serde(default)]
        id: u64,
        reason: String,
    },
    /// Peer acknowledgement of a committed pivot sync sequence number.
    PivotSyncAck {
        site: u32,
        seq: u64,
    },
    /// Gen 9 访客按内容 SHA-256 摘要按需拉取房间媒体资源（独立低优先级二进制通道）。
    MediaGet {
        site: u32,
        req_id: u64,
        #[serde(with = "hex32_serde")]
        sha256: [u8; 32],
        #[serde(default)]
        offset: u64,
        /// 本次最多拉取的字节数（0 表示拉取直至资源末尾，由宿主按 `MEDIA_CHUNK_DEFAULT_BYTES` 分片回传）。
        #[serde(default)]
        max_bytes: u32,
        /// 优先级：`0 = 后台回填`、`1 = 视口优先`、`2 = 另存为/导出紧急补齐`。
        #[serde(default)]
        priority: u8,
    },
    /// Gen 9 宿主单播下发的二进制媒体分片（`compact_v3` 下走 `0x10` 原生二进制，免 Base64 与二次压缩）。
    MediaChunk {
        req_id: u64,
        #[serde(with = "hex32_serde")]
        sha256: [u8; 32],
        offset: u64,
        total: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        data_b64: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        raw_data: Vec<u8>,
        done: bool,
    },
    /// Gen 9 宿主对无效/未授权/不可读媒体请求的结构化错误回执。
    MediaError {
        req_id: u64,
        #[serde(with = "hex32_serde")]
        sha256: [u8; 32],
        code: MediaErrorCode,
    },
    /// Gen 9 访客取消在途媒体拉取请求（`req_id == 0` 表示取消该站点全部在途请求）。
    MediaCancel {
        site: u32,
        req_id: u64,
    },
}

// ---------------------------------------------------------------------------
// 远端报文的边界检查
//
// 协作报文来自网络，坐标、数量、时间戳都不可信：一条 col≈40 亿的操作会让每个
// 参与者为整列分配数 GB 内存；一条 ts=u64::MAX 的操作会让逻辑时钟饱和，之后
// 所有本地编辑都在「后写者胜」里输掉；一条 n=u32::MAX 的插入行会让坐标平移溢出。
// 收到的每条报文先过这里，越界的整条丢弃。
// ---------------------------------------------------------------------------

/// 行数上限（与 Excel 工作表一致）
pub const MAX_ROWS: u32 = 1_048_576;
/// 列数上限（与 Excel 工作表一致，XFD）
pub const MAX_COLS: u32 = 16_384;
/// 工作表序号上限（宽松，只拦离谱值）
pub const MAX_SHEET_INDEX: usize = 4_096;
/// 逻辑时钟上限。正常编辑一辈子也到不了 2^48；远端超过它就丢弃，本地自增也永不溢出。
pub const MAX_LOGICAL_TS: u64 = 1 << 48;
const MAX_SORT_CELLS: u64 = 16_000_000;
/// 单条报文里批量条目（样式、快照、回滚）的上限
pub const MAX_BATCH_ITEMS: usize = 2_000_000;
pub const LIVE_OP_BATCH: usize = 512;
pub const SNAPSHOT_CHUNK_OPS: usize = 2_000;
pub const STYLE_PALETTE_CHUNK_ITEMS: usize = 4_096;
/// 名字、文档名等短文本的长度上限（字节）
pub const MAX_SHORT_TEXT: usize = 256;

/// Match the Office open-password form. An empty value is also used in redacted replies.
pub fn open_password_length_ok(password: &str) -> bool {
    const LIMIT: usize = 255;
    password.len() <= 3 * LIMIT && password.encode_utf16().count() <= LIMIT
}

/// Use the same character and byte limits for an editable range and its wire label.
pub fn valid_range_title(title: &str) -> bool {
    crate::cell_shift_patch::valid_excel_label(title)
}
/// 单格批注线程允许的最大条目数（主贴 + 回复）
pub const MAX_THREAD_ENTRIES: usize = 256;
/// 单条批注线程正文允许的最大字节数（64 KiB）
pub const MAX_THREAD_ENTRY_TEXT_BYTES: usize = 64 * 1024;
/// 单条批注线程 ID / 时间戳允许的最大字节数
pub const MAX_THREAD_ENTRY_ID_BYTES: usize = 64;
pub const MAX_THREAD_TIMESTAMP_BYTES: usize = 64;
/// 单条 `RoomTxPatch` / 大型元数据 JSON 载荷的安全上限（严格低于 `MAX_PLAIN_LINE - 1024`）。
pub const MAX_ROOM_TX_WIRE_JSON_BYTES: usize = 48 * 1024 * 1024 - 2048;
/// Gen 9 二进制媒体通道默认分片大小（128 KiB：兼顾局域网吞吐与高优先级编辑帧抢占延迟）。
pub const MEDIA_CHUNK_DEFAULT_BYTES: usize = 128 * 1024;
/// Gen 9 二进制媒体通道单分片原始字节硬上限（256 KiB）。
pub const MAX_MEDIA_CHUNK_BYTES: usize = 256 * 1024;
/// Gen 9 媒体分片非紧凑 JSON Base64 回退长度硬上限。
pub const MAX_MEDIA_CHUNK_B64_BYTES: usize = MAX_MEDIA_CHUNK_BYTES.div_ceil(3) * 4 + 16;
/// Gen 9 单个媒体资源字节体积硬上限（64 MiB，与 `cell_images::SIZE_LIMIT` 对齐；整簿无总体积上限）。
pub const MAX_MEDIA_ASSET_BYTES: u64 = 64 * 1024 * 1024;
/// Gen 9 媒体拉取优先级常量。
pub const MEDIA_PRIO_BACKGROUND: u8 = 0;
pub const MEDIA_PRIO_VIEWPORT: u8 = 1;
pub const MEDIA_PRIO_URGENT: u8 = 2;
pub const MAX_MEDIA_PRIORITY: u8 = MEDIA_PRIO_URGENT;

/// 解码 `Msg::MediaChunk` 的原始字节载荷（优先原生 `raw_data`，回退解码 `data_b64`）。
pub fn decode_media_chunk_payload<'a>(
    raw_data: &'a [u8],
    data_b64: &str,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    if !raw_data.is_empty() {
        if !data_b64.is_empty() || raw_data.len() > MAX_MEDIA_CHUNK_BYTES {
            return None;
        }
        return Some(std::borrow::Cow::Borrowed(raw_data));
    }
    if data_b64.is_empty() {
        return Some(std::borrow::Cow::Borrowed(&[]));
    }
    if data_b64.len() > MAX_MEDIA_CHUNK_B64_BYTES {
        return None;
    }
    let decoded = <base64::engine::GeneralPurpose as base64::Engine>::decode(
        &base64::engine::general_purpose::STANDARD,
        data_b64.as_bytes(),
    )
    .ok()?;
    if decoded.len() > MAX_MEDIA_CHUNK_BYTES {
        return None;
    }
    Some(std::borrow::Cow::Owned(decoded))
}

#[inline]
pub fn thread_entry_valid(e: &crate::notes::ThreadEntry) -> bool {
    e.id.len() <= MAX_THREAD_ENTRY_ID_BYTES
        && e.author.len() <= MAX_SHORT_TEXT
        && e.timestamp.len() <= MAX_THREAD_TIMESTAMP_BYTES
        && e.text.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
}

pub fn cell_style_hash(s: &crate::style::CellStyle) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.bold.hash(&mut h);
    s.italic.hash(&mut h);
    s.underline.hash(&mut h);
    s.double_underline.hash(&mut h);
    if s.accounting_underline { s.accounting_underline.hash(&mut h); }
    s.vertical_text.hash(&mut h);
    s.strikethrough.hash(&mut h);
    s.vert_align.hash(&mut h);
    s.rotation.hash(&mut h);
    s.font.hash(&mut h);
    s.size.to_bits().hash(&mut h);
    s.color.hash(&mut h);
    s.fill.hash(&mut h);
    if let Some(fp) = s.fill_pattern {
        fp.hash(&mut h);
    }
    s.halign.hash(&mut h);
    s.valign.hash(&mut h);
    s.wrap.hash(&mut h);
    s.shrink_to_fit.hash(&mut h);
    s.indent.hash(&mut h);
    s.format.hash(&mut h);
    s.border.hash(&mut h);
    if let Some(d) = &s.diagonal {
        1u8.hash(&mut h);
        d.down.hash(&mut h);
        d.up.hash(&mut h);
        d.style.hash(&mut h);
        d.color.hash(&mut h);
    } else {
        0u8.hash(&mut h);
    }
    s.locked.hash(&mut h);
    s.hidden.hash(&mut h);
    h.finish()
}

fn intern_palette_style(
    palette: &mut Vec<crate::style::CellStyle>,
    buckets: &mut HashMap<u64, Vec<u16>>,
    st: &crate::style::CellStyle,
) -> Option<u16> {
    let h = cell_style_hash(st);
    if let Some(cands) = buckets.get(&h) {
        for &id in cands {
            if &palette[id as usize] == st {
                return Some(id);
            }
        }
    }
    let id = u16::try_from(palette.len()).ok()?;
    palette.push(st.clone());
    buckets.entry(h).or_default().push(id);
    Some(id)
}

/// Fallible palette encoder that returns `None` instead of silently saturating/aliasing
/// style #65,535 when `items` contains more than 65,536 distinct styles.
pub fn try_encode_style_palette(
    items: &[(u32, u32, crate::style::CellStyle)],
) -> Option<(Vec<crate::style::CellStyle>, Vec<(u32, u32, u16)>)> {
    let mut palette: Vec<crate::style::CellStyle> = Vec::new();
    let mut buckets: HashMap<u64, Vec<u16>> = HashMap::new();
    let mut encoded = Vec::with_capacity(items.len());
    for (r, c, st) in items {
        let idx = intern_palette_style(&mut palette, &mut buckets, st)?;
        encoded.push((*r, *c, idx));
    }
    Some((palette, encoded))
}

/// Losslessly split `items` into one or more `u16`-indexed `(palette, items)` chunks so
/// inputs exceeding 65,536 distinct styles never alias or drop styles.
pub fn encode_style_palette_chunks(
    items: &[(u32, u32, crate::style::CellStyle)],
) -> Vec<(Vec<crate::style::CellStyle>, Vec<(u32, u32, u16)>)> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut palette: Vec<crate::style::CellStyle> = Vec::new();
    let mut buckets: HashMap<u64, Vec<u16>> = HashMap::new();
    let mut encoded = Vec::with_capacity(items.len().min(65_536));
    for (r, c, st) in items {
        let idx = match intern_palette_style(&mut palette, &mut buckets, st) {
            Some(id) => id,
            None => {
                chunks.push((std::mem::take(&mut palette), std::mem::take(&mut encoded)));
                buckets.clear();
                intern_palette_style(&mut palette, &mut buckets, st)
                    .expect("empty palette always accepts first style")
            }
        };
        encoded.push((*r, *c, idx));
    }
    if !encoded.is_empty() {
        chunks.push((palette, encoded));
    }
    chunks
}

pub fn encode_style_palette(
    items: &[(u32, u32, crate::style::CellStyle)],
) -> (Vec<crate::style::CellStyle>, Vec<(u32, u32, u16)>) {
    try_encode_style_palette(items).expect(
        "style palette overflow (> 65536 distinct styles): use try_encode_style_palette or encode_style_palette_chunks",
    )
}

pub fn decode_style_palette(
    palette: &[crate::style::CellStyle],
    items: &[(u32, u32, u16)],
) -> Option<Vec<(u32, u32, crate::style::CellStyle)>> {
    let mut out = Vec::with_capacity(items.len());
    for &(r, c, idx) in items {
        let st = palette.get(idx as usize)?.clone();
        out.push((r, c, st));
    }
    Some(out)
}

/// Fallible snapshot palette encoder that returns `None` instead of aliasing style #65,535
/// when `items` exceeds 65,536 distinct styles.
pub fn try_encode_style_snapshot_palette(
    items: &[(usize, u32, u32, crate::style::CellStyle)],
) -> Option<(Vec<crate::style::CellStyle>, Vec<(usize, u32, u32, u16)>)> {
    let mut palette: Vec<crate::style::CellStyle> = Vec::new();
    let mut buckets: HashMap<u64, Vec<u16>> = HashMap::new();
    let mut encoded = Vec::with_capacity(items.len());
    for (s, r, c, st) in items {
        let idx = intern_palette_style(&mut palette, &mut buckets, st)?;
        encoded.push((*s, *r, *c, idx));
    }
    Some((palette, encoded))
}

/// Losslessly split snapshot style items into one or more `u16`-indexed `(palette, items)` chunks.
pub fn encode_style_snapshot_palette_chunks(
    items: &[(usize, u32, u32, crate::style::CellStyle)],
) -> Vec<(Vec<crate::style::CellStyle>, Vec<(usize, u32, u32, u16)>)> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut palette: Vec<crate::style::CellStyle> = Vec::new();
    let mut buckets: HashMap<u64, Vec<u16>> = HashMap::new();
    let mut encoded = Vec::with_capacity(items.len().min(65_536));
    for (s, r, c, st) in items {
        let idx = match intern_palette_style(&mut palette, &mut buckets, st) {
            Some(id) => id,
            None => {
                chunks.push((std::mem::take(&mut palette), std::mem::take(&mut encoded)));
                buckets.clear();
                intern_palette_style(&mut palette, &mut buckets, st)
                    .expect("empty palette always accepts first style")
            }
        };
        encoded.push((*s, *r, *c, idx));
    }
    if !encoded.is_empty() {
        chunks.push((palette, encoded));
    }
    chunks
}

pub fn encode_style_snapshot_palette(
    items: &[(usize, u32, u32, crate::style::CellStyle)],
) -> (Vec<crate::style::CellStyle>, Vec<(usize, u32, u32, u16)>) {
    try_encode_style_snapshot_palette(items).expect(
        "snapshot style palette overflow (> 65536 distinct styles): use try_encode_style_snapshot_palette or encode_style_snapshot_palette_chunks",
    )
}

pub fn decode_style_snapshot_palette(
    palette: &[crate::style::CellStyle],
    items: &[(usize, u32, u32, u16)],
) -> Option<Vec<(usize, u32, u32, crate::style::CellStyle)>> {
    let mut out = Vec::with_capacity(items.len());
    for &(s, r, c, idx) in items {
        let st = palette.get(idx as usize)?.clone();
        out.push((s, r, c, st));
    }
    Some(out)
}

/// 单元格坐标是否在工作表范围内
pub fn cell_in_bounds(sheet: usize, row: u32, col: u32) -> bool {
    sheet < MAX_SHEET_INDEX && row < MAX_ROWS && col < MAX_COLS
}

fn ts_ok(ts: u64) -> bool {
    ts <= MAX_LOGICAL_TS
}

fn structural_ok(sheet: usize, op: &crate::structural::Structural) -> bool {
    use crate::structural::Structural as S;
    if sheet >= MAX_SHEET_INDEX {
        return false;
    }
    let (at, n, limit) = match *op {
        S::InsertRows { at, n } | S::DeleteRows { at, n } => (at, n, MAX_ROWS),
        S::InsertCols { at, n } | S::DeleteCols { at, n } => (at, n, MAX_COLS),
    };
    n >= 1 && at < limit && (at as u64 + n as u64) <= limit as u64
}

impl Op {
    /// 坐标在表内、时间戳未越界、数值非 NaN/Infinity
    pub fn is_valid(&self) -> bool {
        cell_in_bounds(self.sheet, self.row, self.col)
            && ts_ok(self.ts)
            && !matches!(self.value, ValueWire::Number(n) if !n.is_finite())
    }
}

impl Msg {
    /// 推导握手报文（`Challenge` / `ChallengeSalt` / `Hello` / `Welcome`）宣告的有效协议代际。
    ///
    /// - 对于未携带显式 `protocol_gen` 的 `ChallengeSalt`（v1.99 过渡宿主），返回 `None`，
    ///   由调用方在收到 `Welcome` 后再结合 `reorder_tx` 完成精确判定。
    pub fn effective_protocol_gen(&self) -> Option<u16> {
        match self {
            Msg::Challenge { .. } => Some(PROTOCOL_GEN_LEGACY_UNENCRYPTED),
            Msg::ChallengeSalt {
                room_salt,
                protocol_gen,
                ..
            } => {
                if room_salt.trim().is_empty() {
                    Some(PROTOCOL_GEN_LEGACY_UNENCRYPTED)
                } else if *protocol_gen > 0 {
                    Some(*protocol_gen)
                } else {
                    None
                }
            }
            Msg::Hello {
                protocol_gen,
                reorder_tx,
                ..
            }
            | Msg::Welcome {
                protocol_gen,
                reorder_tx,
                ..
            } => Some(infer_legacy_protocol_gen(*protocol_gen, *reorder_tx)),
            _ => None,
        }
    }

    /// 推导握手报文宣告的对端最低协议代际要求。
    pub fn effective_min_protocol_gen(&self) -> Option<u16> {
        let eff_gen = self.effective_protocol_gen()?;
        let raw_min = match self {
            Msg::Challenge { .. } => 0,
            Msg::ChallengeSalt { min_protocol_gen, .. }
            | Msg::Hello { min_protocol_gen, .. }
            | Msg::Welcome { min_protocol_gen, .. } => *min_protocol_gen,
            _ => return None,
        };
        Some(if raw_min > 0 {
            raw_min
        } else {
            eff_gen.min(1)
        })
    }

    /// 使用本进程当前协议代际 `(PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED)` 评估握手报文。
    pub fn negotiate_protocol(&self) -> Option<ProtocolNegotiation> {
        let peer_gen = self.effective_protocol_gen()?;
        let peer_min = self.effective_min_protocol_gen()?;
        Some(negotiate_with_current(peer_gen, peer_min))
    }

    /// 统一推导 `Msg::Hello` / `Msg::Welcome` 的有效能力集合（`Hello::effective_capabilities()` 语义）：
    /// - `protocol_gen >= PROTOCOL_GEN_CURRENT` 时，全部基线能力由代际号保证为 `true`；
    /// - `N - 1`（Gen 2）过渡端保留其 wire 细粒度能力投影；
    /// - 可选传输编码（`binary_v3` / `compact_v3`）始终尊重双边协商结果。
    pub fn effective_capabilities(&self) -> Option<ProtocolCapabilities> {
        match *self {
            Msg::Hello {
                protocol_gen,
                style_wire_version,
                axis_structural_version,
                row_height_wire_version,
                chart_filter_version,
                cell_float_version,
                reorder_tx,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                overlay_unicode_labels,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                binary_v3,
                compact_v3,
                ..
            } => Some(ProtocolCapabilities::from_hello_fields(
                protocol_gen,
                style_wire_version,
                axis_structural_version,
                row_height_wire_version,
                chart_filter_version,
                cell_float_version,
                reorder_tx,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                overlay_unicode_labels,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                binary_v3,
                compact_v3,
            )),
            Msg::Welcome {
                protocol_gen,
                style_wire_version,
                axis_structural_version,
                row_height_wire_version,
                chart_filter_version,
                cell_float_version,
                reorder_tx,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                batch_ops,
                structural_ack,
                thread_changes,
                binary_v3,
                compact_v3,
                ..
            } => Some(ProtocolCapabilities::from_welcome_fields(
                protocol_gen,
                style_wire_version,
                axis_structural_version,
                row_height_wire_version,
                chart_filter_version,
                cell_float_version,
                reorder_tx,
                cell_shifts,
                sort_permutation,
                palette_styles,
                room_tx,
                full_tx_overlay,
                conditional_paste,
                table_image_sync,
                pivot_sync,
                validation_sync,
                table_filter_sync,
                batch_ops,
                structural_ack,
                thread_changes,
                binary_v3,
                compact_v3,
            )),
            _ => None,
        }
    }

    /// 主持人通过通用范围检查后，在任何写入、回执或转发前检查访客权限和逻辑时钟。
    /// 允许重连补发较早的操作，也允许本地排序回滚、批量合并后时钟领先。
    /// 对端不能用自己提供的时间戳作为这次检查的基准。
    pub fn validate_guest_write(&self, host_clock: u64) -> Result<(), &'static str> {
        let limit = host_clock.saturating_add(MAX_SORT_CELLS + MAX_BATCH_ITEMS as u64)
            .min(MAX_LOGICAL_TS - 2 * MAX_SORT_CELLS);
        let allowed = match self {
            Msg::SheetMetaOp { kind: SheetMetaKind::SheetTab(_), .. } => {
                return Err("协作期间访客不能更改工作表标签或可见性，此次更改未同步");
            }
            Msg::Snapshot { .. }
            | Msg::SnapshotChunk { .. }
            | Msg::SheetMetaSnapshot { .. }
            | Msg::StylePaletteDef { .. }
            | Msg::StylePaletteRefs { .. }
            | Msg::MergeSnapshot { .. } => {
                return Err("访客不能向主持人提交工作簿快照，此次更改未同步");
            }
            Msg::HostClosing { .. } => {
                return Err("访客不能发送主持人退场通知");
            }
            Msg::SaveRejected { .. }
            | Msg::RoomAutosave { .. }
            | Msg::AuditModeRejected { .. }
            | Msg::RangeUnlockResult { .. } => {
                return Err("访客不能发送主持人权威回执");
            }
            Msg::MediaChunk { .. } | Msg::MediaError { .. } => {
                return Err("访客不能发送宿主媒体响应帧");
            }
            Msg::Op(op) => op.ts <= limit,
            Msg::Ops { ops } => ops.iter().all(|op| op.ts <= limit),
            // 排序最多连续分配 MAX_SORT_CELLS 个时间戳，预留一次完整排序和后续编辑的空间。
            // 回退分片还会按已接受的排序计划逐格核对时间戳和总面积。
            Msg::SortPermutation(plan) => plan.first_ts <= limit,
            Msg::SortData { first_ts, items } => *first_ts <= limit
                && items.iter().all(|(op, _)| op.ts < first_ts.saturating_add(MAX_SORT_CELLS)),
            Msg::StyleOp { ts, .. } | Msg::StylePaletteOp { ts, .. }
            | Msg::AxisStyleOp { ts, .. } | Msg::AxisStyleSpanOp { ts, .. }
            | Msg::MergeOp { ts, .. }
            | Msg::SheetMetaOp { ts, .. } => *ts <= limit,
            // 重连游标是房间水位。结构、粘贴和透视事务的编辑时间戳由主持人分配。
            _ => true,
        };
        if allowed { Ok(()) } else { Err("协作编辑时间戳异常，此次更改未同步，请检查本地副本后重新加入") }
    }

    /// 报文里的坐标、数量、时间戳是否都在合理范围内。越界报文应整条丢弃。
    pub fn is_within_limits(&self) -> bool {
        self.within_direction_limits(false)
    }

    /// Reserve JSON framing space, including a 64-byte escaped document id.
    pub fn host_audit_payload_limit() -> usize {
        max_json_frame_bytes_for_tag("AuditSync").saturating_sub(1024)
    }

    /// Only for a guest after Welcome, on authenticated frames from the host.
    pub fn is_within_authenticated_host_limits(&self) -> bool {
        self.within_direction_limits(true)
    }

    fn within_direction_limits(&self, from_host: bool) -> bool {
        match self {
            Msg::Hello { name, doc, resume_room, resume_watermark, .. } => {
                name.len() <= MAX_SHORT_TEXT
                    && doc.len() <= 4 * MAX_SHORT_TEXT
                    && resume_room.len() <= MAX_SHORT_TEXT
                    && ts_ok(*resume_watermark)
            }
            Msg::Rename { name, .. } => name.len() <= MAX_SHORT_TEXT,
            Msg::Welcome { clock, peers, room_id, watermark, acked_op_ts, .. } => {
                ts_ok(*clock)
                    && ts_ok(*watermark)
                    && ts_ok(*acked_op_ts)
                    && room_id.len() <= MAX_SHORT_TEXT
                    && peers.len() <= 1_024
            }
            Msg::Snapshot { ops } | Msg::SnapshotChunk { ops, .. } => {
                ops.len() <= MAX_BATCH_ITEMS && ops.iter().all(Op::is_valid)
            }
            Msg::SortPermutation(p) => p.valid(),
            Msg::SortCommitted { first_ts } | Msg::SortRepairDone { first_ts } => ts_ok(*first_ts),
            Msg::SortData { first_ts,items } => ts_ok(*first_ts) && items.len() <= LIVE_OP_BATCH
                && items.iter().all(|(op,_)| op.is_valid()),
            Msg::SortRepairRequest { sheet, first_ts, keys, .. } => {
                keys.len() <= LIVE_OP_BATCH && ts_ok(first_ts.saturating_add(keys.len().saturating_sub(1) as u64))
                    && keys.iter().all(|(r,c,_)| cell_in_bounds(*sheet,*r,*c))
            }
            Msg::SortRepairs { sheet, first_ts, items } => {
                items.len() <= LIVE_OP_BATCH && ts_ok(first_ts.saturating_add(items.len().saturating_sub(1) as u64))
                    && items.iter().all(|v| ts_ok(v.rejected_ts) && cell_in_bounds(*sheet,v.row,v.col) && v.cell.as_ref().is_none_or(|op|
                        op.is_valid() && (op.sheet,op.row,op.col) == (*sheet,v.row,v.col)))
            }
            Msg::SortReply { first_ts, .. } => ts_ok(*first_ts),
            Msg::Op(op) => op.is_valid(),
            Msg::Ops { ops } => !ops.is_empty() && ops.len() <= LIVE_OP_BATCH && ops.iter().all(Op::is_valid),
            Msg::CursorMsg(c) => {
                cell_in_bounds(c.sheet, c.row, c.col)
                    && c.end_row.is_none_or(|r| r < MAX_ROWS)
                    && c.end_col.is_none_or(|col| col < MAX_COLS)
                    && c.name.len() <= MAX_SHORT_TEXT
            }
            Msg::StyleOp { sheet, ts, items, .. } => {
                *sheet < MAX_SHEET_INDEX
                    && ts_ok(*ts)
                    && items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|(r, c, _)| cell_in_bounds(*sheet, *r, *c))
            }
            Msg::StylePaletteOp { sheet, ts, palette, items, .. } => {
                *sheet < MAX_SHEET_INDEX
                    && ts_ok(*ts)
                    && palette.len() <= u16::MAX as usize + 1
                    && items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|(r, c, idx)| {
                        cell_in_bounds(*sheet, *r, *c) && (*idx as usize) < palette.len()
                    })
            }
            Msg::AxisStyleOp { sheet, ts, patch, .. } => {
                *sheet < MAX_SHEET_INDEX && ts_ok(*ts) && patch.is_within_limits()
            }
            Msg::AxisStyleSpanOp { sheet, ts, patch, .. } => {
                *sheet < MAX_SHEET_INDEX && ts_ok(*ts) && patch.is_within_limits()
            }
            Msg::MergeOp { sheet, ts, r1, c1, r2, c2, .. } => {
                cell_in_bounds(*sheet, *r1, *c1)
                    && cell_in_bounds(*sheet, *r2, *c2)
                    && r1 <= r2
                    && c1 <= c2
                    && ts_ok(*ts)
            }
            Msg::SheetMetaOp { sheet, ts, kind, .. } => ts_ok(*ts) && kind.valid(*sheet),
            Msg::SheetMetaSnapshot { items } => {
                items.len() <= 10_000 && items.iter().all(|(s, k)| k.valid(*s))
            }
            Msg::StyleSnapshot { items } => {
                items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|(s, r, c, _)| cell_in_bounds(*s, *r, *c))
            }
            Msg::StylePaletteSnapshot { palette, items } => {
                palette.len() <= u16::MAX as usize + 1
                    && items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|(s, r, c, idx)| {
                        cell_in_bounds(*s, *r, *c) && (*idx as usize) < palette.len()
                    })
            }
            Msg::StylePaletteDef { styles } => styles.len() <= u16::MAX as usize + 1,
            Msg::StylePaletteRefs { items } => {
                items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|&(s, r, c, _)| cell_in_bounds(s, r, c))
            }
            Msg::MergeSnapshot { items } => {
                items.len() <= MAX_BATCH_ITEMS
                    && items.iter().all(|&(s, r1, c1, r2, c2, _)| {
                        cell_in_bounds(s, r1, c1)
                            && cell_in_bounds(s, r2, c2)
                            && r1 <= r2
                            && c1 <= c2
                    })
            }
            Msg::AxisStyleSnapshot { sheet, patch } => {
                *sheet < MAX_SHEET_INDEX && patch.is_within_limits()
            }
            Msg::AxisStyleSpanSnapshot { sheet, patch } => {
                *sheet < MAX_SHEET_INDEX && patch.is_within_limits()
            }
            Msg::Watermark { seq, structure_revision, ack_ts, .. } => {
                ts_ok(*seq) && ts_ok(*ack_ts) && u64::try_from(*structure_revision).is_ok_and(ts_ok)
            }
            Msg::StructuralLog { items } => {
                items.len() <= MAX_BATCH_ITEMS && items.iter().all(|(s, op)| structural_ok(*s, op))
            }
            Msg::Structural { sheet, op, .. } | Msg::StructuralRequest { sheet, op, .. } => structural_ok(*sheet, op),
            Msg::StructureRevision { revision } => u64::try_from(*revision).is_ok_and(ts_ok),
            Msg::StructuralRejected { reason } => reason.len() <= MAX_SHORT_TEXT,
            Msg::CellShiftRequest { id, revision, patch, .. } =>
                *id > 0 && *revision <= MAX_LOGICAL_TS as usize && patch.wire_valid(),
            Msg::CellShiftCommitted { id, first_ts, seq, patch, .. } =>
                *id > 0 && ts_ok(*seq) && first_ts.checked_add(patch.cells.len() as u64).is_some_and(ts_ok)
                    && patch.wire_valid(),
            Msg::CellShiftOverlayPart { index, seq, data, raw_data, .. } => {
                ts_ok(*seq)
                    && *index < 4096
                    && data.len() <= 1024 * 1024
                    && raw_data.len() <= MAX_COMPACT_OVERLAY_PART_BYTES
            }
            Msg::CellShiftReceipt { id, first_ts, seq, patch, .. } => *id > 0 && ts_ok(*seq) && ts_ok(*first_ts) && patch.wire_valid(),
            Msg::CellShiftAck {seq, ..} => ts_ok(*seq),
            Msg::CellShiftResync => true,
            Msg::CellShiftRejected {id, reason, ..} => *id>0 && reason.len()<=MAX_SHORT_TEXT,
            Msg::RoomTxRequest { id, revision, patch, .. } => {
                *id > 0 && *revision <= MAX_LOGICAL_TS as usize && patch.wire_valid()
            }
            Msg::RoomTxCommitted { id, phase, first_ts, seq, patch, .. } => {
                *id > 0
                    && ts_ok(*seq)
                    && first_ts
                        .checked_add(
                            patch.cell_op_count_for_phase(*phase != CellShiftPhase::Undo) as u64,
                        )
                        .is_some_and(ts_ok)
                    && patch.wire_valid()
            }
            Msg::RoomTxRejected { reason, .. } => reason.len() <= MAX_SHORT_TEXT,
            Msg::RoomTxAck { seq, .. } => ts_ok(*seq),
            Msg::RoomTxReceipt { id, phase, first_ts, seq, patch, .. } => {
                *id > 0
                    && ts_ok(*seq)
                    && first_ts
                        .checked_add(
                            patch.cell_op_count_for_phase(*phase != CellShiftPhase::Undo) as u64,
                        )
                        .is_some_and(ts_ok)
                    && patch.wire_valid()
            }
            Msg::PivotSyncRequest { id, revision, patch, .. } => {
                *id > 0 && *revision <= MAX_LOGICAL_TS as usize && patch.wire_valid()
            }
            Msg::PivotSyncCommitted { id, first_ts, seq, patch, .. } => {
                *id > 0
                    && ts_ok(*seq)
                    && first_ts
                        .checked_add(patch.cell_op_count() as u64)
                        .is_some_and(ts_ok)
                    && patch.wire_valid()
            }
            Msg::PivotSyncRejected { reason, .. } => reason.len() <= MAX_SHORT_TEXT,
            Msg::PivotSyncAck { seq, .. } => ts_ok(*seq),
            Msg::LockReq { sheet, row, col, name, .. } | Msg::LockOk { sheet, row, col, name, .. } => {
                cell_in_bounds(*sheet, *row, *col) && name.len() <= MAX_SHORT_TEXT
            }
            Msg::LockDeny { sheet, row, col, .. } | Msg::LockRelease { sheet, row, col, .. } => {
                cell_in_bounds(*sheet, *row, *col)
            }
            Msg::WriteDeny {
                sheet,
                row,
                col,
                revert_ops,
                revert_styles,
                revert_axis_styles,
                revert_merge,
                denied_ts,
                ..
            } => {
                cell_in_bounds(*sheet, *row, *col)
                    && ts_ok(*denied_ts)
                    && revert_ops.len() <= MAX_BATCH_ITEMS
                    && revert_ops.iter().all(|(r, c, op)| {
                        cell_in_bounds(*sheet, *r, *c) && op.as_ref().is_none_or(Op::is_valid)
                    })
                    && revert_styles.len() <= MAX_BATCH_ITEMS
                    && revert_styles.iter().all(|(r, c, _)| cell_in_bounds(*sheet, *r, *c))
                    && revert_axis_styles.as_deref().is_none_or(AxisStylePatch::is_within_limits)
                    && revert_merge.is_none_or(|(r1, c1, r2, c2, _)| {
                        cell_in_bounds(*sheet, r1, c1) && cell_in_bounds(*sheet, r2, c2)
                    })
            }
            Msg::Saved {
                clock,
                watermark_seq,
                biff8,
                ooxml_charts,
                ooxml_revision,
                ..
            } => {
                ts_ok(*clock)
                    && watermark_seq.is_none_or(ts_ok)
                    && (ooxml_revision.is_none()
                        || (biff8.is_none() && watermark_seq.is_some_and(|wm| wm > 0)))
                    && biff8.as_deref().is_none_or(Biff8SaveReceipt::is_valid)
                    && ooxml_charts
                        .as_deref()
                        .is_none_or(OoxmlChartSaveReceipt::is_valid)
            }
            Msg::UpdateAnnounce {
                version,
                size,
                sha256,
                sig,
                notes,
                ..
            } => {
                !version.is_empty()
                    && version.len() <= 32
                    && *size > 0
                    && *size <= 256 * 1024 * 1024
                    && sha256.len() == 64
                    && sig.len() == 128
                    && notes.len() <= 1024
            }
            Msg::UpdatePull {
                version,
                window_bytes,
                req_id,
                slice_mode,
                ..
            } => !version.is_empty() && version.len() <= 32 && *window_bytes <= 32 * 1024 * 1024
                && (slice_mode.is_legacy() || *req_id != 0),
            Msg::UpdateCancel { version, .. } => !version.is_empty() && version.len() <= 32,
            Msg::UpdateCredit {
                version,
                acked_offset,
                window_bytes,
                ..
            } => {
                !version.is_empty()
                    && version.len() <= 32
                    && *acked_offset <= 256 * 1024 * 1024 + 16 * 1024
                    && *window_bytes <= 32 * 1024 * 1024
            }
            Msg::UpdateSlice {
                version,
                offset,
                total,
                data_b64,
                raw_data,
                done,
                ..
            } => {
                !version.is_empty()
                    && version.len() <= 32
                    && ((*total == 0
                        && *done
                        && *offset == 0
                        && data_b64.is_empty()
                        && raw_data.is_empty())
                        || (*total > 0
                            && *total <= 256 * 1024 * 1024
                            && *offset <= *total
                            && data_b64.len() <= 512 * 1024
                            && raw_data.len() <= 384 * 1024))
            }
            Msg::AuditIdentity {
                name,
                os_user,
                machine,
                pubkey_hex,
                sig_hex,
                ..
            } => {
                name.len() <= 256
                    && os_user.len() <= 256
                    && machine.len() <= 256
                    && pubkey_hex.len() == 128
                    && sig_hex.len() == 128
            }
            Msg::AuditAttest {
                doc_id,
                changes_digest,
                pubkey_hex,
                sig_hex,
                ..
            } => {
                doc_id.len() <= 64
                    && changes_digest.len() == 64
                    && pubkey_hex.len() == 128
                    && sig_hex.len() == 128
            }
            Msg::AuditSync {
                doc_id,
                payload_b64,
                ..
            } => {
                if doc_id.len() > 64 {
                    return false;
                }
                if payload_b64.len() <= 1024 * 1024 {
                    return true;
                }
                if !from_host || doc_id.is_empty() || payload_b64.len() > Self::host_audit_payload_limit()
                    || payload_b64.len() % 4 != 0
                {
                    return false;
                }
                let body = payload_b64.trim_end_matches('=');
                payload_b64.len() - body.len() <= 2
                    && body.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
            }
            Msg::AuditModeReq { .. } => true,
            Msg::SaveRejected { reason } | Msg::AuditModeRejected { reason } => {
                reason.len() <= MAX_SHORT_TEXT
            }
            Msg::RangeUnlockReq {
                sheet,
                title,
                password,
                ..
            } => {
                *sheet < MAX_SHEET_INDEX
                    && !title.is_empty()
                    && valid_range_title(title)
                    && password.len() <= MAX_SHORT_TEXT
            }
            Msg::RangeUnlockResult {
                sheet,
                title,
                reason,
                ..
            } => {
                *sheet < MAX_SHEET_INDEX
                    && valid_range_title(title)
                    && reason.len() <= MAX_SHORT_TEXT
            }
            Msg::MediaGet {
                req_id,
                offset,
                max_bytes,
                priority,
                ..
            } => {
                *req_id > 0
                    && *offset <= MAX_MEDIA_ASSET_BYTES
                    && u64::from(*max_bytes) <= MAX_MEDIA_ASSET_BYTES
                    && offset
                        .checked_add(u64::from(*max_bytes))
                        .is_some_and(|end| end <= MAX_MEDIA_ASSET_BYTES)
                    && *priority <= MAX_MEDIA_PRIORITY
            }
            Msg::MediaChunk {
                req_id,
                offset,
                total,
                data_b64,
                raw_data,
                done,
                ..
            } => {
                *req_id > 0
                    && *total > 0
                    && *total <= MAX_MEDIA_ASSET_BYTES
                    && *offset <= *total
                    && raw_data.len() <= MAX_MEDIA_CHUNK_BYTES
                    && data_b64.len() <= MAX_MEDIA_CHUNK_B64_BYTES
                    && (raw_data.is_empty() || data_b64.is_empty())
                    && match decode_media_chunk_payload(raw_data, data_b64) {
                        Some(payload) => {
                            (!payload.is_empty() || (*done && *offset == *total))
                                && offset
                                    .checked_add(payload.len() as u64)
                                    .is_some_and(|end| end <= *total)
                        }
                        None => false,
                    }
            }
            Msg::MediaError { req_id, .. } => *req_id > 0,
            Msg::MediaCancel { .. } => true,
            Msg::HostClosing { session, .. } => session.len() <= MAX_SHORT_TEXT,
            Msg::Challenge { .. }
            | Msg::ChallengeSalt { .. }
            | Msg::Denied { .. }
            | Msg::SaveReq { .. }
            | Msg::RoomAutosaveReq { .. }
            | Msg::RoomAutosave { .. }
            | Msg::Bye { .. } => true,
        }
    }
}

// ---------------------------------------------------------------------------
// 协议 v3 紧凑二进制内层编码（V3_FLAG_COMPACT_BIN）
//
// 首字节 tag：
//   0x00 = UTF-8 JSON 回退（用于低频控制/握手/结构消息）
//   0x01 = Msg::Op
//   0x02 = Msg::Ops
//   0x03 = Msg::Snapshot
//   0x04 = Msg::SnapshotChunk
//   0x05 = Msg::StylePaletteOp
//   0x06 = Msg::StylePaletteSnapshot
//   0x07 = Msg::CursorMsg
//   0x08 = Msg::Watermark
//   0x09 = Msg::UpdateSlice（原生二进制，免 Base64 与宿主 JSON 重解析）
//   0x0A = Msg::CellShiftOverlayPart（Gen 8 原生二进制，免 hex 膨胀与外层 JSON）
//   0x0B = Msg::StylePaletteDef（Gen 8 紧凑二进制 CellStyle 定义）
//   0x0C = Msg::StylePaletteRefs（Gen 8 共享调色板引用分片）
//   0x0D = Msg::MergeSnapshot（Gen 8 批量合并区域快照）
//   0x0E = Msg::MergeOp（Gen 8 实时合并操作）
//   0x0F = Msg::MediaGet（Gen 9 二进制媒体按需拉取请求）
//   0x10 = Msg::MediaChunk（Gen 9 原生二进制媒体分片，免 Base64）
//   0x11 = Msg::MediaError（Gen 9 宿主媒体错误回执）
//   0x12 = Msg::MediaCancel（Gen 9 访客取消在途媒体请求）
// ---------------------------------------------------------------------------

pub const COMPACT_TAG_JSON: u8 = 0x00;
pub const COMPACT_TAG_OP: u8 = 0x01;
pub const COMPACT_TAG_OPS: u8 = 0x02;
pub const COMPACT_TAG_SNAPSHOT: u8 = 0x03;
pub const COMPACT_TAG_SNAPSHOT_CHUNK: u8 = 0x04;
pub const COMPACT_TAG_STYLE_PALETTE_OP: u8 = 0x05;
pub const COMPACT_TAG_STYLE_PALETTE_SNAP: u8 = 0x06;
pub const COMPACT_TAG_CURSOR: u8 = 0x07;
pub const COMPACT_TAG_WATERMARK: u8 = 0x08;
pub const COMPACT_TAG_UPDATE_SLICE: u8 = 0x09;
pub const COMPACT_TAG_OVERLAY_PART: u8 = 0x0A;
pub const COMPACT_TAG_STYLE_PALETTE_DEF: u8 = 0x0B;
pub const COMPACT_TAG_STYLE_PALETTE_REFS: u8 = 0x0C;
pub const COMPACT_TAG_MERGE_SNAPSHOT: u8 = 0x0D;
pub const COMPACT_TAG_MERGE_OP: u8 = 0x0E;
pub const COMPACT_TAG_MEDIA_GET: u8 = 0x0F;
pub const COMPACT_TAG_MEDIA_CHUNK: u8 = 0x10;
pub const COMPACT_TAG_MEDIA_ERROR: u8 = 0x11;
pub const COMPACT_TAG_MEDIA_CANCEL: u8 = 0x12;

pub const MAX_COMPACT_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_COMPACT_PALETTE_JSON_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_COMPACT_OVERLAY_PART_BYTES: usize = 512 * 1024;
pub const MAX_COMPACT_STYLE_STR_BYTES: usize = 4096;
/// Minimum encoded byte length of a `CellStyle` in `COMPACT_TAG_STYLE_PALETTE_DEF`:
/// `2B flags + 4B u8s + 2B rotation + 4B size + 3B color + 2B font_len + 2B fmt_len`.
const MIN_COMPACT_CELL_STYLE_BYTES: usize = 19;

#[inline]
fn write_compact_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

#[inline]
fn write_compact_u16_str(out: &mut Vec<u8>, s: &str, max_len: usize) -> bool {
    let b = s.as_bytes();
    if b.len() > max_len || b.len() > u16::MAX as usize {
        return false;
    }
    out.extend_from_slice(&(b.len() as u16).to_le_bytes());
    out.extend_from_slice(b);
    true
}

#[inline]
fn write_compact_op_ext(out: &mut Vec<u8>, op: &Op, allow_utf16_tag: bool) {
    let sh = u32::try_from(op.sheet).unwrap_or(u32::MAX);
    out.extend_from_slice(&sh.to_le_bytes());
    out.extend_from_slice(&op.row.to_le_bytes());
    out.extend_from_slice(&op.col.to_le_bytes());
    out.extend_from_slice(&op.ts.to_le_bytes());
    out.extend_from_slice(&op.site.to_le_bytes());
    let has_f = if op.formula.is_some() { 0x80u8 } else { 0u8 };
    match &op.value {
        ValueWire::Empty => {
            out.push(has_f);
        }
        ValueWire::Number(n) => {
            out.push(has_f | 1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        ValueWire::Bool(false) => {
            out.push(has_f | 2);
        }
        ValueWire::Bool(true) => {
            out.push(has_f | 3);
        }
        ValueWire::Text(s) => {
            if let Some(units) = s.unpaired_units() {
                debug_assert!(
                    allow_utf16_tag,
                    "write_compact_op_ext called with unpaired UTF-16 while allow_utf16_tag=false"
                );
                out.push(has_f | 6);
                out.extend_from_slice(&(units.len() as u32).to_le_bytes());
                for &u in units {
                    out.extend_from_slice(&u.to_le_bytes());
                }
            } else {
                out.push(has_f | 4);
                write_compact_str(out, s);
            }
        }
        ValueWire::Error(s) => {
            out.push(has_f | 5);
            write_compact_str(out, s);
        }
    }
    if let Some(f) = &op.formula {
        write_compact_str(out, f);
    }
}

#[inline]
fn read_u8<'a>(cur: &mut &'a [u8]) -> Option<u8> {
    let (&b, rest) = cur.split_first()?;
    *cur = rest;
    Some(b)
}

#[inline]
fn read_u16<'a>(cur: &mut &'a [u8]) -> Option<u16> {
    if cur.len() < 2 {
        return None;
    }
    let (head, rest) = cur.split_at(2);
    *cur = rest;
    Some(u16::from_le_bytes([head[0], head[1]]))
}

#[inline]
fn read_u32<'a>(cur: &mut &'a [u8]) -> Option<u32> {
    if cur.len() < 4 {
        return None;
    }
    let (head, rest) = cur.split_at(4);
    *cur = rest;
    Some(u32::from_le_bytes([head[0], head[1], head[2], head[3]]))
}

#[inline]
fn read_u64<'a>(cur: &mut &'a [u8]) -> Option<u64> {
    if cur.len() < 8 {
        return None;
    }
    let (head, rest) = cur.split_at(8);
    *cur = rest;
    Some(u64::from_le_bytes(head.try_into().ok()?))
}

#[inline]
fn read_rgb<'a>(cur: &mut &'a [u8]) -> Option<[u8; 3]> {
    if cur.len() < 3 {
        return None;
    }
    let (head, rest) = cur.split_at(3);
    *cur = rest;
    Some([head[0], head[1], head[2]])
}

#[inline]
fn read_fixed_32<'a>(cur: &mut &'a [u8]) -> Option<[u8; 32]> {
    if cur.len() < 32 {
        return None;
    }
    let (head, rest) = cur.split_at(32);
    *cur = rest;
    head.try_into().ok()
}

#[inline]
fn read_bytes<'a>(cur: &mut &'a [u8], max_len: usize) -> Option<&'a [u8]> {
    let len = read_u32(cur)? as usize;
    if len > max_len || cur.len() < len {
        return None;
    }
    let (head, rest) = cur.split_at(len);
    *cur = rest;
    Some(head)
}

#[inline]
fn read_str<'a>(cur: &mut &'a [u8], max_len: usize) -> Option<&'a str> {
    std::str::from_utf8(read_bytes(cur, max_len)?).ok()
}

#[inline]
fn read_u16_str<'a>(cur: &mut &'a [u8], max_len: usize) -> Option<&'a str> {
    let len = read_u16(cur)? as usize;
    if len > max_len || cur.len() < len {
        return None;
    }
    let (head, rest) = cur.split_at(len);
    *cur = rest;
    std::str::from_utf8(head).ok()
}

/// Lossless compact binary encoder covering every field of `CellStyle`.
/// Uses exhaustive destructuring so adding any future field triggers a compile error here.
fn write_compact_cell_style(out: &mut Vec<u8>, st: &crate::style::CellStyle) -> bool {
    let crate::style::CellStyle {
        bold,
        italic,
        underline,
        double_underline,
        accounting_underline,
        vertical_text,
        strikethrough,
        vert_align,
        rotation,
        font,
        size,
        color,
        fill,
        fill_pattern,
        halign,
        valign,
        wrap,
        shrink_to_fit,
        indent,
        format,
        border,
        diagonal,
        locked,
        hidden,
    } = st;

    if !size.is_finite()
        || font.len() > MAX_COMPACT_STYLE_STR_BYTES
        || format.len() > MAX_COMPACT_STYLE_STR_BYTES
    {
        return false;
    }
    if let Some(d) = diagonal {
        if d.style.len() > MAX_COMPACT_STYLE_STR_BYTES
            || d.color_theme.is_some_and(|(_, tint)| !tint.is_finite())
        {
            return false;
        }
    }

    let default_border = crate::style::Border::default();
    let mut border_mask = 0u8;
    for (i, b) in border.iter().enumerate() {
        if *b != default_border {
            border_mask |= 1u8 << i;
        }
    }

    let mut flags = 0u16;
    if *bold { flags |= 1 << 0; }
    if *italic { flags |= 1 << 1; }
    if *underline { flags |= 1 << 2; }
    if *double_underline { flags |= 1 << 3; }
    if *accounting_underline { flags |= 1 << 4; }
    if *vertical_text { flags |= 1 << 5; }
    if *strikethrough { flags |= 1 << 6; }
    if *wrap { flags |= 1 << 7; }
    if *shrink_to_fit { flags |= 1 << 8; }
    if *locked { flags |= 1 << 9; }
    if *hidden { flags |= 1 << 10; }
    if fill.is_some() { flags |= 1 << 11; }
    if fill_pattern.is_some() { flags |= 1 << 12; }
    if diagonal.is_some() { flags |= 1 << 13; }
    if border_mask != 0 { flags |= 1 << 14; }

    let start = out.len();
    out.extend_from_slice(&flags.to_le_bytes());
    out.push(*vert_align);
    out.push(*halign);
    out.push(*valign);
    out.push(*indent);
    out.extend_from_slice(&rotation.to_le_bytes());
    out.extend_from_slice(&size.to_bits().to_le_bytes());
    out.extend_from_slice(color);
    if !write_compact_u16_str(out, font, MAX_COMPACT_STYLE_STR_BYTES)
        || !write_compact_u16_str(out, format, MAX_COMPACT_STYLE_STR_BYTES)
    {
        out.truncate(start);
        return false;
    }
    if let Some(rgb) = fill {
        out.extend_from_slice(rgb);
    }
    if let Some(fp) = fill_pattern {
        out.push(fp.kind);
        out.extend_from_slice(&fp.fg);
    }
    if border_mask != 0 {
        out.push(border_mask);
        for (i, b) in border.iter().enumerate() {
            if (border_mask & (1u8 << i)) != 0 {
                out.push(b.style);
                out.extend_from_slice(&b.color);
            }
        }
    }
    if let Some(d) = diagonal {
        let diag_flags = u8::from(d.up)
            | (u8::from(d.down) << 1)
            | (u8::from(d.color_theme.is_some()) << 2);
        out.push(diag_flags);
        out.extend_from_slice(&d.color);
        if !write_compact_u16_str(out, &d.style, MAX_COMPACT_STYLE_STR_BYTES) {
            out.truncate(start);
            return false;
        }
        if let Some((theme, tint)) = d.color_theme {
            out.push(theme);
            out.extend_from_slice(&tint.to_bits().to_le_bytes());
        }
    }
    true
}

fn read_compact_cell_style(cur: &mut &[u8]) -> Option<crate::style::CellStyle> {
    let flags = read_u16(cur)?;
    if (flags & (1 << 15)) != 0 {
        return None;
    }
    let vert_align = read_u8(cur)?;
    let halign = read_u8(cur)?;
    let valign = read_u8(cur)?;
    let indent = read_u8(cur)?;
    let rotation = read_u16(cur)? as i16;
    let size = f32::from_bits(read_u32(cur)?);
    if !size.is_finite() {
        return None;
    }
    let color = read_rgb(cur)?;
    let font = read_u16_str(cur, MAX_COMPACT_STYLE_STR_BYTES)?.to_string();
    let format = read_u16_str(cur, MAX_COMPACT_STYLE_STR_BYTES)?.to_string();
    let fill = if (flags & (1 << 11)) != 0 {
        Some(read_rgb(cur)?)
    } else {
        None
    };
    let fill_pattern = if (flags & (1 << 12)) != 0 {
        let kind = read_u8(cur)?;
        let fg = read_rgb(cur)?;
        Some(crate::style_ext::SimpleFillPattern { kind, fg })
    } else {
        None
    };
    let mut border = [crate::style::Border::default(); 4];
    if (flags & (1 << 14)) != 0 {
        let border_mask = read_u8(cur)?;
        if border_mask == 0 || (border_mask & 0xF0) != 0 {
            return None;
        }
        for (i, slot) in border.iter_mut().enumerate() {
            if (border_mask & (1u8 << i)) != 0 {
                let style = read_u8(cur)?;
                let bcolor = read_rgb(cur)?;
                *slot = crate::style::Border { style, color: bcolor };
            }
        }
    }
    let diagonal = if (flags & (1 << 13)) != 0 {
        let diag_flags = read_u8(cur)?;
        if (diag_flags & !0x07) != 0 {
            return None;
        }
        let dcolor = read_rgb(cur)?;
        let dstyle = read_u16_str(cur, MAX_COMPACT_STYLE_STR_BYTES)?.to_string();
        let color_theme = if (diag_flags & 0x04) != 0 {
            let theme = read_u8(cur)?;
            let tint = f32::from_bits(read_u32(cur)?);
            if !tint.is_finite() {
                return None;
            }
            Some((theme, tint))
        } else {
            None
        };
        Some(crate::style_ext::DiagBorder {
            style: dstyle,
            color: dcolor,
            color_theme,
            up: (diag_flags & 0x01) != 0,
            down: (diag_flags & 0x02) != 0,
        })
    } else {
        None
    };
    Some(crate::style::CellStyle {
        bold: (flags & (1 << 0)) != 0,
        italic: (flags & (1 << 1)) != 0,
        underline: (flags & (1 << 2)) != 0,
        double_underline: (flags & (1 << 3)) != 0,
        accounting_underline: (flags & (1 << 4)) != 0,
        vertical_text: (flags & (1 << 5)) != 0,
        strikethrough: (flags & (1 << 6)) != 0,
        vert_align,
        rotation,
        font,
        size,
        color,
        fill,
        fill_pattern,
        halign,
        valign,
        wrap: (flags & (1 << 7)) != 0,
        shrink_to_fit: (flags & (1 << 8)) != 0,
        indent,
        format,
        border,
        diagonal,
        locked: (flags & (1 << 9)) != 0,
        hidden: (flags & (1 << 10)) != 0,
    })
}

#[inline]
fn read_compact_op(cur: &mut &[u8]) -> Option<Op> {
    let sheet = read_u32(cur)? as usize;
    let row = read_u32(cur)?;
    let col = read_u32(cur)?;
    let ts = read_u64(cur)?;
    let site = read_u32(cur)?;
    let tag = read_u8(cur)?;
    let has_f = (tag & 0x80) != 0;
    let value = match tag & 0x7F {
        0 => ValueWire::Empty,
        1 => {
            let bits = read_u64(cur)?;
            let n = f64::from_bits(bits);
            if !n.is_finite() {
                return None;
            }
            ValueWire::Number(n)
        }
        2 => ValueWire::Bool(false),
        3 => ValueWire::Bool(true),
        4 => ValueWire::Text(read_str(cur, MAX_COMPACT_TEXT_BYTES)?.into()),
        5 => ValueWire::Error(Arc::from(read_str(cur, MAX_SHORT_TEXT)?)),
        6 => {
            let unit_len = read_u32(cur)? as usize;
            if unit_len > MAX_COMPACT_TEXT_BYTES / 2 {
                return None;
            }
            let byte_len = unit_len.checked_mul(2)?;
            if cur.len() < byte_len {
                return None;
            }
            let (raw, rest) = cur.split_at(byte_len);
            *cur = rest;
            let mut units = Vec::with_capacity(unit_len);
            for pair in raw.chunks_exact(2) {
                units.push(u16::from_le_bytes([pair[0], pair[1]]));
            }
            ValueWire::Text(crate::model::CellText::from_utf16(units))
        }
        _ => return None,
    };
    let formula = if has_f {
        Some(Arc::from(read_str(cur, MAX_COMPACT_TEXT_BYTES)?))
    } else {
        None
    };
    Some(Op {
        sheet,
        row,
        col,
        value,
        formula,
        ts,
        site,
    })
}

fn write_compact_json(out: &mut Vec<u8>, msg: &Msg) {
    out.clear();
    out.push(COMPACT_TAG_JSON);
    serde_json::to_writer(out, msg).expect("serializing a worksheet message into memory");
}

fn encode_snapshot_chunk_ref_compact_slice(ops: &[&Op], last: bool, allow_utf16_tag: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + ops.len() * 34);
    out.push(COMPACT_TAG_SNAPSHOT_CHUNK);
    out.push(u8::from(last));
    out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        write_compact_op_ext(&mut out, op, allow_utf16_tag);
    }
    out
}

fn encode_snapshot_ref_compact_slice(ops: &[&Op], allow_utf16_tag: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + ops.len() * 34);
    out.push(COMPACT_TAG_SNAPSHOT);
    out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        write_compact_op_ext(&mut out, op, allow_utf16_tag);
    }
    out
}

fn encode_arc_ops_compact_slice(ops: &[Arc<Op>], allow_utf16_tag: bool) -> Vec<u8> {
    if ops.len() == 1 {
        let mut out = Vec::with_capacity(40);
        out.push(COMPACT_TAG_OP);
        write_compact_op_ext(&mut out, &ops[0], allow_utf16_tag);
        return out;
    }
    let mut out = Vec::with_capacity(5 + ops.len() * 34);
    out.push(COMPACT_TAG_OPS);
    out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        write_compact_op_ext(&mut out, op, allow_utf16_tag);
    }
    out
}

/// 零深拷贝直接从 `&[&Op]` 生成 `SnapshotChunk` 紧凑二进制帧列表：
/// - `allow_utf16_tag == true`（Gen 8）：正常单元格单帧二进制直出（孤立 UTF-16 代理对走 `value_tag = 6`），
///   仅把超出 `compact_v3` 载荷上限（`MAX_COMPACT_TEXT_BYTES` / `MAX_SHORT_TEXT`）的单元格拆成有界 `COMPACT_TAG_JSON` 帧；
/// - `allow_utf16_tag == false`（Gen 7）：额外把含孤立 UTF-16 代理对的连续片段拆成极小 `COMPACT_TAG_JSON` 帧，
///   其余正常片段仍保持零深拷贝二进制紧凑编码，`last` 仅置于最后一帧。
pub fn encode_snapshot_chunk_ref_compact_frames(
    ops: &[&Op],
    last: bool,
    allow_utf16_tag: bool,
) -> Vec<Vec<u8>> {
    if ops.is_empty()
        || !ops
            .iter()
            .any(|op| op.needs_compact_json_fallback(allow_utf16_tag))
    {
        return vec![encode_snapshot_chunk_ref_compact_slice(ops, last, allow_utf16_tag)];
    }
    let json_cap = max_json_frame_bytes_for_tag("SnapshotChunk");
    let mut frames = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        let needs_json = ops[i].needs_compact_json_fallback(allow_utf16_tag);
        let mut j = i + 1;
        while j < ops.len() && ops[j].needs_compact_json_fallback(allow_utf16_tag) == needs_json {
            j += 1;
        }
        let is_last_run = j == ops.len();
        if needs_json {
            let mut batch: Vec<Op> = Vec::new();
            let mut est_bytes = 64usize;
            for (k, op) in ops[i..j].iter().enumerate() {
                let op_est = op.value.text_payload_len()
                    .saturating_add(op.formula.as_deref().map_or(0, str::len))
                    .saturating_mul(6)
                    .saturating_add(160);
                if !batch.is_empty() && est_bytes.saturating_add(op_est) > json_cap {
                    let mut buf = Vec::new();
                    write_compact_json(
                        &mut buf,
                        &Msg::SnapshotChunk {
                            ops: std::mem::take(&mut batch),
                            last: false,
                        },
                    );
                    frames.push(buf);
                    est_bytes = 64;
                }
                batch.push((*op).clone());
                est_bytes = est_bytes.saturating_add(op_est);
                if k + 1 == j - i {
                    let mut buf = Vec::new();
                    write_compact_json(
                        &mut buf,
                        &Msg::SnapshotChunk {
                            ops: std::mem::take(&mut batch),
                            last: last && is_last_run,
                        },
                    );
                    frames.push(buf);
                }
            }
        } else {
            frames.push(encode_snapshot_chunk_ref_compact_slice(
                &ops[i..j],
                last && is_last_run,
                allow_utf16_tag,
            ));
        }
        i = j;
    }
    frames
}

/// 零深拷贝直接从 `&[&Op]` 生成 `Snapshot` 紧凑二进制帧列表（`allow_utf16_tag` 规则同上；
/// 拆分时前置片段为 `SnapshotChunk { last: false }`，最后一段为 `Snapshot`）。
pub fn encode_snapshot_ref_compact_frames(ops: &[&Op], allow_utf16_tag: bool) -> Vec<Vec<u8>> {
    if ops.is_empty()
        || !ops
            .iter()
            .any(|op| op.needs_compact_json_fallback(allow_utf16_tag))
    {
        return vec![encode_snapshot_ref_compact_slice(ops, allow_utf16_tag)];
    }
    let json_cap = max_json_frame_bytes_for_tag("Snapshot");
    let mut frames = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        let needs_json = ops[i].needs_compact_json_fallback(allow_utf16_tag);
        let mut j = i + 1;
        while j < ops.len() && ops[j].needs_compact_json_fallback(allow_utf16_tag) == needs_json {
            j += 1;
        }
        let is_final = j == ops.len();
        if needs_json {
            let mut batch: Vec<Op> = Vec::new();
            let mut est_bytes = 64usize;
            for (k, op) in ops[i..j].iter().enumerate() {
                let op_est = op.value.text_payload_len()
                    .saturating_add(op.formula.as_deref().map_or(0, str::len))
                    .saturating_mul(6)
                    .saturating_add(160);
                if !batch.is_empty() && est_bytes.saturating_add(op_est) > json_cap {
                    let mut buf = Vec::new();
                    write_compact_json(
                        &mut buf,
                        &Msg::SnapshotChunk {
                            ops: std::mem::take(&mut batch),
                            last: false,
                        },
                    );
                    frames.push(buf);
                    est_bytes = 64;
                }
                batch.push((*op).clone());
                est_bytes = est_bytes.saturating_add(op_est);
                if k + 1 == j - i {
                    let mut buf = Vec::new();
                    let cloned = std::mem::take(&mut batch);
                    if is_final {
                        write_compact_json(&mut buf, &Msg::Snapshot { ops: cloned });
                    } else {
                        write_compact_json(&mut buf, &Msg::SnapshotChunk { ops: cloned, last: false });
                    }
                    frames.push(buf);
                }
            }
        } else if is_final {
            frames.push(encode_snapshot_ref_compact_slice(&ops[i..j], allow_utf16_tag));
        } else {
            frames.push(encode_snapshot_chunk_ref_compact_slice(
                &ops[i..j],
                false,
                allow_utf16_tag,
            ));
        }
        i = j;
    }
    frames
}

/// 零深拷贝直接从 `&[Arc<Op>]` 生成 `Ops` / `Op` 紧凑二进制帧列表（空切片返回空列表；
/// Gen 8 单帧直出 `value_tag = 6`，仅将超 `compact_v3` 文本上限或 Gen 7 孤立 UTF-16 片段隔离走有界 JSON）。
pub fn encode_arc_ops_compact_frames(ops: &[Arc<Op>], allow_utf16_tag: bool) -> Vec<Vec<u8>> {
    if ops.is_empty() {
        return Vec::new();
    }
    if !ops
        .iter()
        .any(|op| op.needs_compact_json_fallback(allow_utf16_tag))
    {
        return vec![encode_arc_ops_compact_slice(ops, allow_utf16_tag)];
    }
    let json_cap = max_json_frame_bytes_for_tag("Ops");
    let mut frames = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        let needs_json = ops[i].needs_compact_json_fallback(allow_utf16_tag);
        let mut j = i + 1;
        while j < ops.len() && ops[j].needs_compact_json_fallback(allow_utf16_tag) == needs_json {
            j += 1;
        }
        if needs_json {
            let mut batch: Vec<Op> = Vec::new();
            let mut est_bytes = 64usize;
            for (k, op) in ops[i..j].iter().enumerate() {
                let op_est = op.value.text_payload_len()
                    .saturating_add(op.formula.as_deref().map_or(0, str::len))
                    .saturating_mul(6)
                    .saturating_add(160);
                if !batch.is_empty() && est_bytes.saturating_add(op_est) > json_cap {
                    let mut buf = Vec::new();
                    let chunk = std::mem::take(&mut batch);
                    if chunk.len() == 1 {
                        write_compact_json(&mut buf, &Msg::Op(chunk.into_iter().next().unwrap()));
                    } else {
                        write_compact_json(&mut buf, &Msg::Ops { ops: chunk });
                    }
                    frames.push(buf);
                    est_bytes = 64;
                }
                batch.push((**op).clone());
                est_bytes = est_bytes.saturating_add(op_est);
                if k + 1 == j - i {
                    let mut buf = Vec::new();
                    let chunk = std::mem::take(&mut batch);
                    if chunk.len() == 1 {
                        write_compact_json(&mut buf, &Msg::Op(chunk.into_iter().next().unwrap()));
                    } else {
                        write_compact_json(&mut buf, &Msg::Ops { ops: chunk });
                    }
                    frames.push(buf);
                }
            }
        } else {
            frames.push(encode_arc_ops_compact_slice(&ops[i..j], allow_utf16_tag));
        }
        i = j;
    }
    frames
}

/// 零深拷贝直接从 `&[&Op]` 生成 `SnapshotChunk` 紧凑二进制帧负载（保留 Gen 7 兼容签名）
pub fn encode_snapshot_chunk_ref_compact(ops: &[&Op], last: bool) -> Vec<u8> {
    if ops.iter().any(|op| op.needs_compact_json_fallback(false)) {
        return encode_msg_compact(&Msg::SnapshotChunk { ops: ops.iter().map(|op| (*op).clone()).collect(), last });
    }
    encode_snapshot_chunk_ref_compact_slice(ops, last, false)
}

/// 零深拷贝直接从 `&[&Op]` 生成 `Snapshot` 紧凑二进制帧负载（保留 Gen 7 兼容签名）
pub fn encode_snapshot_ref_compact(ops: &[&Op]) -> Vec<u8> {
    if ops.iter().any(|op| op.needs_compact_json_fallback(false)) {
        return encode_msg_compact(&Msg::Snapshot { ops: ops.iter().map(|op| (*op).clone()).collect() });
    }
    encode_snapshot_ref_compact_slice(ops, false)
}

/// 零深拷贝直接从 `&[Arc<Op>]` 生成 `Ops`（或单条 `Op`）紧凑二进制帧负载（保留 Gen 7 兼容签名）
pub fn encode_arc_ops_compact(ops: &[Arc<Op>]) -> Vec<u8> {
    if ops.iter().any(|op| op.needs_compact_json_fallback(false)) {
        return if ops.len() == 1 { encode_msg_compact(&Msg::Op((*ops[0]).clone())) } else {
            encode_msg_compact(&Msg::Ops { ops: ops.iter().map(|op| (**op).clone()).collect() })
        };
    }
    encode_arc_ops_compact_slice(ops, false)
}

/// 直接编码原生二进制 `CellShiftOverlayPart`（`COMPACT_TAG_OVERLAY_PART = 0x0A`，零 hex 膨胀与零克隆）
pub fn encode_overlay_part_compact(seq: u64, index: u32, last: bool, raw_data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8 + 4 + 1 + 4 + raw_data.len());
    out.push(COMPACT_TAG_OVERLAY_PART);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&index.to_le_bytes());
    out.push(u8::from(last));
    out.extend_from_slice(&(raw_data.len() as u32).to_le_bytes());
    out.extend_from_slice(raw_data);
    out
}

fn write_compact_style_palette_def_into(
    styles: &[crate::style::CellStyle],
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    out.reserve(5 + styles.len().saturating_mul(32));
    out.push(COMPACT_TAG_STYLE_PALETTE_DEF);
    out.extend_from_slice(&(styles.len() as u32).to_le_bytes());
    for st in styles {
        if !write_compact_cell_style(out, st) {
            out.clear();
            return false;
        }
    }
    true
}

/// 直接编码 Gen 8 共享样式调色板定义（`COMPACT_TAG_STYLE_PALETTE_DEF = 0x0B`）。
/// 若个别样式含超长字符串则自动回退 `COMPACT_TAG_JSON`。
/// 批量发送多条样式时请使用 [`encode_style_palette_def_compact_frames`]，避免单帧回退超过 16 MiB 上限导致后续下标错位。
pub fn encode_style_palette_def_compact(styles: &[crate::style::CellStyle]) -> Vec<u8> {
    let mut out = Vec::new();
    if write_compact_style_palette_def_into(styles, &mut out) {
        return out;
    }
    write_compact_json(&mut out, &Msg::StylePaletteDef { styles: styles.to_vec() });
    out
}

/// 将 Gen 8 共享样式调色板定义按序拆分为一个或多个保证可解码的帧：
/// - 普通样式保持紧凑二进制 `0x0B`（单帧上限 16 MiB）；
/// - 含 > 4096B 字符串或非有限浮点数的样式仅隔离至 `COMPACT_TAG_JSON` 帧，
///   严格满足 `json_bytes.len() <= max_json_frame_bytes_for_tag("StylePaletteDef")`（16 MiB），
///   绝不拖累整批回退或丢帧导致后续 `StylePaletteRefs` 下标错位。
pub fn encode_style_palette_def_compact_frames(
    styles: &[crate::style::CellStyle],
) -> Vec<Vec<u8>> {
    if styles.is_empty() {
        return Vec::new();
    }
    let json_cap = max_json_frame_bytes_for_tag("StylePaletteDef");
    // Fast path: all styles fit in one compact binary frame within `json_cap`.
    let mut fast = Vec::new();
    if write_compact_style_palette_def_into(styles, &mut fast) && fast.len() <= json_cap {
        return vec![fast];
    }

    const JSON_PREFIX: &[u8] = b"{\"t\":\"StylePaletteDef\",\"styles\":[";
    const JSON_SUFFIX: &[u8] = b"]}";

    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut bin_buf: Vec<u8> = Vec::new();
    let mut bin_count: u32 = 0;
    let mut json_buf: Vec<u8> = Vec::new();
    let mut json_count: usize = 0;

    let flush_bin = |frames: &mut Vec<Vec<u8>>, bin_buf: &mut Vec<u8>, bin_count: &mut u32| {
        if *bin_count > 0 {
            bin_buf[1..5].copy_from_slice(&bin_count.to_le_bytes());
            frames.push(std::mem::take(bin_buf));
            *bin_count = 0;
        }
    };
    let flush_json = |frames: &mut Vec<Vec<u8>>, json_buf: &mut Vec<u8>, json_count: &mut usize| {
        if *json_count > 0 {
            json_buf.extend_from_slice(JSON_SUFFIX);
            frames.push(std::mem::take(json_buf));
            *json_count = 0;
        }
    };

    for st in styles {
        if bin_count == 0 {
            bin_buf.clear();
            bin_buf.push(COMPACT_TAG_STYLE_PALETTE_DEF);
            bin_buf.extend_from_slice(&0u32.to_le_bytes());
        }
        let prev_len = bin_buf.len();
        if write_compact_cell_style(&mut bin_buf, st) {
            if json_count > 0 {
                // Flush pending JSON run before emitting this binary style so palette indices stay strictly ordered.
                let encoded_style = bin_buf.split_off(prev_len);
                flush_json(&mut frames, &mut json_buf, &mut json_count);
                bin_buf.clear();
                bin_buf.push(COMPACT_TAG_STYLE_PALETTE_DEF);
                bin_buf.extend_from_slice(&0u32.to_le_bytes());
                bin_buf.extend_from_slice(&encoded_style);
                bin_count = 1;
            } else if bin_buf.len() > json_cap && bin_count > 0 {
                let encoded_style = bin_buf.split_off(prev_len);
                flush_bin(&mut frames, &mut bin_buf, &mut bin_count);
                bin_buf.push(COMPACT_TAG_STYLE_PALETTE_DEF);
                bin_buf.extend_from_slice(&0u32.to_le_bytes());
                bin_buf.extend_from_slice(&encoded_style);
                bin_count = 1;
            } else {
                bin_count += 1;
            }
        } else {
            bin_buf.truncate(prev_len);
            flush_bin(&mut frames, &mut bin_buf, &mut bin_count);
            let st_json = serde_json::to_vec(st).expect("serializing CellStyle into memory");
            let sep = usize::from(json_count > 0);
            if json_count > 0
                && (json_buf.len() - 1)
                    .saturating_add(sep)
                    .saturating_add(st_json.len())
                    .saturating_add(JSON_SUFFIX.len())
                    > json_cap
            {
                flush_json(&mut frames, &mut json_buf, &mut json_count);
            }
            if json_count == 0 {
                json_buf.reserve(1 + JSON_PREFIX.len() + st_json.len() + JSON_SUFFIX.len());
                json_buf.push(COMPACT_TAG_JSON);
                json_buf.extend_from_slice(JSON_PREFIX);
            } else {
                json_buf.push(b',');
            }
            json_buf.extend_from_slice(&st_json);
            json_count += 1;
        }
    }
    flush_bin(&mut frames, &mut bin_buf, &mut bin_count);
    flush_json(&mut frames, &mut json_buf, &mut json_count);
    frames
}

/// 直接编码 Gen 8 共享样式调色板引用分片（`COMPACT_TAG_STYLE_PALETTE_REFS = 0x0C`，14B/条，零重复样式字节）。
pub fn encode_style_palette_refs_compact(items: &[(usize, u32, u32, u16)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + items.len().saturating_mul(14));
    out.push(COMPACT_TAG_STYLE_PALETTE_REFS);
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for &(sh, r, c, idx) in items {
        out.extend_from_slice(&(u32::try_from(sh).unwrap_or(u32::MAX)).to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
        out.extend_from_slice(&c.to_le_bytes());
        out.extend_from_slice(&idx.to_le_bytes());
    }
    out
}

/// 直接编码 Gen 8 批量合并区域快照（`COMPACT_TAG_MERGE_SNAPSHOT = 0x0D`，21B/条）。
pub fn encode_merge_snapshot_compact(items: &[(usize, u32, u32, u32, u32, bool)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + items.len().saturating_mul(21));
    out.push(COMPACT_TAG_MERGE_SNAPSHOT);
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for &(sh, r1, c1, r2, c2, on) in items {
        out.extend_from_slice(&(u32::try_from(sh).unwrap_or(u32::MAX)).to_le_bytes());
        out.extend_from_slice(&r1.to_le_bytes());
        out.extend_from_slice(&c1.to_le_bytes());
        out.extend_from_slice(&r2.to_le_bytes());
        out.extend_from_slice(&c2.to_le_bytes());
        out.push(u8::from(on));
    }
    out
}

/// 直接编码 Gen 8 实时合并操作（`COMPACT_TAG_MERGE_OP = 0x0E`，固定 34 字节）。
pub fn encode_merge_op_compact(
    site: u32,
    sheet: usize,
    ts: u64,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    on: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(34);
    out.push(COMPACT_TAG_MERGE_OP);
    out.extend_from_slice(&site.to_le_bytes());
    out.extend_from_slice(&(u32::try_from(sheet).unwrap_or(u32::MAX)).to_le_bytes());
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(&r1.to_le_bytes());
    out.extend_from_slice(&c1.to_le_bytes());
    out.extend_from_slice(&r2.to_le_bytes());
    out.extend_from_slice(&c2.to_le_bytes());
    out.push(u8::from(on));
    out
}

/// 直接编码原生二进制 `UpdateSlice`（免 Base64 膨胀与 JSON 转义）
pub fn encode_update_slice_compact(
    from_site: u32,
    to_site: u32,
    version: &str,
    offset: u64,
    total: u64,
    raw: &[u8],
    done: bool,
) -> Vec<u8> {
    encode_update_slice_for_request(from_site, to_site, version, offset, total, raw, done, 0)
}

// The original version is at most 32 bytes. Bit 7 of its length marks
// the additional request id, and is clear for every legacy frame.
#[allow(clippy::too_many_arguments)]
pub fn encode_update_slice_for_request(
    from_site: u32, to_site: u32, version: &str, offset: u64, total: u64,
    raw: &[u8], done: bool, req_id: u64,
) -> Vec<u8> {
    let vb = version.as_bytes();
    let vlen = vb.len().min(127);
    let tagged = req_id != 0;
    let mut out = Vec::with_capacity(31 + vlen + raw.len() + usize::from(tagged) * 8);
    out.push(COMPACT_TAG_UPDATE_SLICE);
    out.extend_from_slice(&from_site.to_le_bytes());
    out.extend_from_slice(&to_site.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    out.push(u8::from(done));
    out.push(vlen as u8 | if tagged { 0x80 } else { 0 });
    out.extend_from_slice(&vb[..vlen]);
    if tagged {
        out.extend_from_slice(&req_id.to_le_bytes());
    }
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(raw);
    out
}

/// Parsed once by both the host relay and the owning receiver.
pub struct UpdateSliceRef<'a> {
    pub from_site: u32,
    pub to_site: u32,
    pub version: &'a str,
    pub req_id: u64,
    pub done: bool,
    offset: u64,
    total: u64,
    raw: &'a [u8],
}

pub fn compact_update_slice(bytes: &[u8]) -> Option<UpdateSliceRef<'_>> {
    let mut cur = bytes.strip_prefix(&[COMPACT_TAG_UPDATE_SLICE])?;
    let from_site = read_u32(&mut cur)?;
    let to_site = read_u32(&mut cur)?;
    let offset = read_u64(&mut cur)?;
    let total = read_u64(&mut cur)?;
    let done = read_u8(&mut cur)? != 0;
    let width = read_u8(&mut cur)?;
    let vlen = (width & 0x7f) as usize;
    if !(1..=32).contains(&vlen) || cur.len() < vlen + 4 {
        return None;
    }
    let (vb, rest) = cur.split_at(vlen);
    cur = rest;
    let version = std::str::from_utf8(vb).ok()?;
    let req_id = if width & 0x80 != 0 {
        let id = read_u64(&mut cur)?;
        if id == 0 { return None; }
        id
    } else {
        0
    };
    let raw = read_bytes(&mut cur, 384 * 1024)?;
    cur.is_empty().then_some(UpdateSliceRef {
        from_site, to_site, version, req_id, done, offset, total, raw,
    })
}

/// 宿主零拷贝快速窥探紧凑二进制 `UpdateSlice` 的 `(from_site, to_site)`，免整包反序列化直接路由！
#[inline]
pub fn peek_compact_update_slice_target(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 1 + 4 + 4 + 8 + 8 + 1 + 1 || bytes[0] != COMPACT_TAG_UPDATE_SLICE {
        return None;
    }
    let from_site = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let to_site = u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    Some((from_site, to_site))
}

/// 直接编码 Gen 9 紧凑二进制 `MediaGet`（`COMPACT_TAG_MEDIA_GET = 0x0F`，固定 58 字节）。
pub fn encode_media_get_compact(
    site: u32,
    req_id: u64,
    sha256: &[u8; 32],
    offset: u64,
    max_bytes: u32,
    priority: u8,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(58);
    out.push(COMPACT_TAG_MEDIA_GET);
    out.extend_from_slice(&site.to_le_bytes());
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(sha256);
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&max_bytes.to_le_bytes());
    out.push(priority);
    out
}

/// 直接编码 Gen 9 原生二进制 `MediaChunk`（`COMPACT_TAG_MEDIA_CHUNK = 0x10`，62B 头 + 原始字节，零 Base64）。
pub fn encode_media_chunk_compact(
    req_id: u64,
    sha256: &[u8; 32],
    offset: u64,
    total: u64,
    raw: &[u8],
    done: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(62 + raw.len());
    out.push(COMPACT_TAG_MEDIA_CHUNK);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(sha256);
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    out.push(u8::from(done));
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(raw);
    out
}

/// 直接编码 Gen 9 紧凑二进制 `MediaError`（`COMPACT_TAG_MEDIA_ERROR = 0x11`，固定 42 字节）。
pub fn encode_media_error_compact(
    req_id: u64,
    sha256: &[u8; 32],
    code: MediaErrorCode,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(42);
    out.push(COMPACT_TAG_MEDIA_ERROR);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(sha256);
    out.push(code.as_u8());
    out
}

/// 直接编码 Gen 9 紧凑二进制 `MediaCancel`（`COMPACT_TAG_MEDIA_CANCEL = 0x12`，固定 13 字节）。
pub fn encode_media_cancel_compact(site: u32, req_id: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(13);
    out.push(COMPACT_TAG_MEDIA_CANCEL);
    out.extend_from_slice(&site.to_le_bytes());
    out.extend_from_slice(&req_id.to_le_bytes());
    out
}

/// 按目标对端代际将任意 `Msg` 编码为紧凑二进制内层帧并写入 `out`：
/// - `allow_v8 == true`：启用 Gen 8 紧凑扩展（`value_tag = 6` UTF-16 代理对、`0x0E` MergeOp、二进制 `CellShiftOverlayPart` 走 `0x0A`）；
/// - `allow_v8 == false`：对 Gen 7 共享消息（含 `CellShiftOverlayPart` 与 `MergeOp`）严格保持 `0x00..=0x09` 线缆兼容，不发出 `0x0A`/`0x0E`（仅 Gen 8 专用消息 `StylePaletteDef`/`StylePaletteRefs`/`MergeSnapshot` 走 `0x0B..=0x0D`）。
pub fn encode_msg_compact_for_gen_into(msg: &Msg, allow_v8: bool, out: &mut Vec<u8>) {
    out.clear();
    match msg {
        Msg::Op(op) if op.needs_compact_json_fallback(allow_v8) => write_compact_json(out, msg),
        Msg::Ops { ops } | Msg::Snapshot { ops } | Msg::SnapshotChunk { ops, .. }
            if ops
                .iter()
                .any(|op| op.needs_compact_json_fallback(allow_v8)) =>
        {
            write_compact_json(out, msg)
        }
        Msg::Op(op) => {
            out.reserve(40);
            out.push(COMPACT_TAG_OP);
            write_compact_op_ext(out, op, allow_v8);
        }
        Msg::Ops { ops } => {
            out.reserve(5 + ops.len() * 34);
            out.push(COMPACT_TAG_OPS);
            out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
            for op in ops {
                write_compact_op_ext(out, op, allow_v8);
            }
        }
        Msg::Snapshot { ops } => {
            out.reserve(5 + ops.len() * 34);
            out.push(COMPACT_TAG_SNAPSHOT);
            out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
            for op in ops {
                write_compact_op_ext(out, op, allow_v8);
            }
        }
        Msg::SnapshotChunk { ops, last } => {
            out.reserve(6 + ops.len() * 34);
            out.push(COMPACT_TAG_SNAPSHOT_CHUNK);
            out.push(u8::from(*last));
            out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
            for op in ops {
                write_compact_op_ext(out, op, allow_v8);
            }
        }
        Msg::StylePaletteOp {
            site,
            sheet,
            ts,
            palette,
            items,
        } => {
            if let Ok(pal_json) = serde_json::to_vec(palette)
                && pal_json.len() <= MAX_COMPACT_PALETTE_JSON_BYTES
            {
                out.reserve(1 + 4 + 4 + 8 + 4 + pal_json.len() + 4 + items.len() * 10);
                out.push(COMPACT_TAG_STYLE_PALETTE_OP);
                out.extend_from_slice(&site.to_le_bytes());
                out.extend_from_slice(&(u32::try_from(*sheet).unwrap_or(u32::MAX)).to_le_bytes());
                out.extend_from_slice(&ts.to_le_bytes());
                out.extend_from_slice(&(pal_json.len() as u32).to_le_bytes());
                out.extend_from_slice(&pal_json);
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for &(r, c, idx) in items {
                    out.extend_from_slice(&r.to_le_bytes());
                    out.extend_from_slice(&c.to_le_bytes());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                return;
            }
            out.push(COMPACT_TAG_JSON);
            let _ = serde_json::to_writer(&mut *out, msg);
        }
        Msg::StylePaletteSnapshot { palette, items } => {
            if let Ok(pal_json) = serde_json::to_vec(palette)
                && pal_json.len() <= MAX_COMPACT_PALETTE_JSON_BYTES
            {
                out.reserve(1 + 4 + pal_json.len() + 4 + items.len() * 14);
                out.push(COMPACT_TAG_STYLE_PALETTE_SNAP);
                out.extend_from_slice(&(pal_json.len() as u32).to_le_bytes());
                out.extend_from_slice(&pal_json);
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for &(sh, r, c, idx) in items {
                    out.extend_from_slice(&(u32::try_from(sh).unwrap_or(u32::MAX)).to_le_bytes());
                    out.extend_from_slice(&r.to_le_bytes());
                    out.extend_from_slice(&c.to_le_bytes());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                return;
            }
            out.push(COMPACT_TAG_JSON);
            let _ = serde_json::to_writer(&mut *out, msg);
        }
        Msg::StylePaletteDef { styles } => {
            if !write_compact_style_palette_def_into(styles, out) {
                write_compact_json(out, msg);
            }
        }
        Msg::StylePaletteRefs { items } => {
            *out = encode_style_palette_refs_compact(items);
        }
        Msg::MergeSnapshot { items } => {
            *out = encode_merge_snapshot_compact(items);
        }
        Msg::MergeOp {
            site,
            sheet,
            ts,
            r1,
            c1,
            r2,
            c2,
            on,
        } if allow_v8 => {
            *out = encode_merge_op_compact(*site, *sheet, *ts, *r1, *c1, *r2, *c2, *on);
        }
        Msg::CellShiftOverlayPart {
            seq,
            index,
            last,
            data,
            raw_data,
        } => {
            if allow_v8 && (!raw_data.is_empty() || data.is_empty()) {
                *out = encode_overlay_part_compact(*seq, *index, *last, raw_data);
            } else if !allow_v8 && !raw_data.is_empty() {
                let hex_data = if data.is_empty() {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let mut s = String::with_capacity(raw_data.len() * 2);
                    for &b in raw_data {
                        s.push(HEX[(b >> 4) as usize] as char);
                        s.push(HEX[(b & 0x0f) as usize] as char);
                    }
                    s
                } else {
                    data.clone()
                };
                let legacy = Msg::CellShiftOverlayPart {
                    seq: *seq,
                    index: *index,
                    last: *last,
                    data: hex_data,
                    raw_data: Vec::new(),
                };
                write_compact_json(out, &legacy);
            } else {
                write_compact_json(out, msg);
            }
        }
        Msg::CursorMsg(cur) => {
            let nb = cur.name.as_bytes();
            let nlen = nb.len().min(u16::MAX as usize);
            let has_end = cur.end_row.is_some() || cur.end_col.is_some();
            out.reserve(1 + 4 + 1 + 4 + 4 + 4 + 2 + nlen + if has_end { 8 } else { 0 });
            out.push(COMPACT_TAG_CURSOR);
            out.extend_from_slice(&cur.site.to_le_bytes());
            out.push(cur.color);
            out.extend_from_slice(&(u32::try_from(cur.sheet).unwrap_or(u32::MAX)).to_le_bytes());
            out.extend_from_slice(&cur.row.to_le_bytes());
            out.extend_from_slice(&cur.col.to_le_bytes());
            out.extend_from_slice(&(nlen as u16).to_le_bytes());
            out.extend_from_slice(&nb[..nlen]);
            if has_end {
                out.extend_from_slice(&cur.end_row.unwrap_or(cur.row).to_le_bytes());
                out.extend_from_slice(&cur.end_col.unwrap_or(cur.col).to_le_bytes());
            }
        }
        Msg::Watermark {
            seq,
            structure_revision,
            ack_site,
            ack_ts,
        } => {
            let has_ack = *ack_site != 0 || *ack_ts != 0;
            out.reserve(if has_ack { 29 } else { 17 });
            out.push(COMPACT_TAG_WATERMARK);
            out.extend_from_slice(&seq.to_le_bytes());
            out.extend_from_slice(&(*structure_revision as u64).to_le_bytes());
            if has_ack {
                out.extend_from_slice(&ack_site.to_le_bytes());
                out.extend_from_slice(&ack_ts.to_le_bytes());
            }
        }
        Msg::UpdateSlice {
            from_site,
            to_site,
            version,
            req_id,
            offset,
            total,
            data_b64,
            raw_data,
            done,
        } => {
            if !raw_data.is_empty() || data_b64.is_empty() {
                *out = encode_update_slice_for_request(
                    *from_site,
                    *to_site,
                    version,
                    *offset,
                    *total,
                    raw_data,
                    *done,
                    *req_id,
                );
            } else if let Ok(decoded) =
                <base64::engine::GeneralPurpose as base64::Engine>::decode(
                    &base64::engine::general_purpose::STANDARD,
                    data_b64.as_bytes(),
                )
            {
                *out = encode_update_slice_for_request(
                    *from_site,
                    *to_site,
                    version,
                    *offset,
                    *total,
                    &decoded,
                    *done,
                    *req_id,
                );
            } else {
                out.push(COMPACT_TAG_JSON);
                let _ = serde_json::to_writer(&mut *out, msg);
            }
        }
        Msg::MediaGet {
            site,
            req_id,
            sha256,
            offset,
            max_bytes,
            priority,
        } => {
            *out = encode_media_get_compact(*site, *req_id, sha256, *offset, *max_bytes, *priority);
        }
        Msg::MediaChunk {
            req_id,
            sha256,
            offset,
            total,
            data_b64,
            raw_data,
            done,
        } => {
            if !raw_data.is_empty() || data_b64.is_empty() {
                *out = encode_media_chunk_compact(*req_id, sha256, *offset, *total, raw_data, *done);
            } else if let Ok(decoded) =
                <base64::engine::GeneralPurpose as base64::Engine>::decode(
                    &base64::engine::general_purpose::STANDARD,
                    data_b64.as_bytes(),
                )
            {
                *out = encode_media_chunk_compact(*req_id, sha256, *offset, *total, &decoded, *done);
            } else {
                out.push(COMPACT_TAG_JSON);
                let _ = serde_json::to_writer(&mut *out, msg);
            }
        }
        Msg::MediaError {
            req_id,
            sha256,
            code,
        } => {
            *out = encode_media_error_compact(*req_id, sha256, *code);
        }
        Msg::MediaCancel { site, req_id } => {
            *out = encode_media_cancel_compact(*site, *req_id);
        }
        _ => {
            out.push(COMPACT_TAG_JSON);
            let _ = serde_json::to_writer(&mut *out, msg);
        }
    }
}

pub fn encode_msg_compact_for_gen(msg: &Msg, allow_v8: bool) -> Vec<u8> {
    let mut out = Vec::new();
    encode_msg_compact_for_gen_into(msg, allow_v8, &mut out);
    out
}

pub fn encode_msg_compact_v8_into(msg: &Msg, out: &mut Vec<u8>) {
    encode_msg_compact_for_gen_into(msg, true, out);
}

pub fn encode_msg_compact_v8(msg: &Msg) -> Vec<u8> {
    encode_msg_compact_for_gen(msg, true)
}

/// 将任意 `Msg` 编码为紧凑二进制内层帧并写入 `out`（对 Gen 7 共享消息保持 Gen 7 兼容编码）
pub fn encode_msg_compact_into(msg: &Msg, out: &mut Vec<u8>) {
    encode_msg_compact_for_gen_into(msg, false, out);
}

pub fn encode_msg_compact(msg: &Msg) -> Vec<u8> {
    let mut out = Vec::new();
    encode_msg_compact_into(msg, &mut out);
    out
}

/// Fast O(1) prefix scan for the serde externally/internally tagged `"t":"Variant"` discriminator.
/// Returns `Some(tag)` when `"t"` appears as the first JSON object key (the exact layout emitted
/// by `serde_json` for `#[serde(tag = "t")] enum Msg`).
pub fn peek_json_msg_tag(json_bytes: &[u8]) -> Option<&str> {
    let mut i = 0usize;
    while i < json_bytes.len() && json_bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if json_bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    while i < json_bytes.len() && json_bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if json_bytes.get(i..i + 3) != Some(b"\"t\"") {
        return None;
    }
    i += 3;
    while i < json_bytes.len() && json_bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if json_bytes.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < json_bytes.len() && json_bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if json_bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let start = i;
    while i < json_bytes.len() && (i - start) < 64 {
        let b = json_bytes[i];
        if b == b'"' {
            return std::str::from_utf8(&json_bytes[start..i]).ok();
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

/// Per-message-type JSON byte upper bound for v3 `DecodedWireFrame::Text` and `COMPACT_TAG_JSON`
/// frames (F33). Prevents an authenticated peer from abusing the 48 MiB `RoomTx` ceiling with
/// giant JSON bombs disguised as small control/cursor/lock/unknown messages, while preserving
/// legitimate `COMPACT_TAG_JSON` fallback payloads.
pub fn max_json_frame_bytes_for_tag(tag: &str) -> usize {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    match tag {
        // Control, handshake, lock, ack, presence, single merge, and rejection frames.
        "Challenge"
        | "ChallengeSalt"
        | "Denied"
        | "Hello"
        | "Rename"
        | "CursorMsg"
        | "MergeOp"
        | "Watermark"
        | "StructuralRejected"
        | "StructureRevision"
        | "LockReq"
        | "LockOk"
        | "LockDeny"
        | "LockRelease"
        | "SaveReq"
        | "RoomAutosaveReq"
        | "RoomAutosave"
        | "SaveRejected"
        | "UpdateAnnounce"
        | "UpdatePull"
        | "UpdateCancel"
        | "UpdateCredit"
        | "AuditIdentity"
        | "AuditAttest"
        | "AuditModeReq"
        | "AuditModeRejected"
        | "RangeUnlockReq"
        | "RangeUnlockResult"
        | "Bye"
        | "HostClosing"
        | "SortCommitted"
        | "SortRepairDone"
        | "SortReply"
        | "CellShiftAck"
        | "CellShiftResync"
        | "CellShiftRejected"
        | "RoomTxRejected"
        | "RoomTxAck"
        | "PivotSyncRejected"
        | "PivotSyncAck"
        | "MediaGet"
        | "MediaError"
        | "MediaCancel" => 64 * KIB,
        // Welcome may list up to 64 peer display names.
        "Welcome" => 256 * KIB,
        // Binary transfer slices (base64-encoded 128–256 KiB chunks).
        "UpdateSlice" | "MediaChunk" => MIB,
        // Chunked overlay parts.
        "CellShiftOverlayPart" => 2 * MIB,
        // Single structural op or save receipt with BIFF8/OOXML metadata.
        "Saved" | "Structural" | "StructuralRequest" => 4 * MIB,
        // Single cell edit (may contain large text/formula).
        "Op" => 8 * MIB,
        // Batched cell/sort/history/axis/palette-def/ref frames.
        "Ops"
        | "SortPermutation"
        | "SortData"
        | "SortRepairRequest"
        | "SortRepairs"
        | "StructuralLog"
        | "MergeSnapshot"
        | "AxisStyleOp"
        | "AxisStyleSpanOp"
        | "AxisStyleSnapshot"
        | "AxisStyleSpanSnapshot"
        | "StylePaletteDef"
        | "StylePaletteRefs" => 16 * MIB,
        // Signed audit chain snapshot & bulk lease rollback payloads.
        "AuditSync" | "WriteDeny" => 24 * MIB,
        // Pivot sync payloads (24 MiB binary + JSON/base64 overhead).
        "PivotSyncRequest" | "PivotSyncCommitted" => 32 * MIB,
        // Full room transactions, cell-shift patches, snapshots, rich styles, and sheet metadata.
        "Snapshot"
        | "SnapshotChunk"
        | "StyleOp"
        | "StylePaletteOp"
        | "StyleSnapshot"
        | "StylePaletteSnapshot"
        | "SheetMetaOp"
        | "SheetMetaSnapshot"
        | "CellShiftRequest"
        | "CellShiftCommitted"
        | "CellShiftReceipt"
        | "RoomTxRequest"
        | "RoomTxCommitted"
        | "RoomTxReceipt" => 48 * MIB,
        // Unknown future message tags: allow small forward-compat notifications to skip cleanly,
        // reject multi-MiB unknown JSON bombs before invoking serde_json.
        _ => 256 * KIB,
    }
}

/// Return the per-message-type JSON byte upper bound for `msg` (single source of truth
/// matching [`decode_msg_json_bounded`]).
#[inline]
pub fn max_json_frame_bytes_for_msg(msg: &Msg) -> usize {
    max_json_frame_bytes_for_tag(msg_tag_name(msg))
}

pub fn msg_tag_name(msg: &Msg) -> &'static str {
    match msg {
        Msg::Challenge { .. } => "Challenge",
        Msg::ChallengeSalt { .. } => "ChallengeSalt",
        Msg::Denied { .. } => "Denied",
        Msg::Hello { .. } => "Hello",
        Msg::Rename { .. } => "Rename",
        Msg::Welcome { .. } => "Welcome",
        Msg::Snapshot { .. } => "Snapshot",
        Msg::SnapshotChunk { .. } => "SnapshotChunk",
        Msg::Op(_) => "Op",
        Msg::Ops { .. } => "Ops",
        Msg::SortPermutation(_) => "SortPermutation",
        Msg::SortData { .. } => "SortData",
        Msg::SortCommitted { .. } => "SortCommitted",
        Msg::SortRepairDone { .. } => "SortRepairDone",
        Msg::SortReply { .. } => "SortReply",
        Msg::SortRepairRequest { .. } => "SortRepairRequest",
        Msg::SortRepairs { .. } => "SortRepairs",
        Msg::CursorMsg(_) => "CursorMsg",
        Msg::StyleOp { .. } => "StyleOp",
        Msg::StylePaletteOp { .. } => "StylePaletteOp",
        Msg::AxisStyleOp { .. } => "AxisStyleOp",
        Msg::AxisStyleSpanOp { .. } => "AxisStyleSpanOp",
        Msg::MergeOp { .. } => "MergeOp",
        Msg::SheetMetaOp { .. } => "SheetMetaOp",
        Msg::SheetMetaSnapshot { .. } => "SheetMetaSnapshot",
        Msg::StyleSnapshot { .. } => "StyleSnapshot",
        Msg::StylePaletteSnapshot { .. } => "StylePaletteSnapshot",
        Msg::StylePaletteDef { .. } => "StylePaletteDef",
        Msg::StylePaletteRefs { .. } => "StylePaletteRefs",
        Msg::MergeSnapshot { .. } => "MergeSnapshot",
        Msg::AxisStyleSnapshot { .. } => "AxisStyleSnapshot",
        Msg::AxisStyleSpanSnapshot { .. } => "AxisStyleSpanSnapshot",
        Msg::Watermark { .. } => "Watermark",
        Msg::StructuralLog { .. } => "StructuralLog",
        Msg::Structural { .. } => "Structural",
        Msg::StructuralRequest { .. } => "StructuralRequest",
        Msg::StructuralRejected { .. } => "StructuralRejected",
        Msg::StructureRevision { .. } => "StructureRevision",
        Msg::LockReq { .. } => "LockReq",
        Msg::LockOk { .. } => "LockOk",
        Msg::LockDeny { .. } => "LockDeny",
        Msg::WriteDeny { .. } => "WriteDeny",
        Msg::LockRelease { .. } => "LockRelease",
        Msg::SaveReq { .. } => "SaveReq",
        Msg::RoomAutosaveReq { .. } => "RoomAutosaveReq",
        Msg::RoomAutosave { .. } => "RoomAutosave",
        Msg::Saved { .. } => "Saved",
        Msg::SaveRejected { .. } => "SaveRejected",
        Msg::UpdateAnnounce { .. } => "UpdateAnnounce",
        Msg::UpdatePull { .. } => "UpdatePull",
        Msg::UpdateCancel { .. } => "UpdateCancel",
        Msg::UpdateCredit { .. } => "UpdateCredit",
        Msg::UpdateSlice { .. } => "UpdateSlice",
        Msg::AuditIdentity { .. } => "AuditIdentity",
        Msg::AuditAttest { .. } => "AuditAttest",
        Msg::AuditSync { .. } => "AuditSync",
        Msg::AuditModeReq { .. } => "AuditModeReq",
        Msg::AuditModeRejected { .. } => "AuditModeRejected",
        Msg::RangeUnlockReq { .. } => "RangeUnlockReq",
        Msg::RangeUnlockResult { .. } => "RangeUnlockResult",
        Msg::Bye { .. } => "Bye",
        Msg::HostClosing { .. } => "HostClosing",
        Msg::CellShiftRequest { .. } => "CellShiftRequest",
        Msg::CellShiftCommitted { .. } => "CellShiftCommitted",
        Msg::CellShiftOverlayPart { .. } => "CellShiftOverlayPart",
        Msg::CellShiftReceipt { .. } => "CellShiftReceipt",
        Msg::CellShiftAck { .. } => "CellShiftAck",
        Msg::CellShiftResync => "CellShiftResync",
        Msg::CellShiftRejected { .. } => "CellShiftRejected",
        Msg::RoomTxRequest { .. } => "RoomTxRequest",
        Msg::RoomTxCommitted { .. } => "RoomTxCommitted",
        Msg::RoomTxRejected { .. } => "RoomTxRejected",
        Msg::RoomTxAck { .. } => "RoomTxAck",
        Msg::RoomTxReceipt { .. } => "RoomTxReceipt",
        Msg::PivotSyncRequest { .. } => "PivotSyncRequest",
        Msg::PivotSyncCommitted { .. } => "PivotSyncCommitted",
        Msg::PivotSyncRejected { .. } => "PivotSyncRejected",
        Msg::PivotSyncAck { .. } => "PivotSyncAck",
        Msg::MediaGet { .. } => "MediaGet",
        Msg::MediaChunk { .. } => "MediaChunk",
        Msg::MediaError { .. } => "MediaError",
        Msg::MediaCancel { .. } => "MediaCancel",
    }
}

/// Decode a JSON `Msg` payload after enforcing per-message-type byte caps (F33).
pub fn decode_msg_json_bounded(json_bytes: &[u8]) -> Option<Msg> {
    if let Some(tag) = peek_json_msg_tag(json_bytes) {
        if json_bytes.len() > max_json_frame_bytes_for_tag(tag) {
            return None;
        }
        return serde_json::from_slice(json_bytes).ok();
    }
    // Reordered keys (non-standard JSON where `"t"` is not the first key): only permit
    // small payloads <= 256 KiB and still enforce the parsed variant's own byte cap.
    if json_bytes.len() > 256 * 1024 {
        return None;
    }
    let msg: Msg = serde_json::from_slice(json_bytes).ok()?;
    if json_bytes.len() > max_json_frame_bytes_for_tag(msg_tag_name(&msg)) {
        return None;
    }
    Some(msg)
}

/// 解码紧凑二进制内层帧为 `Msg`（含严格边界与 OOM 防护检查）
pub fn decode_msg_compact(bytes: &[u8]) -> Option<Msg> {
    let mut cur = bytes;
    let tag = read_u8(&mut cur)?;
    match tag {
        COMPACT_TAG_JSON => decode_msg_json_bounded(cur),
        COMPACT_TAG_OP => {
            let op = read_compact_op(&mut cur)?;
            cur.is_empty().then_some(Msg::Op(op))
        }
        COMPACT_TAG_OPS | COMPACT_TAG_SNAPSHOT => {
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() < count.saturating_mul(25) {
                return None;
            }
            let mut ops = Vec::with_capacity(count);
            for _ in 0..count {
                ops.push(read_compact_op(&mut cur)?);
            }
            if !cur.is_empty() {
                return None;
            }
            Some(if tag == COMPACT_TAG_OPS {
                Msg::Ops { ops }
            } else {
                Msg::Snapshot { ops }
            })
        }
        COMPACT_TAG_SNAPSHOT_CHUNK => {
            let last = read_u8(&mut cur)? != 0;
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() < count.saturating_mul(25) {
                return None;
            }
            let mut ops = Vec::with_capacity(count);
            for _ in 0..count {
                ops.push(read_compact_op(&mut cur)?);
            }
            cur.is_empty().then_some(Msg::SnapshotChunk { ops, last })
        }
        COMPACT_TAG_STYLE_PALETTE_OP => {
            let site = read_u32(&mut cur)?;
            let sheet = read_u32(&mut cur)? as usize;
            let ts = read_u64(&mut cur)?;
            let pal_bytes = read_bytes(&mut cur, MAX_COMPACT_PALETTE_JSON_BYTES)?;
            let palette: Vec<crate::style::CellStyle> = serde_json::from_slice(pal_bytes).ok()?;
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() != count.saturating_mul(10) {
                return None;
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let r = read_u32(&mut cur)?;
                let c = read_u32(&mut cur)?;
                let idx = read_u16(&mut cur)?;
                items.push((r, c, idx));
            }
            Some(Msg::StylePaletteOp {
                site,
                sheet,
                ts,
                palette,
                items,
            })
        }
        COMPACT_TAG_STYLE_PALETTE_SNAP => {
            let pal_bytes = read_bytes(&mut cur, MAX_COMPACT_PALETTE_JSON_BYTES)?;
            let palette: Vec<crate::style::CellStyle> = serde_json::from_slice(pal_bytes).ok()?;
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() != count.saturating_mul(14) {
                return None;
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let sh = read_u32(&mut cur)? as usize;
                let r = read_u32(&mut cur)?;
                let c = read_u32(&mut cur)?;
                let idx = read_u16(&mut cur)?;
                items.push((sh, r, c, idx));
            }
            Some(Msg::StylePaletteSnapshot { palette, items })
        }
        COMPACT_TAG_CURSOR => {
            let site = read_u32(&mut cur)?;
            let color = read_u8(&mut cur)?;
            let sheet = read_u32(&mut cur)? as usize;
            let row = read_u32(&mut cur)?;
            let col = read_u32(&mut cur)?;
            let nlen = read_u16(&mut cur)? as usize;
            if cur.len() < nlen {
                return None;
            }
            let (nb, mut tail) = cur.split_at(nlen);
            let name = std::str::from_utf8(nb).ok()?.to_string();
            let (end_row, end_col) = if tail.is_empty() {
                (None, None)
            } else if tail.len() == 8 {
                let er = read_u32(&mut tail)?;
                let ec = read_u32(&mut tail)?;
                (Some(er), Some(ec))
            } else {
                return None;
            };
            Some(Msg::CursorMsg(Cursor {
                site,
                name,
                color,
                sheet,
                row,
                col,
                end_row,
                end_col,
            }))
        }
        COMPACT_TAG_WATERMARK => {
            let seq = read_u64(&mut cur)?;
            let structure_revision = usize::try_from(read_u64(&mut cur)?).ok()?;
            let (ack_site, ack_ts) = if cur.is_empty() {
                (0, 0)
            } else if cur.len() == 12 {
                let s = read_u32(&mut cur)?;
                let t = read_u64(&mut cur)?;
                (s, t)
            } else {
                return None;
            };
            Some(Msg::Watermark {
                seq,
                structure_revision,
                ack_site,
                ack_ts,
            })
        }
        COMPACT_TAG_UPDATE_SLICE => {
            let slice = compact_update_slice(bytes)?;
            Some(Msg::UpdateSlice {
                from_site: slice.from_site,
                to_site: slice.to_site,
                version: slice.version.to_owned(),
                req_id: slice.req_id,
                offset: slice.offset,
                total: slice.total,
                data_b64: String::new(),
                raw_data: slice.raw.to_vec(),
                done: slice.done,
            })
        }
        COMPACT_TAG_OVERLAY_PART => {
            let seq = read_u64(&mut cur)?;
            let index = read_u32(&mut cur)?;
            if index >= 4096 {
                return None;
            }
            let last_b = read_u8(&mut cur)?;
            if last_b > 1 {
                return None;
            }
            let raw_bytes = read_bytes(&mut cur, MAX_COMPACT_OVERLAY_PART_BYTES)?;
            if !cur.is_empty() {
                return None;
            }
            Some(Msg::CellShiftOverlayPart {
                seq,
                index,
                last: last_b != 0,
                data: String::new(),
                raw_data: raw_bytes.to_vec(),
            })
        }
        COMPACT_TAG_STYLE_PALETTE_DEF => {
            let count = read_u32(&mut cur)? as usize;
            if count > u16::MAX as usize + 1
                || cur.len() < count.saturating_mul(MIN_COMPACT_CELL_STYLE_BYTES)
            {
                return None;
            }
            let mut styles = Vec::with_capacity(count);
            for _ in 0..count {
                styles.push(read_compact_cell_style(&mut cur)?);
            }
            cur.is_empty().then_some(Msg::StylePaletteDef { styles })
        }
        COMPACT_TAG_STYLE_PALETTE_REFS => {
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() != count.saturating_mul(14) {
                return None;
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let sh = read_u32(&mut cur)? as usize;
                let r = read_u32(&mut cur)?;
                let c = read_u32(&mut cur)?;
                let idx = read_u16(&mut cur)?;
                items.push((sh, r, c, idx));
            }
            Some(Msg::StylePaletteRefs { items })
        }
        COMPACT_TAG_MERGE_SNAPSHOT => {
            let count = read_u32(&mut cur)? as usize;
            if count > MAX_BATCH_ITEMS || cur.len() != count.saturating_mul(21) {
                return None;
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let sh = read_u32(&mut cur)? as usize;
                let r1 = read_u32(&mut cur)?;
                let c1 = read_u32(&mut cur)?;
                let r2 = read_u32(&mut cur)?;
                let c2 = read_u32(&mut cur)?;
                let on_b = read_u8(&mut cur)?;
                if on_b > 1 {
                    return None;
                }
                items.push((sh, r1, c1, r2, c2, on_b != 0));
            }
            Some(Msg::MergeSnapshot { items })
        }
        COMPACT_TAG_MERGE_OP => {
            if cur.len() != 33 {
                return None;
            }
            let site = read_u32(&mut cur)?;
            let sheet = read_u32(&mut cur)? as usize;
            let ts = read_u64(&mut cur)?;
            let r1 = read_u32(&mut cur)?;
            let c1 = read_u32(&mut cur)?;
            let r2 = read_u32(&mut cur)?;
            let c2 = read_u32(&mut cur)?;
            let on_b = read_u8(&mut cur)?;
            if on_b > 1 {
                return None;
            }
            Some(Msg::MergeOp {
                site,
                sheet,
                ts,
                r1,
                c1,
                r2,
                c2,
                on: on_b != 0,
            })
        }
        COMPACT_TAG_MEDIA_GET => {
            if cur.len() != 57 {
                return None;
            }
            let site = read_u32(&mut cur)?;
            let req_id = read_u64(&mut cur)?;
            let sha256 = read_fixed_32(&mut cur)?;
            let offset = read_u64(&mut cur)?;
            let max_bytes = read_u32(&mut cur)?;
            let priority = read_u8(&mut cur)?;
            if req_id == 0
                || priority > MAX_MEDIA_PRIORITY
                || offset > MAX_MEDIA_ASSET_BYTES
                || u64::from(max_bytes) > MAX_MEDIA_ASSET_BYTES
                || offset
                    .checked_add(u64::from(max_bytes))
                    .is_none_or(|end| end > MAX_MEDIA_ASSET_BYTES)
            {
                return None;
            }
            Some(Msg::MediaGet {
                site,
                req_id,
                sha256,
                offset,
                max_bytes,
                priority,
            })
        }
        COMPACT_TAG_MEDIA_CHUNK => {
            if cur.len() < 61 {
                return None;
            }
            let req_id = read_u64(&mut cur)?;
            let sha256 = read_fixed_32(&mut cur)?;
            let offset = read_u64(&mut cur)?;
            let total = read_u64(&mut cur)?;
            let done_b = read_u8(&mut cur)?;
            if req_id == 0 || done_b > 1 || total == 0 || total > MAX_MEDIA_ASSET_BYTES || offset > total {
                return None;
            }
            let done = done_b != 0;
            let raw_bytes = read_bytes(&mut cur, MAX_MEDIA_CHUNK_BYTES)?;
            if !cur.is_empty() {
                return None;
            }
            if raw_bytes.is_empty() && !(done && offset == total) {
                return None;
            }
            if offset
                .checked_add(raw_bytes.len() as u64)
                .is_none_or(|end| end > total)
            {
                return None;
            }
            Some(Msg::MediaChunk {
                req_id,
                sha256,
                offset,
                total,
                data_b64: String::new(),
                raw_data: raw_bytes.to_vec(),
                done,
            })
        }
        COMPACT_TAG_MEDIA_ERROR => {
            if cur.len() != 41 {
                return None;
            }
            let req_id = read_u64(&mut cur)?;
            let sha256 = read_fixed_32(&mut cur)?;
            let code = MediaErrorCode::from_u8(read_u8(&mut cur)?)?;
            if req_id == 0 {
                return None;
            }
            Some(Msg::MediaError {
                req_id,
                sha256,
                code,
            })
        }
        COMPACT_TAG_MEDIA_CANCEL => {
            if cur.len() != 12 {
                return None;
            }
            let site = read_u32(&mut cur)?;
            let req_id = read_u64(&mut cur)?;
            Some(Msg::MediaCancel { site, req_id })
        }
        _ => None,
    }
}

/// 按矩形范围稀疏遍历工作表非空单元格（跳过空白页与空白列块）
pub fn iter_sheet_rect(
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
) -> impl Iterator<Item = (crate::model::CellRef, std::borrow::Cow<'_, Cell>)> {
    sheet.cells().iter_rect(rect)
}

/// 构造仅保留公式求值与格式化所需字段的轻量级 CoW 工作簿快照，
/// 避免后台只读计算/AI 复核深拷贝图片、图表、批注、条件格式、数据验证与透视表缓存。
pub fn calc_snapshot_workbook(wb: &crate::model::Workbook) -> crate::model::Workbook {
    let mut out = crate::model::Workbook::new_blank();
    out.names = wb.names.clone();
    out.hidden_names = wb.hidden_names.clone();
    out.cell_images = wb.cell_images.clone();
    out.cell_image_catalog = wb.cell_image_catalog.clone();
    out.links = wb.links.clone();
    out.styles = wb.styles.clone();
    out.path = wb.path.clone();
    out.date_system = wb.date_system;
    out.compatibility_version = wb.compatibility_version;
    out.calc_manual = wb.calc_manual;
    out.precision_as_displayed = wb.precision_as_displayed;
    out.calc_iterate = wb.calc_iterate;
    out.calc_max_iterations = wb.calc_max_iterations;
    out.calc_max_change = wb.calc_max_change;
    out.calc_pending = wb.calc_pending;
    out.calc_pending_sheets = wb.calc_pending_sheets.clone();
    out.coord_epoch = wb.coord_epoch;
    out.sheets = wb
        .sheets
        .iter()
        .map(|sh| {
            let mut snap = sh.search_snapshot();
            snap.shared_lookup = sh.shared_lookup.clone();
            snap.cleared = sh.cleared.clone();
            snap.spilled = sh.spilled.clone();
            snap.spill_shapes = sh.spill_shapes.clone();
            snap.removed_spill_requires_recalc = sh.removed_spill_requires_recalc;
            snap.declared_dynamic_formulas = sh.declared_dynamic_formulas.clone();
            snap.arrays = sh.arrays.clone();
            snap.tables = sh.tables.clone();
            snap.merges = sh.merges.clone();
            snap.cols = sh.cols.clone();
            snap.rows = sh.rows.clone();
            snap.hidden_rows = sh.hidden_rows.clone();
            snap.in_place_advanced_filter = sh.in_place_advanced_filter;
            snap.hidden_rows_user = sh.hidden_rows_user.clone();
            snap.hidden_cols = sh.hidden_cols.clone();
            snap.filter = sh.filter.clone();
            snap
        })
        .collect();
    out
}

/// 将后台监督线程组装完成的列式快照无损移交至加入者工作簿：
/// - 先清空现有全部工作表的单元格、动态溢出与显式单元格/整行/整列样式（包含快照未触及的尾表），
/// - 100% 保留每张工作表的 `name`、`identity`、`source_part`、`cols`/`rows`（列宽行高）、`freeze`、
///   `charts`、`pictures`、`cf`、`dv`、`notes`、`tables`、`filter`、隐藏行列及原文件基础 `merges`，
/// - 保留原文件 `StyleTable` 的 `themes`/`patterns`/`quotes`（已用 `&wb.styles` 作种子时 `O(1)` 替换，未作种子时自动重映射），
/// - 最后按序回放房间增量 `merge_ops`（含 `on == false` 拆并原文件基础合并格）。
pub fn install_guest_snapshot_into_workbook(
    wb: &mut crate::model::Workbook,
    src_sheets: Vec<Sheet>,
    src_styles: crate::style::StyleTable,
    has_seed_styles: bool,
    merge_ops: &[(usize, u32, u32, u32, u32, bool)],
) {
    let mut prior_state = Vec::with_capacity(wb.sheets.len());
    for (si, dst) in wb.sheets.iter_mut().enumerate() {
        let had_cells = !dst.is_empty();
        let old_styles = std::mem::take(&mut dst.styles);
        let old_row_styles = std::mem::take(&mut dst.row_styles);
        let old_col_styles = std::mem::take(&mut dst.col_styles);
        prior_state.push((had_cells, old_styles, old_row_styles, old_col_styles));
        // Older peers send only cell inputs here. Retain the workbook's
        // declaration exactly when the incoming snapshot still has that formula.
        let declarations = src_sheets.get(si).map_or_else(Default::default, |src| {
            let mut keep = src.declared_dynamic_formulas.clone();
            for k in &dst.declared_dynamic_formulas {
                if src.formula_of(k.row, k.col).is_some_and(|f| Some(f) == dst.formula_of(k.row, k.col)) {
                    keep.insert(*k);
                }
            }
            keep
        });
        dst.clear();
        dst.spilled.clear();
        dst.spill_shapes.clear();
        dst.declared_dynamic_formulas = declarations;
        dst.shared_lookup = Default::default();
        dst.coordinates_shifted();
    }

    let trivial_base_styles = wb.styles.is_empty()
        || (wb.styles.len() == 1
            && !src_styles.is_empty()
            && wb.styles.get(0) == src_styles.get(0)
            && wb.styles.theme_of(0) == Default::default()
            && wb.styles.pattern_of(0).is_none()
            && !wb.styles.quote_of(0));

    if has_seed_styles || trivial_base_styles {
        wb.styles = src_styles;
        for (si, mut src) in src_sheets.into_iter().enumerate() {
            if let Some(dst) = wb.sheets.get_mut(si) {
                dst.replace_cell_store(src.cells().clone());
                dst.row_styles = std::mem::take(&mut src.row_styles);
                dst.col_styles = std::mem::take(&mut src.col_styles);
                dst.styles = std::mem::take(&mut src.styles);
                dst.coordinates_shifted();
            } else {
                src.loading = false;
                src.edited = !src.is_empty()
                    || !src.styles.is_empty()
                    || !src.row_styles.is_empty()
                    || !src.col_styles.is_empty();
                src.row_styles_dirty = !src.row_styles.is_empty();
                src.col_styles_dirty = !src.col_styles.is_empty();
                src.styles_dirty =
                    !src.styles.is_empty() || src.row_styles_dirty || src.col_styles_dirty;
                wb.sheets.push(src);
            }
        }
    } else {
        let mut remap = Vec::with_capacity(src_styles.len());
        remap.push(0u16);
        for idx in 1..src_styles.len() {
            remap.push(wb.styles.copy_from(&src_styles, idx as u16));
        }
        let map_id = |id: u16| -> u16 {
            if id == 0 {
                0
            } else {
                remap.get(id as usize).copied().unwrap_or(0)
            }
        };
        for (si, src) in src_sheets.into_iter().enumerate() {
            if si >= wb.sheets.len() {
                let mut extra = Sheet::new_blank(src.name.clone());
                extra.declared_dynamic_formulas = src.declared_dynamic_formulas.clone();
                extra.loading = false;
                wb.sheets.push(extra);
            }
            let dst = &mut wb.sheets[si];
            dst.replace_cell_store(src.cells().clone());
            for (&r, &id) in &src.row_styles {
                dst.set_row_style_loaded(r, map_id(id));
            }
            for (&c, &id) in &src.col_styles {
                dst.set_col_style_loaded(c, map_id(id));
            }
            for (pos, &id) in src.styles.iter() {
                dst.set_style_loaded(pos.row, pos.col, map_id(id));
            }
            if si >= prior_state.len() {
                dst.row_styles_dirty = !dst.row_styles.is_empty();
                dst.col_styles_dirty = !dst.col_styles.is_empty();
                dst.styles_dirty =
                    !dst.styles.is_empty() || dst.row_styles_dirty || dst.col_styles_dirty;
                dst.edited = !dst.is_empty() || dst.styles_dirty;
            }
            dst.coordinates_shifted();
        }
    }

    for (si, (had_cells, old_styles, old_row_styles, old_col_styles)) in
        prior_state.into_iter().enumerate()
    {
        let dst = &mut wb.sheets[si];
        if had_cells || !dst.is_empty() {
            dst.edited = true;
        }
        if dst.row_styles != old_row_styles {
            dst.row_styles_dirty = true;
            dst.styles_dirty = true;
            dst.edited = true;
        }
        if dst.col_styles != old_col_styles {
            dst.col_styles_dirty = true;
            dst.styles_dirty = true;
            dst.edited = true;
        }
        if dst.styles != old_styles {
            dst.styles_dirty = true;
            dst.edited = true;
        }
    }

    for &(sheet, r1, c1, r2, c2, on) in merge_ops {
        while wb.sheets.len() <= sheet {
            let idx = wb.sheets.len() + 1;
            wb.sheets.push(Sheet::new_blank(format!("Sheet{idx}")));
        }
        if on {
            wb.sheets[sheet].merge_range(r1, c1, r2, c2);
        } else {
            wb.sheets[sheet].unmerge_range(r1, c1, r2, c2);
        }
    }
    wb.bump_coord_epoch();
}

const BASELINE_PENDING_STRUCTURAL_CAP: usize = 32;

/// Sorted, non-adjacent closed row deletion intervals `[(lo_0, hi_0), ...]`
/// with prefix deleted counts for `O(log K)` forward/inverse mapping and formula rewriting.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowDeleteIntervals {
    intervals: Vec<(u32, u32)>,
    prefix_deleted: Vec<u32>,
    /// True when fused from sequential `Structural::DeleteRows` steps (canonicalizes non-canonical
    /// spellings below `min_at` identically to `BaselineBook::shift_structural`); false when
    /// constructed from `DeleteRowIntervalsPatch` (matching `structural::RowDeleteMap`).
    canonicalize_below_min: bool,
}

impl RowDeleteIntervals {
    fn from_intervals(raw: &[(u32, u32)]) -> Option<Self> {
        Self::from_intervals_with_canonicalize(raw, false)
    }

    fn from_intervals_with_canonicalize(
        raw: &[(u32, u32)],
        canonicalize_below_min: bool,
    ) -> Option<Self> {
        let mut sorted: Vec<(u32, u32)> = raw
            .iter()
            .copied()
            .filter(|&(lo, hi)| lo <= hi && lo < MAX_ROWS)
            .map(|(lo, hi)| (lo, hi.min(MAX_ROWS - 1)))
            .collect();
        if sorted.is_empty() {
            return None;
        }
        sorted.sort_unstable_by_key(|&(lo, _)| lo);
        let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
        for (lo, hi) in sorted {
            if let Some(last) = intervals.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                intervals.push((lo, hi));
            }
        }
        let mut prefix_deleted = Vec::with_capacity(intervals.len() + 1);
        prefix_deleted.push(0);
        let mut acc = 0u32;
        for &(lo, hi) in &intervals {
            acc = acc.saturating_add(hi - lo + 1);
            prefix_deleted.push(acc);
        }
        Some(Self {
            intervals,
            prefix_deleted,
            canonicalize_below_min,
        })
    }

    #[inline]
    fn min_at(&self) -> u32 {
        self.intervals[0].0
    }

    #[inline]
    fn fwd_row(&self, r: u32) -> Option<u32> {
        if r >= MAX_ROWS {
            return None;
        }
        let k = self.intervals.partition_point(|&(lo, _)| lo <= r);
        if k > 0 && r <= self.intervals[k - 1].1 {
            return None;
        }
        Some(r - self.prefix_deleted[k])
    }

    #[inline]
    fn inv_row(&self, new_r: u32) -> Option<u32> {
        if new_r >= MAX_ROWS {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = self.intervals.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let pre_deleted = self.prefix_deleted[mid];
            let interval_start_after = self.intervals[mid].0 - pre_deleted;
            if interval_start_after <= new_r {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let old = new_r.checked_add(self.prefix_deleted[lo])?;
        (old < MAX_ROWS && self.fwd_row(old) == Some(new_r)).then_some(old)
    }

    #[inline]
    fn inv_row_range(&self, r1: u32, r2: u32) -> Option<(u32, u32)> {
        if r1 > r2 || r1 >= MAX_ROWS {
            return None;
        }
        let r2 = r2.min(MAX_ROWS - 1);
        let pre_r1 = self.inv_row(r1)?;
        let pre_r2 = self.inv_row(r2).unwrap_or(MAX_ROWS - 1);
        (pre_r1 <= pre_r2).then_some((pre_r1, pre_r2))
    }

    #[inline]
    fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        if hi >= MAX_ROWS {
            return None;
        }
        let k_lo = self.intervals.partition_point(|&(start, _)| start <= lo);
        let first_surviving = if k_lo > 0 && lo <= self.intervals[k_lo - 1].1 {
            self.intervals[k_lo - 1].1.checked_add(1)?
        } else {
            lo
        };
        if first_surviving > hi {
            return None;
        }
        let k_hi = self.intervals.partition_point(|&(start, _)| start <= hi);
        let last_surviving = if k_hi > 0 && hi <= self.intervals[k_hi - 1].1 {
            self.intervals[k_hi - 1].0.checked_sub(1)?
        } else {
            hi
        };
        if first_surviving > last_surviving {
            return None;
        }
        Some((self.fwd_row(first_surviving)?, self.fwd_row(last_surviving)?))
    }

    fn rewrite_formula_for_source(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> Option<String> {
        if !crate::transform::formula_may_be_affected_from(
            formula,
            crate::refs::Axis::Row,
            self.min_at(),
        ) {
            return None;
        }
        let mentioned = extract_mentioned_rows(formula);
        let end_idx = mentioned
            .last()
            .map_or(0, |&max_r| self.intervals.partition_point(|&(lo, _)| lo <= max_r));
        let mut steps: Vec<(u32, u32)> = Vec::with_capacity(mentioned.len() * 2 + 1);
        let mut cur_idx = 0usize;
        for &r in &mentioned {
            if cur_idx >= end_idx {
                break;
            }
            let before_r =
                cur_idx + self.intervals[cur_idx..end_idx].partition_point(|&(_, hi)| hi < r);
            if before_r > cur_idx {
                let at = self.intervals[cur_idx].0;
                let n = self.prefix_deleted[before_r] - self.prefix_deleted[cur_idx];
                steps.push((at, n));
                cur_idx = before_r;
            }
            if cur_idx < end_idx && self.intervals[cur_idx].0 <= r && r <= self.intervals[cur_idx].1
            {
                let (lo, hi) = self.intervals[cur_idx];
                steps.push((lo, hi - lo + 1));
                cur_idx += 1;
            }
        }
        if cur_idx < end_idx {
            let at = self.intervals[cur_idx].0;
            let n = self.prefix_deleted[end_idx] - self.prefix_deleted[cur_idx];
            steps.push((at, n));
        }
        if steps.is_empty() {
            if !self.canonicalize_below_min {
                return None;
            }
            // Non-canonical spelling below `min_at` (e.g., `=sum(a1:a2)`, `=A001`, `=SUM(A3:A1)`,
            // `=sum(a:a)`) passed `formula_may_be_affected_from`; run one no-move pass at `min_at`
            // so compacted `DeleteRows` canonicalizes identically to sequential `shift_structural`.
            steps.push((self.min_at(), 1));
        }
        let mut cur = std::borrow::Cow::Borrowed(formula);
        let mut sh = crate::refs::Shift {
            axis: crate::refs::Axis::Row,
            at: self.min_at(),
            n: 1,
            delete: true,
            own_sheet: own_sheet.to_string(),
            target_sheet: target_sheet.to_string(),
            ..Default::default()
        };
        for &(at, n) in steps.iter().rev() {
            sh.at = at;
            sh.n = n;
            let next = crate::refs::rewrite_cell_for_source(&cur, &sh, biff8);
            if next != cur.as_ref() {
                cur = std::borrow::Cow::Owned(next);
            }
        }
        match cur {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s),
        }
    }
}

/// Sorted, strictly increasing pre-insert row insertion runs `[(at_0, n_0), ...]`,
/// equivalent to applying `InsertRows { at: at_i, n: n_i }` in descending `at` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InsertRowRuns {
    runs: Vec<(u32, u32)>,
    prefix_inserted: Vec<u32>,
    /// Only these columns move (`None` = whole rows), mirroring `structural::RowDeleteMap::band`.
    band: Option<(u32, u32)>,
}

impl InsertRowRuns {
    /// Blank runs that put every row deleted by `del` back where it was, inside `band` only.
    pub(crate) fn undoing(
        del: &crate::structural::RowDeleteMap,
        band: (u32, u32),
    ) -> Option<Self> {
        let runs: Vec<(u32, u32)> = del
            .intervals
            .iter()
            .zip(&del.prefix_deleted)
            .map(|(&(lo, hi), &removed)| (lo - removed, hi - lo + 1))
            .collect();
        Self::from_sorted_runs(&runs).map(|ins| Self { band: Some(band), ..ins })
    }

    /// Move the closed row span `[lo, hi]`, splitting it where blank rows are inserted inside.
    pub(crate) fn push_moved_spans(&self, mut lo: u32, hi: u32, out: &mut Vec<(u32, u32)>) {
        let mut next = self.runs.partition_point(|&(at, _)| at <= lo);
        while lo <= hi {
            let end = self.runs.get(next).map_or(hi, |&(at, _)| hi.min(at - 1));
            out.extend(self.map_range(lo, end));
            lo = end + 1;
            next += 1;
        }
    }

    fn from_sorted_runs(raw: &[(u32, u32)]) -> Option<Self> {
        let mut runs: Vec<(u32, u32)> = Vec::with_capacity(raw.len());
        for &(at, n) in raw {
            if n == 0 || at >= MAX_ROWS {
                continue;
            }
            if let Some(last) = runs.last_mut()
                && last.0 == at
            {
                last.1 = last.1.saturating_add(n);
            } else {
                runs.push((at, n));
            }
        }
        if runs.is_empty() {
            return None;
        }
        let mut prefix_inserted = Vec::with_capacity(runs.len() + 1);
        prefix_inserted.push(0);
        let mut acc = 0u32;
        for &(_, n) in &runs {
            acc = acc.saturating_add(n);
            prefix_inserted.push(acc);
        }
        Some(Self {
            runs,
            prefix_inserted,
            band: None,
        })
    }

    #[inline]
    pub(crate) fn min_at(&self) -> u32 {
        self.runs[0].0
    }

    /// Sorted old rows where the offset changes, ending with the first row pushed off the grid.
    pub(crate) fn cuts(&self) -> Vec<u32> {
        let total = self.prefix_inserted.last().copied().unwrap_or(0);
        let mut cuts: Vec<u32> = self.runs.iter().map(|&(at, _)| at).collect();
        cuts.push(MAX_ROWS.saturating_sub(total));
        cuts.sort_unstable();
        cuts
    }

    #[inline]
    pub(crate) fn fwd_row(&self, r: u32) -> Option<u32> {
        if r >= MAX_ROWS {
            return None;
        }
        let k = self.runs.partition_point(|&(at, _)| at <= r);
        r.checked_add(self.prefix_inserted[k])
            .filter(|&nr| nr < MAX_ROWS)
    }

    #[inline]
    pub(crate) fn inv_row(&self, new_r: u32) -> Option<u32> {
        if new_r >= MAX_ROWS {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = self.runs.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let start_after = self.runs[mid].0.saturating_add(self.prefix_inserted[mid]);
            if start_after <= new_r {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 0 {
            let prev_end_excl = self.runs[lo - 1]
                .0
                .saturating_add(self.prefix_inserted[lo]);
            if new_r < prev_end_excl {
                return None;
            }
        }
        Some(new_r - self.prefix_inserted[lo])
    }

    #[inline]
    fn inv_row_range(&self, r1: u32, r2: u32) -> Option<(u32, u32)> {
        if r1 > r2 || r1 >= MAX_ROWS {
            return None;
        }
        let r2 = r2.min(MAX_ROWS - 1);
        let count_le = |target: u32| -> usize {
            let mut lo = 0usize;
            let mut hi = self.runs.len();
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let start_after = self.runs[mid].0.saturating_add(self.prefix_inserted[mid]);
                if start_after <= target {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo
        };
        let lo1 = count_le(r1);
        let pre_r1 = if lo1 > 0 && r1 < self.runs[lo1 - 1].0.saturating_add(self.prefix_inserted[lo1])
        {
            self.runs[lo1 - 1].0
        } else {
            r1 - self.prefix_inserted[lo1]
        };
        let lo2 = count_le(r2);
        let pre_r2 = if lo2 > 0 && r2 < self.runs[lo2 - 1].0.saturating_add(self.prefix_inserted[lo2])
        {
            self.runs[lo2 - 1].0.checked_sub(1)?
        } else {
            r2 - self.prefix_inserted[lo2]
        };
        (pre_r1 <= pre_r2).then_some((pre_r1, pre_r2))
    }

    #[inline]
    pub(crate) fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        Some((self.fwd_row(lo)?, self.fwd_row(hi)?))
    }

    /// Coalesce runs that no row token in `formula` separates into ascending `(at, n)` steps.
    pub(crate) fn coalesced_steps_for(&self, formula: &str) -> Vec<(u32, u32)> {
        let mentioned = extract_mentioned_rows(formula);
        let end_idx = mentioned
            .last()
            .map_or(0, |&max_r| self.runs.partition_point(|&(at, _)| at <= max_r));
        let mut steps: Vec<(u32, u32)> = Vec::with_capacity(mentioned.len() + 1);
        let mut cur_idx = 0usize;
        for &r in &mentioned {
            if cur_idx >= end_idx {
                break;
            }
            let up_to_r = cur_idx + self.runs[cur_idx..end_idx].partition_point(|&(at, _)| at <= r);
            if up_to_r > cur_idx {
                let at = self.runs[cur_idx].0;
                let n = self.prefix_inserted[up_to_r] - self.prefix_inserted[cur_idx];
                steps.push((at, n));
                cur_idx = up_to_r;
            }
        }
        steps
    }

    pub(crate) fn rewrite_formula_for_source(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> Option<String> {
        if !crate::transform::formula_may_be_affected_from(
            formula,
            crate::refs::Axis::Row,
            self.min_at(),
        ) {
            return None;
        }
        let mut steps = self.coalesced_steps_for(formula);
        if steps.is_empty() {
            if self.band.is_some() {
                return None;
            }
            // Non-canonical spelling below `min_at` (e.g., `=sum(a1:a2)`, `=A001`, `=SUM(A3:A1)`,
            // `=sum(a:a)`) passed `formula_may_be_affected_from`; run one no-move pass at `min_at`
            // so compacted `InsertRows` canonicalizes identically to sequential `shift_structural`.
            steps.push((self.min_at(), 1));
        }
        let mut cur = std::borrow::Cow::Borrowed(formula);
        let mut sh = crate::refs::Shift {
            axis: crate::refs::Axis::Row,
            at: self.min_at(),
            n: 1,
            delete: false,
            col_filter: self.band,
            own_sheet: own_sheet.to_string(),
            target_sheet: target_sheet.to_string(),
            ..Default::default()
        };
        for &(at, n) in steps.iter().rev() {
            sh.at = at;
            sh.n = n;
            let next = crate::refs::rewrite_cell_for_source(&cur, &sh, biff8);
            if next != cur.as_ref() {
                cur = std::borrow::Cow::Owned(next);
            }
        }
        match cur {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s),
        }
    }
}

fn extract_mentioned_rows(formula: &str) -> Vec<u32> {
    let mut mentioned: Vec<u32> = Vec::new();
    let bytes = formula.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut val = 0u64;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                val = val.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
                i += 1;
            }
            if (1..=u64::from(MAX_ROWS)).contains(&val) {
                mentioned.push((val - 1) as u32);
            }
        } else {
            i += 1;
        }
    }
    mentioned.sort_unstable();
    mentioned.dedup();
    mentioned
}

#[derive(Clone, Debug)]
enum BatchSheetOp {
    Structural(crate::structural::Structural),
    DeleteRowIntervals(RowDeleteIntervals),
    InsertRowRuns(InsertRowRuns),
    /// Rows deleted (or put back) inside one column band. Whole-row maps treat it as identity.
    Band(Arc<crate::band_delete::BandMap>),
}

impl BatchSheetOp {
    #[inline]
    fn is_noop(&self) -> bool {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(S::InsertRows { at, n } | S::DeleteRows { at, n }) => {
                *n == 0 || *at >= MAX_ROWS
            }
            Self::Structural(S::InsertCols { at, n } | S::DeleteCols { at, n }) => {
                *n == 0 || *at >= MAX_COLS
            }
            Self::DeleteRowIntervals(d) => d.intervals.is_empty(),
            Self::InsertRowRuns(ins) => ins.runs.is_empty(),
            Self::Band(_) => false,
        }
    }

    #[inline]
    fn affects_rows(&self) -> bool {
        use crate::structural::Structural as S;
        matches!(
            self,
            Self::Structural(S::InsertRows { .. } | S::DeleteRows { .. })
                | Self::DeleteRowIntervals(_)
                | Self::InsertRowRuns(_)
                | Self::Band(_)
        )
    }

    #[inline]
    fn affects_cols(&self) -> bool {
        use crate::structural::Structural as S;
        matches!(
            self,
            Self::Structural(S::InsertCols { .. } | S::DeleteCols { .. })
        )
    }

    #[inline]
    fn min_at(&self) -> u32 {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(
                S::InsertRows { at, .. }
                | S::DeleteRows { at, .. }
                | S::InsertCols { at, .. }
                | S::DeleteCols { at, .. },
            ) => *at,
            Self::DeleteRowIntervals(d) => d.min_at(),
            Self::InsertRowRuns(ins) => ins.min_at(),
            Self::Band(map) => map.min_row(),
        }
    }

    #[inline]
    fn fwd_row(&self, r: u32) -> Option<u32> {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(S::InsertRows { at, n }) => {
                if r >= *at {
                    r.checked_add(*n).filter(|&nr| nr < MAX_ROWS)
                } else {
                    (r < MAX_ROWS).then_some(r)
                }
            }
            Self::Structural(S::DeleteRows { at, n }) => {
                if r >= MAX_ROWS {
                    None
                } else if r < *at {
                    Some(r)
                } else if r < at.saturating_add(*n) {
                    None
                } else {
                    Some(r - *n)
                }
            }
            Self::DeleteRowIntervals(d) => d.fwd_row(r),
            Self::InsertRowRuns(ins) => ins.fwd_row(r),
            Self::Structural(S::InsertCols { .. } | S::DeleteCols { .. }) | Self::Band(_) => Some(r),
        }
    }

    #[inline]
    fn fwd_col(&self, c: u32) -> Option<u32> {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(S::InsertCols { at, n }) => {
                if c >= *at {
                    c.checked_add(*n).filter(|&nc| nc < MAX_COLS)
                } else {
                    (c < MAX_COLS).then_some(c)
                }
            }
            Self::Structural(S::DeleteCols { at, n }) => {
                if c >= MAX_COLS {
                    None
                } else if c < *at {
                    Some(c)
                } else if c < at.saturating_add(*n) {
                    None
                } else {
                    Some(c - *n)
                }
            }
            _ => Some(c),
        }
    }

    #[inline]
    fn fwd_coord(&self, r: u32, c: u32) -> Option<(u32, u32)> {
        if let Self::Band(map) = self {
            map.map_coord(r, c)
        } else if self.affects_rows() {
            self.fwd_row(r).map(|nr| (nr, c))
        } else {
            self.fwd_col(c).map(|nc| (r, nc))
        }
    }

    #[inline]
    fn inv_coord(&self, r: u32, c: u32) -> Option<(u32, u32)> {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(S::InsertRows { at, n }) => {
                if r >= MAX_ROWS {
                    None
                } else if r < *at {
                    Some((r, c))
                } else if r < at.saturating_add(*n) {
                    None
                } else {
                    Some((r - *n, c))
                }
            }
            Self::Structural(S::DeleteRows { at, n }) => {
                if r >= MAX_ROWS {
                    None
                } else if r < *at {
                    Some((r, c))
                } else {
                    let old_r = r.checked_add(*n)?;
                    (old_r < MAX_ROWS).then_some((old_r, c))
                }
            }
            Self::Structural(S::InsertCols { at, n }) => {
                if c >= MAX_COLS {
                    None
                } else if c < *at {
                    Some((r, c))
                } else if c < at.saturating_add(*n) {
                    None
                } else {
                    Some((r, c - *n))
                }
            }
            Self::Structural(S::DeleteCols { at, n }) => {
                if c >= MAX_COLS {
                    None
                } else if c < *at {
                    Some((r, c))
                } else {
                    let old_c = c.checked_add(*n)?;
                    (old_c < MAX_COLS).then_some((r, old_c))
                }
            }
            Self::DeleteRowIntervals(d) => d.inv_row(r).map(|old_r| (old_r, c)),
            Self::InsertRowRuns(ins) => ins.inv_row(r).map(|old_r| (old_r, c)),
            Self::Band(map) => map.inv_coord(r, c),
        }
    }

    #[inline]
    fn inv_rect(&self, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
        use crate::structural::Structural as S;
        match self {
            Self::Structural(S::InsertRows { at, n }) => {
                let pre_r1 = if r1 < *at {
                    r1
                } else if r1 < at.saturating_add(*n) {
                    *at
                } else {
                    r1 - *n
                };
                let pre_r2 = if r2 < *at {
                    r2
                } else if r2 < at.saturating_add(*n) {
                    at.checked_sub(1)?
                } else {
                    r2 - *n
                };
                (pre_r1 <= pre_r2).then_some((pre_r1, c1, pre_r2, c2))
            }
            Self::Structural(S::DeleteRows { at, n }) => {
                let pre_r1 = if r1 < *at {
                    r1
                } else {
                    r1.checked_add(*n).filter(|&v| v < MAX_ROWS)?
                };
                let pre_r2 = if r2 < *at {
                    r2
                } else {
                    r2.saturating_add(*n).min(MAX_ROWS - 1)
                };
                (pre_r1 <= pre_r2).then_some((pre_r1, c1, pre_r2, c2))
            }
            Self::Structural(S::InsertCols { at, n }) => {
                let pre_c1 = if c1 < *at {
                    c1
                } else if c1 < at.saturating_add(*n) {
                    *at
                } else {
                    c1 - *n
                };
                let pre_c2 = if c2 < *at {
                    c2
                } else if c2 < at.saturating_add(*n) {
                    at.checked_sub(1)?
                } else {
                    c2 - *n
                };
                (pre_c1 <= pre_c2).then_some((r1, pre_c1, r2, pre_c2))
            }
            Self::Structural(S::DeleteCols { at, n }) => {
                let pre_c1 = if c1 < *at {
                    c1
                } else {
                    c1.checked_add(*n).filter(|&v| v < MAX_COLS)?
                };
                let pre_c2 = if c2 < *at {
                    c2
                } else {
                    c2.saturating_add(*n).min(MAX_COLS - 1)
                };
                (pre_c1 <= pre_c2).then_some((r1, pre_c1, r2, pre_c2))
            }
            Self::DeleteRowIntervals(d) => {
                let (pre_r1, pre_r2) = d.inv_row_range(r1, r2)?;
                Some((pre_r1, c1, pre_r2, c2))
            }
            Self::InsertRowRuns(ins) => {
                let (pre_r1, pre_r2) = ins.inv_row_range(r1, r2)?;
                Some((pre_r1, c1, pre_r2, c2))
            }
            // Columns inside and outside the band move differently, so cover both.
            Self::Band(_) => Some((0, c1, MAX_ROWS - 1, c2)),
        }
    }

    #[inline]
    fn map_merge_rect(
        &self,
        rect @ (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        match self {
            Self::Structural(op) => op.shift_merge_rect(rect),
            Self::DeleteRowIntervals(d) => {
                let (a, b) = d.map_range(r1, r2)?;
                (b > a || c2 > c1).then_some((a, c1, b, c2))
            }
            Self::InsertRowRuns(ins) => {
                let (nr1, nr2) = ins.map_range(r1, r2)?;
                (nr2 > nr1 || c2 > c1).then_some((nr1, c1, nr2, c2))
            }
            Self::Band(map) => map.map_merge(rect),
        }
    }

    fn rewrite_formula(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> Option<String> {
        match self {
            Self::Structural(op) => {
                let (axis, at) = match *op {
                    crate::structural::Structural::InsertRows { at, .. }
                    | crate::structural::Structural::DeleteRows { at, .. } => {
                        (crate::refs::Axis::Row, at)
                    }
                    crate::structural::Structural::InsertCols { at, .. }
                    | crate::structural::Structural::DeleteCols { at, .. } => {
                        (crate::refs::Axis::Col, at)
                    }
                };
                if !crate::transform::formula_may_be_affected_from(formula, axis, at) {
                    return None;
                }
                let mut shift = op.reference_shift();
                shift.own_sheet = own_sheet.to_string();
                shift.target_sheet = target_sheet.to_string();
                let rewritten = crate::refs::rewrite_cell_for_source(formula, &shift, biff8);
                (rewritten != formula).then_some(rewritten)
            }
            Self::DeleteRowIntervals(d) => {
                d.rewrite_formula_for_source(formula, own_sheet, target_sheet, biff8)
            }
            Self::InsertRowRuns(ins) => {
                ins.rewrite_formula_for_source(formula, own_sheet, target_sheet, biff8)
            }
            Self::Band(map) => map.rewrite_formula(formula, own_sheet, target_sheet, biff8),
        }
    }
}

/// Compact `steps` into a minimal sequence of `BatchSheetOp`s by fusing consecutive descending
/// `DeleteRows` into a single `RowDeleteIntervals` and consecutive descending `InsertRows`
/// into a single `InsertRowRuns`.
fn compact_structural_steps(steps: &[crate::structural::Structural]) -> Vec<BatchSheetOp> {
    use crate::structural::Structural as S;
    let mut out: Vec<BatchSheetOp> = Vec::new();
    let mut i = 0usize;
    while i < steps.len() {
        let op = &steps[i];
        match *op {
            S::DeleteRows { at, n } if n > 0 && at < MAX_ROWS => {
                let mut j = i + 1;
                let mut prev_min = at;
                while j < steps.len() {
                    if let S::DeleteRows { at: a2, n: n2 } = steps[j]
                        && n2 > 0
                        && a2.saturating_add(n2) <= prev_min
                    {
                        prev_min = a2;
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j - i >= 2 {
                    let raw: Vec<(u32, u32)> = steps[i..j]
                        .iter()
                        .rev()
                        .filter_map(|s| match *s {
                            S::DeleteRows { at: a, n: cnt } if cnt > 0 && a < MAX_ROWS => {
                                Some((a, a.saturating_add(cnt - 1).min(MAX_ROWS - 1)))
                            }
                            _ => None,
                        })
                        .collect();
                    if let Some(del) = RowDeleteIntervals::from_intervals_with_canonicalize(&raw, true) {
                        out.push(BatchSheetOp::DeleteRowIntervals(del));
                    }
                    i = j;
                } else {
                    out.push(BatchSheetOp::Structural(op.clone()));
                    i += 1;
                }
            }
            S::InsertRows { at, n } if n > 0 && at < MAX_ROWS => {
                let mut j = i + 1;
                let mut prev_min = at;
                while j < steps.len() {
                    if let S::InsertRows { at: a2, n: n2 } = steps[j]
                        && n2 > 0
                        && a2 <= prev_min
                    {
                        prev_min = a2;
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j - i >= 2 {
                    let raw: Vec<(u32, u32)> = steps[i..j]
                        .iter()
                        .rev()
                        .filter_map(|s| match *s {
                            S::InsertRows { at: a, n: cnt } if cnt > 0 && a < MAX_ROWS => {
                                Some((a, cnt))
                            }
                            _ => None,
                        })
                        .collect();
                    if let Some(ins) = InsertRowRuns::from_sorted_runs(&raw) {
                        out.push(BatchSheetOp::InsertRowRuns(ins));
                    }
                    i = j;
                } else {
                    out.push(BatchSheetOp::Structural(op.clone()));
                    i += 1;
                }
            }
            _ => {
                let wrapped = BatchSheetOp::Structural(op.clone());
                if !wrapped.is_noop() {
                    out.push(wrapped);
                }
                i += 1;
            }
        }
    }
    out
}

/// Compact, single-pass batch of structural operations on one sheet.
/// Fuses descending `DeleteRows` (`DeleteRowIntervals` / `Subtotal`) and descending `InsertRows`
/// (`Subtotal`) so host shadow maps, locks, merges, cursors, watermarks, and `BaselineBook`
/// process `K`-step batches in one pass instead of `O(K * N)`.
#[derive(Clone, Debug)]
pub struct StructuralBatch {
    ops: Vec<BatchSheetOp>,
}

impl StructuralBatch {
    pub fn from_structural(op: &crate::structural::Structural) -> Self {
        let wrapped = BatchSheetOp::Structural(op.clone());
        if wrapped.is_noop() {
            Self { ops: Vec::new() }
        } else {
            Self { ops: vec![wrapped] }
        }
    }

    pub fn from_steps(steps: &[crate::structural::Structural]) -> Self {
        Self {
            ops: compact_structural_steps(steps),
        }
    }

    pub fn from_delete_row_intervals(intervals: &[(u32, u32)]) -> Self {
        match RowDeleteIntervals::from_intervals(intervals) {
            Some(del) => Self {
                ops: vec![BatchSheetOp::DeleteRowIntervals(del)],
            },
            None => Self { ops: Vec::new() },
        }
    }

    /// Multi-block cell deletion with the cells below moving up (`forward`), or its inverse.
    pub fn from_band_rows(bands: &[crate::band_delete::BandRowIntervals], forward: bool) -> Self {
        Self {
            ops: bands
                .iter()
                .filter_map(|band| crate::band_delete::BandMap::new(band, forward))
                .map(|map| BatchSheetOp::Band(Arc::new(map)))
                .collect(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[inline]
    pub fn has_row_ops(&self) -> bool {
        self.ops.iter().any(BatchSheetOp::affects_rows)
    }

    #[inline]
    pub fn has_col_ops(&self) -> bool {
        self.ops.iter().any(BatchSheetOp::affects_cols)
    }

    #[inline]
    pub fn min_row_at(&self) -> Option<u32> {
        self.ops
            .iter()
            .filter(|op| op.affects_rows())
            .map(BatchSheetOp::min_at)
            .min()
    }

    #[inline]
    pub fn min_col_at(&self) -> Option<u32> {
        self.ops
            .iter()
            .filter(|op| op.affects_cols())
            .map(BatchSheetOp::min_at)
            .min()
    }

    #[inline]
    pub fn map_row(&self, mut r: u32) -> Option<u32> {
        for op in &self.ops {
            if op.affects_rows() {
                r = op.fwd_row(r)?;
            }
        }
        Some(r)
    }

    #[inline]
    pub fn map_col(&self, mut c: u32) -> Option<u32> {
        for op in &self.ops {
            if op.affects_cols() {
                c = op.fwd_col(c)?;
            }
        }
        Some(c)
    }

    #[inline]
    pub fn map_coord(&self, mut r: u32, mut c: u32) -> Option<(u32, u32)> {
        for op in &self.ops {
            (r, c) = op.fwd_coord(r, c)?;
        }
        Some((r, c))
    }

    #[inline]
    pub fn map_merge_rect(
        &self,
        mut rect: (u32, u32, u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        for op in &self.ops {
            rect = op.map_merge_rect(rect)?;
        }
        Some(rect)
    }

    /// Shift/delete sorted non-overlapping inclusive axis spans `(lo, hi, val)` in `O(|spans| * |ops|)`
    /// without ever expanding spans into individual indices.
    pub fn map_axis_spans<T: Clone + PartialEq>(
        &self,
        is_row: bool,
        mut spans: Vec<(u32, u32, T)>,
    ) -> Vec<(u32, u32, T)> {
        let limit = if is_row { MAX_ROWS } else { MAX_COLS };
        for op in &self.ops {
            if spans.is_empty() {
                break;
            }
            match op {
                BatchSheetOp::Structural(s) => {
                    use crate::structural::Structural as S;
                    let (at, n, delete) = match (is_row, s) {
                        (true, &S::InsertRows { at, n }) => (at, n, false),
                        (true, &S::DeleteRows { at, n }) => (at, n, true),
                        (false, &S::InsertCols { at, n }) => (at, n, false),
                        (false, &S::DeleteCols { at, n }) => (at, n, true),
                        _ => continue,
                    };
                    if n == 0 {
                        continue;
                    }
                    let mut next: Vec<(u32, u32, T)> = Vec::with_capacity(spans.len() + 1);
                    for (lo, hi, val) in spans {
                        if !delete {
                            if hi < at {
                                next.push((lo, hi, val));
                            } else if lo >= at {
                                if let Some(nlo) = lo.checked_add(n)
                                    && nlo < limit
                                {
                                    let nhi = hi.saturating_add(n).min(limit - 1);
                                    next.push((nlo, nhi, val));
                                }
                            } else {
                                next.push((lo, at - 1, val.clone()));
                                if let Some(nlo) = at.checked_add(n)
                                    && nlo < limit
                                {
                                    let nhi = hi.saturating_add(n).min(limit - 1);
                                    next.push((nlo, nhi, val));
                                }
                            }
                        } else {
                            let del_end = at.saturating_add(n);
                            if hi < at {
                                next.push((lo, hi, val));
                            } else if lo >= del_end {
                                next.push((lo - n, hi - n, val));
                            } else {
                                if lo < at {
                                    next.push((lo, at - 1, val.clone()));
                                }
                                if hi >= del_end {
                                    next.push((at, hi - n, val));
                                }
                            }
                        }
                    }
                    spans = next;
                }
                BatchSheetOp::DeleteRowIntervals(del) if is_row => {
                    let mut next: Vec<(u32, u32, T)> = Vec::with_capacity(spans.len());
                    for (mut lo, hi, val) in spans {
                        // Walk deleted intervals intersecting `[lo, hi]` in O(|spans| + |intervals|).
                        let mut di = del.intervals.partition_point(|&(_, de)| de < lo);
                        let mut prefix_removed = del.prefix_deleted[di];
                        while lo <= hi && di < del.intervals.len() {
                            let (ds, de) = del.intervals[di];
                            if ds > hi {
                                break;
                            }
                            if lo < ds {
                                let seg_hi = ds - 1;
                                next.push((lo - prefix_removed, seg_hi - prefix_removed, val.clone()));
                            }
                            prefix_removed = del.prefix_deleted[di + 1];
                            let Some(after) = de.checked_add(1) else {
                                lo = u32::MAX;
                                break;
                            };
                            lo = after;
                            di += 1;
                        }
                        if lo <= hi {
                            next.push((lo - prefix_removed, hi - prefix_removed, val));
                        }
                    }
                    spans = next;
                }
                BatchSheetOp::InsertRowRuns(ins) if is_row => {
                    let mut next: Vec<(u32, u32, T)> = Vec::with_capacity(spans.len());
                    for (mut lo, hi, val) in spans {
                        let mut ri = ins.runs.partition_point(|&(at, _)| at <= lo);
                        let mut shift = ins.prefix_inserted[ri];
                        while lo <= hi && ri < ins.runs.len() {
                            let (at, _) = ins.runs[ri];
                            if at > hi {
                                break;
                            }
                            if lo < at {
                                if let Some(nlo) = lo.checked_add(shift)
                                    && nlo < MAX_ROWS
                                {
                                    let nhi = (at - 1).saturating_add(shift).min(MAX_ROWS - 1);
                                    if nlo <= nhi {
                                        next.push((nlo, nhi, val.clone()));
                                    }
                                }
                                lo = at;
                            }
                            shift = ins.prefix_inserted[ri + 1];
                            ri += 1;
                        }
                        if lo <= hi
                            && let Some(nlo) = lo.checked_add(shift)
                            && nlo < MAX_ROWS
                        {
                            let nhi = hi.saturating_add(shift).min(MAX_ROWS - 1);
                            if nlo <= nhi {
                                next.push((nlo, nhi, val));
                            }
                        }
                    }
                    spans = next;
                }
                BatchSheetOp::DeleteRowIntervals(_) | BatchSheetOp::InsertRowRuns(_) => {}
                // Row and column formats belong to whole rows, so a band never moves them.
                BatchSheetOp::Band(_) => continue,
            }
            // Coalesce adjacent equal spans after each op.
            let mut merged: Vec<(u32, u32, T)> = Vec::with_capacity(spans.len());
            for (lo, hi, val) in spans {
                if let Some(last) = merged.last_mut()
                    && last.2 == val
                    && last.1.checked_add(1) == Some(lo)
                {
                    last.1 = hi;
                } else {
                    merged.push((lo, hi, val));
                }
            }
            spans = merged;
        }
        spans
    }

    pub fn rewrite_formula(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> Option<String> {
        if self.ops.is_empty() {
            return None;
        }
        let mut cur = std::borrow::Cow::Borrowed(formula);
        for op in &self.ops {
            if let Some(next) = op.rewrite_formula(&cur, own_sheet, target_sheet, biff8) {
                cur = std::borrow::Cow::Owned(next);
            }
        }
        match cur {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s),
        }
    }

    pub fn shift_coord_set(&self, coords: &mut BTreeSet<(usize, u32, u32)>, sheet: usize) {
        if self.ops.is_empty() || coords.is_empty() {
            return;
        }
        let mut moved = Vec::new();
        let mut extract = |set: &mut BTreeSet<(usize, u32, u32)>, first, last| {
            for (_, r, c) in set.extract_if(first..=last, |_| true) {
                if let Some((nr, nc)) = self.map_coord(r, c) {
                    moved.push((sheet, nr, nc));
                }
            }
        };
        let has_rows = self.has_row_ops();
        let has_cols = self.has_col_ops();
        if has_rows && !has_cols {
            let min_r = self.min_row_at().unwrap_or(0);
            extract(coords, (sheet, min_r, 0), (sheet, u32::MAX, u32::MAX));
        } else if !has_rows && has_cols {
            let min_c = self.min_col_at().unwrap_or(0);
            if min_c == 0 {
                extract(coords, (sheet, 0, 0), (sheet, u32::MAX, u32::MAX));
            } else {
                let mut start = 0u32;
                while let Some(&(_, row, _)) = coords
                    .range((sheet, start, 0)..=(sheet, u32::MAX, u32::MAX))
                    .next()
                {
                    extract(coords, (sheet, row, min_c), (sheet, row, u32::MAX));
                    let Some(next) = row.checked_add(1) else {
                        break;
                    };
                    start = next;
                }
            }
        } else {
            extract(coords, (sheet, 0, 0), (sheet, u32::MAX, u32::MAX));
        }
        coords.extend(moved);
    }
}

#[derive(Clone, Debug)]
struct PendingBaselineOp {
    sheet: usize,
    op: BatchSheetOp,
}

fn compact_pending_baseline_ops(pending: &mut Vec<PendingBaselineOp>) {
    use crate::structural::Structural as S;
    if pending.len() < 2 {
        return;
    }
    let old = std::mem::take(pending);
    let mut out: Vec<PendingBaselineOp> = Vec::with_capacity(old.len());
    let mut i = 0usize;
    while i < old.len() {
        let sheet = old[i].sheet;
        // 1. Try compacting a descending run of DeleteRowIntervals / DeleteRows on `sheet`.
        if matches!(
            old[i].op,
            BatchSheetOp::DeleteRowIntervals(_)
                | BatchSheetOp::Structural(S::DeleteRows { .. })
        ) {
            let mut j = i + 1;
            let mut prev_min = old[i].op.min_at();
            while j < old.len() && old[j].sheet == sheet {
                match &old[j].op {
                    BatchSheetOp::Structural(S::DeleteRows { at, n })
                        if *n > 0 && at.saturating_add(*n) <= prev_min =>
                    {
                        prev_min = *at;
                        j += 1;
                    }
                    BatchSheetOp::DeleteRowIntervals(d)
                        if d.intervals
                            .last()
                            .is_some_and(|&(_, hi)| hi < prev_min) =>
                    {
                        prev_min = d.min_at();
                        j += 1;
                    }
                    _ => break,
                }
            }
            if j - i >= 2 {
                let mut raw: Vec<(u32, u32)> = Vec::new();
                let mut canonicalize_below_min = false;
                for item in &old[i..j] {
                    match &item.op {
                        BatchSheetOp::Structural(S::DeleteRows { at, n })
                            if *n > 0 && *at < MAX_ROWS =>
                        {
                            raw.push((*at, at.saturating_add(*n - 1).min(MAX_ROWS - 1)));
                            canonicalize_below_min = true;
                        }
                        BatchSheetOp::DeleteRowIntervals(d) => {
                            raw.extend_from_slice(&d.intervals);
                            canonicalize_below_min |= d.canonicalize_below_min;
                        }
                        _ => {}
                    }
                }
                if let Some(del) =
                    RowDeleteIntervals::from_intervals_with_canonicalize(&raw, canonicalize_below_min)
                {
                    out.push(PendingBaselineOp {
                        sheet,
                        op: BatchSheetOp::DeleteRowIntervals(del),
                    });
                }
                i = j;
                continue;
            }
        }
        // 2. Try compacting a descending run of InsertRowRuns / InsertRows on `sheet`.
        if matches!(
            old[i].op,
            BatchSheetOp::InsertRowRuns(_)
                | BatchSheetOp::Structural(S::InsertRows { .. })
        ) {
            let mut j = i + 1;
            let mut prev_min = old[i].op.min_at();
            while j < old.len() && old[j].sheet == sheet {
                match &old[j].op {
                    BatchSheetOp::Structural(S::InsertRows { at, n })
                        if *n > 0 && *at <= prev_min =>
                    {
                        prev_min = *at;
                        j += 1;
                    }
                    BatchSheetOp::InsertRowRuns(ins)
                        if ins.runs.last().is_some_and(|&(a, _)| a <= prev_min) =>
                    {
                        prev_min = ins.min_at();
                        j += 1;
                    }
                    _ => break,
                }
            }
            if j - i >= 2 {
                let mut raw: Vec<(u32, u32)> = Vec::new();
                for item in old[i..j].iter().rev() {
                    match &item.op {
                        BatchSheetOp::Structural(S::InsertRows { at, n })
                            if *n > 0 && *at < MAX_ROWS =>
                        {
                            raw.push((*at, *n));
                        }
                        BatchSheetOp::InsertRowRuns(ins) => {
                            raw.extend_from_slice(&ins.runs);
                        }
                        _ => {}
                    }
                }
                raw.sort_unstable_by_key(|&(at, _)| at);
                if let Some(ins) = InsertRowRuns::from_sorted_runs(&raw) {
                    out.push(PendingBaselineOp {
                        sheet,
                        op: BatchSheetOp::InsertRowRuns(ins),
                    });
                }
                i = j;
                continue;
            }
        }
        out.push(old[i].clone());
        i += 1;
    }
    *pending = out;
}

fn rewrite_formula_through_pending(
    formula: &str,
    own_sheet_idx: usize,
    own_name: &str,
    sheet_names: &[String],
    pending: &[PendingBaselineOp],
    biff8: bool,
) -> Option<String> {
    if pending.is_empty() {
        return None;
    }
    let mut cur = std::borrow::Cow::Borrowed(formula);
    for p in pending {
        if p.sheet != own_sheet_idx && !cur.contains('!') {
            continue;
        }
        let Some(target_name) = sheet_names.get(p.sheet) else {
            continue;
        };
        if let Some(next) = p.op.rewrite_formula(&cur, own_name, target_name, biff8) {
            cur = std::borrow::Cow::Owned(next);
        }
    }
    match cur {
        std::borrow::Cow::Borrowed(_) => None,
        std::borrow::Cow::Owned(s) => Some(s),
    }
}

/// Sentinel `site` stamped on post-save compacted [`BaselineBook`] instances so local peer
/// sites never invert equal-timestamp `(ts, site)` LWW tiebreaks and joining guests can identify
/// compacted baseline cells to preserve zero-overlay joins.
pub const COMPACTED_BASELINE_SITE: u32 = u32::MAX;

/// A member folds its own log independently of the host. Only the host may raise the room's
/// timestamp floor. Retain the actual winner for each folded edit on a member, using the last
/// snapshot stamp for cells which have not been edited since joining.
#[derive(Clone, Debug)]
struct GuestStamps {
    seed: (u64, u32),
    edits: BTreeMap<(usize, u32, u32), (u64, u32)>,
}

/// 宿主开房时的零拷贝 CoW 基准工作簿快照（基于 `Sheet::search_snapshot` 列块共享）
#[derive(Clone, Debug)]
pub struct BaselineBook {
    pub site: u32,
    /// Authoritative logical timestamp floor of cells stored in this baseline (`1` on initial
    /// seed; `saved_clock.max(1)` after post-save compaction so delayed stale ops cannot overwrite
    /// compacted cells).
    pub base_ts: u64,
    /// Monotonic post-save compaction floor (`0` on initial seed; `cutoff_clock` after post-save
    /// compaction). The host rejects any op with `op.ts <= compacted_floor_ts`, even for empty or
    /// deleted coordinates, so compaction never resurrects deleted cells, and tells the author.
    /// Members keep tombstones instead and accept whatever the host relays.
    pub compacted_floor_ts: u64,
    pub sheets: Vec<Sheet>,
    pub styles: Arc<crate::style::StyleTable>,
    /// Source grid for rewriting formulas in the room snapshot, never sent as a capability.
    pub biff8: bool,
    /// Last authors of cells whose edits a save folded into this baseline.
    writers: Arc<CellWriters>,
    guest_stamps: Option<Arc<GuestStamps>>,
    /// Deferred structural ops (inverse-mapped on reads; materialized in one fused pass on demand).
    pending_structural: Vec<PendingBaselineOp>,
}

impl BaselineBook {
    pub fn from_workbook(site: u32, wb: &crate::model::Workbook) -> Self {
        Self::from_workbook_at(site, wb, 1)
    }

    pub fn from_workbook_at(site: u32, wb: &crate::model::Workbook, base_ts: u64) -> Self {
        let is_compacted = base_ts > 1;
        Self {
            site: if is_compacted {
                COMPACTED_BASELINE_SITE
            } else {
                site
            },
            base_ts: base_ts.max(1),
            compacted_floor_ts: if is_compacted { base_ts } else { 0 },
            sheets: wb.sheets.iter().map(Sheet::search_snapshot).collect(),
            styles: Arc::new(wb.styles.clone()),
            biff8: wb.biff8_source.is_some(),
            writers: Default::default(),
            guest_stamps: None,
            pending_structural: Vec::new(),
        }
    }

    /// Construct a post-save compacted baseline at `cutoff_clock`, enforcing both the deleted-cell
    /// floor (`compacted_floor_ts`) and [`COMPACTED_BASELINE_SITE`] tiebreak protection.
    pub fn compacted_from_workbook(wb: &crate::model::Workbook, cutoff_clock: u64) -> Self {
        let floor = cutoff_clock.max(1);
        Self {
            site: COMPACTED_BASELINE_SITE,
            base_ts: floor,
            compacted_floor_ts: floor,
            sheets: wb.sheets.iter().map(Sheet::search_snapshot).collect(),
            styles: Arc::new(wb.styles.clone()),
            biff8: wb.biff8_source.is_some(),
            writers: Default::default(),
            guest_stamps: None,
            pending_structural: Vec::new(),
        }
    }

    /// Take over the authors known to `prev` and those of the edits this baseline replaces.
    pub fn keep_writers<'a>(
        &mut self,
        prev: Option<&Self>,
        folded: impl Iterator<Item = (&'a (usize, u32, u32), &'a Arc<Op>)>,
    ) {
        if let Some(prev) = prev {
            self.writers = Arc::clone(&prev.writers);
        }
        Arc::make_mut(&mut self.writers).record(folded.map(|(&key, op)| (key, op.site)));
    }

    pub fn writers(&self) -> &CellWriters {
        &self.writers
    }

    fn move_writers(&mut self, sheet: usize, map: impl Fn(u32, u32) -> Option<(u32, u32)>) {
        if let Some(stamps) = &mut self.guest_stamps {
            let edits = &mut Arc::make_mut(stamps).edits;
            let moved: Vec<_> = edits
                .extract_if((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX), |_, _| true)
                .filter_map(|((s, r, c), stamp)| map(r, c).map(|(r, c)| ((s, r, c), stamp)))
                .collect();
            edits.extend(moved);
        }
        if !self.writers.is_empty() {
            Arc::make_mut(&mut self.writers).map(sheet, map);
        }
    }

    fn move_writer_sheets(&mut self, map: impl Fn(usize) -> Option<usize>) {
        if let Some(stamps) = &mut self.guest_stamps {
            let edits = &mut Arc::make_mut(stamps).edits;
            *edits = std::mem::take(edits)
                .into_iter()
                .filter_map(|((s, r, c), stamp)| Some(((map(s)?, r, c), stamp)))
                .collect();
        }
        if !self.writers.is_empty() {
            Arc::make_mut(&mut self.writers).map_sheets(map);
        }
    }

    fn stamp(&self, key: (usize, u32, u32)) -> (u64, u32) {
        self.guest_stamps.as_ref().map_or((self.base_ts, self.site), |stamps| {
            stamps.edits.get(&key).copied().unwrap_or(stamps.seed)
        })
    }

    /// Returns `true` if `op` beats this baseline under LWW semantics (single source of truth
    /// shared by `Peer::apply_shared` and host shadow-grid ingestion).
    #[inline]
    pub fn op_beats_baseline(&self, op: &Op) -> bool {
        !(self.compacted_floor_ts > 0 && op.ts <= self.compacted_floor_ts)
            && self.op_beats_baseline_with_removed(op, false)
    }

    /// The rule for a member's own replica. The host has already judged what reaches it, and
    /// compaction keeps the marks of cleared cells, so an old timestamp alone is no reason to
    /// refuse a write to a blank cell: every other member has it. Accounts for explicit removals
    /// (`CellOps::removed_baseline`, e.g. from host lease rollback).
    #[inline]
    pub fn op_beats_baseline_with_removed(&self, op: &Op, removed_from_baseline: bool) -> bool {
        if !removed_from_baseline
            && (op.ts, op.site) <= self.stamp((op.sheet, op.row, op.col))
            && self.has_cell(op.sheet, op.row, op.col)
        {
            return false;
        }
        true
    }

    /// Returns `true` if a full-snapshot `Op` originated directly from a `BaselineBook`
    /// (either initial seed `ts <= 1` or post-save compacted baseline `site == COMPACTED_BASELINE_SITE`),
    /// allowing joining guests to install it directly into their baseline with zero overlay bloat.
    #[inline]
    pub fn is_baseline_snapshot_op(op: &Op) -> bool {
        op.ts <= 1 || op.site == COMPACTED_BASELINE_SITE
    }

    #[inline]
    pub fn sheet_count(&self) -> usize {
        self.sheets.len()
    }

    #[inline]
    pub fn has_pending_structural(&self) -> bool {
        !self.pending_structural.is_empty()
    }

    #[inline]
    pub fn pending_structural_len(&self) -> usize {
        self.pending_structural.len()
    }

    #[inline]
    fn inverse_map_coord(&self, sheet: usize, mut row: u32, mut col: u32) -> Option<(u32, u32)> {
        if self.pending_structural.is_empty() {
            return Some((row, col));
        }
        for p in self.pending_structural.iter().rev() {
            if p.sheet == sheet {
                (row, col) = p.op.inv_coord(row, col)?;
            }
        }
        Some((row, col))
    }

    #[inline]
    fn forward_map_coord(&self, sheet: usize, mut row: u32, mut col: u32) -> Option<(u32, u32)> {
        if self.pending_structural.is_empty() {
            return Some((row, col));
        }
        for p in &self.pending_structural {
            if p.sheet == sheet {
                (row, col) = p.op.fwd_coord(row, col)?;
            }
        }
        Some((row, col))
    }

    fn inverse_map_rect(
        &self,
        sheet: usize,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        if r1 > r2 || c1 > c2 || r1 >= MAX_ROWS || c1 >= MAX_COLS {
            return None;
        }
        let mut rect = (r1, c1, r2.min(MAX_ROWS - 1), c2.min(MAX_COLS - 1));
        for p in self.pending_structural.iter().rev() {
            if p.sheet == sheet {
                rect = p.op.inv_rect(rect)?;
            }
        }
        Some(rect)
    }

    fn rewrite_formula_for_pending(&self, sheet: usize, formula: &str) -> Option<String> {
        if self.pending_structural.is_empty() {
            return None;
        }
        let own_name = self.sheets.get(sheet)?.name.as_str();
        let mut cur = std::borrow::Cow::Borrowed(formula);
        for p in &self.pending_structural {
            if p.sheet != sheet && !cur.contains('!') {
                continue;
            }
            let Some(target_name) = self.sheets.get(p.sheet).map(|s| s.name.as_str()) else {
                continue;
            };
            if let Some(next) = p.op.rewrite_formula(&cur, own_name, target_name, self.biff8) {
                cur = std::borrow::Cow::Owned(next);
            }
        }
        match cur {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s),
        }
    }

    /// Flush all queued structural operations into `self.sheets` in ONE fused pass per sheet
    /// (no `styles.diff_into_journal`, no `cleared` journal, no `rewrite_sheet_cf_dv`, parallel formula rewrite).
    pub fn materialize(&mut self) {
        if self.pending_structural.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_structural);
        let sheet_names: Vec<String> = self.sheets.iter().map(|s| s.name.clone()).collect();

        // Phase 1: Fused coordinate + style remap per affected sheet (at most 1 row pass + 1 col pass).
        for si in 0..self.sheets.len() {
            let row_ops: Vec<&BatchSheetOp> = pending
                .iter()
                .filter(|p| p.sheet == si && p.op.affects_rows())
                .map(|p| &p.op)
                .collect();
            if !row_ops.is_empty() {
                let min_row_at = row_ops.iter().map(|op| op.min_at()).min().unwrap();
                let map_row = |r: u32| -> Option<u32> {
                    let mut cur = r;
                    for op in &row_ops {
                        cur = op.fwd_row(cur)?;
                    }
                    Some(cur)
                };
                let sh = &mut self.sheets[si];
                sh.remap_cell_axis_no_journal(true, min_row_at, map_row);
                if !sh.row_styles.is_empty() {
                    use crate::structural::Structural as S;
                    for op in &row_ops {
                        match op {
                            BatchSheetOp::Structural(S::InsertRows { at, n }) => {
                                sh.row_styles.shift_axis_bounded(*at, *n, false, MAX_ROWS);
                            }
                            BatchSheetOp::Structural(S::DeleteRows { at, n }) => {
                                sh.row_styles.shift_axis_bounded(*at, *n, true, MAX_ROWS);
                            }
                            BatchSheetOp::DeleteRowIntervals(d) => {
                                sh.row_styles
                                    .shift_delete_intervals_bounded(&d.intervals, MAX_ROWS);
                            }
                            BatchSheetOp::InsertRowRuns(ins) => {
                                sh.row_styles.remap_insertions(|r| ins.fwd_row(r));
                            }
                            BatchSheetOp::Structural(S::InsertCols { .. } | S::DeleteCols { .. })
                            | BatchSheetOp::Band(_) => {}
                        }
                    }
                }
            }

            let col_ops: Vec<&BatchSheetOp> = pending
                .iter()
                .filter(|p| p.sheet == si && p.op.affects_cols())
                .map(|p| &p.op)
                .collect();
            if !col_ops.is_empty() {
                let min_col_at = col_ops.iter().map(|op| op.min_at()).min().unwrap();
                let map_col = |c: u32| -> Option<u32> {
                    let mut cur = c;
                    for op in &col_ops {
                        cur = op.fwd_col(cur)?;
                    }
                    Some(cur)
                };
                let sh = &mut self.sheets[si];
                sh.remap_cell_axis_no_journal(false, min_col_at, map_col);
                if !sh.col_styles.is_empty() {
                    use crate::structural::Structural as S;
                    for op in &col_ops {
                        match op {
                            BatchSheetOp::Structural(S::InsertCols { at, n }) => {
                                sh.col_styles.shift_axis_bounded(*at, *n, false, MAX_COLS);
                            }
                            BatchSheetOp::Structural(S::DeleteCols { at, n }) => {
                                sh.col_styles.shift_axis_bounded(*at, *n, true, MAX_COLS);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // Phase 2: Fused single parallel formula pass per sheet across all pending ops in order.
        let biff8 = self.biff8;
        let single_target = {
            let first = pending[0].sheet;
            pending.iter().all(|p| p.sheet == first).then_some(first)
        };
        for (si, sh) in self.sheets.iter_mut().enumerate() {
            let own_name = &sheet_names[si];
            let has_self_op = pending.iter().any(|p| p.sheet == si);
            let foreign_sheet = single_target
                .filter(|&t| t != si)
                .and_then(|t| sheet_names.get(t).map(String::as_str));
            let changed = sh.cells_mut().rewrite_formulas_parallel(foreign_sheet, |old| {
                if !has_self_op && !old.contains('!') {
                    return None;
                }
                rewrite_formula_through_pending(old, si, own_name, &sheet_names, &pending, biff8)
                    .map(Arc::from)
            });
            sh.edited |= changed;
        }
    }

    fn maybe_compact_or_materialize(&mut self) {
        if self.pending_structural.len() > BASELINE_PENDING_STRUCTURAL_CAP {
            compact_pending_baseline_ops(&mut self.pending_structural);
            if self.pending_structural.len() > BASELINE_PENDING_STRUCTURAL_CAP {
                self.materialize();
            }
        }
    }

    pub fn has_cell(&self, sheet: usize, row: u32, col: u32) -> bool {
        let Some((old_r, old_c)) = self.inverse_map_coord(sheet, row, col) else {
            return false;
        };
        self.sheets
            .get(sheet)
            .and_then(|sh| sh.get(old_r, old_c))
            .is_some()
    }

    #[inline]
    pub fn cell_value_wire(
        &self,
        sheet: usize,
        row: u32,
        col: u32,
    ) -> Option<(ValueWire, Option<Arc<str>>)> {
        let (old_r, old_c) = self.inverse_map_coord(sheet, row, col)?;
        let cell = self.sheets.get(sheet)?.get(old_r, old_c)?;
        let formula = match cell.formula.as_deref() {
            Some(f) if !self.pending_structural.is_empty() => self
                .rewrite_formula_for_pending(sheet, f)
                .map(Arc::from)
                .or_else(|| cell.formula.clone()),
            _ => cell.formula.clone(),
        };
        Some((ValueWire::from(&cell.value), formula))
    }

    #[inline]
    pub fn cell_style_id(&self, sheet: usize, row: u32, col: u32) -> Option<u16> {
        let (old_r, old_c) = self.inverse_map_coord(sheet, row, col)?;
        self.sheets.get(sheet)?.explicit_style_of(old_r, old_c)
    }

    pub fn cell_op(&self, sheet: usize, row: u32, col: u32) -> Option<Op> {
        let (value, formula) = self.cell_value_wire(sheet, row, col)?;
        let (ts, site) = self.stamp((sheet, row, col));
        Some(Op {
            sheet,
            row,
            col,
            value,
            formula,
            ts,
            site,
        })
    }

    pub fn cell_style(&self, sheet: usize, row: u32, col: u32) -> Option<crate::style::CellStyle> {
        let sid = self.cell_style_id(sheet, row, col)?;
        Some(self.styles.get(sid).clone())
    }

    pub fn for_each_cell_in_rect(
        &self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut f: impl FnMut(u32, u32, &Cell),
    ) {
        let Some(sh) = self.sheets.get(sheet) else { return };
        if self.pending_structural.is_empty() {
            for (k, cell) in sh.cells().iter_rect(rect) {
                f(k.row, k.col, &cell);
            }
            return;
        }
        let Some(pre_rect) = self.inverse_map_rect(sheet, rect) else {
            return;
        };
        let (r1, c1, r2, c2) = rect;
        for (k, mut cell) in sh.cells().iter_rect(pre_rect) {
            let Some((nr, nc)) = self.forward_map_coord(sheet, k.row, k.col) else {
                continue;
            };
            if nr < r1 || nr > r2 || nc < c1 || nc > c2 {
                continue;
            }
            if let Some(formula) = cell.formula.as_deref()
                && let Some(rewritten) = self.rewrite_formula_for_pending(sheet, formula)
            {
                cell.to_mut().formula = Some(Arc::from(rewritten));
            }
            f(nr, nc, &cell);
        }
    }

    pub fn any_cell_in_rect(
        &self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut pred: impl FnMut(u32, u32, &Cell) -> bool,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return false;
        };
        if self.pending_structural.is_empty() {
            for (k, cell) in sh.cells().iter_rect(rect) {
                if pred(k.row, k.col, &cell) {
                    return true;
                }
            }
            return false;
        }
        let Some(pre_rect) = self.inverse_map_rect(sheet, rect) else {
            return false;
        };
        let (r1, c1, r2, c2) = rect;
        for (k, mut cell) in sh.cells().iter_rect(pre_rect) {
            let Some((nr, nc)) = self.forward_map_coord(sheet, k.row, k.col) else {
                continue;
            };
            if nr < r1 || nr > r2 || nc < c1 || nc > c2 {
                continue;
            }
            if let Some(formula) = cell.formula.as_deref()
                && let Some(rewritten) = self.rewrite_formula_for_pending(sheet, formula)
            {
                cell.to_mut().formula = Some(Arc::from(rewritten));
            }
            if pred(nr, nc, &cell) {
                return true;
            }
        }
        false
    }

    pub fn for_each_style_in_rect(
        &self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut f: impl FnMut(u32, u32, &crate::style::CellStyle),
    ) {
        let Some(sh) = self.sheets.get(sheet) else { return };
        if self.pending_structural.is_empty() {
            for (k, sid) in sh.styles.iter_rect(rect) {
                f(k.row, k.col, self.styles.get(sid));
            }
            return;
        }
        let Some(pre_rect) = self.inverse_map_rect(sheet, rect) else {
            return;
        };
        let (r1, c1, r2, c2) = rect;
        for (k, sid) in sh.styles.iter_rect(pre_rect) {
            let Some((nr, nc)) = self.forward_map_coord(sheet, k.row, k.col) else {
                continue;
            };
            if nr < r1 || nr > r2 || nc < c1 || nc > c2 {
                continue;
            }
            f(nr, nc, self.styles.get(sid));
        }
    }

    pub fn default_style(&self) -> &crate::style::CellStyle {
        self.styles.get(0)
    }

    pub fn any_style_in_rect(
        &self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut pred: impl FnMut(u32, u32, &crate::style::CellStyle) -> bool,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return false;
        };
        if self.pending_structural.is_empty() {
            for (k, sid) in sh.styles.iter_rect(rect) {
                if pred(k.row, k.col, self.styles.get(sid)) {
                    return true;
                }
            }
            return false;
        }
        let Some(pre_rect) = self.inverse_map_rect(sheet, rect) else {
            return false;
        };
        let (r1, c1, r2, c2) = rect;
        for (k, sid) in sh.styles.iter_rect(pre_rect) {
            if let Some((nr, nc)) = self.forward_map_coord(sheet, k.row, k.col)
                && nr >= r1
                && nr <= r2
                && nc >= c1
                && nc <= c2
                && pred(nr, nc, self.styles.get(sid))
            {
                return true;
            }
        }
        false
    }

    pub fn has_any_style_in_rect(&self, sheet: usize, rect: (u32, u32, u32, u32)) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return false;
        };
        if self.pending_structural.is_empty() {
            return sh.styles.iter_rect(rect).next().is_some();
        }
        let Some(pre_rect) = self.inverse_map_rect(sheet, rect) else {
            return false;
        };
        let (r1, c1, r2, c2) = rect;
        for (k, _) in sh.styles.iter_rect(pre_rect) {
            if let Some((nr, nc)) = self.forward_map_coord(sheet, k.row, k.col)
                && nr >= r1
                && nr <= r2
                && nc >= c1
                && nc <= c2
            {
                return true;
            }
        }
        false
    }

    /// Stream every surviving cell on `sheet` in current post-structural coordinates.
    /// Returns `false` if `f` short-circuited by returning `false`.
    pub fn for_each_sheet_cell_try(
        &self,
        sheet: usize,
        mut f: impl FnMut(u32, u32, &Cell) -> bool,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return true;
        };
        if self.pending_structural.is_empty() {
            for (pos, cell) in sh.iter() {
                if !f(pos.row, pos.col, &cell) {
                    return false;
                }
            }
            return true;
        }
        let has_coord_ops = self.pending_structural.iter().any(|p| p.sheet == sheet);
        for (pos, mut cell) in sh.iter() {
            let (nr, nc) = if has_coord_ops {
                let Some(mapped) = self.forward_map_coord(sheet, pos.row, pos.col) else {
                    continue;
                };
                mapped
            } else {
                (pos.row, pos.col)
            };
            if let Some(formula) = cell.formula.as_deref()
                && (has_coord_ops || formula.contains('!'))
                && let Some(rewritten) = self.rewrite_formula_for_pending(sheet, formula)
            {
                cell.to_mut().formula = Some(Arc::from(rewritten));
            }
            if !f(nr, nc, &cell) {
                return false;
            }
        }
        true
    }

    /// Stream every surviving coordinate on `sheet` without rewriting formulas.
    pub fn for_each_sheet_coord_try(
        &self,
        sheet: usize,
        mut f: impl FnMut(u32, u32) -> bool,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return true;
        };
        if self.pending_structural.is_empty() {
            for (pos, _) in sh.iter() {
                if !f(pos.row, pos.col) {
                    return false;
                }
            }
            return true;
        }
        let has_coord_ops = self.pending_structural.iter().any(|p| p.sheet == sheet);
        for (pos, _) in sh.iter() {
            let (nr, nc) = if has_coord_ops {
                let Some(mapped) = self.forward_map_coord(sheet, pos.row, pos.col) else {
                    continue;
                };
                mapped
            } else {
                (pos.row, pos.col)
            };
            if !f(nr, nc) {
                return false;
            }
        }
        true
    }

    /// Stream every surviving explicit style entry on `sheet` in current post-structural coordinates.
    /// Returns `false` if `f` short-circuited by returning `false`.
    pub fn for_each_sheet_style_try(
        &self,
        sheet: usize,
        mut f: impl FnMut(u32, u32, u16) -> bool,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return true;
        };
        let has_coord_ops = self.pending_structural.iter().any(|p| p.sheet == sheet);
        if !has_coord_ops {
            for (pos, &id) in sh.styles.iter() {
                if !f(pos.row, pos.col, id) {
                    return false;
                }
            }
            return true;
        }
        for (pos, &id) in sh.styles.iter() {
            let Some((nr, nc)) = self.forward_map_coord(sheet, pos.row, pos.col) else {
                continue;
            };
            if !f(nr, nc, id) {
                return false;
            }
        }
        true
    }

    pub fn shift_structural(&mut self, target_sheet: usize, op: &crate::structural::Structural) {
        if target_sheet >= self.sheets.len() {
            return;
        }
        let wrapped = BatchSheetOp::Structural(op.clone());
        if wrapped.is_noop() {
            return;
        }
        self.move_writers(target_sheet, |r, c| shift_structural_coord(r, c, op));
        self.pending_structural.push(PendingBaselineOp {
            sheet: target_sheet,
            op: wrapped,
        });
        self.maybe_compact_or_materialize();
    }

    /// Queue a batch of structural steps on `target_sheet` in `O(steps)` without eager full-sheet remap.
    pub fn shift_structural_steps(
        &mut self,
        target_sheet: usize,
        steps: &[crate::structural::Structural],
    ) {
        if target_sheet >= self.sheets.len() || steps.is_empty() {
            return;
        }
        for step in steps {
            self.move_writers(target_sheet, |r, c| shift_structural_coord(r, c, step));
        }
        for op in compact_structural_steps(steps) {
            self.pending_structural.push(PendingBaselineOp {
                sheet: target_sheet,
                op,
            });
        }
        self.maybe_compact_or_materialize();
    }

    /// Queue a pre-compacted `StructuralBatch` on `target_sheet` in `O(1)` without eager full-sheet remap.
    pub fn shift_structural_batch(&mut self, target_sheet: usize, batch: &StructuralBatch) {
        if target_sheet >= self.sheets.len() || batch.is_empty() {
            return;
        }
        self.move_writers(target_sheet, |r, c| batch.map_coord(r, c));
        for op in &batch.ops {
            if let BatchSheetOp::Band(map) = op {
                self.move_band(target_sheet, map);
                continue;
            }
            self.pending_structural.push(PendingBaselineOp {
                sheet: target_sheet,
                op: op.clone(),
            });
        }
        self.maybe_compact_or_materialize();
    }

    /// Band moves depend on both axes and do not commute with the fused row and column passes,
    /// so flush the queue and move the band right away.
    fn move_band(&mut self, target_sheet: usize, map: &crate::band_delete::BandMap) {
        self.materialize();
        let biff8 = self.biff8;
        let target_name = self.sheets[target_sheet].name.clone();
        self.sheets[target_sheet].remap_col_band_rows_no_journal(map);
        for (si, sh) in self.sheets.iter_mut().enumerate() {
            let foreign = (si != target_sheet).then_some(target_name.as_str());
            map.rewrite_cell_formulas(sh, foreign, &target_name, biff8);
        }
    }

    /// Bulk-restore cells and palette-indexed explicit styles onto this `BaselineBook`.
    /// Pre-interns `palette` once and installs sorted batches via columnar page builders
    /// (`LoadedPagesBuilder` / `LoadedStylesBuilder`) without per-cell style interning or
    /// `Arc::make_mut` churn. Returns immediately without materializing when `cells` is empty.
    pub fn apply_restored_cells_batch(
        &mut self,
        palette: &[(crate::style::CellStyle, crate::cell_shift_patch::StyleExtras)],
        cells: &[crate::axis_structural_sync::PortableAxisCell],
    ) {
        if cells.is_empty() {
            return;
        }
        self.materialize();
        let palette_ids: Vec<u16> = if palette.is_empty() {
            Vec::new()
        } else {
            let styles = Arc::make_mut(&mut self.styles);
            palette
                .iter()
                .map(|(s, e)| {
                    styles.intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
                })
                .collect()
        };

        const BATCH_THRESHOLD: usize = 256;
        let apply_seq = |sheets: &mut [Sheet], c: &crate::axis_structural_sync::PortableAxisCell| {
            let Some(sh) = sheets.get_mut(c.sheet) else {
                return;
            };
            if c.changes_input {
                let cell = c.value.to_cell();
                if cell.is_blank() {
                    sh.remove(c.row, c.col);
                } else {
                    sh.set(c.row, c.col, cell);
                }
            }
            if c.keeps_style {
                return;
            }
            let desired_sid = c
                .style_idx
                .and_then(|idx| palette_ids.get(idx as usize).copied());
            if sh.explicit_style_of(c.row, c.col) != desired_sid {
                let key = crate::model::CellRef::new(c.row, c.col);
                match desired_sid {
                    Some(sid) => {
                        sh.styles.insert(key, sid);
                    }
                    None => {
                        sh.styles.remove(&key);
                    }
                }
            }
        };

        let strictly_sorted_unique = cells.len() > BATCH_THRESHOLD
            && cells
                .windows(2)
                .all(|w| (w[0].sheet, w[0].row, w[0].col) < (w[1].sheet, w[1].row, w[1].col));

        if !strictly_sorted_unique {
            for c in cells {
                apply_seq(&mut self.sheets, c);
            }
            return;
        }

        let mut idx = 0usize;
        let total = cells.len();
        while idx < total {
            let si = cells[idx].sheet;
            let mut end = idx + 1;
            while end < total && cells[end].sheet == si {
                end += 1;
            }
            let slice = &cells[idx..end];
            idx = end;
            if slice.len() <= BATCH_THRESHOLD {
                for c in slice {
                    apply_seq(&mut self.sheets, c);
                }
                continue;
            }
            let Some(sh) = self.sheets.get_mut(si) else {
                continue;
            };
            let mut cell_builder =
                crate::store::LoadedPagesBuilder::new(crate::store::PAGE_ROWS as usize);
            let mut style_builder =
                crate::store::LoadedStylesBuilder::new(crate::store::PAGE_ROWS as usize);
            let mut has_cells = false;
            let mut has_styles = false;
            let styles_empty = sh.styles.is_empty();

            for c in slice {
                let in_bounds = c.row < MAX_ROWS && c.col < MAX_COLS;
                if c.changes_input {
                    let cell = c.value.to_cell();
                    if !in_bounds || cell.is_blank() {
                        if cell.is_blank() {
                            sh.remove(c.row, c.col);
                        } else {
                            sh.set(c.row, c.col, cell);
                        }
                    } else {
                        cell_builder.set(c.row, c.col, cell);
                        has_cells = true;
                    }
                }
                if c.keeps_style {
                    continue;
                }
                let desired_sid = c
                    .style_idx
                    .and_then(|pidx| palette_ids.get(pidx as usize).copied());
                let cur_sid = if styles_empty {
                    None
                } else {
                    sh.explicit_style_of(c.row, c.col)
                };
                if cur_sid != desired_sid {
                    let key = crate::model::CellRef::new(c.row, c.col);
                    match desired_sid {
                        Some(sid) => {
                            style_builder.set(key, sid);
                            has_styles = true;
                        }
                        None => {
                            sh.styles.remove(&key);
                        }
                    }
                }
            }

            if has_cells {
                let loaded_pages = cell_builder.finish();
                if sh.cells_mut().install_loaded_pages(loaded_pages) {
                    sh.bump_formula_revision();
                }
                sh.edited = true;
            }
            if has_styles {
                sh.styles.install_loaded_pages(style_builder.finish());
                sh.styles_dirty = true;
            }
        }
    }


    fn save_axis_observers<'a>(
        &mut self,
        p: &'a crate::room_tx::AxisPermutePatch,
        forward: bool,
    ) -> Vec<&'a crate::axis_structural_sync::FormulaGuard> {
        if forward || p.formula_repairs().is_empty() {
            return Vec::new();
        }
        self.materialize();
        p.formula_repairs()
            .iter()
            .filter(|g| {
                self.sheets
                    .get(g.sheet)
                    .is_some_and(|s| s.formula_of(g.after_row, g.after_col) == g.after.formula.as_deref())
            })
            .collect()
    }

    fn finish_axis_observers(&mut self, list: &[&crate::axis_structural_sync::FormulaGuard]) {
        for g in list {
            if let Some(text) = g.before.formula.as_deref()
                && let Some(sh) = self.sheets.get_mut(g.sheet)
            {
                sh.set_formula_in_place(g.before_row, g.before_col, text.into());
            }
        }
    }

    pub fn permute_axis_patch(&mut self, p: &crate::room_tx::AxisPermutePatch, forward: bool) {
        let old = self.save_axis_observers(p, forward);
        let (axis, from, n, at) = p.effective_move(forward);
        self.permute_axis(p.sheet, axis, from, n, at);
        self.finish_axis_observers(&old);
    }

    pub fn permute_axis(
        &mut self,
        target_sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) {
        self.materialize();
        let Some(tx) = crate::transform::CoordTransform::from_axis_permute(
            target_sheet,
            axis,
            from,
            n,
            at,
        ) else {
            return;
        };
        let Some(target_name) = self.sheets.get(target_sheet).map(|s| s.name.clone()) else {
            return;
        };
        self.move_writers(target_sheet, |r, c| permute_axis_coord(r, c, axis, from, n, at));
        let rows = axis == crate::refs::Axis::Row;
        let lo = from.min(at);
        let hi = from.saturating_add(n).max(at.saturating_add(n));
        let perm = |v: u32| crate::refs::permute_index(v, from, n, at);
        if let Some(sh) = self.sheets.get_mut(target_sheet) {
            let mut dummy_cleared = crate::model::CellJournal::default();
            sh.cells_mut()
                .permute_band(rows, lo, hi, perm, &mut dummy_cleared);
            sh.styles.permute_band(rows, lo, hi, perm);
            let axis_styles = if rows { &mut sh.row_styles } else { &mut sh.col_styles };
            if !axis_styles.is_empty() && axis_styles.keys().any(|&p| p >= lo && p < hi) {
                let old = std::mem::take(axis_styles);
                let mut out = HashMap::with_capacity(old.len());
                for (p, st) in old {
                    out.insert(perm(p), st);
                }
                if rows {
                    sh.row_styles = out.into();
                } else {
                    sh.col_styles = out.into();
                }
            }
        }
        for sh in &mut self.sheets {
            tx.rewrite_sheet_cell_formulas(sh, &target_name);
        }
    }

    /// 惰性入队不连续行区间删除（闭区间 `(lo, hi)`），在 `O(K log K)` 内完成记录；读取按逆映射解析，必要时单遍融合落盘。
    pub fn delete_row_intervals(&mut self, target_sheet: usize, intervals: &[(u32, u32)]) {
        if target_sheet >= self.sheets.len() {
            return;
        }
        let Some(del) = RowDeleteIntervals::from_intervals(intervals) else {
            return;
        };
        if let Some(rows) = crate::structural::RowDeleteMap::from_intervals(intervals) {
            self.move_writers(target_sheet, |r, c| rows.map(r).map(|r| (r, c)));
        }
        self.pending_structural.push(PendingBaselineOp {
            sheet: target_sheet,
            op: BatchSheetOp::DeleteRowIntervals(del),
        });
        self.maybe_compact_or_materialize();
    }

    pub fn insert_sheets(&mut self, at: usize, count: usize) {
        if count == 0 || at > self.sheets.len() {
            return;
        }
        self.materialize();
        self.sheets
            .splice(at..at, (0..count).map(|_| Sheet::new_blank(String::new())));
        self.move_writer_sheets(|s| Some(if s >= at { s + count } else { s }));
    }

    pub fn remove_sheets(&mut self, at: usize, count: usize) {
        if count == 0 || at >= self.sheets.len() {
            return;
        }
        self.materialize();
        let end = at.saturating_add(count).min(self.sheets.len());
        self.sheets.drain(at..end);
        self.move_writer_sheets(|s| match s {
            s if s < at => Some(s),
            s if s < end => None,
            s => Some(s - (end - at)),
        });
    }

    pub fn reorder_sheet(&mut self, from: usize, to: usize) {
        if from == to || from >= self.sheets.len() || to >= self.sheets.len() {
            return;
        }
        self.materialize();
        let sh = self.sheets.remove(from);
        self.sheets.insert(to, sh);
        self.move_writer_sheets(|s| Some(remap_sheet_index_reorder(s, from, to)));
    }

    pub fn duplicate_sheet(&mut self, from: usize, to: usize, name: &str) {
        if from >= self.sheets.len() || to > self.sheets.len() {
            return;
        }
        self.materialize();
        let mut copy = self.sheets[from].clone();
        copy.name = name.to_owned();
        copy.hidden = false;
        copy.very_hidden = false;
        copy.renew_identity();
        self.sheets.insert(to, copy);
        self.move_writer_sheets(|s| Some(if s >= to { s + 1 } else { s }));
        let source = if from >= to { from + 1 } else { from };
        if let Some(stamps) = &mut self.guest_stamps {
            let edits = &mut Arc::make_mut(stamps).edits;
            let copied: Vec<_> = edits
                .range((source, 0, 0)..=(source, u32::MAX, u32::MAX))
                .map(|(&(_, r, c), &stamp)| ((to, r, c), stamp))
                .collect();
            edits.extend(copied);
        }
        if !self.writers.is_empty() {
            Arc::make_mut(&mut self.writers).copy_sheet(source, to);
        }
    }

    pub fn rename_sheet(&mut self, idx: usize, old_name: &str, new_name: &str) {
        if idx >= self.sheets.len() {
            return;
        }
        self.materialize();
        if let Some(target) = self.sheets.get_mut(idx) {
            target.name = new_name.to_owned();
        }
        for sh in &mut self.sheets {
            sh.cells_mut().rewrite_formulas_parallel(None, |formula| {
                if !formula.contains('!') {
                    return None;
                }
                let rewritten = crate::refs::rewrite_sheet(formula, old_name, Some(new_name));
                (rewritten != formula).then(|| Arc::from(rewritten))
            });
        }
    }

    pub fn delete_sheet_with_formulas(&mut self, at: usize, old_name: &str, pre_order: &[String]) {
        if at >= self.sheets.len() {
            return;
        }
        self.materialize();
        self.sheets.remove(at);
        self.move_writer_sheets(|s| match s.cmp(&at) {
            std::cmp::Ordering::Less => Some(s),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(s - 1),
        });
        for sh in &mut self.sheets {
            sh.cells_mut().rewrite_formulas_parallel(None, |formula| {
                if !formula.contains('!') {
                    return None;
                }
                let rewritten = crate::refs::rewrite_sheet(
                    &crate::refs::retarget_3d_endpoint(formula, old_name, pre_order),
                    old_name,
                    None,
                );
                (rewritten != formula).then(|| Arc::from(rewritten))
            });
        }
    }
}

/// 一个副本的状态机（与网络无关，便于单元测试）
pub struct Peer {
    pub site: u32,
    pub clock: u64,
    /// 每个格子的当前胜出版本
    pub cells: CellOps,
    /// 已知的其他站点（site → 名字、颜色）
    pub peers: HashMap<u32, (String, u8)>,
}

/// Discard deleted coordinates and relocate only keys affected by the edit.
/// Uses `BTreeMap::split_off` + bulk `from_iter` / `append` on row shifts to avoid
/// O(N log N) per-entry rebalancing when deleting or shifting large restored blocks.
pub fn shift_cell_map<V>(cells: &mut std::collections::BTreeMap<(usize, u32, u32), V>, sheet: usize,
                         op: &crate::structural::Structural, mut relocate: impl FnMut(&mut V, u32, u32)) {
    if cells.is_empty() {
        return;
    }
    use crate::structural::Structural::*;
    match *op {
        DeleteRows { at, n } => {
            if n == 0 {
                return;
            }
            let mut tail = cells.split_off(&(sheet, at, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                if let Some(end_r) = at.checked_add(n) {
                    let surviving = tail.split_off(&(sheet, end_r, 0));
                    drop(tail);
                    if !surviving.is_empty() {
                        let mut shifted: std::collections::BTreeMap<_, V> = surviving
                            .into_iter()
                            .map(|((_, r, c), mut value)| {
                                let nr = r - n;
                                relocate(&mut value, nr, c);
                                ((sheet, nr, c), value)
                            })
                            .collect();
                        cells.append(&mut shifted);
                    }
                } else {
                    drop(tail);
                }
            }
            if !after_sheet.is_empty() {
                cells.append(&mut after_sheet);
            }
        }
        InsertRows { at, n } => {
            if n == 0 {
                return;
            }
            let mut tail = cells.split_off(&(sheet, at, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                let mut shifted: std::collections::BTreeMap<_, V> = tail
                    .into_iter()
                    .filter_map(|((_, r, c), mut value)| {
                        let (nr, nc) = shift_structural_coord(r, c, op)?;
                        relocate(&mut value, nr, nc);
                        Some(((sheet, nr, nc), value))
                    })
                    .collect();
                cells.append(&mut shifted);
            }
            if !after_sheet.is_empty() {
                cells.append(&mut after_sheet);
            }
        }
        InsertCols { at: 0, .. } | DeleteCols { at: 0, .. } => {
            let mut tail = cells.split_off(&(sheet, 0, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                let mut shifted: std::collections::BTreeMap<_, V> = tail
                    .into_iter()
                    .filter_map(|((_, r, c), mut value)| {
                        let (nr, nc) = shift_structural_coord(r, c, op)?;
                        relocate(&mut value, nr, nc);
                        Some(((sheet, nr, nc), value))
                    })
                    .collect();
                cells.append(&mut shifted);
            }
            if !after_sheet.is_empty() {
                cells.append(&mut after_sheet);
            }
        }
        InsertCols { at, .. } | DeleteCols { at, .. } => {
            // Seek directly to each occupied row's affected suffix.
            let mut moved = Vec::new();
            let mut start = 0;
            while let Some((&(_, row, _), _)) =
                cells.range((sheet, start, 0)..=(sheet, u32::MAX, u32::MAX)).next()
            {
                for ((_, r, c), mut value) in
                    cells.extract_if((sheet, row, at)..=(sheet, row, u32::MAX), |_, _| true)
                {
                    if let Some((nr, nc)) = shift_structural_coord(r, c, op) {
                        relocate(&mut value, nr, nc);
                        moved.push(((sheet, nr, nc), value));
                    }
                }
                let Some(next) = row.checked_add(1) else { break };
                start = next;
            }
            cells.extend(moved);
        }
    }
}

pub fn shift_coord_set(
    coords: &mut BTreeSet<(usize, u32, u32)>,
    sheet: usize,
    op: &crate::structural::Structural,
) {
    if coords.is_empty() {
        return;
    }
    use crate::structural::Structural::*;
    match *op {
        DeleteRows { at, n } => {
            if n == 0 {
                return;
            }
            let mut tail = coords.split_off(&(sheet, at, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                if let Some(end_r) = at.checked_add(n) {
                    let surviving = tail.split_off(&(sheet, end_r, 0));
                    drop(tail);
                    if !surviving.is_empty() {
                        let mut shifted: BTreeSet<_> = surviving
                            .into_iter()
                            .map(|(_, r, c)| (sheet, r - n, c))
                            .collect();
                        coords.append(&mut shifted);
                    }
                } else {
                    drop(tail);
                }
            }
            if !after_sheet.is_empty() {
                coords.append(&mut after_sheet);
            }
        }
        InsertRows { at, n } => {
            if n == 0 {
                return;
            }
            let mut tail = coords.split_off(&(sheet, at, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                let mut shifted: BTreeSet<_> = tail
                    .into_iter()
                    .filter_map(|(_, r, c)| {
                        shift_structural_coord(r, c, op).map(|(nr, nc)| (sheet, nr, nc))
                    })
                    .collect();
                coords.append(&mut shifted);
            }
            if !after_sheet.is_empty() {
                coords.append(&mut after_sheet);
            }
        }
        InsertCols { at: 0, .. } | DeleteCols { at: 0, .. } => {
            let mut tail = coords.split_off(&(sheet, 0, 0));
            if tail.is_empty() {
                return;
            }
            let mut after_sheet = sheet
                .checked_add(1)
                .map(|ns| tail.split_off(&(ns, 0, 0)))
                .unwrap_or_default();
            if !tail.is_empty() {
                let mut shifted: BTreeSet<_> = tail
                    .into_iter()
                    .filter_map(|(_, r, c)| {
                        shift_structural_coord(r, c, op).map(|(nr, nc)| (sheet, nr, nc))
                    })
                    .collect();
                coords.append(&mut shifted);
            }
            if !after_sheet.is_empty() {
                coords.append(&mut after_sheet);
            }
        }
        InsertCols { at, .. } | DeleteCols { at, .. } => {
            let mut moved = Vec::new();
            let mut start = 0;
            while let Some(&(_, row, _)) =
                coords.range((sheet, start, 0)..=(sheet, u32::MAX, u32::MAX)).next()
            {
                for (_, r, c) in
                    coords.extract_if((sheet, row, at)..=(sheet, row, u32::MAX), |_| true)
                {
                    if let Some((nr, nc)) = shift_structural_coord(r, c, op) {
                        moved.push((sheet, nr, nc));
                    }
                }
                let Some(next) = row.checked_add(1) else { break };
                start = next;
            }
            coords.extend(moved);
        }
    }
}

/// Discard coordinates inside deleted row intervals and shift surviving rows `>= min_row` in one pass.
pub fn shift_cell_map_delete_rows<V>(
    cells: &mut BTreeMap<(usize, u32, u32), V>,
    sheet: usize,
    intervals: &[(u32, u32)],
    mut relocate: impl FnMut(&mut V, u32, u32),
) {
    if cells.is_empty() {
        return;
    }
    let Some(del) = crate::structural::RowDeleteMap::from_intervals(intervals) else {
        return;
    };
    let min_row = del.min_at();
    let mut tail = cells.split_off(&(sheet, min_row, 0));
    if tail.is_empty() {
        return;
    }
    let mut after_sheet = sheet
        .checked_add(1)
        .map(|ns| tail.split_off(&(ns, 0, 0)))
        .unwrap_or_default();
    if !tail.is_empty() {
        let mut shifted: BTreeMap<_, V> = tail
            .into_iter()
            .filter_map(|((_, r, c), mut value)| {
                let row = del.map(r)?;
                relocate(&mut value, row, c);
                Some(((sheet, row, c), value))
            })
            .collect();
        cells.append(&mut shifted);
    }
    if !after_sheet.is_empty() {
        cells.append(&mut after_sheet);
    }
}

/// Discard coordinates inside deleted row intervals and shift surviving rows `>= min_row` in one pass.
pub fn shift_coord_set_delete_rows(
    coords: &mut BTreeSet<(usize, u32, u32)>,
    sheet: usize,
    intervals: &[(u32, u32)],
) {
    if coords.is_empty() {
        return;
    }
    let Some(del) = crate::structural::RowDeleteMap::from_intervals(intervals) else {
        return;
    };
    let min_row = del.min_at();
    let mut tail = coords.split_off(&(sheet, min_row, 0));
    if tail.is_empty() {
        return;
    }
    let mut after_sheet = sheet
        .checked_add(1)
        .map(|ns| tail.split_off(&(ns, 0, 0)))
        .unwrap_or_default();
    if !tail.is_empty() {
        let mut shifted: BTreeSet<_> = tail
            .into_iter()
            .filter_map(|(_, r, c)| del.map(r).map(|row| (sheet, row, c)))
            .collect();
        coords.append(&mut shifted);
    }
    if !after_sheet.is_empty() {
        coords.append(&mut after_sheet);
    }
}

/// Bijectively permute only entries inside `[lo, hi)` on `sheet` in `O(occupied_in_band)`.
pub fn permute_cell_map<V>(
    cells: &mut BTreeMap<(usize, u32, u32), V>,
    sheet: usize,
    axis: crate::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
    mut relocate: impl FnMut(&mut V, u32, u32),
) {
    let limit = match axis {
        crate::refs::Axis::Row => MAX_ROWS,
        crate::refs::Axis::Col => MAX_COLS,
    };
    if n == 0
        || from == at
        || from.checked_add(n).is_none_or(|e| e > limit)
        || at.checked_add(n).is_none_or(|e| e > limit)
    {
        return;
    }
    let lo = from.min(at);
    let hi_incl = from.saturating_add(n).max(at.saturating_add(n)) - 1;
    let mut moved = Vec::new();
    let mut extract = |map: &mut BTreeMap<_, V>, first, last| {
        for ((_, r, c), mut value) in map.extract_if(first..=last, |_, _| true) {
            if let Some((row, col)) = permute_axis_coord(r, c, axis, from, n, at) {
                relocate(&mut value, row, col);
                moved.push(((sheet, row, col), value));
            }
        }
    };
    match axis {
        crate::refs::Axis::Row => {
            extract(cells, (sheet, lo, 0), (sheet, hi_incl, u32::MAX));
        }
        crate::refs::Axis::Col => {
            let mut start = 0;
            while let Some((&(_, row, _), _)) =
                cells.range((sheet, start, 0)..=(sheet, u32::MAX, u32::MAX)).next()
            {
                extract(cells, (sheet, row, lo), (sheet, row, hi_incl));
                let Some(next) = row.checked_add(1) else { break };
                start = next;
            }
        }
    }
    cells.extend(moved);
}

/// Bijectively permute only coordinates inside `[lo, hi)` on `sheet` in `O(occupied_in_band)`.
pub fn permute_coord_set(
    coords: &mut BTreeSet<(usize, u32, u32)>,
    sheet: usize,
    axis: crate::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) {
    let limit = match axis {
        crate::refs::Axis::Row => MAX_ROWS,
        crate::refs::Axis::Col => MAX_COLS,
    };
    if n == 0
        || from == at
        || from.checked_add(n).is_none_or(|e| e > limit)
        || at.checked_add(n).is_none_or(|e| e > limit)
    {
        return;
    }
    let lo = from.min(at);
    let hi_incl = from.saturating_add(n).max(at.saturating_add(n)) - 1;
    let mut moved = Vec::new();
    let mut extract = |set: &mut BTreeSet<(usize, u32, u32)>, first, last| {
        for (_, r, c) in set.extract_if(first..=last, |_| true) {
            if let Some((row, col)) = permute_axis_coord(r, c, axis, from, n, at) {
                moved.push((sheet, row, col));
            }
        }
    };
    match axis {
        crate::refs::Axis::Row => {
            extract(coords, (sheet, lo, 0), (sheet, hi_incl, u32::MAX));
        }
        crate::refs::Axis::Col => {
            let mut start = 0;
            while let Some(&(_, row, _)) =
                coords.range((sheet, start, 0)..=(sheet, u32::MAX, u32::MAX)).next()
            {
                extract(coords, (sheet, row, lo), (sheet, row, hi_incl));
                let Some(next) = row.checked_add(1) else { break };
                start = next;
            }
        }
    }
    coords.extend(moved);
}

#[test]
fn sort_permutation_validates_bounds_and_defaults_old_hello_to_legacy() {
    let mut sort = SortPermutation { structural_revision: 0, sheet: 1, name: "one".into(), region: (3,7,6,9),
        horizontal: true, order: vec![9,7,8], first_ts: 10, site: 3, digest: [0;32] };
    assert!(sort.valid());
    for bad in [vec![9,8],vec![9,8,9],vec![9,8,6],vec![9,8,10]] {
        sort.order = bad;
        assert!(!sort.valid());
    }
    sort.region = (0,0,MAX_ROWS-1,MAX_COLS-1);
    sort.horizontal = false;
    assert!(!sort.valid());
    let hello: Msg = serde_json::from_str(r#"{"t":"Hello","site":1,"name":"a","doc":"d","proof":"p"}"#).unwrap();
    assert!(matches!(hello,Msg::Hello { sort_permutation: false, palette_styles: false, resume_watermark: 0, binary_v3: false, room_tx: false, full_tx_overlay: false, .. }));
    let welcome: Msg = serde_json::from_str(r#"{"t":"Welcome","site":2,"doc":"d","peers":[]}"#).unwrap();
    assert!(matches!(welcome, Msg::Welcome { binary_v3: false, room_tx: false, full_tx_overlay: false, .. }));
}

#[test]
fn shifting_sparse_column_suffixes_preserves_other_rows_and_sheets() {
    use crate::structural::Structural;
    let mut map = std::collections::BTreeMap::from([
        ((0,0,19), 1), ((1,0,3), 2), ((1,0,9), 3), ((1,0,12), 4),
        ((1,64,1), 5), ((1,999_999,14), 6), ((2,0,10), 7)
    ]);
    let mut moved = Vec::new();
    shift_cell_map(&mut map,1,&Structural::DeleteCols { at:9, n:2 }, |v,r,c| moved.push((*v,r,c)));
    assert_eq!(moved, [(4,0,10),(6,999_999,12)]);
    assert_eq!(map.keys().copied().collect::<Vec<_>>(),
        [(0,0,19),(1,0,3),(1,0,10),(1,64,1),(1,999_999,12),(2,0,10)]);
    shift_cell_map(&mut map,1,&Structural::InsertCols { at:0, n:2 },|_,_,_| {});
    assert_eq!(map.keys().copied().collect::<Vec<_>>(),
        [(0,0,19),(1,0,5),(1,0,12),(1,64,3),(1,999_999,14),(2,0,10)]);
}

pub type CellOpMap = BTreeMap<(usize, u32, u32), Arc<Op>>;

#[derive(Clone, Debug)]
pub enum OpView<'a> {
    Shared(&'a Arc<Op>),
    Owned(Op),
}

impl std::ops::Deref for OpView<'_> {
    type Target = Op;
    fn deref(&self) -> &Op {
        match self {
            Self::Shared(arc) => arc,
            Self::Owned(op) => op,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CellOps {
    overlay: CellOpMap,
    formula_keys: BTreeSet<(usize, u32, u32)>,
    removed_baseline: BTreeSet<(usize, u32, u32)>,
    baseline: Option<BaselineBook>,
}

impl CellOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_baseline(&mut self, baseline: BaselineBook) {
        self.overlay.clear();
        self.formula_keys.clear();
        self.removed_baseline.clear();
        self.baseline = Some(baseline);
    }

    pub fn baseline(&self) -> Option<&BaselineBook> {
        self.baseline.as_ref()
    }

    #[inline]
    pub fn overlay_len(&self) -> usize {
        self.overlay.len()
    }

    /// Collapse a member's saved edits without advancing the time on unrelated cells.
    pub fn compact_guest_overlay(&mut self, mut baseline: BaselineBook, cutoff_clock: u64) -> usize {
        let seed = self.baseline.as_ref().map_or((1, COMPACTED_BASELINE_SITE), |b| (b.base_ts, b.site));
        let mut stamps = self.baseline.as_mut().and_then(|b| b.guest_stamps.take())
            .unwrap_or_else(|| Arc::new(GuestStamps { seed, edits: BTreeMap::new() }));
        let edits = &mut Arc::make_mut(&mut stamps).edits;
        for key in &self.removed_baseline {
            edits.remove(key);
        }
        for (&key, op) in &self.overlay {
            if op.ts <= cutoff_clock {
                if op.value == ValueWire::Empty && op.formula.is_none() {
                    // The overlay retains the deletion itself.
                    edits.remove(&key);
                } else {
                    edits.insert(key, (op.ts, op.site));
                }
            }
        }
        baseline.guest_stamps = Some(stamps);
        self.compact_overlay_into_baseline(baseline, cutoff_clock)
    }

    /// Rebase saved overlay entries into a fresh CoW `BaselineBook` when the in-memory overlay
    /// grows large across long-running sessions (M9), preserving any concurrent ops with
    /// `op.ts > cutoff_clock` or content that diverges from the saved baseline, while maintaining
    /// a monotonic `compacted_floor_ts` and [`COMPACTED_BASELINE_SITE`] so compaction neither
    /// resurrects deleted cells nor inverts equal-timestamp `(ts, site)` tiebreaks.
    pub fn compact_overlay_into_baseline(
        &mut self,
        mut baseline: BaselineBook,
        cutoff_clock: u64,
    ) -> usize {
        let prev_floor = self.baseline.as_ref().map_or(0, |b| b.compacted_floor_ts);
        let floor = cutoff_clock
            .max(baseline.compacted_floor_ts)
            .max(prev_floor);
        baseline.base_ts = baseline.base_ts.max(floor.max(1));
        baseline.compacted_floor_ts = floor;
        if floor > 0 {
            baseline.site = COMPACTED_BASELINE_SITE;
        }
        baseline.keep_writers(self.baseline.as_ref(), self.overlay.iter());
        let before = self.overlay.len();
        self.overlay.retain(|&(si, r, c), op| {
            if op.ts > floor {
                return true;
            }
            match baseline.cell_value_wire(si, r, c) {
                Some((bv, bf)) => op.value != bv || op.formula != bf,
                // Also a cleared cell: without its mark a late write would bring the value back.
                None => true,
            }
        });
        self.removed_baseline.clear();
        self.formula_keys.retain(|k| self.overlay.contains_key(k));
        self.baseline = Some(baseline);
        before.saturating_sub(self.overlay.len())
    }

    pub fn clear(&mut self) {
        self.overlay.clear();
        self.formula_keys.clear();
        self.removed_baseline.clear();
        self.baseline = None;
    }

    pub fn is_empty(&self) -> bool {
        if !self.overlay.is_empty() {
            return false;
        }
        match &self.baseline {
            None => true,
            Some(base) => (0..base.sheet_count()).all(|si| {
                base.for_each_sheet_coord_try(si, |row, col| {
                    self.removed_baseline.contains(&(si, row, col))
                })
            }),
        }
    }

    pub fn len(&self) -> usize {
        match &self.baseline {
            None => self.overlay.len(),
            Some(base) => {
                let mut count = self.overlay.len();
                for si in 0..base.sheet_count() {
                    base.for_each_sheet_coord_try(si, |row, col| {
                        let key = (si, row, col);
                        if !self.overlay.contains_key(&key)
                            && !self.removed_baseline.contains(&key)
                        {
                            count += 1;
                        }
                        true
                    });
                }
                count
            }
        }
    }

    pub fn get(&self, key: &(usize, u32, u32)) -> Option<OpView<'_>> {
        if let Some(op) = self.overlay.get(key) {
            return Some(OpView::Shared(op));
        }
        if self.removed_baseline.contains(key) {
            return None;
        }
        let base = self.baseline.as_ref()?;
        base.cell_op(key.0, key.1, key.2).map(OpView::Owned)
    }

    /// Whether someone other than `site` wrote this cell last. A saved baseline alone is not
    /// another author, but a cell whose author was given up counts as changed.
    pub fn changed_by_other(&self, key: &(usize, u32, u32), site: u32) -> bool {
        let folded = || {
            self.baseline
                .as_ref()
                .filter(|_| !self.removed_baseline.contains(key))
                .and_then(|base| base.writers.get(*key))
        };
        match self.get(key) {
            Some(op) if op.site != COMPACTED_BASELINE_SITE => op.site != site,
            Some(_) => folded() != Some(site),
            None => folded().is_some_and(|by| by != site),
        }
    }

    /// Whether someone other than `site` wrote any cell of `sheet` that `inside` accepts.
    pub fn any_changed_by_other(
        &self,
        sheet: usize,
        site: u32,
        inside: impl Fn(u32, u32) -> bool,
    ) -> bool {
        self.overlay
            .range((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX))
            .any(|(&(_, r, c), op)| op.site != site && inside(r, c))
            || self.baseline.as_ref().is_some_and(|base| {
                base.writers.any_other(sheet, site, |r, c| {
                    inside(r, c)
                        && !self.overlay.contains_key(&(sheet, r, c))
                        && !self.removed_baseline.contains(&(sheet, r, c))
                })
            })
    }

    pub fn get_overlay(&self, key: &(usize, u32, u32)) -> Option<&Arc<Op>> {
        self.overlay.get(key)
    }

    pub fn insert(&mut self, key: (usize, u32, u32), op: Arc<Op>) -> Option<Arc<Op>> {
        if !self.removed_baseline.is_empty() {
            self.removed_baseline.remove(&key);
        }
        if op.formula.is_some() {
            self.formula_keys.insert(key);
        } else if !self.formula_keys.is_empty() {
            self.formula_keys.remove(&key);
        }
        self.overlay.insert(key, op)
    }

    pub fn remove(&mut self, key: &(usize, u32, u32)) -> Option<Arc<Op>> {
        self.formula_keys.remove(key);
        if self.baseline.is_some() {
            self.removed_baseline.insert(*key);
        }
        self.overlay.remove(key)
    }

    pub fn keys(&self) -> std::collections::btree_map::Keys<'_, (usize, u32, u32), Arc<Op>> {
        self.overlay.keys()
    }

    pub fn iter(&self) -> std::collections::btree_map::Iter<'_, (usize, u32, u32), Arc<Op>> {
        self.overlay.iter()
    }

    pub fn values(&self) -> std::collections::btree_map::Values<'_, (usize, u32, u32), Arc<Op>> {
        self.overlay.values()
    }

    pub fn values_mut(
        &mut self,
    ) -> std::collections::btree_map::ValuesMut<'_, (usize, u32, u32), Arc<Op>> {
        self.overlay.values_mut()
    }

    /// 仅对实际含公式的覆盖单元格执行引用改写，跳过全部纯数值/文本格
    pub fn rewrite_formulas(&mut self, shifts: &[crate::refs::Shift]) {
        self.rewrite_formulas_for_source(shifts, self.baseline.as_ref().is_some_and(|b| b.biff8));
    }

    fn rewrite_formulas_for_source(&mut self, shifts: &[crate::refs::Shift], biff8: bool) {
        for &key in &self.formula_keys {
            if let Some(cell) = self.overlay.get_mut(&key) {
                if let Some(formula) = cell.shifted_formula_for_source(shifts, biff8) {
                    Arc::make_mut(cell).formula = Some(Arc::from(formula));
                }
            }
        }
    }

    /// 仅对实际含公式的覆盖单元格执行整行/整列块移动引用改写
    pub fn rewrite_formulas_axis_permute(
        &mut self,
        names: &[String],
        target_sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) {
        if n == 0 || from == at || names.get(target_sheet).is_none() {
            return;
        }
        for &key in &self.formula_keys {
            if let Some(cell) = self.overlay.get_mut(&key) {
                if let Some(formula) = cell.permuted_formula(names, target_sheet, axis, from, n, at)
                {
                    Arc::make_mut(cell).formula = Some(Arc::from(formula));
                }
            }
        }
    }

    /// 仅对实际含公式的覆盖单元格执行单遍多区间删行公式引用改写
    pub fn rewrite_formulas_delete_row_intervals(
        &mut self,
        names: &[String],
        target_sheet: usize,
        intervals: &[(u32, u32)],
        biff8: bool,
    ) {
        let Some(del) = crate::structural::RowDeleteMap::from_intervals(intervals) else {
            return;
        };
        let Some(target_name) = names.get(target_sheet) else {
            return;
        };
        for &key in &self.formula_keys {
            if let Some(cell) = self.overlay.get_mut(&key)
                && let Some(own_name) = names.get(cell.sheet)
                && let Some(f) = cell.formula.as_deref()
            {
                let rewritten = del.rewrite_formula_for_source(f, own_name, target_name, biff8);
                if rewritten != f {
                    Arc::make_mut(cell).formula = Some(Arc::from(rewritten));
                }
            }
        }
    }

    /// 单遍平移覆盖单元格、公式索引与基准工作簿，再改写覆盖单元格里的公式。
    fn shift_structural_batch(
        &mut self,
        names: &[String],
        sheet: usize,
        batch: &StructuralBatch,
        biff8: bool,
    ) {
        if batch.is_empty() {
            return;
        }
        let first = (sheet, if batch.has_col_ops() { 0 } else { batch.min_row_at().unwrap_or(0) }, 0);
        let moved: Vec<_> = self
            .overlay
            .extract_if(first..=(sheet, u32::MAX, u32::MAX), |_, _| true)
            .filter_map(|((_, r, c), mut op)| {
                let (row, col) = batch.map_coord(r, c)?;
                if (row, col) != (r, c) {
                    let cell = Arc::make_mut(&mut op);
                    (cell.row, cell.col) = (row, col);
                }
                Some(((sheet, row, col), op))
            })
            .collect();
        self.overlay.extend(moved);
        batch.shift_coord_set(&mut self.formula_keys, sheet);
        if let Some(base) = &mut self.baseline {
            batch.shift_coord_set(&mut self.removed_baseline, sheet);
            base.shift_structural_batch(sheet, batch);
        }
        let Some(target_name) = names.get(sheet) else {
            return;
        };
        for key in &self.formula_keys {
            if let Some(cell) = self.overlay.get_mut(key)
                && let Some(own_name) = names.get(cell.sheet)
                && let Some(formula) = cell.formula.as_deref()
                && let Some(next) = batch.rewrite_formula(formula, own_name, target_name, biff8)
            {
                Arc::make_mut(cell).formula = Some(Arc::from(next));
            }
        }
    }

    pub fn insert_sheets(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        let moved_overlay: Vec<_> = self
            .overlay
            .extract_if((at, 0, 0).., |_, _| true)
            .filter_map(|((s, r, c), mut op)| {
                let ns = s.checked_add(count).filter(|&i| i < MAX_SHEET_INDEX)?;
                Arc::make_mut(&mut op).sheet = ns;
                Some(((ns, r, c), op))
            })
            .collect();
        self.overlay.extend(moved_overlay);

        let moved_formulas: Vec<_> = self
            .formula_keys
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| {
                let ns = s.checked_add(count).filter(|&i| i < MAX_SHEET_INDEX)?;
                Some((ns, r, c))
            })
            .collect();
        self.formula_keys.extend(moved_formulas);

        let moved_removed: Vec<_> = self
            .removed_baseline
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| {
                let ns = s.checked_add(count).filter(|&i| i < MAX_SHEET_INDEX)?;
                Some((ns, r, c))
            })
            .collect();
        self.removed_baseline.extend(moved_removed);

        if let Some(base) = &mut self.baseline {
            base.insert_sheets(at, count);
        }
    }

    pub fn remove_sheets(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        let end = at.saturating_add(count);
        let moved_overlay: Vec<_> = self
            .overlay
            .extract_if((at, 0, 0).., |_, _| true)
            .filter_map(|((s, r, c), mut op)| {
                if s < end {
                    return None;
                }
                let ns = s - count;
                Arc::make_mut(&mut op).sheet = ns;
                Some(((ns, r, c), op))
            })
            .collect();
        self.overlay.extend(moved_overlay);

        let moved_formulas: Vec<_> = self
            .formula_keys
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| (s >= end).then(|| (s - count, r, c)))
            .collect();
        self.formula_keys.extend(moved_formulas);

        let moved_removed: Vec<_> = self
            .removed_baseline
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| (s >= end).then(|| (s - count, r, c)))
            .collect();
        self.removed_baseline.extend(moved_removed);

        if let Some(base) = &mut self.baseline {
            base.remove_sheets(at, count);
        }
    }

    pub fn reorder_sheet(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let lo = from.min(to);
        let hi = from.max(to);
        let moved_overlay: Vec<_> = self
            .overlay
            .extract_if((lo, 0, 0)..=(hi, u32::MAX, u32::MAX), |_, _| true)
            .map(|((s, r, c), mut op)| {
                let ns = remap_sheet_index_reorder(s, from, to);
                Arc::make_mut(&mut op).sheet = ns;
                ((ns, r, c), op)
            })
            .collect();
        self.overlay.extend(moved_overlay);

        let moved_formulas: Vec<_> = self
            .formula_keys
            .extract_if((lo, 0, 0)..=(hi, u32::MAX, u32::MAX), |_| true)
            .map(|(s, r, c)| (remap_sheet_index_reorder(s, from, to), r, c))
            .collect();
        self.formula_keys.extend(moved_formulas);

        let moved_removed: Vec<_> = self
            .removed_baseline
            .extract_if((lo, 0, 0)..=(hi, u32::MAX, u32::MAX), |_| true)
            .map(|(s, r, c)| (remap_sheet_index_reorder(s, from, to), r, c))
            .collect();
        self.removed_baseline.extend(moved_removed);

        if let Some(base) = &mut self.baseline {
            base.reorder_sheet(from, to);
        }
    }

    pub fn rename_sheet_formulas(&mut self, idx: usize, old_name: &str, new_name: &str) {
        if let Some(base) = &mut self.baseline {
            base.rename_sheet(idx, old_name, new_name);
        }
        let keys: Vec<_> = self.formula_keys.iter().copied().collect();
        for key in keys {
            if let Some(cell) = self.overlay.get_mut(&key)
                && let Some(formula) = cell.sheet_renamed_formula(old_name, new_name)
            {
                Arc::make_mut(cell).formula = Some(Arc::from(formula));
            }
        }
    }

    pub fn delete_sheet_with_formulas(&mut self, at: usize, old_name: &str, pre_order: &[String]) {
        self.remove_sheets_overlay_only(at, 1);
        if let Some(base) = &mut self.baseline {
            base.delete_sheet_with_formulas(at, old_name, pre_order);
        }
        let keys: Vec<_> = self.formula_keys.iter().copied().collect();
        for key in keys {
            if let Some(cell) = self.overlay.get_mut(&key)
                && let Some(formula) = cell.sheet_deleted_formula(old_name, pre_order)
            {
                Arc::make_mut(cell).formula = Some(Arc::from(formula));
            }
        }
    }

    fn remove_sheets_overlay_only(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        let end = at.saturating_add(count);
        let moved_overlay: Vec<_> = self
            .overlay
            .extract_if((at, 0, 0).., |_, _| true)
            .filter_map(|((s, r, c), mut op)| {
                if s < end {
                    return None;
                }
                let ns = s - count;
                Arc::make_mut(&mut op).sheet = ns;
                Some(((ns, r, c), op))
            })
            .collect();
        self.overlay.extend(moved_overlay);

        let moved_formulas: Vec<_> = self
            .formula_keys
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| (s >= end).then(|| (s - count, r, c)))
            .collect();
        self.formula_keys.extend(moved_formulas);

        let moved_removed: Vec<_> = self
            .removed_baseline
            .extract_if((at, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| (s >= end).then(|| (s - count, r, c)))
            .collect();
        self.removed_baseline.extend(moved_removed);
    }

    pub fn duplicate_sheet(&mut self, from: usize, to: usize, name: &str) {
        // 先克隆原表 `from` 在 overlay / formula_keys / removed_baseline 中的状态，
        // 再整体平移 `>= to` 下标并插入到 `to`。
        let cloned_overlay: Vec<_> = self
            .overlay
            .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
            .map(|(&(_, r, c), op)| {
                let mut dup = op.clone();
                Arc::make_mut(&mut dup).sheet = to;
                ((to, r, c), dup)
            })
            .collect();
        let cloned_formulas: Vec<_> = self
            .formula_keys
            .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
            .map(|&(_, r, c)| (to, r, c))
            .collect();
        let cloned_removed: Vec<_> = self
            .removed_baseline
            .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
            .map(|&(_, r, c)| (to, r, c))
            .collect();

        // 平移 >= to 下标（不触碰 baseline，下面统一 duplicate_sheet）
        let moved_overlay: Vec<_> = self
            .overlay
            .extract_if((to, 0, 0).., |_, _| true)
            .filter_map(|((s, r, c), mut op)| {
                let ns = s.checked_add(1).filter(|&i| i < MAX_SHEET_INDEX)?;
                Arc::make_mut(&mut op).sheet = ns;
                Some(((ns, r, c), op))
            })
            .collect();
        self.overlay.extend(moved_overlay);
        self.overlay.extend(cloned_overlay);

        let moved_formulas: Vec<_> = self
            .formula_keys
            .extract_if((to, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| {
                let ns = s.checked_add(1).filter(|&i| i < MAX_SHEET_INDEX)?;
                Some((ns, r, c))
            })
            .collect();
        self.formula_keys.extend(moved_formulas);
        self.formula_keys.extend(cloned_formulas);

        let moved_removed: Vec<_> = self
            .removed_baseline
            .extract_if((to, 0, 0).., |_| true)
            .filter_map(|(s, r, c)| {
                let ns = s.checked_add(1).filter(|&i| i < MAX_SHEET_INDEX)?;
                Some((ns, r, c))
            })
            .collect();
        self.removed_baseline.extend(moved_removed);
        self.removed_baseline.extend(cloned_removed);

        if let Some(base) = &mut self.baseline {
            base.duplicate_sheet(from, to, name);
        }
    }
}

impl std::ops::Index<&(usize, u32, u32)> for CellOps {
    type Output = Arc<Op>;
    fn index(&self, key: &(usize, u32, u32)) -> &Self::Output {
        &self.overlay[key]
    }
}

/// Use the same per-sheet reference context as the workbook's structural edit.
pub fn structural_reference_shifts(names: &[String], target: usize, op: &crate::structural::Structural)
    -> Vec<crate::refs::Shift> {
    let Some(name) = names.get(target) else { return Vec::new() };
    let base = op.reference_shift();
    names.iter().map(|own| crate::refs::Shift {
        target_sheet:name.clone(), own_sheet:own.clone(), ..base.clone()
    }).collect()
}

impl Op {
    pub fn shifted_formula(&self, shifts: &[crate::refs::Shift]) -> Option<String> {
        self.shifted_formula_for_source(shifts, false)
    }

    pub fn shifted_formula_for_source(&self, shifts: &[crate::refs::Shift], biff8: bool) -> Option<String> {
        let formula = self.formula.as_deref()?;
        let rewritten = crate::refs::rewrite_cell_for_source(formula, shifts.get(self.sheet)?, biff8);
        (rewritten != formula).then_some(rewritten)
    }

    pub fn permuted_formula(
        &self,
        names: &[String],
        target_sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) -> Option<String> {
        if n == 0 || from == at {
            return None;
        }
        let formula = self.formula.as_deref()?;
        let target_name = names.get(target_sheet)?;
        let own_name = names.get(self.sheet)?;
        let rewritten =
            crate::refs::permute_axis(formula, axis, from, n, at, target_name, own_name);
        (rewritten != formula).then_some(rewritten)
    }

    pub fn sheet_renamed_formula(&self, old_name: &str, new_name: &str) -> Option<String> {
        let formula = self.formula.as_deref()?;
        if !formula.contains('!') {
            return None;
        }
        let rewritten = crate::refs::rewrite_sheet(formula, old_name, Some(new_name));
        (rewritten != formula).then_some(rewritten)
    }

    pub fn sheet_deleted_formula(&self, old_name: &str, pre_order: &[String]) -> Option<String> {
        let formula = self.formula.as_deref()?;
        if !formula.contains('!') {
            return None;
        }
        let rewritten = crate::refs::rewrite_sheet(
            &crate::refs::retarget_3d_endpoint(formula, old_name, pre_order),
            old_name,
            None,
        );
        (rewritten != formula).then_some(rewritten)
    }

    pub fn delete_row_intervals_formula_for_source(
        &self,
        names: &[String],
        target_sheet: usize,
        intervals: &[(u32, u32)],
        biff8: bool,
    ) -> Option<String> {
        let del = crate::structural::RowDeleteMap::from_intervals(intervals)?;
        let formula = self.formula.as_deref()?;
        let target_name = names.get(target_sheet)?;
        let own_name = names.get(self.sheet)?;
        let rewritten = del.rewrite_formula_for_source(formula, own_name, target_name, biff8);
        (rewritten != formula).then_some(rewritten)
    }
}

pub fn delete_row_intervals_cell_ops(cells: &mut CellOps, sheet: usize, intervals: &[(u32, u32)]) {
    if intervals.is_empty() {
        return;
    }
    shift_cell_map_delete_rows(&mut cells.overlay, sheet, intervals, |op, row, col| {
        let cell = Arc::make_mut(op);
        cell.row = row;
        cell.col = col;
    });
    shift_coord_set_delete_rows(&mut cells.formula_keys, sheet, intervals);
    if cells.baseline.is_some() {
        shift_coord_set_delete_rows(&mut cells.removed_baseline, sheet, intervals);
        if let Some(base) = &mut cells.baseline {
            base.delete_row_intervals(sheet, intervals);
        }
    }
}

pub fn shift_cell_ops(cells: &mut CellOps, sheet: usize, op: &crate::structural::Structural) {
    shift_cell_map(&mut cells.overlay, sheet, op, |op, row, col| {
        let cell = Arc::make_mut(op);
        cell.row = row;
        cell.col = col;
    });
    shift_coord_set(&mut cells.formula_keys, sheet, op);
    if cells.baseline.is_some() {
        shift_coord_set(&mut cells.removed_baseline, sheet, op);
        if let Some(base) = &mut cells.baseline {
            base.shift_structural(sheet, op);
        }
    }
}

pub fn permute_cell_ops(
    cells: &mut CellOps,
    sheet: usize,
    axis: crate::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) {
    permute_cell_map(&mut cells.overlay, sheet, axis, from, n, at, |op, row, col| {
        let cell = Arc::make_mut(op);
        cell.row = row;
        cell.col = col;
    });
    permute_coord_set(&mut cells.formula_keys, sheet, axis, from, n, at);
    if cells.baseline.is_some() {
        permute_coord_set(&mut cells.removed_baseline, sheet, axis, from, n, at);
        if let Some(base) = &mut cells.baseline {
            base.permute_axis(sheet, axis, from, n, at);
        }
    }
}

impl Peer {
    pub fn new(site: u32) -> Self {
        Self { site, clock: 0, cells: CellOps::new(), peers: HashMap::new() }
    }

    /// 宿主启动时以 O(页数) CoW 快照建立只读基准（零逐格分配、零字符串克隆）
    pub fn seed_workbook(&mut self, wb: &crate::model::Workbook) -> BaselineBook {
        self.clock = self.clock.max(1);
        let base = BaselineBook::from_workbook(self.site, wb);
        self.cells.set_baseline(base.clone());
        base
    }

    /// 宿主启动时将磁盘基准单元格放入初始快照：所有未改基准格统一赋 `ts = 1`，
    /// 确保任何后加入成员首次编辑（`ts >= 2`）严格新于全部基准格，不会因 `local_set` 自增出数万时间戳而误判乱序丢弃。
    pub fn seed_cell(&mut self, sheet: usize, row: u32, col: u32, cell: &Cell) {
        self.clock = self.clock.max(1);
        let op = Op {
            sheet,
            row,
            col,
            value: ValueWire::from(&cell.value),
            formula: cell.formula.clone(),
            ts: 1,
            site: self.site,
        };
        self.cells.insert((sheet, row, col), op.into());
    }

    /// 本地编辑：递增逻辑时钟并返回要广播的操作
    pub fn local_set(&mut self, sheet: usize, row: u32, col: u32, cell: &Cell) -> Op {
        (*self.local_set_shared(sheet, row, col, cell)).clone()
    }

    pub fn local_set_shared(&mut self, sheet: usize, row: u32, col: u32, cell: &Cell) -> Arc<Op> {
        self.clock = self.clock.saturating_add(1);
        let op = Op {
            sheet,
            row,
            col,
            value: ValueWire::from(&cell.value),
            formula: cell.formula.clone(),
            ts: self.clock,
            site: self.site,
        };
        let op = Arc::new(op);
        self.cells.insert((sheet, row, col), op.clone());
        op
    }

    /// 应用远端操作；返回是否真的改动了本地状态
    pub fn apply(&mut self, op: Op) -> bool {
        self.apply_shared(op.into())
    }

    pub fn apply_shared(&mut self, op: Arc<Op>) -> bool {
        if !op.is_valid() {
            return false; // 越界坐标或离谱时间戳：不进副本，也不推高时钟
        }
        self.clock = self.clock.max(op.ts);
        let key = (op.sheet, op.row, op.col);
        match self.cells.overlay.entry(key) {
            std::collections::btree_map::Entry::Occupied(mut occ) => {
                if !op.newer_than(occ.get()) {
                    return false;
                }
                let had_formula = occ.get().formula.is_some();
                let has_formula = op.formula.is_some();
                if has_formula && !had_formula {
                    self.cells.formula_keys.insert(key);
                } else if !has_formula && had_formula {
                    self.cells.formula_keys.remove(&key);
                }
                if !self.cells.removed_baseline.is_empty() {
                    self.cells.removed_baseline.remove(&key);
                }
                occ.insert(op);
                true
            }
            std::collections::btree_map::Entry::Vacant(vac) => {
                if let Some(base) = self.cells.baseline.as_ref()
                    && !base.op_beats_baseline_with_removed(
                        &op,
                        self.cells.removed_baseline.contains(&key),
                    )
                {
                    return false;
                }
                if !self.cells.removed_baseline.is_empty() {
                    self.cells.removed_baseline.remove(&key);
                }
                if op.formula.is_some() {
                    self.cells.formula_keys.insert(key);
                }
                vac.insert(op);
                true
            }
        }
    }

    /// Batch-apply a collection of remote/restored ops with exact LWW parity against per-op `apply`.
    /// Uses bottom-up `BTreeMap` construction / `append` when the batch is large, valid, strictly
    /// sorted, beats any baseline timestamp, and does not overlap existing overlay keys.
    /// Returns the number of ops that actually updated local state.
    pub fn apply_batch(&mut self, ops: impl IntoIterator<Item = Op>) -> usize {
        self.apply_shared_batch(ops.into_iter().map(Arc::new))
    }

    fn check_shared_batch_fast(&self, batch: &[Arc<Op>]) -> Option<u64> {
        if batch.len() < 32 {
            return None;
        }
        let base_ref = self.cells.baseline.as_ref();
        let mut prev_key: Option<(usize, u32, u32)> = None;
        let mut max_ts = self.clock;
        for op in batch {
            if !op.is_valid() {
                return None;
            }
            if let Some(base) = base_ref
                && ((base.compacted_floor_ts > 0 && op.ts <= base.compacted_floor_ts)
                    || (op.ts, op.site) <= (base.base_ts, base.site))
            {
                return None;
            }
            let key = (op.sheet, op.row, op.col);
            if let Some(prev) = prev_key
                && key <= prev
            {
                return None;
            }
            prev_key = Some(key);
            max_ts = max_ts.max(op.ts);
        }
        let first_key = {
            let op = &batch[0];
            (op.sheet, op.row, op.col)
        };
        let last_key = prev_key?;
        let disjoint_overlay = self.cells.overlay.is_empty()
            || self
                .cells
                .overlay
                .range(first_key..=last_key)
                .next()
                .is_none();
        let disjoint_removed = self.cells.removed_baseline.is_empty()
            || self
                .cells
                .removed_baseline
                .range(first_key..=last_key)
                .next()
                .is_none();
        (disjoint_overlay && disjoint_removed).then_some(max_ts)
    }

    fn install_shared_batch_fast(&mut self, batch: Vec<Arc<Op>>, max_ts: u64) -> usize {
        let count = batch.len();
        let first_key = {
            let op = &batch[0];
            (op.sheet, op.row, op.col)
        };
        self.clock = max_ts;
        let mut fkeys: BTreeSet<(usize, u32, u32)> = batch
            .iter()
            .filter(|op| op.formula.is_some())
            .map(|op| (op.sheet, op.row, op.col))
            .collect();
        let mut built: BTreeMap<(usize, u32, u32), Arc<Op>> = batch
            .into_iter()
            .map(|op| ((op.sheet, op.row, op.col), op))
            .collect();
        if self.cells.overlay.is_empty() {
            self.cells.overlay = built;
        } else {
            let mut after = self.cells.overlay.split_off(&first_key);
            self.cells.overlay.append(&mut built);
            if !after.is_empty() {
                self.cells.overlay.append(&mut after);
            }
        }
        if !fkeys.is_empty() {
            if self.cells.formula_keys.is_empty() {
                self.cells.formula_keys = fkeys;
            } else {
                let mut after_f = self.cells.formula_keys.split_off(&first_key);
                self.cells.formula_keys.append(&mut fkeys);
                if !after_f.is_empty() {
                    self.cells.formula_keys.append(&mut after_f);
                }
            }
        }
        count
    }

    pub fn apply_shared_batch(&mut self, ops: impl IntoIterator<Item = Arc<Op>>) -> usize {
        let iter = ops.into_iter();
        let (low, _) = iter.size_hint();
        if low < 32 {
            let mut applied = 0usize;
            for op in iter {
                if self.apply_shared(op) {
                    applied += 1;
                }
            }
            return applied;
        }
        let batch: Vec<Arc<Op>> = iter.collect();
        if let Some(max_ts) = self.check_shared_batch_fast(&batch) {
            return self.install_shared_batch_fast(batch, max_ts);
        }
        let mut applied = 0usize;
        for op in batch {
            if self.apply_shared(op) {
                applied += 1;
            }
        }
        applied
    }

    /// Apply a batch of shared ops, returning `None` when every op in `ops` was accepted
    /// (zero extra `Vec` allocation on the disjoint sorted fast path) or `Some(accepted)`
    /// preserving exact LWW acceptance order when any op was rejected.
    pub fn apply_shared_batch_accepted(&mut self, ops: &[Arc<Op>]) -> Option<Vec<Arc<Op>>> {
        if let Some(max_ts) = self.check_shared_batch_fast(ops) {
            let _ = self.install_shared_batch_fast(ops.to_vec(), max_ts);
            return None;
        }
        let mut all_accepted = true;
        let mut accepted = Vec::new();
        for (idx, op) in ops.iter().enumerate() {
            if self.apply_shared(op.clone()) {
                if !all_accepted {
                    accepted.push(op.clone());
                }
            } else if all_accepted {
                all_accepted = false;
                accepted.reserve(ops.len().saturating_sub(1));
                accepted.extend(ops[..idx].iter().cloned());
            }
        }
        (!all_accepted).then_some(accepted)
    }

    /// 强制以宿主权威版本覆盖单格状态（用于租约冲突被宿主驳回后的本地回滚）
    pub fn force_cell(&mut self, sheet: usize, row: u32, col: u32, op: Option<Op>) {
        let key = (sheet, row, col);
        match op {
            Some(op) if !op.is_valid() => {}
            Some(op) => {
                self.clock = self.clock.max(op.ts);
                self.cells.insert(key, op.into());
            }
            None => {
                self.cells.remove(&key);
            }
        }
    }

    /// 结构性增删行列后同步平移副本状态坐标
    pub fn shift_structural(&mut self, sheet: usize, op: &crate::structural::Structural) {
        shift_cell_ops(&mut self.cells, sheet, op);
    }

    /// 平移副本坐标并仅针对实际含公式的单元格改写引用（跳过百万纯数值格）
    pub fn shift_structural_with_formulas(
        &mut self,
        names: &[String],
        sheet: usize,
        op: &crate::structural::Structural,
    ) {
        let biff8 = self.cells.baseline().is_some_and(|b| b.biff8);
        self.shift_structural_for_source(names, sheet, op, biff8);
    }

    pub fn shift_structural_for_source(
        &mut self,
        names: &[String],
        sheet: usize,
        op: &crate::structural::Structural,
        biff8: bool,
    ) {
        shift_cell_ops(&mut self.cells, sheet, op);
        let shifts = structural_reference_shifts(names, sheet, op);
        self.cells.rewrite_formulas_for_source(&shifts, biff8);
    }

    /// 整行/整列块移动后同步双射置换副本状态坐标
    pub fn permute_axis(
        &mut self,
        sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) {
        permute_cell_ops(&mut self.cells, sheet, axis, from, n, at);
    }


    /// Update overlays only if the exact pre-move formula was present. If the
    /// current observer resides in the compacted baseline, repair it there.
    /// Retain the author, clock, manual result and declaration.
    pub fn permute_axis_patch(
        &mut self,
        names: &[String],
        p: &crate::room_tx::AxisPermutePatch,
        forward: bool,
    ) {
        let (axis, from, n, at) = p.effective_move(forward);
        if forward || p.formula_repairs().is_empty() {
            self.permute_axis_with_formulas(names, p.sheet, axis, from, n, at);
            return;
        }
        let before =
            self.cells.baseline.as_mut().map_or_else(Vec::new, |base| base.save_axis_observers(p, false));
        let overlay = p
            .formula_repairs()
            .iter()
            .filter(|g| {
                self.cells
                    .get_overlay(&(g.sheet, g.after_row, g.after_col))
                    .is_some_and(|op| op.formula.as_deref() == g.after.formula.as_deref())
            })
            .collect::<Vec<_>>();
        self.permute_axis_with_formulas(names, p.sheet, axis, from, n, at);
        if let Some(base) = &mut self.cells.baseline {
            base.finish_axis_observers(&before);
        }
        for g in overlay {
            if let Some(op) = self.cells.overlay.get_mut(&(g.sheet, g.before_row, g.before_col))
                && let Some(text) = g.before.formula.as_deref()
            {
                Arc::make_mut(op).formula = Some(Arc::from(text));
            }
        }
    }

    /// 整行/整列块移动后双射置换副本坐标，并仅针对实际含公式的单元格改写引用
    pub fn permute_axis_with_formulas(
        &mut self,
        names: &[String],
        sheet: usize,
        axis: crate::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) {
        permute_cell_ops(&mut self.cells, sheet, axis, from, n, at);
        self.cells
            .rewrite_formulas_axis_permute(names, sheet, axis, from, n, at);
    }

    /// 批量删除不连续行区间后单遍平移副本坐标并改写全工作簿公式引用（与逆序逐段删除完全等价）。
    pub fn delete_row_intervals_with_formulas(
        &mut self,
        names: &[String],
        sheet: usize,
        intervals: &[(u32, u32)],
    ) {
        let biff8 = self.cells.baseline().is_some_and(|b| b.biff8);
        self.delete_row_intervals_for_source(names, sheet, intervals, biff8);
    }

    pub fn delete_row_intervals_for_source(
        &mut self,
        names: &[String],
        sheet: usize,
        intervals: &[(u32, u32)],
        biff8: bool,
    ) {
        if intervals.is_empty() {
            return;
        }
        delete_row_intervals_cell_ops(&mut self.cells, sheet, intervals);
        self.cells
            .rewrite_formulas_delete_row_intervals(names, sheet, intervals, biff8);
    }

    /// 按 `batch` 单遍平移副本坐标并改写全工作簿公式引用。
    pub fn shift_structural_batch_for_source(
        &mut self,
        names: &[String],
        sheet: usize,
        batch: &StructuralBatch,
        biff8: bool,
    ) {
        self.cells.shift_structural_batch(names, sheet, batch, biff8);
    }

    /// 工作表插入后同步平移副本状态中的所有表索引
    pub fn insert_sheets(&mut self, at: usize, count: usize) {
        self.cells.insert_sheets(at, count);
    }

    /// 工作表删除后同步平移副本状态中的所有表索引，并丢弃被删工作表的格状态
    pub fn remove_sheets(&mut self, at: usize, count: usize) {
        self.cells.remove_sheets(at, count);
    }

    /// 工作表重排后同步置换副本状态中的所有表索引
    pub fn reorder_sheet(&mut self, from: usize, to: usize) {
        self.cells.reorder_sheet(from, to);
    }

    /// 工作表重命名后同步改写副本状态中的跨表公式引用
    pub fn rename_sheet_formulas(&mut self, idx: usize, old_name: &str, new_name: &str) {
        self.cells.rename_sheet_formulas(idx, old_name, new_name);
    }

    /// 工作表删除后同步丢弃被删表状态、平移其余表下标，并改写跨表及三维引用公式
    pub fn delete_sheet_with_formulas(&mut self, at: usize, old_name: &str, pre_order: &[String]) {
        self.cells.delete_sheet_with_formulas(at, old_name, pre_order);
    }

    /// 工作表复制后同步克隆原表状态至目标位置并平移其余表下标
    pub fn duplicate_sheet(&mut self, from: usize, to: usize, name: &str) {
        self.cells.duplicate_sheet(from, to, name);
    }

    pub fn snapshot(&self) -> Vec<Op> {
        let Some(base) = self.cells.baseline() else {
            return self.cells.values().map(|op| op.as_ref().clone()).collect();
        };
        let mut merged: BTreeMap<(usize, u32, u32), Op> = BTreeMap::new();
        for si in 0..base.sheet_count() {
            base.for_each_sheet_cell_try(si, |row, col, cell| {
                let key = (si, row, col);
                if !self.cells.removed_baseline.contains(&key) {
                    let (ts, site) = base.stamp(key);
                    merged.insert(
                        key,
                        Op {
                            sheet: si,
                            row,
                            col,
                            value: ValueWire::from(&cell.value),
                            formula: cell.formula.clone(),
                            ts,
                            site,
                        },
                    );
                }
                true
            });
        }
        for (&key, op) in self.cells.iter() {
            merged.insert(key, op.as_ref().clone());
        }
        merged.into_values().collect()
    }

    pub fn merge_snapshot(&mut self, ops: Vec<Op>) -> Vec<Op> {
        let mut applied = Vec::new();
        for op in ops {
            if self.apply(op.clone()) {
                applied.push(op);
            }
        }
        applied
    }

    /// 把当前状态写回表格（清掉已被删除的格子）
    /// 只把指定的这几个格子写回对应工作表（协作增量用，避免整表重写）
    pub fn apply_list_to_workbook(&self, wb: &mut crate::model::Workbook, keys: &[(usize, u32, u32)]) {
        for (si, r, c) in keys {
            if let Some(op) = self.cells.get(&(*si, *r, *c)) {
                if let Some(sheet) = wb.sheets.get_mut(*si) {
                    let cell = Cell { value: Value::from(&op.value), formula: op.formula.clone() };
                    sheet.apply_collab_cell(*r, *c, cell);
                }
            } else if let Some(sheet) = wb.sheets.get_mut(*si) {
                sheet.apply_collab_cell(*r, *c, Cell::default());
            }
        }
    }

    /// 整本工作簿写回（加入房间时用）
    pub fn apply_all_to_workbook(&self, wb: &mut crate::model::Workbook) {
        if let Some(base) = self.cells.baseline() {
            for si in 0..base.sheet_count() {
                if let Some(dst) = wb.sheets.get_mut(si) {
                    base.for_each_sheet_cell_try(si, |row, col, cell| {
                        if !self.cells.removed_baseline.contains(&(si, row, col)) {
                            dst.apply_collab_cell(row, col, cell.clone());
                        }
                        true
                    });
                }
            }
        }
        for ((si, r, c), op) in self.cells.iter() {
            if let Some(sheet) = wb.sheets.get_mut(*si) {
                let cell = Cell { value: Value::from(&op.value), formula: op.formula.clone() };
                sheet.apply_collab_cell(*r, *c, cell);
            }
        }
    }

    /// 兼容旧调用：只写第 0 张表
    pub fn apply_to_sheet(&self, sheet: &mut Sheet) {
        if let Some(base) = self.cells.baseline() {
            base.for_each_sheet_cell_try(0, |row, col, cell| {
                if !self.cells.removed_baseline.contains(&(0, row, col)) {
                    sheet.apply_collab_cell(row, col, cell.clone());
                }
                true
            });
        }
        for ((si, r, c), op) in self.cells.iter() {
            if *si != 0 {
                continue;
            }
            let cell = Cell { value: Value::from(&op.value), formula: op.formula.clone() };
            sheet.apply_collab_cell(*r, *c, cell);
        }
    }
}

/// 新加入者单批次上限保护（全量快照按 `SNAPSHOT_CHUNK_OPS` 流式分片传输）
pub const MAX_SNAPSHOT_OPS: usize = MAX_BATCH_ITEMS;

#[cfg(test)]
mod tests {
    use super::*;

    fn cell_num(n: f64) -> Cell {
        Cell { value: Value::Number(n), formula: None }
    }

    #[test]
    fn hostile_coordinates_and_clocks_are_rejected() {
        use crate::structural::Structural;
        let op = |sheet: usize, row: u32, col: u32, ts: u64| Op {
            sheet,
            row,
            col,
            value: ValueWire::Number(1.0),
            formula: None,
            ts,
            site: 9,
        };
        let mut p = Peer::new(1);
        assert!(!p.apply(op(0, 0, 4_000_000_000, 5)), "列号越界");
        assert!(!p.apply(op(0, MAX_ROWS, 0, 5)), "行号越界");
        assert!(!p.apply(op(MAX_SHEET_INDEX, 0, 0, 5)), "表序号越界");
        assert!(!p.apply(op(0, 0, 0, u64::MAX)), "时间戳越界");
        assert!(p.cells.is_empty());
        assert_eq!(p.clock, 0, "被拒的报文不得推高逻辑时钟");
        assert!(p.apply(op(0, MAX_ROWS - 1, MAX_COLS - 1, 5)), "表内最后一格合法");

        // 本地自增永不溢出
        p.clock = u64::MAX;
        let mine = p.local_set(0, 0, 0, &cell_num(1.0));
        assert_eq!(mine.ts, u64::MAX);

        let s = |op: Structural| Msg::Structural { site: 1, sheet: 0, op };
        assert!(s(Structural::InsertRows { at: 5, n: 3 }).is_within_limits());
        assert!(!s(Structural::InsertRows { at: 5, n: u32::MAX }).is_within_limits());
        assert!(!s(Structural::DeleteCols { at: MAX_COLS, n: 1 }).is_within_limits());
        assert!(!s(Structural::InsertCols { at: 0, n: 0 }).is_within_limits());
        let merge = |r2: u32, c2: u32| Msg::MergeOp { site: 1, sheet: 0, ts: 1, r1: 2, c1: 2, r2, c2, on: true };
        assert!(merge(3, 3).is_within_limits());
        assert!(!merge(1, 3).is_within_limits(), "r2 < r1");
        assert!(!merge(3, MAX_COLS).is_within_limits());
        assert!(!Msg::Op(op(0, 0, 0, MAX_LOGICAL_TS + 1)).is_within_limits());
        assert!(!Msg::Rename { site: 1, name: "x".repeat(MAX_SHORT_TEXT + 1) }.is_within_limits());
    }

    #[test]
    fn guest_write_permissions_and_clock_are_checked_against_room_state() {
        for tab in [
            SheetTabSync::Add { name: "New".into() },
            SheetTabSync::Delete { index: 0 },
            SheetTabSync::Rename { index: 0, name: "Renamed".into() },
            SheetTabSync::Move { from: 0, to: 1 },
            SheetTabSync::Visibility { name: "Sheet1".into(), hidden: true, very_hidden: true },
        ] {
            let kind = SheetMetaKind::SheetTab(tab);
            let live = Msg::SheetMetaOp { site: 2, sheet: 0, ts: 0, kind: kind.clone() };
            let snapshot = Msg::SheetMetaSnapshot { items: vec![(0, kind)] };
            for msg in [live, snapshot] {
                assert!(msg.is_within_limits(), "host messages remain valid");
                assert!(msg.validate_guest_write(1).is_err());
            }
        }
        let high = 1_u64 << 40;
        let max = high + MAX_SORT_CELLS + MAX_BATCH_ITEMS as u64;
        let op = |ts| Op {
            sheet: 0, row: 0, col: 0, value: ValueWire::Number(42.), formula: None, ts, site: 2,
        };
        for ts in [1, high, high + 1, max] {
            assert!(Msg::Op(op(ts)).validate_guest_write(high).is_ok());
        }
        assert!(Msg::Op(op(max + 1)).validate_guest_write(high).is_err());
        assert!(Msg::Op(op(MAX_LOGICAL_TS)).validate_guest_write(MAX_LOGICAL_TS - 1).is_err());
        assert!(Msg::SortData { first_ts: high, items: vec![(op(high + 1), None)] }
            .validate_guest_write(high).is_ok());
        for msg in [
            Msg::Snapshot { ops: vec![op(high)] },
            Msg::SnapshotChunk { ops: vec![op(high)], last: true },
            Msg::SortData { first_ts: high, items: vec![(op(MAX_LOGICAL_TS), None)] },
            Msg::StyleOp { site: 2, sheet: 0, ts: max + 1, items: Vec::new() },
            Msg::SheetMetaOp { site: 2, sheet: 0, ts: max + 1, kind: SheetMetaKind::Freeze(None) },
        ] {
            assert!(msg.validate_guest_write(high).is_err());
        }
    }

    #[test]
    fn two_peers_converge() {
        let mut a = Peer::new(1);
        let mut b = Peer::new(2);

        let op1 = a.local_set(0, 0, 0, &cell_num(1.0));
        let op2 = b.local_set(0, 0, 1, &cell_num(2.0));

        b.apply(op1.clone());
        a.apply(op2.clone());

        assert_eq!(a.cells.len(), 2);
        assert_eq!(b.cells.len(), 2);
        assert_eq!(a.cells[&(0, 0, 0)].value, b.cells[&(0, 0, 0)].value);
        assert_eq!(a.cells[&(0, 0, 1)].value, b.cells[&(0, 0, 1)].value);
    }

    #[test]
    fn concurrent_same_cell_resolves_deterministically() {
        let mut a = Peer::new(1);
        let mut b = Peer::new(2);
        // 双方都以为自己是第 1 次写入
        let opa = a.local_set(0, 5, 5, &cell_num(10.0));
        let opb = b.local_set(0, 5, 5, &cell_num(20.0));
        assert_eq!(opa.ts, 1);
        assert_eq!(opb.ts, 1);

        a.apply(opb.clone());
        b.apply(opa.clone());
        // 时间戳相同 → 比站点号，2 大，所以 B 的值胜出
        assert_eq!(a.cells[&(0, 5, 5)].value, ValueWire::Number(20.0));
        assert_eq!(b.cells[&(0, 5, 5)].value, ValueWire::Number(20.0));
    }

    #[test]
    fn later_edit_wins_over_earlier() {
        let mut a = Peer::new(1);
        let op1 = a.local_set(0, 0, 0, &cell_num(1.0));
        let op2 = a.local_set(0, 0, 0, &cell_num(2.0));
        let mut b = Peer::new(9);
        b.apply(op2);
        // 迟到的旧操作不能覆盖新值
        assert!(!b.apply(op1));
        assert_eq!(b.cells[&(0, 0, 0)].value, ValueWire::Number(2.0));
    }

    #[test]
    fn snapshot_brings_new_peer_up_to_date() {
        let mut a = Peer::new(1);
        a.local_set(0, 0, 0, &cell_num(1.0));
        a.local_set(0, 1, 0, &cell_num(2.0));
        let mut c = Peer::new(3);
        c.merge_snapshot(a.snapshot());
        assert_eq!(c.cells.len(), 2);
        // 新来者的后续编辑时间戳要大于快照里的最大值
        let op = c.local_set(0, 2, 0, &cell_num(3.0));
        assert!(op.ts > 2);
    }

    #[test]
    fn deletions_sync_as_empty_writes() {
        let mut a = Peer::new(1);
        a.local_set(0, 0, 0, &cell_num(1.0));
        let del = a.local_set(0, 0, 0, &Cell::default());
        let mut b = Peer::new(2);
        b.apply(del);
        assert_eq!(b.cells[&(0, 0, 0)].value, ValueWire::Empty);
    }

    #[test]
    fn seed_workbook_cow_baseline_and_palette_encoding_preserve_semantics() {
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("共享文本".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(10.0), formula: Some("=A1".into()) });

        let mut host_peer = Peer::new(5);
        let base = host_peer.seed_workbook(&wb);
        assert_eq!(base.sheets.len(), 1);
        assert_eq!(host_peer.cells.len(), 2);
        assert_eq!(
            host_peer.cells.get(&(0, 0, 0)).unwrap().value,
            ValueWire::Text("共享文本".into())
        );

        // Stale remote write at ts=1 with lower site loses to baseline (ts=1, site=5)
        assert!(!host_peer.apply(Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(99.0),
            formula: None,
            ts: 1,
            site: 2,
        }));
        // Newer write at ts=2 wins over baseline
        assert!(host_peer.apply(Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(42.0),
            formula: None,
            ts: 2,
            site: 2,
        }));

        // Structural insert shifts both baseline formula cell and overlay cell
        host_peer.shift_structural_with_formulas(
            &["Sheet1".to_string()],
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 2 },
        );
        assert_eq!(
            host_peer.cells.get(&(0, 2, 0)).unwrap().value,
            ValueWire::Number(42.0)
        );
        assert_eq!(
            host_peer.cells.get(&(0, 3, 0)).unwrap().formula.as_deref(),
            Some("=A3")
        );

        let mut st_a = crate::style::CellStyle::default();
        st_a.bold = true;
        let mut st_b = crate::style::CellStyle::default();
        st_b.italic = true;
        let raw_items = vec![
            (0, 0, st_a.clone()),
            (0, 1, st_b.clone()),
            (0, 2, st_a.clone()),
        ];
        let (palette, items) = encode_style_palette(&raw_items);
        assert_eq!(palette.len(), 2);
        assert_eq!(items, vec![(0, 0, 0), (0, 1, 1), (0, 2, 0)]);
        assert!(Msg::StylePaletteOp {
            site: 5,
            sheet: 0,
            ts: 3,
            palette: palette.clone(),
            items: items.clone(),
        }
        .is_within_limits());
        assert_eq!(decode_style_palette(&palette, &items).unwrap(), raw_items);
    }

    #[test]
    fn compact_msg_codec_roundtrips_all_hot_variants_and_shrinks_wire_size() {
        // 1. 覆盖全部 ValueWire 变体与公式的批量 Ops / SnapshotChunk
        let ops: Vec<Op> = (0..200u32)
            .map(|r| Op {
                sheet: (r % 2) as usize,
                row: r,
                col: r % 8,
                value: match r % 6 {
                    0 => ValueWire::Number(r as f64 * 1.25),
                    1 => ValueWire::Empty,
                    2 => ValueWire::Bool(false),
                    3 => ValueWire::Bool(true),
                    4 => ValueWire::Text(format!("行{r}").into()),
                    _ => ValueWire::Error("#DIV/0!".into()),
                },
                formula: (r % 5 == 0).then(|| format!("=A{}", r + 1).into()),
                ts: 100 + u64::from(r),
                site: 7,
            })
            .collect();

        let refs: Vec<&Op> = ops.iter().collect();
        let compact_chunk = encode_snapshot_chunk_ref_compact(&refs, true);
        let json_chunk = serde_json::to_string(&SnapshotChunkRef {
            t: "SnapshotChunk",
            ops: &refs,
            last: true,
        })
        .unwrap();
        assert!(
            compact_chunk.len() * 2 < json_chunk.len(),
            "紧凑二进制批量帧应显著小于 JSON：compact={} vs json={}",
            compact_chunk.len(),
            json_chunk.len()
        );
        match decode_msg_compact(&compact_chunk).expect("decode compact chunk") {
            Msg::SnapshotChunk { ops: got, last } => {
                assert!(last);
                assert_eq!(got, ops);
            }
            other => panic!("unexpected decoded msg: {other:?}"),
        }

        // 2. Arc<Op> 零克隆编码
        let shared: Vec<Arc<Op>> = ops[..3].iter().cloned().map(Arc::new).collect();
        let raw_arc = encode_arc_ops_compact(&shared);
        match decode_msg_compact(&raw_arc).expect("decode arc ops") {
            Msg::Ops { ops: got } => assert_eq!(got, ops[..3]),
            other => panic!("unexpected: {other:?}"),
        }

        // 3. 调色板样式、光标、水位线与 JSON 兜底控制帧
        let mut st = crate::style::CellStyle::default();
        st.bold = true;
        let pal_op = Msg::StylePaletteOp {
            site: 3,
            sheet: 1,
            ts: 55,
            palette: vec![st.clone()],
            items: vec![(10, 2, 0), (11, 2, 0)],
        };
        let raw_pal = encode_msg_compact(&pal_op);
        match decode_msg_compact(&raw_pal).unwrap() {
            Msg::StylePaletteOp { site, sheet, ts, palette, items } => {
                assert_eq!((site, sheet, ts, palette, items), (3, 1, 55, vec![st.clone()], vec![(10, 2, 0), (11, 2, 0)]));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let wm = Msg::Watermark { seq: 9876, structure_revision: 4, ack_site: 0, ack_ts: 0 };
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&wm)),
            Some(Msg::Watermark { seq: 9876, structure_revision: 4, ack_site: 0, ack_ts: 0 })
        ));
        let wm_ack = Msg::Watermark { seq: 9877, structure_revision: 4, ack_site: 2, ack_ts: 42 };
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&wm_ack)),
            Some(Msg::Watermark { seq: 9877, structure_revision: 4, ack_site: 2, ack_ts: 42 })
        ));

        let cur = Msg::CursorMsg(Cursor {
            site: 2,
            name: "张三".into(),
            color: 2,
            sheet: 0,
            row: 8,
            col: 4,
            end_row: Some(12),
            end_col: Some(6),
        });
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&cur)),
            Some(Msg::CursorMsg(ref c)) if c.name == "张三" && (c.row, c.col) == (8, 4) && (c.end_row, c.end_col) == (Some(12), Some(6))
        ));

        let rename = Msg::Rename { site: 2, name: "新名字".into() };
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&rename)),
            Some(Msg::Rename { site: 2, ref name }) if name == "新名字"
        ));

        // 4. 原生二进制 UpdateSlice（零 Base64 + 站点头快速窥探 + 繁忙拒绝信号）
        let bin_slice = encode_update_slice_compact(2, 5, "1.77", 196_608, 600_000, &[0xAB, 0xCD, 0xEF], false);
        assert_eq!(peek_compact_update_slice_target(&bin_slice), Some((2, 5)));
        let decoded_slice = decode_msg_compact(&bin_slice).expect("decode binary UpdateSlice");
        assert!(decoded_slice.is_within_limits());
        match decoded_slice {
            Msg::UpdateSlice { from_site, to_site, version, offset, total, data_b64, raw_data, done, req_id } => {
                assert_eq!(req_id, 0);
                assert_eq!((from_site, to_site, version.as_str(), offset, total, done), (2, 5, "1.77", 196_608, 600_000, false));
                assert!(data_b64.is_empty());
                assert_eq!(raw_data, vec![0xAB, 0xCD, 0xEF]);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let busy_reject = encode_update_slice_compact(2, 5, "1.77", 0, 0, &[], true);
        let decoded_reject = decode_msg_compact(&busy_reject).expect("decode busy reject");
        assert!(decoded_reject.is_within_limits());
    }

    #[test]
    fn install_guest_snapshot_preserves_sheet_metadata_themes_and_save_dirty_flags() {
        let mut wb = crate::model::Workbook::new_blank();
        // 单样式原表挂载主题色与 quotePrefix，验证无种子重映射也不会覆盖索引 0 样式扩展
        let custom_theme = crate::style_theme::XfTheme {
            font: Some(crate::style_theme::ThemeRef { idx: 4, tint: 0.25 }),
            fill: None,
        };
        wb.styles.set_theme(0, custom_theme);
        wb.styles.set_quote(0, true);

        let sh0 = &mut wb.sheets[0];
        sh0.cols.set(0, 165.0);
        sh0.rows.set(0, 28.0);
        sh0.freeze = Some((1, 1));
        sh0.merge_range(4, 0, 5, 1);
        sh0.merge_range(7, 0, 8, 1);
        sh0.cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 10, 0)],
            rules: Vec::new(),
            pivot: false,
        });
        sh0.dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 0, 5, 0)],
            kind: crate::dv::DvKind::List,
            op: crate::dv::DvOp::Between,
            f1: "A,B,C".into(),
            f2: String::new(),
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
        sh0.tables.push(crate::table::Table {
            name: "TblBudget".into(),
            display: "TblBudget".into(),
            range: (0, 0, 3, 1),
            columns: vec!["科目".into(), "金额".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh0.charts.push(crate::charts::Chart {
            kind: crate::charts::ChartKind::Column,
            title: "预算柱状图".into(),
            legend: true,
            anchor: (0, 3, 10, 8),
            legend_pos: "r".into(),
            part: "xl/charts/chart1.xml".into(),
            drawing: "xl/drawings/drawing1.xml".into(),
            ..Default::default()
        });
        sh0.edited = false;
        sh0.styles_dirty = false;
        sh0.merges_dirty = false;

        let mut src_styles = crate::style::StyleTable::new();
        let mut bold = crate::style::CellStyle::default();
        bold.bold = true;
        let bold_src_id = src_styles.intern(bold);

        let mut src_sh0 = Sheet::new("Sheet1");
        src_sh0.loading = true;
        src_sh0.set(0, 0, Cell { value: Value::Number(88.0), formula: None });
        src_sh0.set_style_loaded(0, 0, bold_src_id);

        install_guest_snapshot_into_workbook(
            &mut wb,
            vec![src_sh0],
            src_styles,
            false,
            &[(0, 7, 0, 8, 1, false), (0, 1, 0, 2, 1, true)],
        );

        assert_eq!(wb.styles.theme_of(0), custom_theme);
        assert!(wb.styles.quote_of(0));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(88.0));
        assert!(wb.styles.get(wb.sheets[0].style_of(0, 0)).bold);
        assert!(wb.sheets[0].edited && wb.sheets[0].styles_dirty);
        assert!((wb.sheets[0].cols.pos(1) - 165.0).abs() < 0.05);
        assert!((wb.sheets[0].rows.pos(1) - 28.0).abs() < 0.05);
        assert_eq!(wb.sheets[0].freeze, Some((1, 1)));
        assert_eq!(wb.sheets[0].cf.blocks.len(), 1);
        assert_eq!(wb.sheets[0].dv.len(), 1);
        assert_eq!(wb.sheets[0].tables.len(), 1);
        assert_eq!(wb.sheets[0].charts.len(), 1);
        assert_eq!(wb.sheets[0].merge_at(4, 0), Some((4, 0, 5, 1)));
        assert_eq!(wb.sheets[0].merge_at(7, 0), None);
        assert_eq!(wb.sheets[0].merge_at(1, 0), Some((1, 0, 2, 1)));
    }

    #[test]
    fn pivot_sync_msgs_compact_roundtrip_limits_and_legacy_hello_welcome_defaults() {
        let legacy_hello: Msg =
            serde_json::from_str(r#"{"t":"Hello","site":1,"name":"a","doc":"d","proof":"p"}"#)
                .unwrap();
        assert!(matches!(legacy_hello, Msg::Hello { pivot_sync: false, .. }));
        let legacy_welcome: Msg =
            serde_json::from_str(r#"{"t":"Welcome","site":2,"doc":"d","peers":[]}"#).unwrap();
        assert!(matches!(legacy_welcome, Msg::Welcome { pivot_sync: false, .. }));

        let patch = Arc::new(crate::pivot_sync::PivotSyncPatch {
            label: "刷新透视表".into(),
            ..Default::default()
        });
        let req = Msg::PivotSyncRequest {
            site: 2,
            id: 11,
            revision: 3,
            patch: patch.clone(),
        };
        assert!(req.is_within_limits());
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&req)),
            Some(Msg::PivotSyncRequest { site: 2, id: 11, revision: 3, .. })
        ));

        let committed = Msg::PivotSyncCommitted {
            site: 2,
            id: 11,
            first_ts: 100,
            seq: 5,
            patch: patch.clone(),
        };
        assert!(committed.is_within_limits());
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&committed)),
            Some(Msg::PivotSyncCommitted { site: 2, id: 11, first_ts: 100, seq: 5, .. })
        ));

        let rejected = Msg::PivotSyncRejected {
            id: 11,
            reason: "版本已变化".into(),
        };
        assert!(rejected.is_within_limits());
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&rejected)),
            Some(Msg::PivotSyncRejected { id: 11, ref reason }) if reason == "版本已变化"
        ));

        let ack = Msg::PivotSyncAck { site: 2, seq: 5 };
        assert!(ack.is_within_limits());
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact(&ack)),
            Some(Msg::PivotSyncAck { site: 2, seq: 5 })
        ));

        // Hostile bounds checks.
        assert!(!Msg::PivotSyncRequest { site: 2, id: 0, revision: 0, patch: patch.clone() }.is_within_limits());
        assert!(!Msg::PivotSyncCommitted { site: 2, id: 1, first_ts: MAX_LOGICAL_TS + 1, seq: 1, patch }.is_within_limits());
        assert!(!Msg::PivotSyncAck { site: 2, seq: MAX_LOGICAL_TS + 1 }.is_within_limits());
        assert!(!Msg::PivotSyncRejected { id: 1, reason: "x".repeat(MAX_SHORT_TEXT + 1) }.is_within_limits());
    }

    #[test]
    fn peer_baseline_and_lock_table_remap_sheets_on_insert_and_remove() {
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, cell_num(10.0));
        let mut sh1 = Sheet::new("Sheet2");
        sh1.set(1, 1, cell_num(20.0));
        sh1.set(2, 2, cell_num(30.0));
        wb.sheets.push(sh1);

        let mut peer = Peer::new(1);
        peer.seed_workbook(&wb);
        // Live formula overlay on sheet 1 + remove a baseline cell on sheet 1.
        let fcell = Cell { value: Value::Number(50.0), formula: Some("=B2+10".into()) };
        peer.local_set(1, 3, 3, &fcell);
        peer.cells.remove(&(1, 2, 2));

        let mut locks = LockTable::default();
        assert_eq!(locks.request(0, 0, 0, 1, "A", 100), LockOutcome::Granted);
        assert_eq!(locks.request(1, 1, 1, 2, "B", 100), LockOutcome::Granted);

        // Insert 2 sheets at index 1 -> old sheet 1 shifts to sheet 3.
        peer.insert_sheets(1, 2);
        locks.shift_sheets_insert(1, 2);

        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(10.0));
        assert!(peer.cells.get(&(1, 1, 1)).is_none());
        assert!(peer.cells.get(&(2, 1, 1)).is_none());
        assert_eq!(peer.cells.get(&(3, 1, 1)).unwrap().value, ValueWire::Number(20.0));
        assert!(peer.cells.get(&(3, 2, 2)).is_none(), "removed_baseline must shift with sheet");
        let moved_formula = peer.cells.get(&(3, 3, 3)).expect("overlay op must shift");
        assert_eq!(moved_formula.sheet, 3, "op.sheet inside Arc<Op> must be updated");
        assert_eq!(moved_formula.formula.as_deref(), Some("=B2+10"));
        assert_eq!(locks.holder(0, 0, 0).map(|h| h.site), Some(1));
        assert!(locks.holder(1, 1, 1).is_none());
        assert_eq!(locks.holder(3, 1, 1).map(|h| h.site), Some(2));

        // Add live cell and lock on inserted sheet 1, then remove sheets 1..3.
        peer.local_set(1, 0, 0, &cell_num(99.0));
        assert_eq!(locks.request(1, 0, 0, 3, "C", 100), LockOutcome::Granted);
        peer.remove_sheets(1, 2);
        locks.shift_sheets_delete(1, 2);

        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(10.0));
        assert!(peer.cells.get(&(1, 0, 0)).is_none(), "removed sheet ops must be dropped");
        assert_eq!(peer.cells.get(&(1, 1, 1)).unwrap().value, ValueWire::Number(20.0));
        assert!(peer.cells.get(&(1, 2, 2)).is_none());
        let restored_formula = peer.cells.get(&(1, 3, 3)).expect("shifted back overlay op");
        assert_eq!(restored_formula.sheet, 1);
        assert!(peer.cells.get(&(3, 3, 3)).is_none());
        assert_eq!(locks.holder(0, 0, 0).map(|h| h.site), Some(1));
        assert!(locks.holder(1, 0, 0).is_none(), "removed sheet lock must be dropped");
        assert_eq!(locks.holder(1, 1, 1).map(|h| h.site), Some(2));
        assert!(locks.holder(3, 1, 1).is_none());
    }

    #[test]
    fn protocol_generation_negotiation_matrix_and_copy() {
        // Window invariant: current generation N supports N and N - 1.
        assert_eq!(PROTOCOL_GEN_CURRENT, 15);
        assert_eq!(PROTOCOL_GEN_MIN_SUPPORTED, 14);
        assert_eq!(PROTOCOL_GEN_CANVAS_OBJECT_TX, 5);
        assert_eq!(PROTOCOL_GEN_SHEET_FILTER_SYNC, 6);
        assert_eq!(PROTOCOL_GEN_PEER_EQ_META, 6);
        assert_eq!(PROTOCOL_GEN_DYNAMIC_ARRAY_TX, 7);
        assert_eq!(PROTOCOL_GEN_COMPACT_PERF_V8, 8);
        assert_eq!(PROTOCOL_GEN_MEDIA_CHANNEL, 9);
        assert_eq!(PROTOCOL_GEN_BAND_DELETE, 10);
        assert_eq!(PROTOCOL_GEN_PASTE_ARRAYS_LINKS, 13);
        assert_eq!(PROTOCOL_GEN_NATIVE_SHIFT, 14);
        assert_eq!(PROTOCOL_GEN_ATOMIC_XLINKS, 15);
        assert_eq!(PROTOCOL_GEN_CURRENT - PROTOCOL_GEN_MIN_SUPPORTED, 1);

        // N <-> N: Compatible, no denial, no upgrade notice.
        let same = negotiate_with_current(PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED);
        assert_eq!(
            same,
            ProtocolNegotiation::Compatible {
                local_gen: PROTOCOL_GEN_CURRENT,
                peer_gen: PROTOCOL_GEN_CURRENT,
            }
        );
        assert!(same.is_compatible() && same.is_allowed() && !same.is_rejected());
        assert!(same.denial_message(ProtocolRole::Host).is_none());
        assert!(same.denial_message(ProtocolRole::Guest).is_none());
        assert!(same.upgrade_notice(ProtocolRole::Host, Some("张三")).is_none());
        assert!(same.upgrade_notice(ProtocolRole::Guest, None).is_none());

        // N <-> N - 1 (Gen 14): UpgradeRecommended, allowed with clear Chinese guidance.
        let prev = negotiate_with_current(PROTOCOL_GEN_MIN_SUPPORTED, 13);
        assert_eq!(
            prev,
            ProtocolNegotiation::UpgradeRecommended {
                local_gen: PROTOCOL_GEN_CURRENT,
                peer_gen: PROTOCOL_GEN_MIN_SUPPORTED,
                min_required: PROTOCOL_GEN_MIN_SUPPORTED,
            }
        );
        assert!(prev.is_upgrade_recommended() && prev.is_allowed() && !prev.is_rejected());
        assert!(prev.denial_message(ProtocolRole::Host).is_none());
        let host_notice = prev.upgrade_notice(ProtocolRole::Host, Some("李四")).unwrap();
        assert!(host_notice.contains("李四") && host_notice.contains("第 14 代") && host_notice.contains("升级"));
        let guest_notice = prev.upgrade_notice(ProtocolRole::Guest, None).unwrap();
        assert!(guest_notice.contains("宿主") && guest_notice.contains("第 14 代") && guest_notice.contains("升级"));

        // N <-> N + 1 (future peer that still accepts N): UpgradeRecommended.
        let next = negotiate_with_current(PROTOCOL_GEN_CURRENT + 1, PROTOCOL_GEN_CURRENT);
        assert!(next.is_upgrade_recommended() && next.is_allowed());
        let guest_upgrade_self = next.upgrade_notice(ProtocolRole::Guest, None).unwrap();
        assert!(guest_upgrade_self.contains("新版协作协议") && guest_upgrade_self.contains("升级本机"));

        assert!(negotiate_with_current(13, 12).is_rejected());
        assert!(negotiate_protocol(13, 12, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED).is_rejected());
        let gen12 = negotiate_with_current(12, 10);
        assert!(gen12.is_rejected() && !gen12.is_allowed());
        assert!(
            gen12
                .denial_message(ProtocolRole::Host)
                .unwrap()
                .contains("升级客户端")
        );
        assert!(
            negotiate_protocol(12, 10, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED)
                .is_rejected()
        );

        // N <-> Gen 8 / Gen 7 / Gen 6 / Gen 5 / Gen 4 / Gen 3 / Gen 2 (< N - 1): RejectedTooOld for both Host and Guest.
        // v2.15 (Gen 10) replays structural edits with older reference rules: both sides must refuse it.
        let gen10 = negotiate_with_current(10, 9);
        assert!(gen10.is_rejected() && !gen10.is_allowed());
        assert!(gen10.denial_message(ProtocolRole::Host).unwrap().contains("升级客户端"));
        assert!(gen10.denial_message(ProtocolRole::Guest).unwrap().contains("升级宿主"));
        let from_v215 = negotiate_protocol(10, 9, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED);
        assert!(from_v215.is_rejected());
        assert!(from_v215.denial_message(ProtocolRole::Guest).unwrap().contains("升级客户端"));
        let gen8 = negotiate_with_current(8, 7);
        assert!(gen8.is_rejected() && !gen8.is_allowed());
        assert!(gen8.denial_message(ProtocolRole::Host).unwrap().contains("升级客户端"));
        assert!(gen8.denial_message(ProtocolRole::Guest).unwrap().contains("升级宿主"));
        let gen7 = negotiate_with_current(7, 6);
        assert!(gen7.is_rejected() && !gen7.is_allowed());
        assert!(gen7.denial_message(ProtocolRole::Host).unwrap().contains("升级客户端"));
        assert!(gen7.denial_message(ProtocolRole::Guest).unwrap().contains("升级宿主"));
        let gen6 = negotiate_with_current(6, 5);
        assert!(gen6.is_rejected() && !gen6.is_allowed());
        assert!(gen6.denial_message(ProtocolRole::Host).unwrap().contains("升级客户端"));
        assert!(gen6.denial_message(ProtocolRole::Guest).unwrap().contains("升级宿主"));
        let gen5 = negotiate_with_current(5, 4);
        assert!(gen5.is_rejected() && !gen5.is_allowed());
        let gen4 = negotiate_with_current(4, 3);
        assert!(gen4.is_rejected() && !gen4.is_allowed());
        let gen3 = negotiate_with_current(3, 2);
        assert!(gen3.is_rejected() && !gen3.is_allowed());
        let gen2 = negotiate_with_current(PROTOCOL_GEN_LEGACY_TRANSITION, 2);
        assert!(gen2.is_rejected() && !gen2.is_allowed());

        // N <-> Gen 1 (< N - 1): RejectedTooOld for both Host and Guest.
        let gen1 = negotiate_with_current(PROTOCOL_GEN_LEGACY_PRE_REORDER, 1);
        assert_eq!(
            gen1,
            ProtocolNegotiation::RejectedTooOld {
                local_gen: PROTOCOL_GEN_CURRENT,
                peer_gen: PROTOCOL_GEN_LEGACY_PRE_REORDER,
                min_required: PROTOCOL_GEN_MIN_SUPPORTED,
            }
        );
        assert!(gen1.is_rejected() && !gen1.is_allowed());
        let host_denial = gen1.denial_message(ProtocolRole::Host).unwrap();
        assert!(host_denial.contains("升级客户端") && is_protocol_upgrade_message(&host_denial));
        let guest_denial = gen1.denial_message(ProtocolRole::Guest).unwrap();
        assert!(guest_denial.contains("升级宿主") && is_protocol_upgrade_message(&guest_denial));

        // N <-> Gen 0 (unencrypted legacy): RejectedTooOld.
        let gen0 = negotiate_with_current(PROTOCOL_GEN_LEGACY_UNENCRYPTED, 0);
        assert!(gen0.is_rejected());
        assert!(gen0.denial_message(ProtocolRole::Guest).unwrap().contains("升级宿主"));

        // N <-> Future Gen 12 requiring min Gen 11 (> N): RejectedTooOld pointing at local upgrade.
        let future_too_new = negotiate_with_current(PROTOCOL_GEN_CURRENT + 2, PROTOCOL_GEN_CURRENT + 1);
        assert_eq!(
            future_too_new,
            ProtocolNegotiation::RejectedTooOld {
                local_gen: PROTOCOL_GEN_CURRENT,
                peer_gen: PROTOCOL_GEN_CURRENT + 2,
                min_required: PROTOCOL_GEN_CURRENT + 1,
            }
        );
        let guest_too_old = future_too_new.denial_message(ProtocolRole::Guest).unwrap();
        assert!(guest_too_old.contains("升级客户端") && guest_too_old.contains("低于房间最低要求"));
        let host_too_old = future_too_new.denial_message(ProtocolRole::Host).unwrap();
        assert!(host_too_old.contains("升级宿主") && host_too_old.contains("低于对方最低要求"));

        // Degenerate/corrupt peer_min > peer_gen (e.g. gen=10, min=12): rejected as local below min.
        let corrupt = negotiate_with_current(PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_CURRENT + 2);
        assert!(corrupt.is_rejected());
        assert!(corrupt.denial_message(ProtocolRole::Guest).unwrap().contains("升级客户端"));
    }

    #[test]
    fn style_wire_version_requires_explicit_gen9_negotiation() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, expected) in [
                (8, None, 0),
                (8, Some(1), 0),
                (9, None, 0),
                (9, Some(0), 0),
                (9, Some(1), 1),
                (9, Some(2), 1),
            ] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "sheet", "name": "peer",
                    "proof": "proof", "peers": [], "protocol_gen": generation,
                    "min_protocol_gen": 8, "binary_v3": true, "compact_v3": true
                });
                if let Some(version) = offered {
                    wire["style_wire_version"] = version.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(caps.style_wire_version, expected);
                assert_eq!(caps.supports_axis_spans(), expected == 1);
                assert_eq!(caps.supports_media_channel(), generation == 9);
                assert_eq!(caps.supports_compact_media_v9(), generation == 9);
                assert_eq!(
                    serde_json::to_value(&msg).unwrap().get("style_wire_version").is_some(),
                    offered.is_some_and(|v| v > 0)
                );
            }
        }
    }

    #[test]
    fn m308_axis_versions_keep_v1_and_require_both_generation_and_offer() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, expected) in [
                (13, None, 0u16),
                (13, Some(0), 0),
                (13, Some(1), 1),
                (13, Some(2), 1),
                (14, None, 0),
                (14, Some(0), 0),
                (14, Some(1), 1),
                (14, Some(2), 2),
                (14, Some(5), 2),
            ] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "doc", "name": "peer", "peers": [],
                    "proof": "test", "protocol_gen": generation, "min_protocol_gen": 13,
                });
                if let Some(v) = offered {
                    wire["axis_structural_version"] = v.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(caps.axis_structural_version, expected, "{kind} gen={generation} {offered:?}");
                assert_eq!(caps.supports_inserted_borders(), expected >= 1);
                assert_eq!(caps.supports_axis_version(AXIS_INVERSE_VERSION), expected == 2);
                assert!(caps.supports_axis_version(0));
                assert!(!caps.supports_axis_version(3));
            }
        }
    }

    #[test]
    fn m308_inverse_preserves_overlay_and_compacted_baseline_ownership() {
        use crate::{Cell, Value, Workbook, refs::Axis, room_tx::AxisPermutePatch};
        for overlay in [false, true] {
            let mut book = Workbook::new_blank();
            let observer = Cell { value: Value::Number(78.), formula: Some("=SUM(A2:A3)".into()) };
            book.sheets[0].set(0, 3, observer.clone());
            let mut peer = Peer::new(3);
            peer.seed_workbook(&book);
            if overlay {
                peer.local_set(0, 0, 3, &observer);
            }
            let names = [book.sheet(0).name.clone()];
            let p = AxisPermutePatch::from_drop(&book, 0, Axis::Row, 2, 1, 11).unwrap();
            let image = |peer: &Peer| {
                let op = peer.cells.get(&(0, 0, 3)).unwrap();
                (op.site, op.ts, op.value.clone(), op.formula.clone(), peer.cells.overlay_len())
            };
            let before = image(&peer);
            assert_eq!(before.3.as_deref(), Some("=SUM(A2:A3)"));
            let clock = peer.clock;
            for _ in 0..2 {
                peer.permute_axis_patch(&names, &p, true);
                peer.permute_axis_patch(&names, &p, false);
                assert_eq!(image(&peer), before, "overlay={overlay}");
                assert_eq!(peer.clock, clock);
            }
        }
    }

    #[test]
    fn inserted_border_version_requires_explicit_gen9_offer_on_both_handshake_messages() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, supported) in [(8, Some(1), false), (9, None, false), (9, Some(1), true), (9, Some(3), true)] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "sheet", "name": "peer", "proof": "proof",
                    "peers": [], "protocol_gen": generation, "style_wire_version": 1,
                });
                if let Some(version) = offered {
                    wire["axis_structural_version"] = version.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(caps.supports_inserted_borders(), supported);
                assert_eq!(caps.axis_structural_version, u16::from(supported));
            }
        }
    }

    #[test]
    fn row_height_wire_version_requires_explicit_gen10_offer_and_downgrades_legacy() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, supported) in [
                (9, Some(1), false),
                (10, None, false),
                (10, Some(0), false),
                (10, Some(1), true),
                (10, Some(3), true),
            ] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "sheet", "name": "peer", "proof": "proof",
                    "peers": [], "protocol_gen": generation, "min_protocol_gen": 9,
                    "style_wire_version": 1, "axis_structural_version": 1,
                });
                if let Some(version) = offered {
                    wire["row_height_wire_version"] = version.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(caps.supports_auto_row_heights(), supported);
                assert_eq!(caps.row_height_wire_version, u16::from(supported));
                assert_eq!(
                    serde_json::to_value(&msg).unwrap().get("row_height_wire_version").is_some(),
                    offered.is_some_and(|v| v > 0)
                );
            }
        }
        let auto = SheetMetaKind::RowHeightsAuto(vec![(2, 42.0, true), (5, 30.0, false)]);
        assert!(auto.valid(0));
        assert_eq!(
            auto.downgrade_for_legacy_row_height(),
            Some(SheetMetaKind::RowHeights(vec![(2, 42.0), (5, 30.0)]))
        );
        assert_eq!(auto.clone().adapt_for_row_height_cap(true), auto);
        assert_eq!(
            auto.adapt_for_row_height_cap(false),
            SheetMetaKind::RowHeights(vec![(2, 42.0), (5, 30.0)])
        );
        // Invalid height / out-of-range row rejected by valid().
        assert!(!SheetMetaKind::RowHeightsAuto(vec![(0, f32::NAN, true)]).valid(0));
        assert!(!SheetMetaKind::RowHeightsAuto(vec![(MAX_ROWS, 24.0, true)]).valid(0));
    }

    #[test]
    fn chart_filter_version_requires_explicit_gen10_offer_on_both_handshake_messages() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, supported) in [
                (9, Some(1), false),
                (10, None, false),
                (10, Some(0), false),
                (10, Some(1), true),
                (10, Some(3), true),
            ] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "sheet", "name": "peer", "proof": "proof",
                    "peers": [], "protocol_gen": generation, "style_wire_version": 1,
                });
                if let Some(version) = offered {
                    wire["chart_filter_version"] = version.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(
                    caps.supports_chart_filter_sync(),
                    supported,
                    "{kind} gen={generation} offered={offered:?}"
                );
                assert_eq!(caps.chart_filter_version, u16::from(supported));
                assert_eq!(
                    serde_json::to_value(&msg)
                        .unwrap()
                        .get("chart_filter_version")
                        .is_some(),
                    offered.is_some_and(|v| v > 0)
                );
            }
        }
    }

    #[test]
    fn cell_float_version_requires_explicit_gen13_offer_on_both_handshake_messages() {
        for kind in ["Hello", "Welcome"] {
            for (generation, offered, supported) in [
                (12, Some(1), false),
                (13, None, false),
                (13, Some(0), false),
                (13, Some(1), true),
                (13, Some(3), true),
            ] {
                let mut wire = serde_json::json!({
                    "t": kind, "site": 2, "doc": "sheet", "name": "peer", "proof": "proof",
                    "peers": [], "protocol_gen": generation, "style_wire_version": 1,
                });
                if let Some(version) = offered {
                    wire["cell_float_version"] = version.into();
                }
                let msg: Msg = serde_json::from_value(wire).unwrap();
                let caps = msg.effective_capabilities().unwrap();
                assert_eq!(
                    caps.supports_cell_float(),
                    supported,
                    "{kind} gen={generation} offered={offered:?}"
                );
                assert_eq!(caps.cell_float_version, u16::from(supported));
                assert_eq!(
                    serde_json::to_value(&msg)
                        .unwrap()
                        .get("cell_float_version")
                        .is_some(),
                    offered.is_some_and(|v| v > 0)
                );
            }
        }
    }

    #[test]
    fn room_autosave_requires_explicit_negotiation_and_host_confirmation() {
        for tag in ["Hello", "Welcome"] {
            for (generation, version, expected) in [
                (14, Some(1), false),
                (15, None, false),
                (15, Some(0), false),
                (15, Some(1), true),
                (15, Some(9), true),
            ] {
                let mut raw = serde_json::json!({
                    "t": tag, "site": 2, "name": "Member", "doc": "Book", "peers": [],
                    "proof": "p", "protocol_gen": generation, "pivot_wire_version": 1
                });
                if let Some(version) = version {
                    raw["room_autosave_version"] = version.into();
                }
                let mut versions = HandshakeVersions::default();
                let msg = versions.decode(&serde_json::to_vec(&raw).unwrap()).unwrap();
                let base = msg.effective_capabilities().unwrap();
                assert!(!base.supports_room_autosave());
                let caps = base.with_handshake_versions(versions);
                assert_eq!(caps.supports_room_autosave(), expected);
                let line = caps.handshake_versions().encode(&msg).unwrap();
                let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(reply.get("room_autosave_version").and_then(|v| v.as_u64()), expected.then_some(1));
                raw["room_autosave_version"] = true.into();
                assert!(versions.decode(&serde_json::to_vec(&raw).unwrap()).is_none());
            }
        }
        let request = Msg::RoomAutosaveReq { site: 2, enabled: false };
        let confirmation = Msg::RoomAutosave { enabled: true };
        assert!(request.validate_guest_write(0).is_ok());
        assert!(confirmation.validate_guest_write(0).is_err());
        for msg in [request, confirmation] {
            assert!(msg.is_within_limits());
            assert!(decode_msg_json_bounded(&serde_json::to_vec(&msg).unwrap()).is_some());
            assert!(decode_msg_compact(&encode_msg_compact(&msg)).is_some());
        }
    }

    #[test]
    fn protocol_handshake_messages_effective_capabilities_and_registry_completeness() {
        // 1. Minimal Gen 15 Hello JSON (omitting individual baseline bools) guarantees all 12 baseline capabilities
        //    plus Gen 4..15 capabilities, while preserving optional transport negotiation (binary_v3 / compact_v3).
        let minimal_current_text: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":2,"name":"Gen15Text","doc":"d","proof":"p","protocol_gen":15,"min_protocol_gen":14,"binary_v3":false,"compact_v3":false}"#,
        )
        .unwrap();
        assert_eq!(minimal_current_text.effective_protocol_gen(), Some(15));
        assert_eq!(minimal_current_text.effective_min_protocol_gen(), Some(14));
        assert_eq!(
            minimal_current_text.negotiate_protocol(),
            Some(ProtocolNegotiation::Compatible {
                local_gen: 15,
                peer_gen: 15,
            })
        );
        let caps = minimal_current_text.effective_capabilities().unwrap();
        assert_eq!(caps.protocol_gen, 15);
        assert!(caps.supports_native_shift() && caps.supports_atomic_xlinks());
        assert!(caps.reorder_tx && caps.cell_shifts && caps.room_tx && caps.full_tx_overlay);
        assert!(caps.conditional_paste && caps.table_image_sync && caps.overlay_unicode_labels);
        assert!(caps.pivot_sync && caps.validation_sync && caps.table_filter_sync);
        assert!(caps.sort_permutation && caps.palette_styles);
        assert!(caps.supports_full_reorder_tx() && caps.supports_table_filter_bundle());
        assert!(caps.supports_sheet_tab_tx());
        assert!(caps.supports_canvas_object_tx());
        assert!(caps.supports_sheet_filter_sync());
        assert!(caps.supports_peer_eq_meta());
        assert!(caps.supports_dynamic_array_tx());
        assert!(caps.supports_merge_snapshot());
        assert!(caps.supports_media_channel());
        assert!(caps.supports_band_delete_tx());
        assert!(caps.supports_paste_arrays_links());
        assert!(!caps.binary_v3 && !caps.compact_v3 && !caps.uses_compact_v3());
        assert!(!caps.supports_lz4_v3() && !caps.supports_compact_perf_v8() && !caps.supports_compact_media_v9());

        // Current generation with binary_v3 only -> LZ4 & media_channel enabled, compact_perf_v8 / compact_media_v9 disabled.
        let gen9_bin = ProtocolCapabilities::current_with_transport(true, false);
        assert!(
            gen9_bin.supports_lz4_v3()
                && !gen9_bin.supports_compact_perf_v8()
                && gen9_bin.supports_merge_snapshot()
                && gen9_bin.supports_media_channel()
                && !gen9_bin.supports_compact_media_v9()
        );
        // Current generation with binary_v3 + compact_v3 -> all v8/v9 transport features enabled.
        let gen9_compact = ProtocolCapabilities::current_with_transport(true, true);
        assert!(
            gen9_compact.supports_lz4_v3()
                && gen9_compact.supports_compact_perf_v8()
                && gen9_compact.supports_merge_snapshot()
                && gen9_compact.supports_media_channel()
                && gen9_compact.supports_compact_media_v9()
        );

        // 2. Both directions preserve Gen 14 (N - 1) features with UpgradeRecommended.
        for kind in ["Hello", "Welcome"] {
            let mut wire = serde_json::json!({
                "t": kind, "site": 3, "doc": "d", "protocol_gen": 14, "min_protocol_gen": 13,
                "reorder_tx": true, "cell_shifts_v2": true, "room_tx": true, "full_tx_overlay": true,
                "conditional_paste": true, "table_image_sync": true, "sort_permutation": true,
                "palette_styles": true, "pivot_sync": true, "validation_sync": true,
                "table_filter_sync": true, "binary_v3": true, "compact_v3": true,
            });
            if kind == "Hello" {
                wire["name"] = "Gen14".into();
                wire["proof"] = "p".into();
                wire["overlay_unicode_labels"] = true.into();
            } else {
                wire["peers"] = serde_json::json!([]);
                wire["batch_ops"] = true.into();
                wire["structural_ack"] = true.into();
                wire["thread_changes"] = true.into();
            }
            let gen14: Msg = serde_json::from_value(wire.clone()).unwrap();
            assert!(gen14.negotiate_protocol().unwrap().is_upgrade_recommended());
            let caps14 = gen14.effective_capabilities().unwrap();
            assert_eq!(caps14.protocol_gen, 14);
            assert!(caps14.supports_sheet_tab_tx() && caps14.supports_canvas_object_tx());
            assert!(caps14.supports_full_reorder_tx() && caps14.supports_sheet_filter_sync());
            assert!(caps14.supports_peer_eq_meta() && caps14.supports_dynamic_array_tx());
            assert!(caps14.binary_v3 && caps14.uses_compact_v3());
            assert!(
                caps14.supports_lz4_v3()
                    && caps14.supports_compact_perf_v8()
                    && caps14.supports_merge_snapshot()
            );
            assert!(caps14.supports_media_channel() && caps14.supports_compact_media_v9());
            assert!(caps14.supports_band_delete_tx() && caps14.supports_paste_arrays_links());
            assert!(caps14.supports_native_shift() && !caps14.supports_atomic_xlinks());
            let mut previous = wire.clone();
            previous["protocol_gen"] = 13.into();
            previous["min_protocol_gen"] = 12.into();
            let previous: Msg = serde_json::from_value(previous).unwrap();
            assert!(previous.negotiate_protocol().unwrap().is_rejected());
            let caps13 = previous.effective_capabilities().unwrap();
            assert_eq!(caps13.protocol_gen, 13);
            assert!(caps13.supports_paste_arrays_links() && !caps13.supports_native_shift());
            let mut retired = wire.clone();
            retired["protocol_gen"] = 12.into();
            retired["min_protocol_gen"] = 11.into();
            let retired: Msg = serde_json::from_value(retired).unwrap();
            assert!(retired.negotiate_protocol().unwrap().is_rejected());
            let old = retired.effective_capabilities().unwrap();
            assert!(old.supports_band_delete_tx());
            assert!(!old.supports_paste_arrays_links() && !old.supports_native_shift());

            for missing in ["table_filter_sync", "room_tx", "conditional_paste"] {
                let mut partial = wire.clone();
                partial.as_object_mut().unwrap().remove(missing);
                let peer: Msg = serde_json::from_value(partial).unwrap();
                assert!(peer.negotiate_protocol().unwrap().is_upgrade_recommended());
                let limited = peer.effective_capabilities().unwrap();
                assert_eq!(limited.supports_sheet_filter_sync(), missing != "table_filter_sync");
                assert_eq!(limited.supports_peer_eq_meta(), missing != "room_tx");
                assert_eq!(limited.supports_full_reorder_tx(), missing == "table_filter_sync");
                assert!(limited.supports_dynamic_array_tx());
                assert!(limited.supports_band_delete_tx());
            }
        }

        // Gen 8 fields remain readable for diagnosis, but Gen 8 is now below the [12, 13] window.
        let legacy_gen8: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":3,"name":"Gen8","doc":"d","proof":"p","protocol_gen":8,"min_protocol_gen":7,"reorder_tx":true,"cell_shifts_v2":true,"room_tx":true,"full_tx_overlay":true,"conditional_paste":true,"binary_v3":true,"compact_v3":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen8.effective_protocol_gen(), Some(8));
        assert!(legacy_gen8.negotiate_protocol().unwrap().is_rejected());
        let caps8 = legacy_gen8.effective_capabilities().unwrap();
        assert!(caps8.supports_compact_perf_v8() && !caps8.supports_media_channel());
        assert!(!caps8.supports_band_delete_tx());

        // Gen 7 fields remain readable for diagnosis, but Gen 7 is now below the [12, 13] window.
        let legacy_gen7: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":3,"name":"Gen7","doc":"d","proof":"p","protocol_gen":7,"min_protocol_gen":6,"reorder_tx":true,"cell_shifts_v2":true,"room_tx":true,"full_tx_overlay":true,"conditional_paste":true,"binary_v3":true,"compact_v3":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen7.effective_protocol_gen(), Some(7));
        assert!(legacy_gen7.negotiate_protocol().unwrap().is_rejected());
        let caps7 = legacy_gen7.effective_capabilities().unwrap();
        assert_eq!(caps7.protocol_gen, 7);
        assert!(caps7.supports_dynamic_array_tx());
        assert!(!caps7.supports_lz4_v3() && !caps7.supports_compact_perf_v8() && !caps7.supports_media_channel());

        // Gen 6 fields remain readable for diagnosis, but Gen 6 is now below the [12, 13] window.
        let legacy_gen6: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":3,"name":"Gen6","doc":"d","proof":"p","protocol_gen":6,"min_protocol_gen":5,"reorder_tx":true,"cell_shifts_v2":true,"room_tx":true,"full_tx_overlay":true,"conditional_paste":false,"binary_v3":true,"compact_v3":false}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen6.effective_protocol_gen(), Some(6));
        assert!(legacy_gen6.negotiate_protocol().unwrap().is_rejected());
        let caps6 = legacy_gen6.effective_capabilities().unwrap();
        assert_eq!(caps6.protocol_gen, 6);
        assert!(caps6.reorder_tx && caps6.cell_shifts && caps6.room_tx && caps6.full_tx_overlay);
        assert!(!caps6.conditional_paste && !caps6.supports_full_reorder_tx());
        assert!(caps6.supports_sheet_tab_tx());
        assert!(caps6.supports_canvas_object_tx());
        assert!(caps6.supports_peer_eq_meta());
        assert!(!caps6.supports_dynamic_array_tx());
        assert!(caps6.binary_v3 && !caps6.compact_v3);

        // 3. Gen 5 / Gen 4 / Gen 3 / Gen 2 / Gen 1 (< N - 1) legacy JSON is rejected.
        let legacy_gen5: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":8,"name":"Gen5","doc":"d","proof":"p","protocol_gen":5,"min_protocol_gen":4,"reorder_tx":true,"cell_shifts_v2":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen5.effective_protocol_gen(), Some(5));
        assert!(legacy_gen5.negotiate_protocol().unwrap().is_rejected());

        let legacy_gen4: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":7,"name":"Gen4","doc":"d","proof":"p","protocol_gen":4,"min_protocol_gen":3,"reorder_tx":true,"cell_shifts_v2":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen4.effective_protocol_gen(), Some(4));
        assert!(legacy_gen4.negotiate_protocol().unwrap().is_rejected());

        let legacy_gen3: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":6,"name":"Gen3","doc":"d","proof":"p","protocol_gen":3,"min_protocol_gen":2,"reorder_tx":true,"cell_shifts_v2":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen3.effective_protocol_gen(), Some(3));
        assert!(legacy_gen3.negotiate_protocol().unwrap().is_rejected());

        let legacy_gen2: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":4,"name":"Gen2","doc":"d","proof":"p","reorder_tx":true,"cell_shifts_v2":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen2.effective_protocol_gen(), Some(2));
        assert!(legacy_gen2.negotiate_protocol().unwrap().is_rejected());

        let legacy_gen1: Msg = serde_json::from_str(
            r#"{"t":"Hello","site":5,"name":"Gen1","doc":"d","proof":"p","cell_shifts_v2":true}"#,
        )
        .unwrap();
        assert_eq!(legacy_gen1.effective_protocol_gen(), Some(1));
        assert!(legacy_gen1.negotiate_protocol().unwrap().is_rejected());

        // 4. Challenge / ChallengeSalt negotiation rules.
        let legacy_challenge = Msg::Challenge { nonce: 1 };
        assert_eq!(legacy_challenge.effective_protocol_gen(), Some(0));
        assert!(legacy_challenge.negotiate_protocol().unwrap().is_rejected());

        let legacy_salt_no_gen: Msg = serde_json::from_str(
            r#"{"t":"ChallengeSalt","nonce":1,"salt":"AAAAAAAAAAAAAAAAAAAAAA==","room_salt":"BBBBBBBBBBBBBBBBBBBBBB=="}"#,
        )
        .unwrap();
        assert_eq!(legacy_salt_no_gen.effective_protocol_gen(), None);
        assert_eq!(legacy_salt_no_gen.negotiate_protocol(), None);

        let future_salt = Msg::ChallengeSalt {
            nonce: 1,
            salt: "AAAAAAAAAAAAAAAAAAAAAA==".into(),
            room_salt: "BBBBBBBBBBBBBBBBBBBBBB==".into(),
            protocol_gen: PROTOCOL_GEN_CURRENT + 2,
            min_protocol_gen: PROTOCOL_GEN_CURRENT + 1,
            room_tag: String::new(),
        };
        assert!(future_salt.negotiate_protocol().unwrap().is_rejected());

        // 5. Registry classification completeness: 12 Baseline + 2 OptionalTransport = 14 unique entries.
        assert_eq!(HELLO_CAPABILITY_REGISTRY.len(), 14);
        let baseline_count = HELLO_CAPABILITY_REGISTRY
            .iter()
            .filter(|s| matches!(s.kind, HelloFlagKind::Baseline { .. }))
            .count();
        let optional_count = HELLO_CAPABILITY_REGISTRY
            .iter()
            .filter(|s| matches!(s.kind, HelloFlagKind::OptionalTransport))
            .count();
        assert_eq!(baseline_count, 12);
        assert_eq!(optional_count, 2);
        let unique_fields: BTreeSet<&str> = HELLO_CAPABILITY_REGISTRY
            .iter()
            .map(|s| s.field_name)
            .collect();
        let unique_wires: BTreeSet<&str> = HELLO_CAPABILITY_REGISTRY
            .iter()
            .map(|s| s.wire_name)
            .collect();
        assert_eq!(unique_fields.len(), HELLO_CAPABILITY_REGISTRY.len());
        assert_eq!(unique_wires.len(), HELLO_CAPABILITY_REGISTRY.len());
    }

    #[test]
    fn gen6_sheet_filter_wire_roundtrip_compact_and_bounds_validation() {
        use crate::layout::HiddenIndices;
        use crate::sort_filter::{CmpOp, Criterion, Filter};

        let mut f = Filter::new(0, 1, 10, 3);
        f.allows.insert(1, ["华东".into()].into_iter().collect());
        f.criteria.insert(2, Criterion::new(CmpOp::Gt, "100"));
        let plain = SheetMetaKind::sheet_filter(None, Some(&f));
        assert!(plain.is_host_arbitrated_filter());
        assert!(plain.valid(0));
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("before_hidden") && !json.contains("after_hidden"));
        assert_eq!(serde_json::from_str::<SheetMetaKind>(&json).unwrap(), plain);

        let before_h = HiddenIndices::from_intervals([(2, 2)]);
        let after_h = HiddenIndices::from_intervals([(2, 3), (7, 9)]);
        let explicit = SheetMetaKind::sheet_filter_with_hidden(
            Some(&f),
            None,
            Some(&before_h),
            Some(&after_h),
        );
        assert!(explicit.valid(0));
        let msg = Msg::SheetMetaOp {
            site: 2,
            sheet: 0,
            ts: 0,
            kind: explicit.clone(),
        };
        assert!(msg.is_within_limits());
        assert!(msg.validate_guest_write(10).is_ok());
        let compact = encode_msg_compact(&msg);
        match decode_msg_compact(&compact) {
            Some(Msg::SheetMetaOp { site: 2, sheet: 0, kind, .. }) => assert_eq!(kind, explicit),
            other => panic!("expected SheetFilter compact roundtrip, got {other:?}"),
        }

        // Host correction carries `before: None, before_hidden: None, after_hidden: Some(...)`.
        let correction = SheetMetaKind::sheet_filter_with_hidden(None, None, None, Some(&after_h));
        assert!(correction.valid(0));

        // Reject out-of-range filter column.
        let mut bad_col = Filter::new(0, 1, 10, 3);
        bad_col.allows.insert(0, ["x".into()].into_iter().collect());
        assert!(!SheetMetaKind::sheet_filter(None, Some(&bad_col)).valid(0));

        // Reject `before_hidden: Some(_)` paired with `after_hidden: None`.
        let bad_pair = SheetMetaKind::SheetFilter {
            before: None,
            after: None,
            before_hidden: Some(vec![(1, 2)]),
            after_hidden: None,
            after_adv: None,
        };
        assert!(!bad_pair.valid(0));

        // Reject unsorted / overlapping / out-of-bounds hidden intervals.
        for bad_ivs in [vec![(5, 3)], vec![(2, 4), (4, 6)], vec![(0, MAX_ROWS)]] {
            let bad = SheetMetaKind::SheetFilter {
                before: None,
                after: None,
                before_hidden: None,
                after_hidden: Some(bad_ivs),
                after_adv: None,
            };
            assert!(!bad.valid(0));
        }
    }

    #[test]
    fn host_closing_roundtrip_limits_and_guest_rejection() {
        let msg = Msg::HostClosing {
            site: 7,
            session: "sess-host-abc123".into(),
        };
        assert!(msg.is_within_limits());
        assert!(
            msg.validate_guest_write(10).is_err(),
            "guest must never be allowed to spoof HostClosing"
        );

        // JSON wire roundtrip & default-field compatibility
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"t\":\"HostClosing\""));
        let decoded_json: Msg = serde_json::from_str(&json).unwrap();
        match decoded_json {
            Msg::HostClosing { site, session } => {
                assert_eq!(site, 7);
                assert_eq!(session, "sess-host-abc123");
            }
            other => panic!("expected HostClosing, got {other:?}"),
        }
        let minimal: Msg = serde_json::from_str(r#"{"t":"HostClosing"}"#).unwrap();
        match minimal {
            Msg::HostClosing { site, session } => {
                assert_eq!(site, 0);
                assert!(session.is_empty());
            }
            other => panic!("expected minimal HostClosing, got {other:?}"),
        }

        // compact_v3 uses COMPACT_TAG_JSON so older peers cleanly decode None and ignore it
        let compact = encode_msg_compact(&msg);
        assert_eq!(compact.first().copied(), Some(COMPACT_TAG_JSON));
        match decode_msg_compact(&compact) {
            Some(Msg::HostClosing { site, session }) => {
                assert_eq!(site, 7);
                assert_eq!(session, "sess-host-abc123");
            }
            other => panic!("expected compact HostClosing, got {other:?}"),
        }

        // Oversized session is rejected by is_within_limits
        let oversized = Msg::HostClosing {
            site: 1,
            session: "x".repeat(MAX_SHORT_TEXT + 1),
        };
        assert!(!oversized.is_within_limits());
    }

    #[test]
    fn biff8_saved_receipt_and_row_op_rebase_roundtrip_and_compat() {
        use crate::model::{BiffRowOp, rebase_biff8_row_ops};

        let op1 = BiffRowOp::InsertRows { sheet_idx: 0, at: 5, count: 1 };
        let op2 = BiffRowOp::DeleteRows { sheet_idx: 0, at: 12, count: 2 };
        let receipt = Biff8SaveReceipt {
            prev_source: Some([0x11; 32]),
            new_source: [0x22; 32],
            committed_row_ops: vec![op1],
            committed_col_ops: Vec::new(),
        };
        let msg = Msg::Saved {
            site: 1,
            clock: 42,
            watermark_seq: Some(9),
            biff8: Some(Box::new(receipt.clone())),
            ooxml_charts: None,
            ooxml_revision: None,
        };
        assert!(msg.is_within_limits());

        // JSON and compact v3 roundtrip preserve Biff8SaveReceipt identically.
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"biff8\""));
        assert!(!json.contains("\"ooxml_charts\""));
        let decoded: Msg = serde_json::from_str(&json).unwrap();
        match decoded {
            Msg::Saved { site, clock, watermark_seq, biff8, ooxml_charts, ooxml_revision } => {
                assert_eq!(ooxml_revision, None);
                assert_eq!(site, 1);
                assert_eq!(clock, 42);
                assert_eq!(watermark_seq, Some(9));
                assert_eq!(biff8.as_deref(), Some(&receipt));
                assert_eq!(ooxml_charts, None);
            }
            other => panic!("expected Saved, got {other:?}"),
        }
        let compact = encode_msg_compact(&msg);
        match decode_msg_compact(&compact) {
            Some(Msg::Saved { biff8, ooxml_charts, .. }) => {
                assert_eq!(biff8.as_deref(), Some(&receipt));
                assert_eq!(ooxml_charts, None);
            }
            other => panic!("expected compact Saved, got {other:?}"),
        }

        // Legacy Saved without biff8/ooxml_charts deserializes cleanly, and plain Saved omits both.
        let legacy: Msg = serde_json::from_str(r#"{"t":"Saved","site":1,"clock":7}"#).unwrap();
        match legacy {
            Msg::Saved { site, clock, watermark_seq, biff8, ooxml_charts, ooxml_revision } => {
                assert_eq!(ooxml_revision, None);
                assert_eq!((site, clock, watermark_seq, biff8, ooxml_charts), (1, 7, None, None, None));
            }
            other => panic!("expected legacy Saved, got {other:?}"),
        }
        let plain_saved = Msg::Saved {
            site: 1,
            clock: 7,
            watermark_seq: Some(3),
            biff8: None,
            ooxml_charts: None,
            ooxml_revision: None,
        };
        let plain_json = serde_json::to_string(&plain_saved).unwrap();
        assert!(!plain_json.contains("\"biff8\""));
        assert!(!plain_json.contains("\"ooxml_charts\""));
        assert!(!plain_json.contains("\"ooxml_revision\""));

        // Invalid row op (count=0 or out-of-range row) rejected by is_within_limits.
        let bad_saved = Msg::Saved {
            site: 1,
            clock: 1,
            watermark_seq: None,
            biff8: Some(Box::new(Biff8SaveReceipt {
                prev_source: None,
                new_source: [0x33; 32],
                committed_row_ops: vec![BiffRowOp::InsertRows { sheet_idx: 0, at: 0, count: 0 }],
                committed_col_ops: Vec::new(),
            })),
            ooxml_charts: None,
            ooxml_revision: None,
        };
        assert!(!bad_saved.is_within_limits());

        // Rebase drains only committed prefix and preserves concurrent post-save ops.
        let mut live = vec![op1, op2];
        assert!(rebase_biff8_row_ops(&mut live, &[op1]));
        assert_eq!(live, vec![op2]);

        // Rebase on diverged journal (op1 undone while save was in flight) emits inverse.
        let mut diverged = Vec::new();
        assert!(!rebase_biff8_row_ops(&mut diverged, &[op1]));
        assert_eq!(diverged, vec![op1.invert()]);
    }

    #[test]
    fn ooxml_save_revision_roundtrip_and_compat() {
        let revision = OoxmlSaveRevision { previous: [0x11; 32], saved: [0x22; 32] };
        let receipt = |watermark_seq, biff8: Option<Biff8SaveReceipt>| Msg::Saved {
            site: 1,
            clock: 42,
            watermark_seq,
            biff8: biff8.map(Box::new),
            ooxml_charts: None,
            ooxml_revision: Some(Box::new(revision)),
        };
        let msg = receipt(Some(9), None);
        assert!(msg.is_within_limits());
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: Msg = serde_json::from_str(&json).unwrap();
        for saved in [decoded, decode_msg_compact(&encode_msg_compact(&msg)).unwrap()] {
            assert!(matches!(saved, Msg::Saved {
                watermark_seq: Some(9), ooxml_revision: Some(r), ..
            } if *r == revision));
        }
        // Older receivers ignore the optional field and still get the saved watermark.
        #[derive(Deserialize)]
        struct LegacySaved { site: u32, clock: u64, watermark_seq: Option<u64> }
        let old: LegacySaved = serde_json::from_str(&json).unwrap();
        assert_eq!((old.site, old.clock, old.watermark_seq), (1, 42, Some(9)));
        assert!(!receipt(None, None).is_within_limits());
        assert!(!receipt(Some(0), None).is_within_limits());
        let biff = Biff8SaveReceipt {
            prev_source: None, new_source: [0x33; 32], committed_row_ops: Vec::new(), committed_col_ops: Vec::new(),
        };
        assert!(!receipt(Some(9), Some(biff)).is_within_limits());
    }

    #[test]
    fn ooxml_chart_save_receipt_roundtrip_and_limits() {
        let receipt = OoxmlChartSaveReceipt {
            assigned_parts: vec![(
                "Sheet1".into(),
                0,
                "xl/charts/chart1.xml".into(),
                "xl/drawings/drawing1.xml".into(),
            )],
            cleared_deleted: vec![(
                "Sheet1".into(),
                "xl/drawings/drawing1.xml".into(),
                "xl/charts/chart9.xml".into(),
            )],
        };
        assert!(!receipt.is_empty());
        assert!(receipt.is_valid());
        let msg = Msg::Saved {
            site: 1,
            clock: 11,
            watermark_seq: Some(5),
            biff8: None,
            ooxml_charts: Some(Box::new(receipt.clone())),
            ooxml_revision: None,
        };
        assert!(msg.is_within_limits());
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"ooxml_charts\""));
        let decoded: Msg = serde_json::from_str(&json).unwrap();
        match decoded {
            Msg::Saved { ooxml_charts, .. } => assert_eq!(ooxml_charts.as_deref(), Some(&receipt)),
            other => panic!("expected Saved, got {other:?}"),
        }
        let compact = encode_msg_compact(&msg);
        match decode_msg_compact(&compact) {
            Some(Msg::Saved { ooxml_charts, .. }) => assert_eq!(ooxml_charts.as_deref(), Some(&receipt)),
            other => panic!("expected compact Saved, got {other:?}"),
        }
        // Empty sheet_name or part is rejected by is_valid / is_within_limits.
        let bad = Msg::Saved {
            site: 1,
            clock: 1,
            watermark_seq: None,
            biff8: None,
            ooxml_revision: None,
            ooxml_charts: Some(Box::new(OoxmlChartSaveReceipt {
                assigned_parts: vec![(
                    String::new(),
                    0,
                    "xl/charts/chart1.xml".into(),
                    "xl/drawings/drawing1.xml".into(),
                )],
                cleared_deleted: Vec::new(),
            })),
        };
        assert!(!bad.is_within_limits());
    }

    fn assert_baseline_parity(
        lazy: &BaselineBook,
        eager: &BaselineBook,
        max_row: u32,
        max_col: u32,
        probe_rows: &[u32],
        label: &str,
    ) {
        assert_eq!(lazy.sheet_count(), eager.sheet_count(), "{label}: sheet_count");
        for si in 0..eager.sheet_count() {
            let mut rows_to_check: Vec<u32> = (0..=max_row).collect();
            rows_to_check.extend_from_slice(probe_rows);
            rows_to_check.sort_unstable();
            rows_to_check.dedup();
            for &r in &rows_to_check {
                for c in 0..=max_col {
                    assert_eq!(
                        lazy.has_cell(si, r, c),
                        eager.has_cell(si, r, c),
                        "{label}: has_cell({si},{r},{c})"
                    );
                    assert_eq!(
                        lazy.cell_op(si, r, c),
                        eager.cell_op(si, r, c),
                        "{label}: cell_op({si},{r},{c})"
                    );
                    assert_eq!(
                        lazy.cell_value_wire(si, r, c),
                        eager.cell_value_wire(si, r, c),
                        "{label}: cell_value_wire({si},{r},{c})"
                    );
                    assert_eq!(
                        lazy.cell_style_id(si, r, c),
                        eager.cell_style_id(si, r, c),
                        "{label}: cell_style_id({si},{r},{c})"
                    );
                    assert_eq!(
                        lazy.cell_style(si, r, c),
                        eager.cell_style(si, r, c),
                        "{label}: cell_style({si},{r},{c})"
                    );
                }
            }
            for rect in [
                (0, 0, max_row, max_col),
                (1, 0, max_row.saturating_sub(1), max_col),
                (2, 1, max_row, max_col.saturating_sub(1)),
                (MAX_ROWS - 10, 0, MAX_ROWS - 1, max_col),
            ] {
                let mut l_cells = BTreeMap::new();
                let mut e_cells = BTreeMap::new();
                lazy.for_each_cell_in_rect(si, rect, |r, c, cell| {
                    l_cells.insert((r, c), (ValueWire::from(&cell.value), cell.formula.clone()));
                });
                eager.for_each_cell_in_rect(si, rect, |r, c, cell| {
                    e_cells.insert((r, c), (ValueWire::from(&cell.value), cell.formula.clone()));
                });
                assert_eq!(l_cells, e_cells, "{label}: for_each_cell_in_rect({si}, {rect:?})");

                let mut l_styles = BTreeMap::new();
                let mut e_styles = BTreeMap::new();
                lazy.for_each_style_in_rect(si, rect, |r, c, st| {
                    l_styles.insert((r, c), st.clone());
                });
                eager.for_each_style_in_rect(si, rect, |r, c, st| {
                    e_styles.insert((r, c), st.clone());
                });
                assert_eq!(l_styles, e_styles, "{label}: for_each_style_in_rect({si}, {rect:?})");
                assert_eq!(
                    lazy.has_any_style_in_rect(si, rect),
                    eager.has_any_style_in_rect(si, rect),
                    "{label}: has_any_style_in_rect({si}, {rect:?})"
                );
            }
            let mut l_stream = BTreeMap::new();
            let mut e_stream = BTreeMap::new();
            lazy.for_each_sheet_cell_try(si, |r, c, cell| {
                l_stream.insert((r, c), (ValueWire::from(&cell.value), cell.formula.clone()));
                true
            });
            eager.for_each_sheet_cell_try(si, |r, c, cell| {
                e_stream.insert((r, c), (ValueWire::from(&cell.value), cell.formula.clone()));
                true
            });
            assert_eq!(l_stream, e_stream, "{label}: for_each_sheet_cell_try({si})");

            let mut l_sstream = BTreeMap::new();
            let mut e_sstream = BTreeMap::new();
            lazy.for_each_sheet_style_try(si, |r, c, sid| {
                l_sstream.insert((r, c), sid);
                true
            });
            eager.for_each_sheet_style_try(si, |r, c, sid| {
                e_sstream.insert((r, c), sid);
                true
            });
            assert_eq!(l_sstream, e_sstream, "{label}: for_each_sheet_style_try({si})");
        }
    }

    #[test]
    fn baseline_book_lazy_pending_structural_matches_eager_across_ops_reads_writes_and_sheet_ops() {
        use crate::structural::Structural as S;
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Main".into();
        wb.sheets.push(Sheet::new("Ref"));
        wb.sheets.push(Sheet::new("Other"));
        let mut bold = crate::style::CellStyle::default();
        bold.bold = true;
        let bold_id = wb.styles.intern(bold);
        let mut italic = crate::style::CellStyle::default();
        italic.italic = true;
        let italic_id = wb.styles.intern(italic);

        for r in 0..12u32 {
            wb.sheets[0].set(r, 0, cell_num((r + 1) as f64 * 10.0));
            wb.sheets[0].set(r, 1, Cell { value: Value::Text(format!("R{r}").into()), formula: None });
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Number(0.0),
                    formula: Some(Arc::from(format!("=A{}+B{}", r + 1, r + 1))),
                },
            );
            wb.sheets[0].set_style(r, 0, if r % 2 == 0 { bold_id } else { 0 });
            wb.sheets[0].set_style(r, 2, italic_id);
        }
        wb.sheets[0].set(
            12,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=SUM(A1:A12)")) },
        );
        // Bottom-edge cell to test push-off-grid + delete-back semantics.
        wb.sheets[0].set(MAX_ROWS - 2, 0, cell_num(999.0));
        wb.sheets[0].set_style(MAX_ROWS - 2, 0, bold_id);
        wb.sheets[0].row_styles.insert(4, bold_id);
        wb.sheets[0].col_styles.insert(1, italic_id);

        // Cross-sheet formulas on Ref!
        wb.sheets[1].set(
            0,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=Main!A5+Main!C10")) },
        );
        wb.sheets[1].set(
            1,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=SUM(Main!A2:A9)")) },
        );
        wb.sheets[1].set(2, 0, cell_num(77.0));
        wb.sheets[2].set(
            0,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=SUM(Main:Ref!A1:A3)")) },
        );

        let mut lazy = BaselineBook::from_workbook(5, &wb);
        let mut eager = BaselineBook::from_workbook(5, &wb);
        let mut lazy_peer = Peer::new(5);
        lazy_peer.cells.set_baseline(lazy.clone());
        let mut eager_peer = Peer::new(5);
        eager_peer.cells.set_baseline(eager.clone());

        let seq: Vec<(usize, S)> = vec![
            (0, S::InsertRows { at: 2, n: 3 }),
            (0, S::DeleteRows { at: 6, n: 2 }),
            (0, S::InsertCols { at: 1, n: 2 }),
            (0, S::DeleteCols { at: 0, n: 1 }),
            (1, S::InsertRows { at: 0, n: 1 }),
            // Delete + Undo pair (rows 3..5 deleted, then blank rows inserted back at 3..5)
            (0, S::DeleteRows { at: 3, n: 2 }),
            (0, S::InsertRows { at: 3, n: 2 }),
            // Push bottom-edge cell off MAX_ROWS and shift back up -> must remain deleted!
            (0, S::InsertRows { at: 0, n: 5 }),
            (0, S::DeleteRows { at: 0, n: 5 }),
        ];
        let names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let probe_rows = [MAX_ROWS - 6, MAX_ROWS - 3, MAX_ROWS - 2, MAX_ROWS - 1];

        for (step_idx, (sh, op)) in seq.iter().enumerate() {
            lazy.shift_structural(*sh, op);
            assert!(
                lazy.has_pending_structural(),
                "step {step_idx}: lazy baseline should remain unmaterialized below cap"
            );
            eager.shift_structural(*sh, op);
            eager.materialize();
            assert!(!eager.has_pending_structural());

            assert_baseline_parity(&lazy, &eager, 22, 6, &probe_rows, &format!("step-{step_idx}"));

            // Also verify Peer parity with overlay writes & Undo cell restores.
            lazy_peer.shift_structural_with_formulas(&names, *sh, op);
            eager_peer.shift_structural_with_formulas(&names, *sh, op);
            // Eagerly materialize eager_peer's OWN cloned baseline after each step so we genuinely
            // compare a lazy Peer baseline against an eagerly materialized Peer baseline!
            eager_peer
                .cells
                .baseline
                .as_mut()
                .expect("eager_peer baseline")
                .materialize();
            assert_eq!(
                eager_peer
                    .cells
                    .baseline()
                    .unwrap()
                    .pending_structural_len(),
                0,
                "step {step_idx}: eager_peer baseline must stay materialized"
            );
            assert!(
                lazy_peer
                    .cells
                    .baseline()
                    .unwrap()
                    .has_pending_structural(),
                "step {step_idx}: lazy_peer baseline must remain lazy below cap"
            );
            if step_idx == 6 {
                // Simulate Undo restoring cells onto newly inserted rows 3..5
                for r in 3..5u32 {
                    let restored = Op {
                        sheet: 0,
                        row: r,
                        col: 0,
                        value: ValueWire::Number(500.0 + r as f64),
                        formula: None,
                        ts: 20 + r as u64,
                        site: 5,
                    };
                    assert!(lazy_peer.apply(restored.clone()));
                    assert!(eager_peer.apply(restored));
                }
            }
            assert_eq!(lazy_peer.cells.len(), eager_peer.cells.len(), "peer len step {step_idx}");
            assert_eq!(lazy_peer.cells.is_empty(), eager_peer.cells.is_empty());
            assert_eq!(lazy_peer.snapshot(), eager_peer.snapshot(), "peer snapshot step {step_idx}");
        }

        // Verify pushed-off bottom-edge cell stayed deleted after Insert(5)+Delete(5).
        assert!(!lazy.has_cell(0, MAX_ROWS - 2, 0));
        assert!(!eager.has_cell(0, MAX_ROWS - 2, 0));

        // Verify Peer::apply_all_to_workbook parity while lazy_peer is still lazy and eager_peer is materialized!
        assert!(lazy_peer.cells.baseline().unwrap().has_pending_structural());
        assert_eq!(
            eager_peer
                .cells
                .baseline()
                .unwrap()
                .pending_structural_len(),
            0
        );
        let mut wb_lazy = crate::model::Workbook::new_blank();
        wb_lazy.sheets.push(Sheet::new("Ref"));
        wb_lazy.sheets.push(Sheet::new("Other"));
        let mut wb_eager = wb_lazy.clone();
        lazy_peer.apply_all_to_workbook(&mut wb_lazy);
        eager_peer.apply_all_to_workbook(&mut wb_eager);
        for si in 0..3 {
            let l: BTreeMap<_, _> = wb_lazy.sheets[si]
                .iter()
                .map(|(k, c)| ((k.row, k.col), (ValueWire::from(&c.value), c.formula.clone())))
                .collect();
            let e: BTreeMap<_, _> = wb_eager.sheets[si]
                .iter()
                .map(|(k, c)| ((k.row, k.col), (ValueWire::from(&c.value), c.formula.clone())))
                .collect();
            assert_eq!(l, e, "apply_all_to_workbook sheet {si}");
        }

        // Sheet-level ops must cleanly materialize lazy baseline and stay bit-identical to eager.
        let mut lazy_ren = lazy.clone();
        let mut eager_ren = eager.clone();
        lazy_ren.rename_sheet(0, "Main", "Ledger");
        eager_ren.rename_sheet(0, "Main", "Ledger");
        assert!(!lazy_ren.has_pending_structural());
        assert_baseline_parity(&lazy_ren, &eager_ren, 22, 6, &probe_rows, "after-rename");
        assert_eq!(lazy_ren.sheets[0].row_styles, eager_ren.sheets[0].row_styles);
        assert_eq!(lazy_ren.sheets[0].col_styles, eager_ren.sheets[0].col_styles);

        lazy_ren.insert_sheets(1, 1);
        eager_ren.insert_sheets(1, 1);
        assert_baseline_parity(&lazy_ren, &eager_ren, 22, 6, &probe_rows, "after-insert-sheet");

        lazy_ren.reorder_sheet(0, 2);
        eager_ren.reorder_sheet(0, 2);
        assert_baseline_parity(&lazy_ren, &eager_ren, 22, 6, &probe_rows, "after-reorder");

        lazy_ren.duplicate_sheet(2, 1, "Ledger Copy");
        eager_ren.duplicate_sheet(2, 1, "Ledger Copy");
        assert_baseline_parity(&lazy_ren, &eager_ren, 22, 6, &probe_rows, "after-duplicate");

        let pre_order: Vec<String> = lazy_ren.sheets.iter().map(|s| s.name.clone()).collect();
        let ledger_idx = lazy_ren
            .sheets
            .iter()
            .position(|s| s.name == "Ledger")
            .expect("Ledger sheet must exist before deletion");
        assert_eq!(
            ledger_idx, 3,
            "move+duplicate should place Ledger at index 3 (after ['', 'Ledger Copy', 'Ref']): {pre_order:?}"
        );
        assert_eq!(eager_ren.sheets[ledger_idx].name, "Ledger");
        let other_before_idx = lazy_ren
            .sheets
            .iter()
            .position(|s| s.name == "Other")
            .expect("Other sheet before delete");
        let other_3d_before = lazy_ren
            .cell_value_wire(other_before_idx, 0, 0)
            .and_then(|(_, f)| f)
            .expect("Other!A1 3D formula before delete");
        assert!(
            other_3d_before.contains("Ledger:Ref!"),
            "Other!A1 should reference Ledger:Ref! before deleting Ledger, got {other_3d_before}"
        );

        lazy_ren.delete_sheet_with_formulas(ledger_idx, "Ledger", &pre_order);
        eager_ren.delete_sheet_with_formulas(ledger_idx, "Ledger", &pre_order);
        assert!(
            lazy_ren.sheets.iter().all(|s| s.name != "Ledger")
                && eager_ren.sheets.iter().all(|s| s.name != "Ledger"),
            "Ledger must actually be removed"
        );
        assert!(
            lazy_ren.sheets.iter().any(|s| s.name == "Ref")
                && eager_ren.sheets.iter().any(|s| s.name == "Ref"),
            "Ref must NOT be accidentally deleted"
        );
        assert_baseline_parity(&lazy_ren, &eager_ren, 22, 6, &probe_rows, "after-delete-sheet");

        // Independently verify the 3D formula on Other!A1 shrunk cleanly from Ledger:Ref! -> Ref:Ref!
        // and that Ref!A1/A2 references to deleted Ledger became #REF!.
        let other_after_idx = lazy_ren
            .sheets
            .iter()
            .position(|s| s.name == "Other")
            .expect("Other sheet after delete");
        let expected_3d_after = other_3d_before.replace("Ledger:Ref!", "Ref:Ref!");
        let lazy_3d_after = lazy_ren
            .cell_value_wire(other_after_idx, 0, 0)
            .and_then(|(_, f)| f)
            .expect("lazy Other!A1 formula after delete");
        let eager_3d_after = eager_ren
            .cell_value_wire(other_after_idx, 0, 0)
            .and_then(|(_, f)| f)
            .expect("eager Other!A1 formula after delete");
        assert_eq!(lazy_3d_after.as_ref(), expected_3d_after);
        assert_eq!(eager_3d_after.as_ref(), expected_3d_after);
        assert!(!lazy_3d_after.contains("Ledger") && !lazy_3d_after.contains("#REF!"));

        let ref_after_idx = lazy_ren
            .sheets
            .iter()
            .position(|s| s.name == "Ref")
            .expect("Ref sheet after delete");
        let ref_a1 = lazy_ren
            .cell_value_wire(ref_after_idx, 1, 0)
            .and_then(|(_, f)| f)
            .expect("Ref!A2 (shifted from A1) formula after deleting Ledger");
        assert!(
            ref_a1.contains("#REF!") && !ref_a1.contains("Ledger"),
            "direct reference on Ref to deleted Ledger must become #REF!, got {ref_a1}"
        );

        // Crossing cap (>32 interleaved ops) auto-materializes cleanly and matches eager.
        let mut lazy_cap = lazy.clone();
        let mut eager_cap = eager.clone();
        for i in 0..40u32 {
            let op = if i % 2 == 0 {
                S::InsertRows { at: (i % 5) + 1, n: 1 }
            } else {
                S::DeleteRows { at: (i % 4) + 2, n: 1 }
            };
            lazy_cap.shift_structural(0, &op);
            eager_cap.shift_structural(0, &op);
            eager_cap.materialize();
        }
        assert!(lazy_cap.pending_structural_len() <= BASELINE_PENDING_STRUCTURAL_CAP);
        assert_baseline_parity(&lazy_cap, &eager_cap, 30, 6, &probe_rows, "after-40-interleaved");
        lazy_cap.materialize();
        assert_baseline_parity(&lazy_cap, &eager_cap, 30, 6, &probe_rows, "after-40-materialized");
    }

    #[test]
    fn baseline_book_lazy_delete_row_intervals_and_subtotal_k100_batches_match_sequential() {
        use crate::structural::Structural as S;
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Summary"));
        let mut styled = crate::style::CellStyle::default();
        styled.bold = true;
        let sid = wb.styles.intern(styled);

        for r in 0..320u32 {
            wb.sheets[0].set(r, 0, cell_num(r as f64));
            if r % 10 == 5 {
                wb.sheets[0].set(
                    r,
                    1,
                    Cell {
                        value: Value::Number(0.0),
                        formula: Some(Arc::from(format!("=SUM(A{}:A{})", r.saturating_sub(3) + 1, r + 1))),
                    },
                );
            }
            if r % 3 == 0 {
                wb.sheets[0].set_style(r, 0, sid);
            }
        }
        wb.sheets[1].set(
            0,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=SUM(Data!A1:A320)")) },
        );
        wb.sheets[1].set(
            1,
            0,
            Cell { value: Value::Number(0.0), formula: Some(Arc::from("=Data!A250+Data!A12")) },
        );

        // 1. K=100 disjoint row deletion intervals: lazy batch vs sequential eager.
        let intervals: Vec<(u32, u32)> = (0..100u32).map(|k| (k * 3 + 1, k * 3 + 1)).collect();
        let mut lazy_del = BaselineBook::from_workbook(1, &wb);
        let mut eager_del = BaselineBook::from_workbook(1, &wb);
        lazy_del.delete_row_intervals(0, &intervals);
        assert_eq!(lazy_del.pending_structural_len(), 1);
        for &(lo, hi) in intervals.iter().rev() {
            eager_del.shift_structural(0, &S::DeleteRows { at: lo, n: hi - lo + 1 });
            eager_del.materialize();
        }
        assert_baseline_parity(&lazy_del, &eager_del, 230, 2, &[], "k100-delete-intervals-lazy");
        lazy_del.materialize();
        assert_baseline_parity(&lazy_del, &eager_del, 230, 2, &[], "k100-delete-intervals-mat");

        // 2. K=100 descending DeleteRows + K=100 descending InsertRows (Subtotal pattern),
        // tested BOTH via `shift_structural_steps` AND via 200 individual `shift_structural` calls!
        let mut subtotal_steps: Vec<S> = Vec::with_capacity(200);
        for k in (0..100u32).rev() {
            subtotal_steps.push(S::DeleteRows { at: k * 3 + 2, n: 1 });
        }
        for k in (0..100u32).rev() {
            subtotal_steps.push(S::InsertRows { at: k * 2 + 1, n: 1 });
        }

        let mut lazy_batch = BaselineBook::from_workbook(1, &wb);
        let mut lazy_loop = BaselineBook::from_workbook(1, &wb);
        let mut eager_seq = BaselineBook::from_workbook(1, &wb);

        lazy_batch.shift_structural_steps(0, &subtotal_steps);
        assert_eq!(
            lazy_batch.pending_structural_len(),
            2,
            "100 descending deletes + 100 descending inserts must compact to 2 lazy ops"
        );
        for step in &subtotal_steps {
            lazy_loop.shift_structural(0, step);
            eager_seq.shift_structural(0, step);
            eager_seq.materialize();
        }
        assert!(
            lazy_loop.has_pending_structural() && lazy_loop.pending_structural_len() <= BASELINE_PENDING_STRUCTURAL_CAP,
            "200 descending loop calls must compact instead of thrashing full remaps"
        );

        assert_baseline_parity(&lazy_batch, &eager_seq, 330, 2, &[], "k100-subtotal-batch-lazy");
        assert_baseline_parity(&lazy_loop, &eager_seq, 330, 2, &[], "k100-subtotal-loop-lazy");
        lazy_batch.materialize();
        lazy_loop.materialize();
        assert_baseline_parity(&lazy_batch, &eager_seq, 330, 2, &[], "k100-subtotal-batch-mat");
        assert_baseline_parity(&lazy_loop, &eager_seq, 330, 2, &[], "k100-subtotal-loop-mat");

        // 3. StructuralBatch coord, merge, LockTable, and formula parity vs sequential steps.
        let batch = StructuralBatch::from_steps(&subtotal_steps);
        for r in 0..320u32 {
            let seq_coord = subtotal_steps
                .iter()
                .try_fold((r, 1u32), |(cr, cc), st| shift_structural_coord(cr, cc, st));
            assert_eq!(batch.map_coord(r, 1), seq_coord, "batch map_coord row {r}");
        }
        for rect in [(0, 0, 5, 2), (2, 0, 2, 1), (10, 1, 25, 3), (100, 0, 200, 0)] {
            let seq_rect = subtotal_steps
                .iter()
                .try_fold(rect, |cur, st| st.shift_merge_rect(cur));
            assert_eq!(batch.map_merge_rect(rect), seq_rect, "batch map_merge_rect {rect:?}");
        }
        let mut locks_batch = LockTable::new(30_000);
        let mut locks_seq = LockTable::new(30_000);
        for r in [0u32, 2, 5, 11, 50, 150, 299] {
            locks_batch.request(0, r, 0, 2, "A", 100);
            locks_seq.request(0, r, 0, 2, "A", 100);
        }
        locks_batch.shift_structural_batch(0, &batch);
        for step in &subtotal_steps {
            locks_seq.shift_structural(0, step);
        }
        assert_eq!(locks_batch.iter().count(), locks_seq.iter().count());
        for (k, h) in locks_seq.iter() {
            assert_eq!(locks_batch.holder(k.0, k.1, k.2).map(|x| x.site), Some(h.site));
        }

        // 4. Non-canonical spellings strictly below `min_at` (`min_at > 3`):
        // compacted descending `DeleteRows` & `InsertRows` must canonicalize identically to
        // sequential `shift_structural`, while `delete_row_intervals` matches `RowDeleteMap`.
        let mut canon_wb = crate::model::Workbook::new_blank();
        canon_wb.sheets[0].name = "Data".into();
        for (col, f) in [
            (0u32, "=sum(a1:a2)"),
            (1, "=A001"),
            (2, "=SUM(A3:A1)"),
            (3, "=SUM(3:1)"),
            (4, "=sum(a:a)"),
        ] {
            canon_wb.sheets[0].set(
                0,
                col,
                Cell {
                    value: Value::Number(0.0),
                    formula: Some(Arc::from(f)),
                },
            );
        }
        let desc_dels: Vec<S> = (0..40u32)
            .rev()
            .map(|k| S::DeleteRows { at: 6 + k * 2, n: 1 })
            .collect();
        let desc_ins: Vec<S> = (0..40u32)
            .rev()
            .map(|k| S::InsertRows { at: 6 + k * 2, n: 1 })
            .collect();
        for (tag, steps) in [("compacted-dels", &desc_dels), ("compacted-ins", &desc_ins)] {
            let mut l_batch = BaselineBook::from_workbook(1, &canon_wb);
            let mut l_loop = BaselineBook::from_workbook(1, &canon_wb);
            let mut e_seq = BaselineBook::from_workbook(1, &canon_wb);
            l_batch.shift_structural_steps(0, steps);
            assert_eq!(l_batch.pending_structural_len(), 1);
            for st in steps {
                l_loop.shift_structural(0, st);
                e_seq.shift_structural(0, st);
                e_seq.materialize();
            }
            assert!(l_loop.has_pending_structural());
            assert_baseline_parity(&l_batch, &e_seq, 4, 5, &[], &format!("{tag}-batch-lazy"));
            assert_baseline_parity(&l_loop, &e_seq, 4, 5, &[], &format!("{tag}-loop-lazy"));
            assert_eq!(l_batch.cell_op(0, 0, 0).unwrap().formula.as_deref(), Some("=sum(A1:A2)"));
            assert_eq!(l_batch.cell_op(0, 0, 1).unwrap().formula.as_deref(), Some("=A1"));
            assert_eq!(l_batch.cell_op(0, 0, 2).unwrap().formula.as_deref(), Some("=SUM(A1:A3)"));
            assert_eq!(l_batch.cell_op(0, 0, 3).unwrap().formula.as_deref(), Some("=SUM(1:3)"));
            assert_eq!(l_batch.cell_op(0, 0, 4).unwrap().formula.as_deref(), Some("=sum(a:a)"));
            l_batch.materialize();
            l_loop.materialize();
            assert_baseline_parity(&l_batch, &e_seq, 4, 5, &[], &format!("{tag}-batch-mat"));
            assert_baseline_parity(&l_loop, &e_seq, 4, 5, &[], &format!("{tag}-loop-mat"));
        }
        // Direct `delete_row_intervals` preserves `structural::RowDeleteMap` semantics (`canonicalize_below_min == false`).
        let mut del_iv_base = BaselineBook::from_workbook(1, &canon_wb);
        let raw_ivs: Vec<(u32, u32)> = (0..5u32).map(|k| (6 + k * 2, 6 + k * 2)).collect();
        del_iv_base.delete_row_intervals(0, &raw_ivs);
        let rdm = crate::structural::RowDeleteMap::from_intervals(&raw_ivs).unwrap();
        for (col, orig) in [
            (0u32, "=sum(a1:a2)"),
            (1, "=A001"),
            (2, "=SUM(A3:A1)"),
            (3, "=SUM(3:1)"),
            (4, "=sum(a:a)"),
        ] {
            let expected = rdm.rewrite_formula_for_source(orig, "Data", "Data", false);
            assert_eq!(
                del_iv_base.cell_op(0, 0, col).unwrap().formula.as_deref(),
                Some(expected.as_str())
            );
        }
        del_iv_base.materialize();
        for (col, orig) in [
            (0u32, "=sum(a1:a2)"),
            (1, "=A001"),
            (2, "=SUM(A3:A1)"),
            (3, "=SUM(3:1)"),
            (4, "=sum(a:a)"),
        ] {
            let expected = rdm.rewrite_formula_for_source(orig, "Data", "Data", false);
            assert_eq!(
                del_iv_base.cell_op(0, 0, col).unwrap().formula.as_deref(),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn peer_apply_restores_and_lazy_baseline_lww_semantics() {
        use crate::structural::Structural as S;
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, cell_num(10.0));
        wb.sheets[0].set(1, 0, cell_num(20.0));
        let mut peer = Peer::new(5);
        peer.seed_workbook(&wb);
        peer.shift_structural_with_formulas(&["Sheet1".into()], 0, &S::InsertRows { at: 1, n: 2 });
        assert!(peer.cells.baseline().unwrap().has_pending_structural());

        // Row 1 is newly inserted -> baseline has NO cell there -> even (ts=1, site=2) wins!
        assert!(peer.apply(Op {
            sheet: 0,
            row: 1,
            col: 0,
            value: ValueWire::Number(111.0),
            formula: None,
            ts: 1,
            site: 2,
        }));
        // Row 3 holds original row 1 -> stale (ts=1, site=2) loses to baseline (ts=1, site=5)!
        assert!(!peer.apply(Op {
            sheet: 0,
            row: 3,
            col: 0,
            value: ValueWire::Number(222.0),
            formula: None,
            ts: 1,
            site: 2,
        }));
        // Newer write (ts=2) wins over shifted baseline cell!
        assert!(peer.apply(Op {
            sheet: 0,
            row: 3,
            col: 0,
            value: ValueWire::Number(333.0),
            formula: None,
            ts: 2,
            site: 2,
        }));
        assert_eq!(peer.cells.get(&(0, 3, 0)).unwrap().value, ValueWire::Number(333.0));
    }

    #[test]
    fn stage25_peer_and_baseline_batch_restore_and_split_off_shift_parity() {
        use crate::axis_structural_sync::PortableAxisCell;
        use crate::cell_shift_patch::{ShiftValue, StyleExtras};
        use crate::structural::Structural as S;
        use crate::style::CellStyle;

        // 1. Peer::apply_batch on 10,500 restored cells (between existing pre-band & post-band edits)
        //    must match cell-by-cell Peer::apply bit-for-bit AND keep BaselineBook lazy!
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets.push(Sheet::new("Ref"));
        wb.sheets[0].set(0, 0, cell_num(1.0));
        wb.sheets[0].set(5, 0, cell_num(5.0));
        wb.sheets[0].set(4000, 0, cell_num(4000.0));
        wb.sheets[1].set(0, 0, cell_num(99.0));

        let mut peer_batch = Peer::new(1);
        let mut peer_seq = Peer::new(1);
        peer_batch.seed_workbook(&wb);
        peer_seq.seed_workbook(&wb);

        let names = vec!["Sheet1".to_string(), "Ref".to_string()];
        // Shift baseline lazily + place pre-band (row 5) and post-band (row 3500) + sheet 1 overlay ops.
        for peer in [&mut peer_batch, &mut peer_seq] {
            peer.shift_structural_with_formulas(&names, 0, &S::InsertRows { at: 1000, n: 1500 });
            assert!(peer.apply(Op {
                sheet: 0,
                row: 5,
                col: 0,
                value: ValueWire::Number(55.0),
                formula: None,
                ts: 10,
                site: 2,
            }));
            assert!(peer.apply(Op {
                sheet: 0,
                row: 3500,
                col: 0,
                value: ValueWire::Empty,
                formula: Some(Arc::from("=A6")),
                ts: 11,
                site: 2,
            }));
            assert!(peer.apply(Op {
                sheet: 1,
                row: 0,
                col: 0,
                value: ValueWire::Number(199.0),
                formula: None,
                ts: 12,
                site: 2,
            }));
        }

        // 1,500 rows x 7 cols = 10,500 sorted restored ops strictly inside [1000..2500).
        let mut restored_ops = Vec::with_capacity(10_500);
        let mut ts = 100u64;
        for r in 1000..2500u32 {
            for c in 0..7u32 {
                let formula = (c == 6).then(|| Arc::<str>::from(format!("=A{}", r + 1)));
                let value = if formula.is_some() {
                    ValueWire::Empty
                } else {
                    ValueWire::Number((r * 10 + c) as f64)
                };
                restored_ops.push(Op {
                    sheet: 0,
                    row: r,
                    col: c,
                    value,
                    formula,
                    ts,
                    site: 1,
                });
                ts += 1;
            }
        }

        let applied_batch = peer_batch.apply_batch(restored_ops.clone());
        let mut applied_seq = 0usize;
        for op in restored_ops {
            if peer_seq.apply(op) {
                applied_seq += 1;
            }
        }
        assert_eq!(applied_batch, 10_500);
        assert_eq!(applied_batch, applied_seq);
        assert_eq!(peer_batch.clock, peer_seq.clock);
        assert_eq!(peer_batch.cells.overlay, peer_seq.cells.overlay);
        assert_eq!(peer_batch.cells.formula_keys, peer_seq.cells.formula_keys);
        assert_eq!(peer_batch.cells.removed_baseline, peer_seq.cells.removed_baseline);
        assert!(
            peer_batch.cells.baseline().unwrap().has_pending_structural(),
            "Peer::apply_batch must NOT eagerly materialize lazy BaselineBook"
        );

        // 2. Overlapping / out-of-order / stale ts=1 batch must ALSO match cell-by-cell apply!
        let mixed_ops = vec![
            Op { sheet: 0, row: 1005, col: 6, value: ValueWire::Number(9.0), formula: None, ts: ts + 5, site: 3 },
            Op { sheet: 0, row: 1005, col: 6, value: ValueWire::Number(1.0), formula: None, ts: 50, site: 9 },
            Op { sheet: 0, row: 5, col: 0, value: ValueWire::Empty, formula: Some(Arc::from("=1+1")), ts: ts + 6, site: 3 },
            Op { sheet: 0, row: 0, col: 0, value: ValueWire::Number(77.0), formula: None, ts: 1, site: 1 },
        ];
        let mixed_applied_batch = peer_batch.apply_batch(mixed_ops.clone());
        let mixed_applied_seq = mixed_ops.into_iter().filter(|op| peer_seq.apply(op.clone())).count();
        assert_eq!(mixed_applied_batch, mixed_applied_seq);
        assert_eq!(peer_batch.cells.overlay, peer_seq.cells.overlay);
        assert_eq!(peer_batch.cells.formula_keys, peer_seq.cells.formula_keys);

        // 3. Redo DeleteRows(1000, 1500) + InsertRows(100, 20) + DeleteRowIntervals on 10.5k overlay
        //    verifies split_off shift_cell_map / shift_coord_set preserves pre/post-band & sheet 1!
        let mut expected_overlay = peer_batch.cells.overlay.clone();
        let mut expected_fkeys = peer_batch.cells.formula_keys.clone();
        // Reference manual shift for DeleteRows(1000, 1500):
        expected_overlay = expected_overlay
            .into_iter()
            .filter_map(|((s, r, c), mut op)| {
                if s != 0 {
                    return Some(((s, r, c), op));
                }
                let (nr, nc) = shift_structural_coord(r, c, &S::DeleteRows { at: 1000, n: 1500 })?;
                Arc::make_mut(&mut op).row = nr;
                Arc::make_mut(&mut op).col = nc;
                Some(((s, nr, nc), op))
            })
            .collect();
        expected_fkeys = expected_fkeys
            .into_iter()
            .filter_map(|(s, r, c)| {
                if s != 0 {
                    return Some((s, r, c));
                }
                let (nr, nc) = shift_structural_coord(r, c, &S::DeleteRows { at: 1000, n: 1500 })?;
                Some((s, nr, nc))
            })
            .collect();

        peer_batch.shift_structural(0, &S::DeleteRows { at: 1000, n: 1500 });
        assert_eq!(peer_batch.cells.overlay, expected_overlay);
        assert_eq!(peer_batch.cells.formula_keys, expected_fkeys);
        assert!(peer_batch.cells.get_overlay(&(0, 2000, 0)).is_some()); // old row 3500 -> 2000!
        assert!(peer_batch.cells.get_overlay(&(1, 0, 0)).is_some()); // sheet 1 untouched!

        // 4. BaselineBook::apply_restored_cells_batch on 10,500 cells + palette styles (incl. sid=0, None, blanks)
        let default_st = CellStyle::default_dark();
        let mut bold = CellStyle::default_dark();
        bold.bold = true;
        let palette = vec![
            (default_st.clone(), StyleExtras::default()),
            (bold.clone(), StyleExtras::default()),
        ];
        let mut base_batch = BaselineBook::from_workbook(1, &wb);
        base_batch.shift_structural(0, &S::InsertRows { at: 1000, n: 1500 });
        // Empty slice must NOT materialize pending structural ops!
        base_batch.apply_restored_cells_batch(&palette, &[]);
        assert!(base_batch.has_pending_structural());

        let mut base_ref = base_batch.clone();
        base_ref.materialize();
        let mut restore_cells = Vec::with_capacity(10_500);
        for r in 1000..2500u32 {
            for c in 0..7u32 {
                let (value, style_idx) = if r == 1002 && c == 0 {
                    (ShiftValue { value: ValueWire::Empty, formula: None }, None)
                } else if c == 6 {
                    (ShiftValue { value: ValueWire::Empty, formula: Some(format!("=A{}", r + 1)) }, Some(1))
                } else {
                    (ShiftValue { value: ValueWire::Number((r * 7 + c) as f64), formula: None }, if c == 0 { Some(0) } else if c % 2 == 1 { Some(1) } else { None })
                };
                restore_cells.push(PortableAxisCell {
                    sheet: 0,
                    row: r,
                    col: c,
                    value,
                    style_idx,
                    changes_input: true,
                    keeps_style: false,
                });
            }
        }
        base_batch.apply_restored_cells_batch(&palette, &restore_cells);
        // Apply cell-by-cell onto base_ref:
        let pal_ids: Vec<u16> = {
            let st = Arc::make_mut(&mut base_ref.styles);
            palette
                .iter()
                .map(|(s, e)| st.intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote))
                .collect()
        };
        for c in &restore_cells {
            let sh = &mut base_ref.sheets[c.sheet];
            let cell = c.value.to_cell();
            if cell.is_blank() {
                sh.remove(c.row, c.col);
            } else {
                sh.set(c.row, c.col, cell);
            }
            let key = crate::model::CellRef::new(c.row, c.col);
            match c.style_idx.and_then(|i| pal_ids.get(i as usize).copied()) {
                Some(sid) => { sh.styles.insert(key, sid); }
                None => { sh.styles.remove(&key); }
            }
        }
        assert_eq!(base_batch.sheets[0].len(), base_ref.sheets[0].len());
        assert_eq!(base_batch.sheets[0].styles.len(), base_ref.sheets[0].styles.len());
        for probe in [(0, 0), (5, 0), (1000, 0), (1000, 1), (1000, 6), (1002, 0), (2499, 6), (5500, 0)] {
            assert_eq!(
                base_batch.cell_op(0, probe.0, probe.1),
                base_ref.cell_op(0, probe.0, probe.1),
                "cell_op mismatch at {probe:?}"
            );
            assert_eq!(
                base_batch.cell_style_id(0, probe.0, probe.1),
                base_ref.cell_style_id(0, probe.0, probe.1),
                "style_id mismatch at {probe:?}"
            );
        }
        assert_eq!(base_batch.cell_style_id(0, 1000, 0), Some(0));
    }

    #[test]
    fn compact_v8_cell_style_binary_roundtrip_all_fields_parity() {
        use crate::style::{Border, CellStyle};
        use crate::style_ext::{DiagBorder, SimpleFillPattern};

        let samples = vec![
            CellStyle::default(),
            CellStyle::default_dark(),
            // Fully populated style exercising every single one of the 24 CellStyle fields.
            CellStyle {
                bold: true,
                italic: true,
                underline: true,
                double_underline: true,
                accounting_underline: true,
                vertical_text: true,
                strikethrough: true,
                vert_align: 2,
                rotation: -45,
                font: "微软雅黑".into(),
                size: 13.75,
                color: [0x12, 0x34, 0x56],
                fill: Some([0xFE, 0xDC, 0xBA]),
                fill_pattern: Some(SimpleFillPattern { kind: 14, fg: [0x99, 0x88, 0x77] }),
                halign: 5,
                valign: 3,
                wrap: true,
                shrink_to_fit: true,
                indent: 7,
                format: "¥#,##0.00;[Red]-¥#,##0.00".into(),
                border: [
                    Border { style: 1, color: [10, 20, 30] },
                    Border { style: 0, color: [40, 50, 60] }, // non-default color with style=0 preserved
                    Border { style: 13, color: [70, 80, 90] },
                    Border { style: 4, color: [200, 210, 220] },
                ],
                diagonal: Some(DiagBorder {
                    style: "mediumDashDot".into(),
                    color: [11, 22, 33],
                    color_theme: Some((4, -0.25)),
                    up: true,
                    down: true,
                }),
                locked: false,
                hidden: true,
            },
            // Partial style: diagonal without color_theme, single bottom border, positive rotation.
            CellStyle {
                bold: false,
                italic: true,
                underline: false,
                double_underline: false,
                accounting_underline: false,
                vertical_text: false,
                strikethrough: false,
                vert_align: 1,
                rotation: 90,
                font: "JetBrains Mono".into(),
                size: 9.5,
                color: [255, 255, 255],
                fill: None,
                fill_pattern: None,
                halign: 2,
                valign: 1,
                wrap: false,
                shrink_to_fit: true,
                indent: 0,
                format: "0.00%".into(),
                border: [
                    Border::default(),
                    Border::default(),
                    Border::default(),
                    Border { style: 2, color: [0, 0, 0] },
                ],
                diagonal: Some(DiagBorder {
                    style: "thin".into(),
                    color: [5, 6, 7],
                    color_theme: None,
                    up: false,
                    down: true,
                }),
                locked: true,
                hidden: false,
            },
        ];

        let encoded = encode_style_palette_def_compact(&samples);
        assert_eq!(encoded[0], COMPACT_TAG_STYLE_PALETTE_DEF);
        // Binary style palette must be much more compact than JSON.
        let json_len = serde_json::to_vec(&Msg::StylePaletteDef { styles: samples.clone() })
            .unwrap()
            .len();
        assert!(
            encoded.len() * 3 < json_len,
            "compact binary CellStyle palette should be >3x smaller than JSON: {} vs {}",
            encoded.len(),
            json_len
        );

        match decode_msg_compact(&encoded) {
            Some(Msg::StylePaletteDef { styles }) => {
                assert_eq!(styles, samples);
                // Also verify hash parity (including diagonal & fill_pattern).
                for (a, b) in styles.iter().zip(samples.iter()) {
                    assert_eq!(cell_style_hash(a), cell_style_hash(b));
                }
            }
            other => panic!("expected StylePaletteDef, got {other:?}"),
        }

        // Reject reserved flag bits, non-finite float size/tint, invalid border/diag masks, and OOM counts.
        let mut bad_reserved = encoded.clone();
        bad_reserved[5 + 1] |= 0x80; // bit 15 of flags in first style
        assert!(decode_msg_compact(&bad_reserved).is_none());

        let mut oom_def = vec![COMPACT_TAG_STYLE_PALETTE_DEF];
        oom_def.extend_from_slice(&65_536u32.to_le_bytes());
        assert!(decode_msg_compact(&oom_def).is_none());

        let mut over_cap_def = vec![COMPACT_TAG_STYLE_PALETTE_DEF];
        over_cap_def.extend_from_slice(&65_537u32.to_le_bytes());
        assert!(decode_msg_compact(&over_cap_def).is_none());
    }

    #[test]
    fn compact_v8_overlay_part_style_palette_def_refs_and_merge_snapshot_roundtrip_and_bounds() {
        use crate::style::CellStyle;

        // 1. CellShiftOverlayPart: binary 0x0A roundtrip + legacy JSON compat + bounds.
        let raw_payload: Vec<u8> = (0..2048).map(|i| ((i * 73 + 11) & 0xFF) as u8).collect();
        let ov_bin = encode_overlay_part_compact(42, 3, true, &raw_payload);
        assert_eq!(ov_bin[0], COMPACT_TAG_OVERLAY_PART);
        assert_eq!(ov_bin.len(), 1 + 8 + 4 + 1 + 4 + raw_payload.len());
        match decode_msg_compact(&ov_bin) {
            Some(Msg::CellShiftOverlayPart { seq, index, last, data, raw_data }) => {
                assert_eq!(seq, 42);
                assert_eq!(index, 3);
                assert!(last);
                assert!(data.is_empty());
                assert_eq!(raw_data, raw_payload);
            }
            other => panic!("expected CellShiftOverlayPart, got {other:?}"),
        }
        // Legacy hex JSON part stays Gen 7 compatible under encode_msg_compact.
        let legacy_ov = Msg::CellShiftOverlayPart {
            seq: 7,
            index: 0,
            last: false,
            data: "deadbeef".into(),
            raw_data: Vec::new(),
        };
        assert!(legacy_ov.is_within_limits());
        let legacy_json = serde_json::to_string(&legacy_ov).unwrap();
        assert!(!legacy_json.contains("raw_data"), "empty raw_data must be omitted in JSON");
        assert_eq!(encode_msg_compact(&legacy_ov)[0], COMPACT_TAG_JSON);
        // Legacy JSON missing raw_data deserializes cleanly.
        let parsed_old: Msg = serde_json::from_str(
            r#"{"t":"CellShiftOverlayPart","seq":7,"index":0,"last":false,"data":"deadbeef"}"#,
        )
        .unwrap();
        assert!(matches!(
            parsed_old,
            Msg::CellShiftOverlayPart { seq: 7, index: 0, last: false, ref data, ref raw_data }
                if data == "deadbeef" && raw_data.is_empty()
        ));
        // Bounds checks on overlay part (index >= 4096, raw_data > 512 KiB, invalid last byte).
        let bad_ov_index = encode_overlay_part_compact(1, 4096, false, b"abc");
        assert!(decode_msg_compact(&bad_ov_index).is_none());
        let bad_ov_len = encode_overlay_part_compact(1, 0, false, &vec![0u8; 512 * 1024 + 1]);
        assert!(decode_msg_compact(&bad_ov_len).is_none());
        let mut bad_ov_last = encode_overlay_part_compact(1, 0, true, b"abc");
        bad_ov_last[1 + 8 + 4] = 2;
        assert!(decode_msg_compact(&bad_ov_last).is_none());
        let oversize_ov_msg = Msg::CellShiftOverlayPart {
            seq: 1,
            index: 0,
            last: true,
            data: String::new(),
            raw_data: vec![0u8; 512 * 1024 + 1],
        };
        assert!(!oversize_ov_msg.is_within_limits());

        // 2. StylePaletteDef & StylePaletteRefs roundtrip, guest rejection, and bounds.
        let def_msg = Msg::StylePaletteDef {
            styles: vec![CellStyle::default_dark()],
        };
        assert!(def_msg.is_within_limits());
        assert!(def_msg.validate_guest_write(10).is_err());
        assert_eq!(encode_msg_compact(&def_msg)[0], COMPACT_TAG_STYLE_PALETTE_DEF);

        let ref_items = vec![(0usize, 0u32, 0u32, 0u16), (2, 100_000, 12, 42), (3, 1, 16_383, 65_535)];
        let refs_bin = encode_style_palette_refs_compact(&ref_items);
        assert_eq!(refs_bin[0], COMPACT_TAG_STYLE_PALETTE_REFS);
        assert_eq!(refs_bin.len(), 5 + ref_items.len() * 14);
        match decode_msg_compact(&refs_bin) {
            Some(Msg::StylePaletteRefs { items }) => assert_eq!(items, ref_items),
            other => panic!("expected StylePaletteRefs, got {other:?}"),
        }
        let refs_msg = Msg::StylePaletteRefs { items: ref_items };
        assert!(refs_msg.is_within_limits());
        assert!(refs_msg.validate_guest_write(10).is_err());
        assert!(!Msg::StylePaletteRefs { items: vec![(0, MAX_ROWS, 0, 0)] }.is_within_limits());
        // Truncated/trailing StylePaletteRefs rejected.
        assert!(decode_msg_compact(&refs_bin[..refs_bin.len() - 1]).is_none());
        let mut refs_extra = refs_bin.clone();
        refs_extra.push(0);
        assert!(decode_msg_compact(&refs_extra).is_none());

        // 3. MergeSnapshot (0x0D, 21B/item) & MergeOp (0x0E, 34B) roundtrip & bounds.
        let merges = vec![
            (0usize, 0u32, 0u32, 2u32, 3u32, true),
            (1, 10, 5, 10, 8, false),
        ];
        let merge_snap_bin = encode_merge_snapshot_compact(&merges);
        assert_eq!(merge_snap_bin[0], COMPACT_TAG_MERGE_SNAPSHOT);
        assert_eq!(merge_snap_bin.len(), 5 + merges.len() * 21);
        match decode_msg_compact(&merge_snap_bin) {
            Some(Msg::MergeSnapshot { items }) => assert_eq!(items, merges),
            other => panic!("expected MergeSnapshot, got {other:?}"),
        }
        let merge_snap_msg = Msg::MergeSnapshot { items: merges };
        assert!(merge_snap_msg.is_within_limits());
        assert!(merge_snap_msg.validate_guest_write(10).is_err());
        // Inverted rect rejected by is_within_limits.
        assert!(!Msg::MergeSnapshot { items: vec![(0, 5, 0, 3, 2, true)] }.is_within_limits());
        // Corrupt boolean byte rejected by decoder.
        let mut bad_merge_snap = merge_snap_bin.clone();
        bad_merge_snap[5 + 20] = 9;
        assert!(decode_msg_compact(&bad_merge_snap).is_none());

        // MergeOp: Gen 8 uses 0x0E (34B), Gen 7 encode_msg_compact stays COMPACT_TAG_JSON!
        let merge_op = Msg::MergeOp {
            site: 4,
            sheet: 2,
            ts: 999,
            r1: 1,
            c1: 2,
            r2: 5,
            c2: 6,
            on: true,
        };
        let merge_v8 = encode_msg_compact_v8(&merge_op);
        assert_eq!(merge_v8[0], COMPACT_TAG_MERGE_OP);
        assert_eq!(merge_v8.len(), 34);
        assert_eq!(merge_v8, encode_merge_op_compact(4, 2, 999, 1, 2, 5, 6, true));
        match decode_msg_compact(&merge_v8) {
            Some(Msg::MergeOp { site: 4, sheet: 2, ts: 999, r1: 1, c1: 2, r2: 5, c2: 6, on: true }) => {}
            other => panic!("expected MergeOp, got {other:?}"),
        }
        let merge_v7 = encode_msg_compact(&merge_op);
        assert_eq!(merge_v7[0], COMPACT_TAG_JSON);
        assert!(decode_msg_compact(&merge_v8[..33]).is_none());
        let mut bad_merge_op = merge_v8.clone();
        bad_merge_op[33] = 2;
        assert!(decode_msg_compact(&bad_merge_op).is_none());
    }

    #[test]
    fn compact_utf16_unpaired_surrogate_v8_single_frame_and_v7_isolated_split_no_batch_downgrade() {
        let unpaired_units = vec![0x0041u16, 0xD800, 0x0042, 0xDC00, 0x4E2D];
        let unpaired_text = crate::model::CellText::from_utf16(unpaired_units.clone());
        assert_eq!(unpaired_text.unpaired_units(), Some(unpaired_units.as_slice()));

        let make_num = |row: u32, ts: u64| Op {
            sheet: 0,
            row,
            col: 1,
            value: ValueWire::Number(row as f64),
            formula: None,
            ts,
            site: 1,
        };
        let make_utf16 = |row: u32, ts: u64, with_formula: bool| Op {
            sheet: 0,
            row,
            col: 1,
            value: ValueWire::Text(unpaired_text.clone()),
            formula: with_formula.then(|| Arc::from("=MID(\"😀\",1,1)")),
            ts,
            site: 1,
        };

        // Build a 100-op batch with 1 unpaired UTF-16 op in the middle (index 40) and 1 at the end (index 99).
        let mut ops_owned = Vec::with_capacity(100);
        for i in 0..100u32 {
            if i == 40 {
                ops_owned.push(make_utf16(i, 100 + i as u64, true));
            } else if i == 99 {
                ops_owned.push(make_utf16(i, 100 + i as u64, false));
            } else {
                ops_owned.push(make_num(i, 100 + i as u64));
            }
        }
        let op_refs: Vec<&Op> = ops_owned.iter().collect();
        let arc_ops: Vec<Arc<Op>> = ops_owned.iter().cloned().map(Arc::new).collect();

        // 1. Gen 8 (allow_utf16_tag = true): SnapshotChunk emits ONE single compact binary frame!
        let v8_chunk_frames = encode_snapshot_chunk_ref_compact_frames(&op_refs, true, true);
        assert_eq!(v8_chunk_frames.len(), 1);
        assert_eq!(v8_chunk_frames[0][0], COMPACT_TAG_SNAPSHOT_CHUNK);
        match decode_msg_compact(&v8_chunk_frames[0]) {
            Some(Msg::SnapshotChunk { ops, last }) => {
                assert!(last);
                assert_eq!(ops, ops_owned);
                assert_eq!(
                    match &ops[40].value {
                        ValueWire::Text(t) => t.unpaired_units(),
                        _ => None,
                    },
                    Some(unpaired_units.as_slice())
                );
                assert_eq!(ops[40].formula.as_deref(), Some("=MID(\"😀\",1,1)"));
            }
            other => panic!("expected v8 SnapshotChunk, got {other:?}"),
        }

        // 2. Gen 7 (allow_utf16_tag = false): splits into 4 runs [0..40 bin, 40..41 json, 41..99 bin, 99..100 json],
        //    preserving last=true ONLY on the final frame and NEVER downgrading normal ops to JSON!
        let v7_chunk_frames = encode_snapshot_chunk_ref_compact_frames(&op_refs, true, false);
        assert_eq!(v7_chunk_frames.len(), 4);
        assert_eq!(v7_chunk_frames[0][0], COMPACT_TAG_SNAPSHOT_CHUNK);
        assert_eq!(v7_chunk_frames[1][0], COMPACT_TAG_JSON);
        assert_eq!(v7_chunk_frames[2][0], COMPACT_TAG_SNAPSHOT_CHUNK);
        assert_eq!(v7_chunk_frames[3][0], COMPACT_TAG_JSON);
        let mut reassembled = Vec::new();
        for (idx, frame) in v7_chunk_frames.iter().enumerate() {
            match decode_msg_compact(frame) {
                Some(Msg::SnapshotChunk { ops, last }) => {
                    assert_eq!(last, idx + 1 == v7_chunk_frames.len());
                    reassembled.extend(ops);
                }
                other => panic!("expected SnapshotChunk at frame {idx}, got {other:?}"),
            }
        }
        assert_eq!(reassembled, ops_owned);

        // Empty snapshot chunk still emits 1 frame preserving `last`.
        let empty_v7 = encode_snapshot_chunk_ref_compact_frames(&[], true, false);
        assert_eq!(empty_v7.len(), 1);
        assert!(matches!(
            decode_msg_compact(&empty_v7[0]),
            Some(Msg::SnapshotChunk { ref ops, last: true }) if ops.is_empty()
        ));

        // 3. Snapshot ref frames: v8 single Snapshot frame vs v7 [SnapshotChunk(last=false)..., Snapshot].
        let v8_snap = encode_snapshot_ref_compact_frames(&op_refs, true);
        assert_eq!(v8_snap.len(), 1);
        assert_eq!(v8_snap[0][0], COMPACT_TAG_SNAPSHOT);
        assert!(matches!(
            decode_msg_compact(&v8_snap[0]),
            Some(Msg::Snapshot { ref ops }) if ops == &ops_owned
        ));

        let v7_snap = encode_snapshot_ref_compact_frames(&op_refs, false);
        assert_eq!(v7_snap.len(), 4);
        assert_eq!(v7_snap[0][0], COMPACT_TAG_SNAPSHOT_CHUNK);
        assert_eq!(v7_snap[1][0], COMPACT_TAG_JSON);
        assert_eq!(v7_snap[2][0], COMPACT_TAG_SNAPSHOT_CHUNK);
        assert_eq!(v7_snap[3][0], COMPACT_TAG_JSON);
        let mut snap_reassembled = Vec::new();
        for (idx, frame) in v7_snap.iter().enumerate() {
            match decode_msg_compact(frame) {
                Some(Msg::SnapshotChunk { ops, last }) => {
                    assert!(!last && idx + 1 < v7_snap.len());
                    snap_reassembled.extend(ops);
                }
                Some(Msg::Snapshot { ops }) => {
                    assert_eq!(idx + 1, v7_snap.len());
                    snap_reassembled.extend(ops);
                }
                other => panic!("unexpected frame at {idx}: {other:?}"),
            }
        }
        assert_eq!(snap_reassembled, ops_owned);

        // 4. Arc<Op> frames: v8 single Ops frame vs v7 split without batch downgrade.
        assert!(encode_arc_ops_compact_frames(&[], true).is_empty());
        let v8_arc = encode_arc_ops_compact_frames(&arc_ops, true);
        assert_eq!(v8_arc.len(), 1);
        assert_eq!(v8_arc[0][0], COMPACT_TAG_OPS);
        assert!(matches!(
            decode_msg_compact(&v8_arc[0]),
            Some(Msg::Ops { ref ops }) if ops == &ops_owned
        ));

        let v7_arc = encode_arc_ops_compact_frames(&arc_ops, false);
        assert_eq!(v7_arc.len(), 4);
        assert_eq!(v7_arc[0][0], COMPACT_TAG_OPS);
        assert_eq!(v7_arc[1][0], COMPACT_TAG_JSON);
        assert_eq!(v7_arc[2][0], COMPACT_TAG_OPS);
        assert_eq!(v7_arc[3][0], COMPACT_TAG_JSON);
        let mut arc_reassembled = Vec::new();
        for frame in &v7_arc {
            match decode_msg_compact(frame) {
                Some(Msg::Op(op)) => arc_reassembled.push(op),
                Some(Msg::Ops { ops }) => arc_reassembled.extend(ops),
                other => panic!("unexpected arc frame: {other:?}"),
            }
        }
        assert_eq!(arc_reassembled, ops_owned);

        // 5. Decoder bounds check on value_tag = 6 (unit_len > MAX_COMPACT_TEXT_BYTES / 2 or truncated).
        let single_utf16 = encode_msg_compact_v8(&Msg::Op(make_utf16(1, 2, false)));
        assert_eq!(single_utf16[0], COMPACT_TAG_OP);
        let mut bad_unit_len = single_utf16.clone();
        // Offset of unit_len: 1 (tag) + 4 (sheet) + 4 (row) + 4 (col) + 8 (ts) + 4 (site) + 1 (val_tag=6) = 26
        let too_many_units = (MAX_COMPACT_TEXT_BYTES / 2 + 1) as u32;
        bad_unit_len[26..30].copy_from_slice(&too_many_units.to_le_bytes());
        assert!(decode_msg_compact(&bad_unit_len).is_none());
        assert!(decode_msg_compact(&single_utf16[..single_utf16.len() - 1]).is_none());
    }

    #[test]
    fn gen7_compact_encoding_never_emits_v8_overlay_tag_0x0a() {
        // 1) Non-empty raw_data with allow_v8 == false must NOT emit 0x0A; it must fall back
        //    to Gen 7 JSON with hex-encoded `data` and omitted `raw_data`.
        let raw_msg = Msg::CellShiftOverlayPart {
            seq: 19,
            index: 2,
            last: true,
            data: String::new(),
            raw_data: vec![0xde, 0xad, 0xbe, 0xef, 0x00, 0x7f],
        };
        let v7_raw = encode_msg_compact_for_gen(&raw_msg, false);
        assert_eq!(v7_raw[0], COMPACT_TAG_JSON);
        assert_ne!(v7_raw[0], COMPACT_TAG_OVERLAY_PART);
        let json_str = std::str::from_utf8(&v7_raw[1..]).expect("valid UTF-8 JSON");
        assert!(
            !json_str.contains("raw_data"),
            "Gen 7 JSON fallback must omit raw_data field: {json_str}"
        );
        match decode_msg_compact(&v7_raw) {
            Some(Msg::CellShiftOverlayPart {
                seq,
                index,
                last,
                data,
                raw_data,
            }) => {
                assert_eq!(seq, 19);
                assert_eq!(index, 2);
                assert!(last);
                assert_eq!(data, "deadbeef007f");
                assert!(raw_data.is_empty());
            }
            other => panic!("expected Gen 7 JSON CellShiftOverlayPart, got {other:?}"),
        }

        // Same message with allow_v8 == true MUST use Gen 8 compact binary tag 0x0A.
        let v8_raw = encode_msg_compact_for_gen(&raw_msg, true);
        assert_eq!(v8_raw[0], COMPACT_TAG_OVERLAY_PART);
        match decode_msg_compact(&v8_raw) {
            Some(Msg::CellShiftOverlayPart {
                seq,
                index,
                last,
                data,
                raw_data,
            }) => {
                assert_eq!(seq, 19);
                assert_eq!(index, 2);
                assert!(last);
                assert!(data.is_empty());
                assert_eq!(raw_data, vec![0xde, 0xad, 0xbe, 0xef, 0x00, 0x7f]);
            }
            other => panic!("expected Gen 8 0x0A CellShiftOverlayPart, got {other:?}"),
        }

        // 2) Empty data + empty raw_data: allow_v8 == false -> JSON, allow_v8 == true -> 0x0A.
        let empty_msg = Msg::CellShiftOverlayPart {
            seq: 20,
            index: 0,
            last: true,
            data: String::new(),
            raw_data: Vec::new(),
        };
        let v7_empty = encode_msg_compact_for_gen(&empty_msg, false);
        assert_eq!(v7_empty[0], COMPACT_TAG_JSON);
        assert_ne!(v7_empty[0], COMPACT_TAG_OVERLAY_PART);
        let v8_empty = encode_msg_compact_for_gen(&empty_msg, true);
        assert_eq!(v8_empty[0], COMPACT_TAG_OVERLAY_PART);

        // 3) Both data and raw_data present: allow_v8 == false stays JSON preserving `data` without `raw_data`.
        let both_msg = Msg::CellShiftOverlayPart {
            seq: 21,
            index: 1,
            last: false,
            data: "cafebabe".into(),
            raw_data: vec![0xca, 0xfe, 0xba, 0xbe],
        };
        let v7_both = encode_msg_compact_for_gen(&both_msg, false);
        assert_eq!(v7_both[0], COMPACT_TAG_JSON);
        assert!(!std::str::from_utf8(&v7_both[1..]).unwrap().contains("raw_data"));
        match decode_msg_compact(&v7_both) {
            Some(Msg::CellShiftOverlayPart {
                data, raw_data, ..
            }) => {
                assert_eq!(data, "cafebabe");
                assert!(raw_data.is_empty());
            }
            other => panic!("expected CellShiftOverlayPart, got {other:?}"),
        }
    }

    #[test]
    fn gen9_media_channel_binary_codec_json_fallback_and_validation_bounds() {
        let sha: [u8; 32] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60,
            0x70, 0x80, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77, 0x88, 0x99,
        ];

        // 1. MediaGet compact (0x0F, exact 58 B) & JSON roundtrip
        let get = Msg::MediaGet {
            site: 7,
            req_id: 42,
            sha256: sha,
            offset: 131_072,
            max_bytes: 262_144,
            priority: MEDIA_PRIO_VIEWPORT,
        };
        assert!(get.is_within_limits());
        assert!(get.validate_guest_write(0).is_ok());
        let bin_get = encode_msg_compact_v8(&get);
        assert_eq!(bin_get.len(), 58);
        assert_eq!(bin_get[0], COMPACT_TAG_MEDIA_GET);
        match decode_msg_compact(&bin_get) {
            Some(Msg::MediaGet {
                site,
                req_id,
                sha256,
                offset,
                max_bytes,
                priority,
            }) => {
                assert_eq!((site, req_id, offset, max_bytes, priority), (7, 42, 131_072, 262_144, MEDIA_PRIO_VIEWPORT));
                assert_eq!(sha256, sha);
            }
            other => panic!("expected MediaGet, got {other:?}"),
        }
        let json_get = serde_json::to_string(&get).unwrap();
        assert!(json_get.contains("0123456789abcdef1020304050607080aabbccddeeff00112233445566778899"));
        let json_get_dec: Msg = serde_json::from_str(&json_get).unwrap();
        assert!(json_get_dec.is_within_limits());

        // 2. MediaChunk compact (0x10, 62 B header + payload) & JSON base64 fallback
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42];
        let chunk = Msg::MediaChunk {
            req_id: 42,
            sha256: sha,
            offset: 0,
            total: payload.len() as u64,
            data_b64: String::new(),
            raw_data: payload.clone(),
            done: true,
        };
        assert!(chunk.is_within_limits());
        assert!(chunk.validate_guest_write(0).is_err(), "guest must never send MediaChunk");
        let bin_chunk = encode_msg_compact_v8(&chunk);
        assert_eq!(bin_chunk.len(), 62 + payload.len());
        assert_eq!(bin_chunk[0], COMPACT_TAG_MEDIA_CHUNK);
        match decode_msg_compact(&bin_chunk) {
            Some(Msg::MediaChunk {
                req_id,
                sha256,
                offset,
                total,
                data_b64,
                raw_data,
                done,
            }) => {
                assert_eq!((req_id, offset, total, done), (42, 0, 5, true));
                assert_eq!(sha256, sha);
                assert!(data_b64.is_empty());
                assert_eq!(raw_data, payload);
            }
            other => panic!("expected MediaChunk, got {other:?}"),
        }

        // JSON base64 MediaChunk converts cleanly into compact 0x10 and decodes via helper
        let b64_chunk = Msg::MediaChunk {
            req_id: 99,
            sha256: sha,
            offset: 0,
            total: 5,
            data_b64: <base64::engine::GeneralPurpose as base64::Engine>::encode(
                &base64::engine::general_purpose::STANDARD,
                &payload,
            ),
            raw_data: Vec::new(),
            done: true,
        };
        assert!(b64_chunk.is_within_limits());
        assert_eq!(
            decode_media_chunk_payload(&[], match &b64_chunk {
                Msg::MediaChunk { data_b64, .. } => data_b64,
                _ => unreachable!(),
            })
            .unwrap()
            .as_ref(),
            payload.as_slice()
        );
        let transcoded = encode_msg_compact_v8(&b64_chunk);
        assert_eq!(transcoded[0], COMPACT_TAG_MEDIA_CHUNK);
        assert!(matches!(
            decode_msg_compact(&transcoded),
            Some(Msg::MediaChunk { req_id: 99, ref raw_data, ref data_b64, done: true, .. })
                if raw_data == &payload && data_b64.is_empty()
        ));

        // 3. MediaError (0x11, exact 42 B) & MediaCancel (0x12, exact 13 B)
        for code in [
            MediaErrorCode::Unauthorized,
            MediaErrorCode::NotFound,
            MediaErrorCode::TooLarge,
            MediaErrorCode::Busy,
            MediaErrorCode::IoError,
        ] {
            let err = Msg::MediaError {
                req_id: 42,
                sha256: sha,
                code,
            };
            assert!(err.is_within_limits());
            assert!(err.validate_guest_write(0).is_err(), "guest must never send MediaError");
            let bin = encode_msg_compact_v8(&err);
            assert_eq!(bin.len(), 42);
            assert_eq!(bin[0], COMPACT_TAG_MEDIA_ERROR);
            assert!(matches!(
                decode_msg_compact(&bin),
                Some(Msg::MediaError { req_id: 42, sha256: s, code: c }) if s == sha && c == code
            ));
            assert_eq!(code.is_retryable(), matches!(code, MediaErrorCode::Busy | MediaErrorCode::IoError));
        }

        let cancel_all = Msg::MediaCancel { site: 7, req_id: 0 };
        assert!(cancel_all.is_within_limits());
        assert!(cancel_all.validate_guest_write(0).is_ok());
        let bin_cancel = encode_msg_compact_v8(&cancel_all);
        assert_eq!(bin_cancel.len(), 13);
        assert_eq!(bin_cancel[0], COMPACT_TAG_MEDIA_CANCEL);
        assert!(matches!(
            decode_msg_compact(&bin_cancel),
            Some(Msg::MediaCancel { site: 7, req_id: 0 })
        ));

        // 4. Bounds & corruption rejection
        assert!(!Msg::MediaGet {
            site: 1,
            req_id: 0,
            sha256: sha,
            offset: 0,
            max_bytes: 0,
            priority: 0,
        }
        .is_within_limits());
        assert!(!Msg::MediaGet {
            site: 1,
            req_id: 1,
            sha256: sha,
            offset: 0,
            max_bytes: 0,
            priority: MAX_MEDIA_PRIORITY + 1,
        }
        .is_within_limits());
        assert!(!Msg::MediaGet {
            site: 1,
            req_id: 1,
            sha256: sha,
            offset: MAX_MEDIA_ASSET_BYTES,
            max_bytes: 1,
            priority: 0,
        }
        .is_within_limits());
        assert!(!Msg::MediaChunk {
            req_id: 1,
            sha256: sha,
            offset: 0,
            total: MAX_MEDIA_ASSET_BYTES + 1,
            data_b64: String::new(),
            raw_data: vec![1],
            done: false,
        }
        .is_within_limits());
        assert!(!Msg::MediaChunk {
            req_id: 1,
            sha256: sha,
            offset: 0,
            total: MAX_MEDIA_CHUNK_BYTES as u64 + 10,
            data_b64: String::new(),
            raw_data: vec![1; MAX_MEDIA_CHUNK_BYTES + 1],
            done: false,
        }
        .is_within_limits());
        assert!(!Msg::MediaChunk {
            req_id: 1,
            sha256: sha,
            offset: 4,
            total: 5,
            data_b64: String::new(),
            raw_data: vec![1, 2],
            done: true,
        }
        .is_within_limits());
        assert!(!Msg::MediaChunk {
            req_id: 1,
            sha256: sha,
            offset: 0,
            total: 5,
            data_b64: String::new(),
            raw_data: Vec::new(),
            done: false,
        }
        .is_within_limits());
        assert!(!Msg::MediaError {
            req_id: 0,
            sha256: sha,
            code: MediaErrorCode::NotFound,
        }
        .is_within_limits());

        // Corrupt compact binary frames must decode as None
        let mut bad_get_trailing = bin_get.clone();
        bad_get_trailing.push(0);
        assert!(decode_msg_compact(&bad_get_trailing).is_none());
        let mut bad_get_prio = bin_get.clone();
        bad_get_prio[57] = 9;
        assert!(decode_msg_compact(&bad_get_prio).is_none());
        let mut bad_chunk_done = bin_chunk.clone();
        bad_chunk_done[57] = 2;
        assert!(decode_msg_compact(&bad_chunk_done).is_none());
        let mut bad_chunk_overflow = encode_media_chunk_compact(1, &sha, 4, 5, &[1, 2], true);
        assert!(decode_msg_compact(&bad_chunk_overflow).is_none());
        bad_chunk_overflow.truncate(20);
        assert!(decode_msg_compact(&bad_chunk_overflow).is_none());
        let mut bad_err_code = encode_media_error_compact(1, &sha, MediaErrorCode::NotFound);
        bad_err_code[41] = 99;
        assert!(decode_msg_compact(&bad_err_code).is_none());
        assert!(serde_json::from_str::<Msg>(
            r#"{"t":"MediaError","req_id":1,"sha256":"short","code":"NotFound"}"#
        )
        .is_err());
    }

    #[test]
    fn axis_style_span_patch_compact_roundtrip_and_cell_ops_compaction() {
        let mut bold = crate::style::CellStyle::default();
        bold.bold = true;
        let patch = AxisStyleSpanPatch {
            palette: vec![bold.clone()],
            rows: vec![(0, MAX_ROWS - 1, Some(0))],
            cols: vec![(0, MAX_COLS - 1, Some(0))],
        };
        assert!(patch.is_within_limits());
        let msg = Msg::AxisStyleSpanSnapshot {
            sheet: 0,
            patch: patch.clone(),
        };
        assert!(msg.is_within_limits());
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.len() < 1024, "1M-row span JSON must stay tiny: {}B", json.len());
        let raw = encode_msg_compact(&msg);
        let decoded = decode_msg_compact(&raw).expect("decode compact AxisStyleSpanSnapshot");
        match decoded {
            Msg::AxisStyleSpanSnapshot { sheet: 0, patch: dp } => assert_eq!(dp, patch),
            other => panic!("unexpected decoded msg: {other:?}"),
        }

        // Streaming legacy chunker stops early without expanding all 1M rows.
        let mut streamed_chunks = 0usize;
        patch.for_each_legacy_chunk(2_048, |ch| {
            assert_eq!(ch.rows.len(), 2_048);
            streamed_chunks += 1;
            streamed_chunks < 2
        });
        assert_eq!(streamed_chunks, 2);

        // CellOps::compact_overlay_into_baseline rebases old entries with preserved `base_ts`,
        // keeps newer concurrent ops, and rejects delayed stale ops with `ts < cutoff`.
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(20.0), formula: None });
        let mut peer = Peer::new(1);
        peer.seed_workbook(&wb);
        peer.clock = 499;
        let _ = peer.local_set(0, 0, 0, &Cell { value: Value::Number(11.0), formula: None }); // ts=500
        let _ = peer.local_set(0, 1, 0, &Cell { value: Value::Number(21.0), formula: None }); // ts=501
        let cutoff = peer.clock;
        let _ = peer.local_set(0, 2, 0, &Cell { value: Value::Number(31.0), formula: None }); // ts=502
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(21.0), formula: None });
        let saved_base = BaselineBook::from_workbook_at(1, &wb, cutoff);
        let evicted = peer.cells.compact_overlay_into_baseline(saved_base, cutoff);
        assert_eq!(evicted, 2);
        assert_eq!(peer.cells.overlay_len(), 1);
        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(11.0));
        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().ts, cutoff);
        assert_eq!(peer.cells.get(&(0, 2, 0)).unwrap().value, ValueWire::Number(31.0));
        // Delayed op with ts=400 < cutoff must NOT overwrite compacted cell (0, 0).
        let stale = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(999.0),
            formula: None,
            ts: 400,
            site: 2,
        };
        assert!(!peer.apply(stale), "delayed op ts < cutoff must be rejected after compaction");
        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(11.0));
        // Newer op with ts > cutoff must still win.
        let newer = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(777.0),
            formula: None,
            ts: cutoff + 5,
            site: 2,
        };
        assert!(peer.apply(newer));
        assert_eq!(peer.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(777.0));
    }

    #[test]
    fn f33_bounded_json_and_compact_tag_json_enforce_per_type_caps_without_disabling_fallback() {
        // 1. Legitimate COMPACT_TAG_JSON fallback (e.g., Rename on v8 & StylePaletteDef on v7) still round-trips.
        let rename_msg = Msg::Rename {
            site: 2,
            name: "Alice".into(),
        };
        let compact_rename = encode_msg_compact_v8(&rename_msg);
        assert_eq!(compact_rename[0], COMPACT_TAG_JSON);
        assert!(matches!(
            decode_msg_compact(&compact_rename),
            Some(Msg::Rename { site: 2, ref name }) if name == "Alice"
        ));

        let mut s = crate::style::CellStyle::default();
        s.bold = true;
        let def_msg = Msg::StylePaletteDef { styles: vec![s.clone()] };
        let mut compact_json_def = vec![COMPACT_TAG_JSON];
        serde_json::to_writer(&mut compact_json_def, &def_msg).unwrap();
        match decode_msg_compact(&compact_json_def) {
            Some(Msg::StylePaletteDef { styles }) => assert_eq!(styles, vec![s]),
            other => panic!("expected StylePaletteDef, got {other:?}"),
        }

        // 2. Small control message padded past its 64 KiB cap is rejected in both JSON and COMPACT_TAG_JSON.
        let pad = " ".repeat(70 * 1024);
        let bloated_bye = format!("{{\"t\":\"Bye\",\"site\":1{pad}}}");
        assert_eq!(peek_json_msg_tag(bloated_bye.as_bytes()), Some("Bye"));
        assert!(decode_msg_json_bounded(bloated_bye.as_bytes()).is_none());
        let mut bloated_compact = Vec::with_capacity(1 + bloated_bye.len());
        bloated_compact.push(COMPACT_TAG_JSON);
        bloated_compact.extend_from_slice(bloated_bye.as_bytes());
        assert!(decode_msg_compact(&bloated_compact).is_none());

        // 3. Reordered keys (non-leading `"t"`) still work for tiny JSON, but reject oversized control JSON.
        let reordered_ok = b"{\"site\":7,\"t\":\"Bye\"}";
        assert!(matches!(
            decode_msg_json_bounded(reordered_ok),
            Some(Msg::Bye { site: 7 })
        ));
        let reordered_bloated = format!("{{\"site\":7{pad},\"t\":\"Bye\"}}");
        assert!(decode_msg_json_bounded(reordered_bloated.as_bytes()).is_none());

        // 4. Unknown future tags are capped at 256 KiB (never allowed up to 48 MiB).
        assert_eq!(max_json_frame_bytes_for_tag("FutureNotify"), 256 * 1024);
        assert_eq!(max_json_frame_bytes_for_tag("RoomTxCommitted"), 48 * 1024 * 1024);
        assert_eq!(max_json_frame_bytes_for_tag("PivotSyncCommitted"), 32 * 1024 * 1024);
        assert_eq!(max_json_frame_bytes_for_tag("CursorMsg"), 64 * 1024);
    }

    #[test]
    fn h6_compact_codec_respects_palette_def_and_op_payload_caps() {
        // 1. StylePaletteOp & StylePaletteSnapshot with pal_json > MAX_COMPACT_PALETTE_JSON_BYTES
        //    must fall back to COMPACT_TAG_JSON and round-trip via decode_msg_compact.
        let mut big_palette = Vec::with_capacity(2_200);
        let pad_fmt = "0".repeat(4_000);
        for i in 0..2_200u32 {
            let mut st = crate::style::CellStyle::default();
            st.format = format!("{pad_fmt}_{i}");
            big_palette.push(st);
        }
        let pal_json_len = serde_json::to_vec(&big_palette).unwrap().len();
        assert!(
            pal_json_len > MAX_COMPACT_PALETTE_JSON_BYTES,
            "test palette json ({pal_json_len}) must exceed 8 MiB"
        );
        let op_msg = Msg::StylePaletteOp {
            site: 2,
            sheet: 0,
            ts: 99,
            palette: big_palette.clone(),
            items: vec![(0, 0, 0), (1, 1, 2_199)],
        };
        let encoded_op = encode_msg_compact_v8(&op_msg);
        assert_eq!(encoded_op[0], COMPACT_TAG_JSON, "oversize StylePaletteOp must fall back to JSON");
        match decode_msg_compact(&encoded_op) {
            Some(Msg::StylePaletteOp { site: 2, sheet: 0, ts: 99, palette, items }) => {
                assert_eq!(palette.len(), 2_200);
                assert_eq!(items, vec![(0, 0, 0), (1, 1, 2_199)]);
            }
            other => panic!("expected decoded StylePaletteOp, got {other:?}"),
        }

        let snap_msg = Msg::StylePaletteSnapshot {
            palette: big_palette,
            items: vec![(0, 2, 3, 1)],
        };
        let encoded_snap = encode_msg_compact_v8(&snap_msg);
        assert_eq!(
            encoded_snap[0], COMPACT_TAG_JSON,
            "oversize StylePaletteSnapshot must fall back to JSON"
        );
        match decode_msg_compact(&encoded_snap) {
            Some(Msg::StylePaletteSnapshot { palette, items }) => {
                assert_eq!(palette.len(), 2_200);
                assert_eq!(items, vec![(0, 2, 3, 1)]);
            }
            other => panic!("expected decoded StylePaletteSnapshot, got {other:?}"),
        }

        // 2. encode_style_palette_def_compact_frames isolates >4096B styles into <=16 MiB JSON
        //    frames while keeping normal styles binary and preserving exact append index order.
        let mut mixed_styles: Vec<crate::style::CellStyle> = Vec::new();
        for i in 0..5u8 {
            let mut st = crate::style::CellStyle::default();
            st.color = [i, 0, 0];
            mixed_styles.push(st);
        }
        // Push 10 oversize styles (~2 MiB each -> ~20 MiB total JSON > 16 MiB cap).
        let huge_fmt = "A".repeat(2 * 1024 * 1024);
        for i in 0..10u8 {
            let mut st = crate::style::CellStyle::default();
            st.color = [0, i, 0];
            st.format = format!("{huge_fmt}_{i}");
            mixed_styles.push(st);
        }
        for i in 0..3u8 {
            let mut st = crate::style::CellStyle::default();
            st.color = [0, 0, i];
            mixed_styles.push(st);
        }
        let def_frames = encode_style_palette_def_compact_frames(&mixed_styles);
        assert!(def_frames.len() >= 4, "must split binary & bounded <=16 MiB JSON frames");
        assert_eq!(def_frames[0][0], COMPACT_TAG_STYLE_PALETTE_DEF);
        assert_eq!(def_frames.last().unwrap()[0], COMPACT_TAG_STYLE_PALETTE_DEF);
        let mut decoded_all = Vec::new();
        let def_cap = max_json_frame_bytes_for_tag("StylePaletteDef");
        for frame in &def_frames {
            if frame[0] == COMPACT_TAG_JSON {
                assert!(
                    frame.len() - 1 <= def_cap,
                    "JSON fallback StylePaletteDef frame must stay <= 16 MiB"
                );
            }
            match decode_msg_compact(frame) {
                Some(Msg::StylePaletteDef { styles }) => decoded_all.extend(styles),
                other => panic!("expected StylePaletteDef, got {other:?}"),
            }
        }
        assert_eq!(decoded_all, mixed_styles, "style index order must match 1:1");

        // 3. write_compact_op_ext vs read_compact_op symmetry: >2 MiB text/formula and >256B error
        //    must fall back to COMPACT_TAG_JSON and decode losslessly.
        let big_text_op = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Text("T".repeat(MAX_COMPACT_TEXT_BYTES + 16).into()),
            formula: None,
            ts: 10,
            site: 1,
        };
        assert!(!big_text_op.fits_compact_encoding());
        let big_err_op = Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Error(Arc::from("E".repeat(MAX_SHORT_TEXT + 8))),
            formula: None,
            ts: 11,
            site: 1,
        };
        assert!(!big_err_op.fits_compact_encoding());
        let big_formula_op = Op {
            sheet: 0,
            row: 0,
            col: 2,
            value: ValueWire::Empty,
            formula: Some(Arc::from(format!("=\"{}\"", "F".repeat(MAX_COMPACT_TEXT_BYTES + 8)))),
            ts: 12,
            site: 1,
        };
        assert!(!big_formula_op.fits_compact_encoding());
        let normal_op = Op {
            sheet: 0,
            row: 0,
            col: 3,
            value: ValueWire::Number(42.0),
            formula: None,
            ts: 13,
            site: 1,
        };
        assert!(normal_op.fits_compact_encoding());

        for op in [&big_text_op, &big_err_op, &big_formula_op] {
            let enc = encode_msg_compact_v8(&Msg::Op(op.clone()));
            assert_eq!(enc[0], COMPACT_TAG_JSON);
            assert!(matches!(decode_msg_compact(&enc), Some(Msg::Op(back)) if &back == op));
        }
        let arc_batch = vec![
            Arc::new(normal_op.clone()),
            Arc::new(big_err_op.clone()),
            Arc::new(normal_op.clone()),
        ];
        let arc_frames = encode_arc_ops_compact_frames(&arc_batch, true);
        assert_eq!(arc_frames.len(), 3);
        assert_eq!(arc_frames[0][0], COMPACT_TAG_OP);
        assert_eq!(arc_frames[1][0], COMPACT_TAG_JSON);
        assert_eq!(arc_frames[2][0], COMPACT_TAG_OP);
        for f in &arc_frames {
            assert!(decode_msg_compact(f).is_some());
        }
        let ref_slice = [&normal_op, &big_err_op];
        let snap_frames = encode_snapshot_chunk_ref_compact_frames(&ref_slice, true, true);
        assert_eq!(snap_frames.len(), 2);
        assert!(matches!(
            decode_msg_compact(&snap_frames[0]),
            Some(Msg::SnapshotChunk { last: false, .. })
        ));
        assert!(matches!(
            decode_msg_compact(&snap_frames[1]),
            Some(Msg::SnapshotChunk { last: true, .. })
        ));
        assert_eq!(
            max_json_frame_bytes_for_msg(&Msg::PivotSyncAck { site: 1, seq: 1 }),
            max_json_frame_bytes_for_tag("PivotSyncAck")
        );
    }

    #[test]
    fn h12_compacted_baseline_blocks_resurrection_tiebreak_inversion_and_preserves_zero_overlay() {
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None }); // A1
        wb.sheets[0].set(0, 1, Cell { value: Value::text("Init"), formula: None }); // B1

        let mut host = Peer::new(1);
        host.seed_workbook(&wb);
        let mut guest2 = Peer::new(2);
        guest2.seed_workbook(&wb);

        // A1 written at ts=100, then deleted at ts=500.
        let write_a1 = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(100.0),
            formula: None,
            ts: 100,
            site: 2,
        };
        let delete_a1 = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Empty,
            formula: None,
            ts: 500,
            site: 2,
        };
        // B1 won by site 5 at (505, 5) -> "Winner".
        let win_b1 = Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Text("Winner".into()),
            formula: None,
            ts: 505,
            site: 5,
        };
        for op in [&write_a1, &delete_a1, &win_b1] {
            assert!(host.apply(op.clone()));
            assert!(guest2.apply(op.clone()));
        }

        // Reflect saved workbook state (A1 blank, B1="Winner") and compact both host & guest2 at cutoff=505.
        wb.sheets[0].remove(0, 0);
        wb.sheets[0].set(0, 1, Cell { value: Value::text("Winner"), formula: None });
        let host_base = BaselineBook::compacted_from_workbook(&wb, 505);
        assert_eq!(host_base.site, COMPACTED_BASELINE_SITE);
        assert_eq!(host_base.compacted_floor_ts, 505);
        host.cells.compact_overlay_into_baseline(host_base, 505);

        // Passing local site=2 to from_workbook_at(2, &wb, 505) must ALSO normalize to COMPACTED_BASELINE_SITE.
        let guest2_base = BaselineBook::from_workbook_at(2, &wb, 505);
        assert_eq!(guest2_base.site, COMPACTED_BASELINE_SITE);
        assert_eq!(guest2_base.compacted_floor_ts, 505);
        guest2.cells.compact_overlay_into_baseline(guest2_base, 505);
        assert_eq!(host.cells.overlay_len(), 1, "only the mark of the cleared A1 stays");
        assert_eq!(guest2.cells.overlay_len(), 1);

        // 1) Delayed op on DELETED cell A1 (ts=400 <= 505) must NOT resurrect A1!
        let stale_a1 = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(999.0),
            formula: None,
            ts: 400,
            site: 9,
        };
        assert!(!host.cells.baseline().unwrap().op_beats_baseline(&stale_a1));
        assert!(!host.apply(stale_a1.clone()), "host must not resurrect deleted cell A1");
        assert!(!guest2.apply(stale_a1.clone()), "guest2 must not resurrect deleted cell A1");
        assert_eq!(host.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Empty);
        assert_eq!(guest2.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Empty);

        // What the host passes on for cells nobody touched is applied, however old it is. The
        // host's own check on what members send stays strict.
        let stale_batch: Vec<Op> = (0..40u32)
            .map(|r| Op {
                sheet: 0,
                row: r,
                col: 5,
                value: ValueWire::Number(1.0),
                formula: None,
                ts: 400,
                site: 9,
            })
            .collect();
        assert!(stale_batch.iter().all(|op| !host.cells.baseline().unwrap().op_beats_baseline(op)));
        assert_eq!(guest2.apply_batch(stale_batch), 40);

        // 2) Concurrent equal-timestamp (505, site=3, "Loser") must NOT invert (505, site=5, "Winner")!
        let tie_loser = Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Text("Loser".into()),
            formula: None,
            ts: 505,
            site: 3,
        };
        assert!(!host.cells.baseline().unwrap().op_beats_baseline(&tie_loser));
        assert!(!host.apply(tie_loser.clone()), "host must not let (505,3) beat compacted (505,5)");
        assert!(!guest2.apply(tie_loser), "guest2 must not let (505,3) beat compacted (505,5)");
        assert_eq!(host.cells.get(&(0, 0, 1)).unwrap().value, ValueWire::Text("Winner".into()));
        assert_eq!(guest2.cells.get(&(0, 0, 1)).unwrap().value, ValueWire::Text("Winner".into()));

        // 3) Zero-overlay join snapshot check: compacted baseline ops are recognized as baseline ops.
        let snap = host.snapshot();
        assert_eq!(snap.len(), 2);
        let kept = snap.iter().find(|op| op.col == 1).unwrap();
        assert_eq!(kept.ts, 505);
        assert_eq!(kept.site, COMPACTED_BASELINE_SITE);
        assert!(BaselineBook::is_baseline_snapshot_op(kept));

        // 4) Post-compaction edits with ts=506 > 505 win cleanly on both deleted and kept cells.
        let fresh_a1 = Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: ValueWire::Number(777.0),
            formula: None,
            ts: 506,
            site: 3,
        };
        assert!(!BaselineBook::is_baseline_snapshot_op(&fresh_a1));
        assert!(host.apply(fresh_a1.clone()));
        assert!(guest2.apply(fresh_a1));
        assert_eq!(host.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(777.0));
        assert_eq!(guest2.cells.get(&(0, 0, 0)).unwrap().value, ValueWire::Number(777.0));
    }

    #[test]
    fn h13_non_finite_numbers_rejected_in_op_validation_and_compact_decode() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let op = Op {
                sheet: 0,
                row: 0,
                col: 0,
                value: ValueWire::Number(bad),
                formula: None,
                ts: 5,
                site: 1,
            };
            assert!(!op.is_valid(), "non-finite {bad} must fail Op::is_valid()");
            assert!(!Msg::Op(op.clone()).is_within_limits());
            let mut peer = Peer::new(1);
            assert!(!peer.apply(op.clone()), "Peer::apply must reject non-finite {bad}");
            assert!(peer.cells.is_empty());

            // Crafted raw compact binary frame encoding tag 1 + non-finite f64 bits.
            let mut raw = Vec::new();
            raw.push(COMPACT_TAG_OP);
            raw.extend_from_slice(&0u32.to_le_bytes()); // sheet
            raw.extend_from_slice(&0u32.to_le_bytes()); // row
            raw.extend_from_slice(&0u32.to_le_bytes()); // col
            raw.extend_from_slice(&5u64.to_le_bytes()); // ts
            raw.extend_from_slice(&1u32.to_le_bytes()); // site
            raw.push(1u8); // ValueWire::Number
            raw.extend_from_slice(&bad.to_le_bytes());
            assert!(
                decode_msg_compact(&raw).is_none(),
                "decode_msg_compact must reject non-finite {bad}"
            );
        }
    }

    #[test]
    fn m12_style_palette_and_axis_span_overflow_never_alias_or_clear() {
        let distinct_count = u16::MAX as usize + 2; // 65,537 distinct styles (> u16::MAX + 1)
        let make_style = |i: usize| -> crate::style::CellStyle {
            crate::style::CellStyle {
                color: [(i & 0xff) as u8, ((i >> 8) & 0xff) as u8, ((i >> 16) & 0xff) as u8],
                ..Default::default()
            }
        };

        // 1) Cell style palette overflow: try_encode returns None; chunked encoder preserves all 65,537.
        let cell_items: Vec<(u32, u32, crate::style::CellStyle)> = (0..distinct_count)
            .map(|i| (i as u32, 0, make_style(i)))
            .collect();
        assert!(
            try_encode_style_palette(&cell_items).is_none(),
            "try_encode_style_palette must return None above 65,536 distinct styles"
        );
        let chunks = encode_style_palette_chunks(&cell_items);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0.len(), 65_536);
        assert_eq!(chunks[1].0.len(), 1);
        let mut decoded_cells = Vec::with_capacity(distinct_count);
        for (pal, enc) in &chunks {
            decoded_cells.extend(decode_style_palette(pal, enc).expect("valid palette chunk"));
        }
        assert_eq!(decoded_cells.len(), distinct_count);
        assert_eq!(decoded_cells[65_535].2.color, make_style(65_535).color);
        assert_eq!(
            decoded_cells[65_536].2.color,
            make_style(65_536).color,
            "style #65,536 must NOT be aliased to style #65,535"
        );

        // 2) Snapshot style palette overflow.
        let snap_items: Vec<(usize, u32, u32, crate::style::CellStyle)> = (0..distinct_count)
            .map(|i| (0, i as u32, 1, make_style(i)))
            .collect();
        assert!(try_encode_style_snapshot_palette(&snap_items).is_none());
        let snap_chunks = encode_style_snapshot_palette_chunks(&snap_items);
        assert_eq!(snap_chunks.len(), 2);
        let mut decoded_snap = Vec::with_capacity(distinct_count);
        for (pal, enc) in &snap_chunks {
            decoded_snap.extend(decode_style_snapshot_palette(pal, enc).expect("valid snap chunk"));
        }
        assert_eq!(decoded_snap.len(), distinct_count);
        assert_eq!(decoded_snap[65_536].3.color, make_style(65_536).color);

        // 3) AxisStyleSpanPatch overflow: try_from_legacy returns None (never maps style to None clear);
        //    from_legacy_chunks preserves every distinct style AND explicit None clear entries.
        let mut rows: Vec<(u32, Option<crate::style::CellStyle>)> = (0..distinct_count)
            .map(|i| (i as u32, Some(make_style(i))))
            .collect();
        rows.push((distinct_count as u32, None));
        let axis_patch = AxisStylePatch { rows, cols: Vec::new() };
        assert!(
            AxisStyleSpanPatch::try_from_legacy(&axis_patch).is_none(),
            "try_from_legacy must return None instead of turning overflow styles into clear sentinel"
        );
        let span_chunks = AxisStyleSpanPatch::from_legacy_chunks(&axis_patch);
        assert_eq!(span_chunks.len(), 2);
        assert!(span_chunks.iter().all(AxisStyleSpanPatch::is_within_limits));
        // Row 65,536 must have Some(style 65,536), NOT None!
        let second = &span_chunks[1];
        assert_eq!(second.rows[0], (65_536, 65_536, Some(0)));
        assert_eq!(second.palette[0].color, make_style(65_536).color);
        // Row 65,537 must retain its explicit None clear sentinel.
        assert_eq!(second.rows[1], (65_537, 65_537, None));
    }

    #[test]
    fn l5_welcome_gen12_preserves_overlay_unicode_labels_and_current_overlay() {
        let gen12_welcome: Msg = serde_json::from_str(
            r#"{"t":"Welcome","site":2,"doc":"d","peers":[],"protocol_gen":12,"min_protocol_gen":11,"cell_shifts_v2":true,"reorder_tx":true}"#,
        )
        .unwrap();
        let caps12 = gen12_welcome.effective_capabilities().unwrap();
        assert!(
            caps12.overlay_unicode_labels,
            "Gen 12 Welcome must infer overlay_unicode_labels=true (guaranteed since Gen 3)"
        );
        assert!(
            caps12.supports_current_overlay(),
            "Gen 12 Welcome with cell_shifts must report supports_current_overlay() == true"
        );

        let gen2_welcome: Msg = serde_json::from_str(
            r#"{"t":"Welcome","site":2,"doc":"d","peers":[],"protocol_gen":2,"min_protocol_gen":2,"cell_shifts_v2":true,"reorder_tx":true}"#,
        )
        .unwrap();
        let caps2 = gen2_welcome.effective_capabilities().unwrap();
        assert!(!caps2.overlay_unicode_labels);
        assert!(!caps2.supports_current_overlay());
    }

    #[test]
    fn update_attempt_roundtrips_only_when_the_pull_opts_in() {
        let old = Msg::UpdatePull {
            from_site: 2, to_site: 3, version: "2.1".into(), req_id: 41,
            window_bytes: 64_000, slice_mode: UpdateSliceMode::Legacy,
        };
        assert!(!serde_json::to_string(&old).unwrap().contains("slice_mode"));
        for mode in [UpdateSliceMode::PreferId, UpdateSliceMode::RequireId] {
            let mut pull = old.clone();
            if let Msg::UpdatePull { slice_mode, .. } = &mut pull { *slice_mode = mode; }
            let mut fields = serde_json::to_value(&pull).unwrap();
            assert!(matches!(serde_json::from_value::<Msg>(fields.clone()).unwrap(),
                Msg::UpdatePull { slice_mode, req_id: 41, .. } if slice_mode == mode));
            // A relay reconstructing just the old fields keeps the old reply format.
            fields.as_object_mut().unwrap().remove("slice_mode");
            let Msg::UpdatePull { req_id, slice_mode, .. } = serde_json::from_value(fields).unwrap()
                else { panic!("missing pull") };
            assert_eq!(slice_mode.reply_id(req_id), 0);
            assert_eq!(mode.accepts(req_id, 0), mode == UpdateSliceMode::PreferId);
            assert!(!mode.accepts(req_id, req_id + 1));
        }
        for id in [0, 41] {
            for (total, raw, done) in [(0, &[][..], true), (8, &[1, 2][..], false), (2, &[1, 2][..], true)] {
                let bytes = encode_update_slice_for_request(3, 2, "2.1", 0, total, raw, done, id);
                assert_eq!(peek_compact_update_slice_target(&bytes), Some((3, 2)));
                let slice = compact_update_slice(&bytes).unwrap();
                assert_eq!((slice.version, slice.req_id, slice.done), ("2.1", id, done));
                assert_eq!(slice.raw, raw);
                let msg = decode_msg_compact(&bytes).unwrap();
                assert!(msg.is_within_limits());
                assert_eq!(encode_msg_compact(&msg), bytes);
                let json = serde_json::to_string(&msg).unwrap();
                assert_eq!(json.contains("req_id"), id != 0);
                assert!(matches!(serde_json::from_str::<Msg>(&json).unwrap(),
                    Msg::UpdateSlice { req_id, raw_data, .. } if req_id == id && raw_data == raw));
                if id == 0 {
                    assert_eq!(bytes[26], 3);
                    assert_eq!(&bytes[27..30], b"2.1");
                    assert_eq!(&bytes[34..], raw);
                }
            }
        }
    }

    #[test]
    fn wire_compat_write_deny_style_denied_and_update_pull_cancel_credit() {
        // 1) WriteDeny style_denied defaults false on legacy JSON, omitted when false, preserved when true.
        let legacy_deny: Msg = serde_json::from_str(
            r#"{"t":"WriteDeny","holder":1,"holder_name":"H","sheet":0,"row":0,"col":0}"#,
        )
        .unwrap();
        assert!(matches!(legacy_deny, Msg::WriteDeny { style_denied: false, .. }));
        let legacy_rt = serde_json::to_string(&legacy_deny).unwrap();
        assert!(!legacy_rt.contains("style_denied"));

        let style_deny = Msg::WriteDeny {
            holder: 0,
            holder_name: "protected".into(),
            sheet: 0,
            row: 0,
            col: 0,
            revert_ops: Vec::new(),
            revert_styles: Vec::new(),
            revert_axis_styles: None,
            revert_merge: None,
            style_denied: true,
            denied_ts: 0,
        };
        assert!(style_deny.is_within_limits());
        let rt = decode_msg_compact(&encode_msg_compact_v8(&style_deny)).unwrap();
        assert!(matches!(rt, Msg::WriteDeny { style_denied: true, .. }));

        // 2) UpdatePull backward compatibility + req_id/window_bytes validation.
        let legacy_pull: Msg = serde_json::from_str(
            r#"{"t":"UpdatePull","from_site":2,"to_site":1,"version":"2.18"}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_pull,
            Msg::UpdatePull { req_id: 0, window_bytes: 0, .. }
        ));
        assert!(!serde_json::to_string(&legacy_pull).unwrap().contains("req_id"));

        let new_pull = Msg::UpdatePull {
            from_site: 2,
            to_site: 1,
            version: "2.18".into(),
            slice_mode: UpdateSliceMode::Legacy,
            req_id: 7,
            window_bytes: 2 * 1024 * 1024,
        };
        assert!(new_pull.is_within_limits());
        let bad_pull = Msg::UpdatePull {
            from_site: 2,
            to_site: 1,
            version: "2.18".into(),
            slice_mode: UpdateSliceMode::Legacy,
            req_id: 7,
            window_bytes: 64 * 1024 * 1024,
        };
        assert!(!bad_pull.is_within_limits());

        // 3) UpdateCancel & UpdateCredit round-trip, 64 KiB cap, and validation.
        let cancel = Msg::UpdateCancel {
            from_site: 2,
            to_site: 1,
            version: "2.18".into(),
            req_id: 7,
        };
        assert!(cancel.is_within_limits());
        assert_eq!(max_json_frame_bytes_for_msg(&cancel), 64 * 1024);
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact_v8(&cancel)),
            Some(Msg::UpdateCancel { from_site: 2, to_site: 1, req_id: 7, .. })
        ));

        let credit = Msg::UpdateCredit {
            from_site: 2,
            to_site: 1,
            version: "2.18".into(),
            req_id: 7,
            acked_offset: 1_048_576,
            window_bytes: 1_966_080,
        };
        assert!(credit.is_within_limits());
        assert_eq!(max_json_frame_bytes_for_msg(&credit), 64 * 1024);
        assert!(matches!(
            decode_msg_compact(&encode_msg_compact_v8(&credit)),
            Some(Msg::UpdateCredit {
                from_site: 2,
                to_site: 1,
                req_id: 7,
                acked_offset: 1_048_576,
                window_bytes: 1_966_080,
                ..
            })
        ));
        let bad_credit = Msg::UpdateCredit {
            from_site: 2,
            to_site: 1,
            version: "2.18".into(),
            req_id: 7,
            acked_offset: 1_048_576,
            window_bytes: 64 * 1024 * 1024,
        };
        assert!(!bad_credit.is_within_limits());
    }

    #[test]
    fn filter_time_roundtrip_and_generation_preserve_day_contract() {
        use crate::sort_filter::{DateClock, DateGroupItem, Filter};

        // This mirrors the old data model. Unknown fields are ignored by serde,
        // so a successful decode by a previous client does not imply equivalence.
        #[derive(serde::Deserialize)]
        struct DayOnly {
            year: i32,
            month: Option<u32>,
            day: Option<u32>,
        }
        let day = DateGroupItem {
            year: 2024,
            month: Some(1),
            day: Some(1),
            clock: DateClock::Unspecified,
        };
        assert_eq!(
            serde_json::to_value(day).unwrap(),
            serde_json::json!({
                "year": 2024, "month": 1, "day": 1
            })
        );
        let mut previous = ProtocolCapabilities::current_with_transport(true, true);
        previous.protocol_gen = PROTOCOL_GEN_FILTER_TIME - 1;
        assert!(previous.supports_sheet_filter_sync());
        assert!(!previous.supports_filter_time());
        let mut matching = ProtocolCapabilities::current_with_transport(true, true);
        assert_eq!(
            matching.supports_filter_time(),
            PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_FILTER_TIME
        );
        matching.table_filter_sync = false;
        assert!(!matching.supports_filter_time());
        assert!(matching.supports_native_shift(), "table filters cannot disable native overlays");
        let time_only = ProtocolCapabilities {
            room_tx: false,
            ..ProtocolCapabilities::current_with_transport(true, true)
        };
        assert!(time_only.supports_filter_time());
        assert!(!time_only.supports_native_shift());
        assert!(!previous.supports_native_shift());
        for clock in [
            DateClock::Unspecified,
            DateClock::Hour(9),
            DateClock::Minute(9, 0),
            DateClock::Second(9, 0, 30),
        ] {
            let entry = DateGroupItem { clock, ..day };
            let decoded: DayOnly =
                serde_json::from_value(serde_json::to_value(entry).unwrap()).unwrap();
            assert_eq!(
                (decoded.year, decoded.month, decoded.day),
                (2024, Some(1), Some(1))
            );
            let mut f = Filter::new(0, 0, 5, 1);
            f.date_groups.insert(0, vec![entry]);
            for kind in [
                SheetMetaKind::sheet_filter(None, Some(&f)),
                SheetMetaKind::sheet_filter(Some(&f), None),
                SheetMetaKind::table_filter("Records", f.range, None, Some(&f)),
                SheetMetaKind::table_filter("Records", f.range, Some(&f), None),
            ] {
                assert!(kind.valid(0));
                assert_eq!(kind.needs_filter_time(), clock != DateClock::Unspecified);
                let msg = Msg::SheetMetaOp {
                    site: 2,
                    sheet: 0,
                    ts: 0,
                    kind: kind.clone(),
                };
                let raw = serde_json::to_string(&msg).unwrap();
                assert_eq!(raw.contains("\"clock\""), !clock.is_unspecified());
                match decode_msg_compact(&encode_msg_compact(&msg)) {
                    Some(Msg::SheetMetaOp { kind: got, .. }) => assert_eq!(got, kind),
                    other => panic!("unexpected round trip {other:?}"),
                }
            }
        }
        for clock in [
            DateClock::Hour(24),
            DateClock::Minute(9, 60),
            DateClock::Second(9, 0, 60),
        ] {
            let mut f = Filter::new(0, 0, 5, 1);
            f.date_groups
                .insert(0, vec![DateGroupItem { clock, ..day }]);
            assert!(!SheetMetaKind::sheet_filter(None, Some(&f)).valid(0));
        }
    }

    #[test]
    fn extended_layout_detects_both_sides_and_roundtrips_only_nondefaults() {
        use crate::cell_shift_patch::{CellShiftOverlay, ConditionalPastePatch};
        use crate::cf::{CfBlock, CfKind, CfRule, Cfvo};
        use crate::room_tx::{RoomTxPatch, SheetTabPatch};
        let mut baseline = crate::Workbook::new_blank();
        let sh = baseline.sheet_mut(0);
        sh.name = "PageSource".into();
        sh.page.print_area = Some((0, 0, 1, 1));
        let plain = sh.page.clone();
        let mut union = plain.clone();
        union.print_area_union = vec![(0, 0, 1, 1), (7, 4, 8, 5)];
        for (before, after, needed) in [(&plain, &plain, false), (&plain, &union, true), (&union, &plain, true)] {
            let meta = SheetMetaKind::PageSetup {
                before: Box::new(before.clone()), after: Box::new(after.clone()),
            };
            assert!(meta.valid(0));
            assert_eq!(meta.needs_extended_layout(), needed);
        }
        for page in [&plain, &union] {
            let mut wb = baseline.clone();
            wb.sheet_mut(0).page = page.clone();
            let dst = crate::Workbook::new_blank();
            let patch = RoomTxPatch::SheetTab(SheetTabPatch::prepare_insert_sheet(
                &dst, &wb, wb.sheet(0), dst.sheets.len(),
            ).unwrap());
            assert!(patch.wire_valid() && patch.needs_arrays_links_gen13());
            assert_eq!(patch.needs_extended_layout(), page == &union);
            assert_eq!(CellShiftOverlay::capture(&wb).has_extended_layout(), page == &union);
        }
        for (mode, needed) in [("average", false), ("equal", true), ("std", true), ("icons", false), ("exclusive", true)] {
            let mut wb = baseline.clone();
            let sh = wb.sheet_mut(0);
            sh.cf.dxfs.push(Default::default());
            let kind = if matches!(mode, "icons" | "exclusive") {
                let mut threshold = Cfvo::from_type("num", Some(30.));
                threshold.exclusive = needed;
                CfKind::IconSet {
                    set: "3Arrows".into(), reverse: false, show_value: true,
                    thresholds: vec![Cfvo::from_type("num", Some(0.)), threshold, Cfvo::from_type("num", Some(60.))],
                }
            } else {
                CfKind::Avg { above: true, equal: mode == "equal", std_dev: i32::from(mode == "std"), dxf: 0 }
            };
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 3, 0)],
                rules: vec![CfRule { kind, stop: false, priority: 1 }],
                ..Default::default()
            });
            assert_eq!(CellShiftOverlay::needs_extended_layout(&wb), needed, "{mode}");
            for (a, b) in [(&baseline, &wb), (&wb, &baseline)] {
                let patch = RoomTxPatch::ConditionalPaste(
                    ConditionalPastePatch::between(a, b, 0, false, false).unwrap(),
                );
                assert_eq!(patch.needs_extended_layout(), needed, "{mode}");
                let pivot = crate::pivot_sync::PivotSyncPatch {
                    relocation: Some(crate::pivot_sync::PortablePivotRelocation {
                        rules: vec![crate::pivot_sync::MovedSheetRules {
                            formats: Some(Box::new((a.sheet(0).cf.clone(), b.sheet(0).cf.clone()))),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                assert!(pivot.needs_moved_rules_gen13());
                assert_eq!(pivot.needs_extended_layout(), needed, "{mode}");
            }
            for overlay in [CellShiftOverlay::capture(&wb), CellShiftOverlay::capture_for_media_channel(&wb)] {
                assert!(overlay.wire_valid());
                let json = serde_json::to_vec(&overlay).unwrap();
                let wire = serde_json::from_slice::<CellShiftOverlay>(&json).unwrap();
                assert_eq!(wire.has_extended_layout(), needed, "{mode}");
                let mut dst = crate::Workbook::new_blank();
                assert!(wire.apply_to_adopting_sheets(&mut dst));
                assert_eq!(dst.sheet(0).cf, wb.sheet(0).cf, "{mode}");
            }
        }
    }

    #[test]
    fn timed_sheet_and_table_overlays_remain_present_for_join_and_insert() {
        use crate::cell_shift_patch::CellShiftOverlay;
        use crate::room_tx::{RoomTxPatch, SheetTabPatch};
        use crate::sort_filter::{DateClock, DateGroupItem, Filter};
        use crate::table::Table;

        for clock in [DateClock::Unspecified, DateClock::Second(9, 0, 30)] {
            for table in [false, true] {
                let mut wb = crate::Workbook::new_blank();
                let mut f = Filter::new(0, 0, 3, 0);
                f.date_groups.insert(
                    0,
                    vec![DateGroupItem {
                        year: 2024,
                        month: Some(1),
                        day: Some(1),
                        clock,
                    }],
                );
                let sh = wb.sheet_mut(0);
                sh.name = "TimeSource".into();
                if table {
                    sh.tables.push(Table {
                        name: "Records".into(),
                        display: "Records".into(),
                        range: f.range,
                        header_row: true,
                        totals_row: false,
                        columns: vec!["Stamp".into()],
                        column_ids: vec![1],
                        style_name: "TableStyleMedium2".into(),
                        totals_fns: vec!["none".into()],
                        calculated_columns: Default::default(),
                        filter: Some(Box::new(f.clone())),
                    });
                } else {
                    sh.filter = Some(f.clone());
                    let target = crate::Workbook::new_blank();
                    let patch = SheetTabPatch::prepare_insert_sheet(
                        &target,
                        &wb,
                        wb.sheet(0),
                        target.sheets.len(),
                    )
                    .expect("the sheet and its filter can be transferred");
                    assert_eq!(
                        RoomTxPatch::SheetTab(patch).needs_filter_time(),
                        !clock.is_unspecified()
                    );
                }
                for overlay in [
                    CellShiftOverlay::capture(&wb),
                    CellShiftOverlay::capture_for_media_channel(&wb),
                ] {
                    assert!(overlay.wire_valid());
                    assert_eq!(overlay.has_filter_time(), !clock.is_unspecified());
                    let mut dst = crate::Workbook::new_blank();
                    assert!(overlay.apply_to_adopting_sheets(&mut dst));
                    let got = if table {
                        dst.sheet(0)
                            .tables
                            .first()
                            .unwrap()
                            .filter
                            .as_deref()
                            .unwrap()
                    } else {
                        dst.sheet(0).ordinary_filter().unwrap()
                    };
                    assert_eq!(got.date_groups, f.date_groups);
                }
            }
        }
    }
}

#[cfg(test)]
mod m5p2d_sync;

#[cfg(test)]
mod m5p2d_pivot_wire;
