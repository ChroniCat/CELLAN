//! Portable compare-and-swap history for a partial row or column shift in a room.
mod conditional_paste;
pub use conditional_paste::{ConditionalPastePatch, PortableMoveRange};
mod merge_history;
mod overlay;
mod native;
use merge_history::MergeHistory;
pub use overlay::{
    CURRENT_OVERLAY_FORMAT_VERSION, CellShiftOverlay, TakeoverSettings, MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES,
    MAX_OVERLAY_PICTURES_PER_SHEET, OverlayCellImageMeta, OverlayFilter, OverlayMediaEntry,
    OverlayScenario as PortableScenario,
};
pub(crate) use conditional_paste::{
    runs_match_value, valid_cell_with_palette, valid_rules, valid_style, valid_validations,
};
pub(crate) use overlay::{
    valid_excel_label, valid_page_setup, valid_protected_range, valid_row_intervals, merge_overlay_full_sources,
    valid_sheet_protection, valid_table, valid_workbook_protection,
};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{
    dv::DataValidation,
    external::{Kind, Source},
    hyperlinks::Hyperlink,
    model::{Cell, CellJournal, CellRef, Sheet, Workbook},
    notes::{Note, ThreadedComment},
    richtext::RichRun,
    structural::CellShift,
    style::CellStyle,
    sync::ValueWire,
};

type Rect = (u32, u32, u32, u32);
const MAX_ENTRIES: usize = 200_000;
/// Maximum number of cell entries permitted in a single `ConditionalPastePatch` room transaction.
pub const MAX_CONDITIONAL_PASTE_ENTRIES: usize = MAX_ENTRIES;

/// VM positions on the wire must refer to the shared OOXML catalogue.
/// Local handles remain valid for offline editing, undo and saving only.
pub(crate) fn portable_native_slot(id: u32) -> bool {
    id != 0 && !crate::xlsx::transient_native_handle(id)
}

pub(crate) fn valid_point(r: u32, c: u32) -> bool {
    r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS
}
pub(crate) fn valid_rect(r: &Rect) -> bool {
    r.0 <= r.2 && r.1 <= r.3 && valid_point(r.2, r.3)
}
pub(crate) fn valid_note(r: u32, c: u32, n: &Note) -> bool {
    (n.r, n.c) == (r, c)
        && n.text.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
        && n.author.len() <= crate::sync::MAX_SHORT_TEXT
}
pub(crate) fn valid_thread(r: u32, c: u32, t: &ThreadedComment) -> bool {
    (t.r, t.c) == (r, c)
        && t.entries.len() <= crate::sync::MAX_THREAD_ENTRIES
        && t.entries.iter().all(crate::sync::thread_entry_valid)
}
pub(crate) fn valid_link(r: u32, c: u32, l: &Hyperlink) -> bool {
    l.span.0 < crate::sync::MAX_ROWS - r && l.span.1 < crate::sync::MAX_COLS - c
}
pub(crate) fn valid_sparkline(sp: &crate::sparkline::Sparkline) -> bool {
    valid_point(sp.r, sp.c)
        && valid_rect(&sp.rect)
        && sp
            .source_sheet
            .as_ref()
            .is_none_or(|n| n.len() <= crate::sync::MAX_SHORT_TEXT)
}
fn valid_changes<T>(
    points: &[ShiftPoint<Option<T>>],
    valid: impl Fn(u32, u32, &T) -> bool,
) -> bool {
    points.iter().all(|p| {
        valid_point(p.row, p.col)
            && p.before
                .iter()
                .chain(&p.after)
                .all(|v| valid(p.row, p.col, v))
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShiftValue {
    #[serde(flatten, with = "crate::sync::value_fields")]
    pub value: ValueWire,
    pub formula: Option<String>,
}

impl ShiftValue {
    pub(crate) fn read(sheet: &Sheet, row: u32, col: u32) -> Self {
        let cell = sheet.get(row, col);
        let formula = cell
            .as_ref()
            .and_then(|c| c.formula.as_deref())
            .map(str::to_owned);
        // Cached formula results depend on each client's calculation schedule.
        let value = cell
            .as_ref()
            .filter(|_| formula.is_none())
            .map_or(ValueWire::Empty, |c| (&c.value).into());
        Self { value, formula }
    }

    // Resolve a portable formula against the book whose retained result it moves.
    // Automatic calculation stays independent of each client's evaluation schedule.
    fn carry_manual_result(&mut self, sh: &Sheet, row: u32, col: u32) {
        if self.formula.is_some() {
            self.value = ValueWire::from(&sh.value(row, col));
        }
    }

    fn same_authored(&self, other: &Self) -> bool {
        self.formula == other.formula && (self.formula.is_some() || self.value == other.value)
    }

    pub(crate) fn read_authored(sheet: &Sheet, row: u32, col: u32) -> Self {
        if sheet.spilled.contains(&CellRef::new(row, col)) {
            return Self {
                value: ValueWire::Empty,
                formula: None,
            };
        }
        Self::read(sheet, row, col)
    }

    pub fn to_cell(&self) -> Cell {
        Cell {
            value: (&self.value).into(),
            formula: self.formula.as_deref().map(Into::into),
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.value.text_payload_len()
            + match &self.value {
                ValueWire::Error(e) => e.len(),
                _ => 0,
            }
            + self.formula.as_ref().map_or(0, String::len)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct StyleExtras {
    pub theme: crate::style_theme::XfTheme,
    pub pattern: Option<crate::style_ext::FillPattern>,
    pub quote: bool,
}

impl StyleExtras {
    pub fn read(wb: &Workbook, id: u16) -> Self {
        Self {
            theme: wb.styles.theme_of(id),
            pattern: wb.styles.pattern_of(id).cloned(),
            quote: wb.styles.quote_of(id),
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.pattern.as_ref().map_or(0, |p| p.kind.len())
    }
}

pub type ShiftStylePaletteEntry = (CellStyle, Option<StyleExtras>);

// PartialEq treats signed zeros alike, but JSON and the replay digest do not.
// Use the same discriminator when interning and when comparing cached requests.
fn style_float_bits(style: Option<&CellStyle>, extras: Option<&StyleExtras>) -> [u32; 6] {
    let theme = extras.map(|ex| ex.theme).unwrap_or_default();
    let pattern = extras.and_then(|ex| ex.pattern.as_ref());
    let color_bits = |color: Option<(u8, f32)>| color.map_or(0, |(_, tint)| tint.to_bits());
    [
        style.map_or(0, |s| s.size.to_bits()),
        color_bits(style.and_then(|s| s.diagonal.as_ref()?.color_theme)),
        theme.font.map_or(0, |t| t.tint.to_bits()),
        theme.fill.map_or(0, |t| t.tint.to_bits()),
        color_bits(pattern.and_then(|p| p.fg_theme)),
        color_bits(pattern.and_then(|p| p.bg_theme)),
    ]
}

/// Cells retained individually (for example by the history) and their parent
/// patch share one immutable palette. An index never refers to a workbook ID.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShiftStylePaletteRef(Option<Arc<[ShiftStylePaletteEntry]>>);

impl ShiftStylePaletteRef {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[ShiftStylePaletteEntry] {
        self.0.as_deref().unwrap_or(&[])
    }
}

/// Workbook style IDs of the palette applied last, filled while its cells are applied.
struct InternedShiftStyles {
    /// Weak, so the styles of an old patch can go. The address cannot be used again meanwhile.
    palette: std::sync::Weak<[ShiftStylePaletteEntry]>,
    /// The table the IDs belong to, see [`crate::style::StyleTable::snapshot_id`].
    table: u64,
    ids: Vec<Option<u16>>,
}

thread_local! {
    static INTERNED: std::cell::RefCell<Option<InternedShiftStyles>> = const { std::cell::RefCell::new(None) };
    /// Styles looked up by content.
    #[cfg(test)]
    static STYLES_INTERNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn hydrate_cells_palette(
    cells: &mut [ShiftCell],
    palette: Vec<ShiftStylePaletteEntry>,
) -> Arc<[ShiftStylePaletteEntry]> {
    let shared: Arc<[_]> = palette.into();
    if !shared.is_empty() {
        for c in cells {
            if c.before_style_idx.is_some() || c.after_style_idx.is_some() {
                c.palette_ref = ShiftStylePaletteRef(Some(Arc::clone(&shared)));
            }
        }
    }
    shared
}

/// Gen 8/9 sends full styles. Intern those values again on receipt so a long
/// undo history does not retain thousands of copies of the same font/format.
/// An indexed input must use its own palette: never repair a dangling index
/// by adding inline entries to that palette before validation.
pub(crate) fn decode_cells_palette(
    cells: &mut [ShiftCell],
    palette: Vec<ShiftStylePaletteEntry>,
) -> Arc<[ShiftStylePaletteEntry]> {
    if !palette.is_empty()
        || cells.iter().any(|c| c.before_style_idx.is_some() || c.after_style_idx.is_some())
    {
        return hydrate_cells_palette(cells, palette);
    }
    let mut builder = ShiftStylePaletteBuilder::new();
    for c in cells.iter_mut() {
        for (style, extras, idx) in [
            (&mut c.before_style, &mut c.before_extras, &mut c.before_style_idx),
            (&mut c.after_style, &mut c.after_extras, &mut c.after_style_idx),
        ] {
            // Keep overflow inline, just as we do for locally prepared patches.
            if builder.palette.len() <= u16::MAX as usize && let Some(st) = style.take() {
                *idx = builder.intern_entry(st, extras.take());
            }
        }
    }
    builder.finish(cells)
}

#[derive(Default)]
pub(crate) struct ShiftStylePaletteBuilder {
    palette: Vec<ShiftStylePaletteEntry>,
    by_hash: HashMap<u64, Vec<u16>>,
    before_sid_map: HashMap<u16, u16>,
    after_sid_map: HashMap<u16, u16>,
}

impl ShiftStylePaletteBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn intern_entry(
        &mut self,
        style: CellStyle,
        extras: Option<StyleExtras>,
    ) -> Option<u16> {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        crate::sync::cell_style_hash(&style).hash(&mut hash);
        let bits = style_float_bits(Some(&style), extras.as_ref());
        bits.hash(&mut hash);
        if let Some(ex) = &extras {
            ex.quote.hash(&mut hash);
            for theme in [ex.theme.font, ex.theme.fill] {
                theme.map(|t| t.idx).hash(&mut hash);
            }
            if let Some(p) = &ex.pattern {
                (&p.kind, p.fg, p.bg, p.fg_indexed, p.bg_indexed).hash(&mut hash);
                for color in [p.fg_theme, p.bg_theme] {
                    color.map(|(i, _)| i).hash(&mut hash);
                }
            }
        }
        let h = hash.finish();
        if let Some(bucket) = self.by_hash.get(&h) {
            for &idx in bucket {
                let entry = &self.palette[idx as usize];
                if entry.0 == style && entry.1 == extras
                    && style_float_bits(Some(&entry.0), entry.1.as_ref()) == bits
                {
                    return Some(idx);
                }
            }
        }
        let idx = u16::try_from(self.palette.len()).ok()?;
        self.palette.push((style, extras));
        self.by_hash.entry(h).or_default().push(idx);
        Some(idx)
    }

    fn intern_from_wb(
        &mut self,
        wb: &Workbook,
        sid: Option<u16>,
        is_after: bool,
    ) -> Option<Option<u16>> {
        let Some(id) = sid else {
            return Some(None);
        };
        let cache = if is_after {
            &self.after_sid_map
        } else {
            &self.before_sid_map
        };
        if let Some(&idx) = cache.get(&id) {
            return Some(Some(idx));
        }
        let style = wb.styles.get(id).clone();
        let extras = {
            let ex = StyleExtras::read(wb, id);
            (ex != StyleExtras::default()).then_some(ex)
        };
        let idx = self.intern_entry(style, extras)?;
        if is_after {
            self.after_sid_map.insert(id, idx);
        } else {
            self.before_sid_map.insert(id, idx);
        }
        Some(Some(idx))
    }

    pub(crate) fn intern_before(&mut self, wb: &Workbook, sid: Option<u16>) -> Option<Option<u16>> {
        self.intern_from_wb(wb, sid, false)
    }

    pub(crate) fn intern_after(&mut self, wb: &Workbook, sid: Option<u16>) -> Option<Option<u16>> {
        self.intern_from_wb(wb, sid, true)
    }

    pub(crate) fn finish(self, cells: &mut [ShiftCell]) -> Arc<[ShiftStylePaletteEntry]> {
        hydrate_cells_palette(cells, self.palette)
    }
}

pub(crate) fn valid_style_palette(palette: &[ShiftStylePaletteEntry]) -> bool {
    palette.len() <= u16::MAX as usize + 1
        && palette.iter().all(|(st, ex)| {
            valid_style(st) && ex.as_ref().is_none_or(conditional_paste::valid_extras)
        })
}

pub(crate) fn palette_estimated_bytes(palette: &[ShiftStylePaletteEntry]) -> usize {
    use std::mem::size_of;
    palette.len() * size_of::<ShiftStylePaletteEntry>()
        + palette
            .iter()
            .map(|(st, ex)| {
                crate::undo::estimate_cell_style_bytes(st)
                    + ex.as_ref().map_or(0, StyleExtras::estimated_bytes)
            })
            .sum::<usize>()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShiftCell {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before: ShiftValue,
    pub after: ShiftValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_style: Option<CellStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_style: Option<CellStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_extras: Option<StyleExtras>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_extras: Option<StyleExtras>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_style_idx: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_style_idx: Option<u16>,
    #[serde(skip)]
    pub(crate) palette_ref: ShiftStylePaletteRef,
}

/// The field order, including null options, is part of the Gen 8/9 replay
/// digest. Borrow styles directly so even a bounded streaming writer does not
/// need a second expanded copy of the patch.
#[derive(Serialize, PartialEq)]
struct InlineShiftCell<'a> {
    sheet: usize,
    row: u32,
    col: u32,
    before: &'a ShiftValue,
    after: &'a ShiftValue,
    before_style: Option<&'a CellStyle>,
    after_style: Option<&'a CellStyle>,
    before_extras: Option<&'a StyleExtras>,
    after_extras: Option<&'a StyleExtras>,
}

pub(crate) fn serialize_inline_cells<S: serde::Serializer>(
    cells: &[ShiftCell],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::{Error, SerializeSeq};
    let mut seq = serializer.serialize_seq(Some(cells.len()))?;
    for c in cells {
        if !c.valid_style_sources(c.palette_ref.as_slice()) {
            return Err(S::Error::custom("invalid shift cell style reference"));
        }
        seq.serialize_element(&c.inline())?;
    }
    seq.end()
}

impl PartialEq for ShiftCell {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.inline(), other.inline());
        a == b
            && style_float_bits(a.before_style, a.before_extras)
                == style_float_bits(b.before_style, b.before_extras)
            && style_float_bits(a.after_style, a.after_extras)
                == style_float_bits(b.after_style, b.after_extras)
    }
}

impl ShiftCell {
    fn inline(&self) -> InlineShiftCell<'_> {
        let palette = self.palette_ref.as_slice();
        let (before_style, before_extras) = self.resolve_style(false, palette);
        let (after_style, after_extras) = self.resolve_style(true, palette);
        InlineShiftCell {
            sheet: self.sheet,
            row: self.row,
            col: self.col,
            before: &self.before,
            after: &self.after,
            before_style,
            after_style,
            before_extras,
            after_extras,
        }
    }

    fn valid_style_sources(&self, palette: &[ShiftStylePaletteEntry]) -> bool {
        // Applying the whole patch and replaying a single cell must see the
        // same styles even if someone replaced a cell in a cloned patch.
        let valid = |index: Option<u16>, style: &Option<CellStyle>, extras: &Option<StyleExtras>| {
            match index {
                Some(i) => std::ptr::eq(palette, self.palette_ref.as_slice())
                    && (i as usize) < palette.len() && style.is_none() && extras.is_none(),
                None => extras.is_none() || style.is_some(),
            }
        };
        valid(self.before_style_idx, &self.before_style, &self.before_extras)
            && valid(self.after_style_idx, &self.after_style, &self.after_extras)
    }

    #[inline]
    pub fn resolve_style<'a>(
        &'a self,
        forward: bool,
        palette: &'a [ShiftStylePaletteEntry],
    ) -> (Option<&'a CellStyle>, Option<&'a StyleExtras>) {
        let idx = if forward {
            self.after_style_idx
        } else {
            self.before_style_idx
        };
        if let Some(i) = idx {
            if let Some((st, ex)) = palette.get(i as usize) {
                return (Some(st), ex.as_ref());
            }
            return (None, None);
        }
        if forward {
            (self.after_style.as_ref(), self.after_extras.as_ref())
        } else {
            (self.before_style.as_ref(), self.before_extras.as_ref())
        }
    }

    pub fn changes_style(&self) -> bool {
        self.changes_style_with_palette(self.palette_ref.as_slice())
    }

    pub fn changes_style_with_palette(&self, palette: &[ShiftStylePaletteEntry]) -> bool {
        if self.before_style_idx.is_some()
            && self.after_style_idx.is_some()
            && self.before_style_idx == self.after_style_idx
        {
            return false;
        }
        self.resolve_style(false, palette) != self.resolve_style(true, palette)
    }

    pub fn changes_input(&self) -> bool {
        self.before != self.after
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.before.estimated_bytes()
            + self.after.estimated_bytes()
            + self
                .before_style
                .as_ref()
                .map_or(0, crate::undo::estimate_cell_style_bytes)
            + self
                .after_style
                .as_ref()
                .map_or(0, crate::undo::estimate_cell_style_bytes)
            + self
                .before_extras
                .as_ref()
                .map_or(0, StyleExtras::estimated_bytes)
            + self
                .after_extras
                .as_ref()
                .map_or(0, StyleExtras::estimated_bytes)
    }

    pub(crate) fn capture_authored_between_paletted(
        before_wb: &Workbook,
        after_wb: &Workbook,
        sheet: usize,
        row: u32,
        col: u32,
        palette: &mut ShiftStylePaletteBuilder,
    ) -> Option<Self> {
        let before_sh = before_wb.sheets.get(sheet)?;
        let after_sh = after_wb.sheets.get(sheet)?;
        let before = ShiftValue::read_authored(before_sh, row, col);
        let after = ShiftValue::read_authored(after_sh, row, col);
        let before_id = before_sh.explicit_style_of(row, col);
        let after_id = after_sh.explicit_style_of(row, col);
        let before_idx = palette.intern_before(before_wb, before_id);
        let after_idx = palette.intern_after(after_wb, after_id);
        match (before_idx, after_idx) {
            (Some(bi), Some(ai)) => {
                if before == after && bi == ai {
                    return None;
                }
                Some(Self {
                    sheet,
                    row,
                    col,
                    before,
                    after,
                    before_style: None,
                    after_style: None,
                    before_extras: None,
                    after_extras: None,
                    before_style_idx: bi,
                    after_style_idx: ai,
                    palette_ref: ShiftStylePaletteRef::default(),
                })
            }
            _ => Self::capture_authored_between(before_wb, after_wb, sheet, row, col),
        }
    }

    pub(crate) fn capture_authored_between(
        before_wb: &Workbook,
        after_wb: &Workbook,
        sheet: usize,
        row: u32,
        col: u32,
    ) -> Option<Self> {
        let before_sh = before_wb.sheets.get(sheet)?;
        let after_sh = after_wb.sheets.get(sheet)?;
        let before = ShiftValue::read_authored(before_sh, row, col);
        let after = ShiftValue::read_authored(after_sh, row, col);
        let read_style = |wb: &Workbook, sh: &Sheet| {
            let id = sh.explicit_style_of(row, col);
            (
                id.map(|i| wb.styles.get(i).clone()),
                id.map(|i| StyleExtras::read(wb, i))
                    .filter(|v| *v != StyleExtras::default()),
            )
        };
        let (before_style, before_extras) = read_style(before_wb, before_sh);
        let (after_style, after_extras) = read_style(after_wb, after_sh);
        if before == after && before_style == after_style && before_extras == after_extras {
            return None;
        }
        Some(Self {
            sheet,
            row,
            col,
            before,
            after,
            before_style,
            after_style,
            before_extras,
            after_extras,
            before_style_idx: None,
            after_style_idx: None,
            palette_ref: ShiftStylePaletteRef::default(),
        })
    }

    pub(crate) fn anchor_authored_paletted(
        wb: &Workbook,
        sheet: usize,
        row: u32,
        col: u32,
        palette: &mut ShiftStylePaletteBuilder,
    ) -> Option<Self> {
        let sh = wb.sheets.get(sheet)?;
        let val = ShiftValue::read_authored(sh, row, col);
        let id = sh.explicit_style_of(row, col);
        if let Some(idx) = palette.intern_before(wb, id) {
            return Some(Self {
                sheet,
                row,
                col,
                before: val.clone(),
                after: val,
                before_style: None,
                after_style: None,
                before_extras: None,
                after_extras: None,
                before_style_idx: idx,
                after_style_idx: idx,
                palette_ref: ShiftStylePaletteRef::default(),
            });
        }
        Self::anchor_authored(wb, sheet, row, col)
    }

    /// Build a CAS anchor `ShiftCell` (`before == after`) for a cell whose rich-text
    /// runs changed without changing its authored text/formula or explicit style.
    pub(crate) fn anchor_authored(
        wb: &Workbook,
        sheet: usize,
        row: u32,
        col: u32,
    ) -> Option<Self> {
        let sh = wb.sheets.get(sheet)?;
        let val = ShiftValue::read_authored(sh, row, col);
        let id = sh.explicit_style_of(row, col);
        let style = id.map(|i| wb.styles.get(i).clone());
        let extras = id
            .map(|i| StyleExtras::read(wb, i))
            .filter(|v| *v != StyleExtras::default());
        Some(Self {
            sheet,
            row,
            col,
            before: val.clone(),
            after: val,
            before_style: style.clone(),
            after_style: style,
            before_extras: extras.clone(),
            after_extras: extras,
            before_style_idx: None,
            after_style_idx: None,
            palette_ref: ShiftStylePaletteRef::default(),
        })
    }

    pub(crate) fn matches_workbook(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches_workbook_with_palette(wb, forward, self.palette_ref.as_slice())
    }

    pub(crate) fn matches_workbook_with_palette(
        &self,
        wb: &Workbook,
        forward: bool,
        palette: &[ShiftStylePaletteEntry],
    ) -> bool {
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return false;
        };
        let actual = ShiftValue::read_authored(sh, self.row, self.col);
        let expected = pick(&self.before, &self.after, !forward);
        if !actual.same_authored(expected) {
            return false;
        }
        let id = sh.explicit_style_of(self.row, self.col);
        let (exp_st, exp_ex) = self.resolve_style(!forward, palette);
        if id.map(|i| wb.styles.get(i)) != exp_st {
            return false;
        }
        let ex = id
            .map(|i| StyleExtras::read(wb, i))
            .filter(|v| *v != StyleExtras::default());
        ex.as_ref() == exp_ex
    }

    /// Restore an explicit format, including theme/pattern/quotePrefix, for a winning cell write.
    /// A room patch is applied cell by cell, so the ID of a palette entry is remembered from
    /// its first use for as long as the workbook's table only grows.
    pub fn apply_style(&self, wb: &mut Workbook, forward: bool) {
        let Some(palette) = &self.palette_ref.0 else {
            return self.apply_style_with_palette(wb, forward, &[], None);
        };
        INTERNED.with_borrow_mut(|last| {
            let known = match last {
                Some(known) if known.table == wb.styles.snapshot_id()
                    && std::ptr::eq(known.palette.as_ptr(), Arc::as_ptr(palette)) => known,
                _ => last.insert(InternedShiftStyles {
                    palette: Arc::downgrade(palette),
                    table: 0,
                    ids: vec![None; palette.len()],
                }),
            };
            self.apply_style_with_palette(wb, forward, palette, Some(&mut known.ids));
            // Adding a style may give a shared table a new identity. Its earlier IDs stay.
            known.table = wb.styles.snapshot_id();
        });
    }

    /// Intern on first use in the actual replay direction. Unreferenced entries
    /// and styles seen only in the baseline must never grow the workbook.
    pub(crate) fn apply_style_with_palette(
        &self,
        wb: &mut Workbook,
        forward: bool,
        palette: &[ShiftStylePaletteEntry],
        interned_palette: Option<&mut [Option<u16>]>,
    ) {
        let Some(sh) = wb.sheets.get_mut(self.sheet) else {
            return;
        };
        let idx = if forward {
            self.after_style_idx
        } else {
            self.before_style_idx
        };
        let id = if let Some(i) = idx {
            palette.get(i as usize).map(|(s, extras)| {
                let mut intern = || {
                    #[cfg(test)]
                    STYLES_INTERNED.with(|n| n.set(n.get() + 1));
                    let ex = extras.clone().unwrap_or_default();
                    wb.styles
                        .intern_with_ext(s.clone(), ex.theme, ex.pattern, ex.quote)
                };
                match interned_palette.and_then(|ids| ids.get_mut(i as usize)) {
                    Some(slot) => *slot.get_or_insert_with(intern),
                    None => intern(),
                }
            })
        } else {
            let style = pick(&self.before_style, &self.after_style, forward);
            style.as_ref().map(|s| {
                let extras = pick(&self.before_extras, &self.after_extras, forward)
                    .clone()
                    .unwrap_or_default();
                wb.styles
                    .intern_with_ext(s.clone(), extras.theme, extras.pattern, extras.quote)
            })
        };
        if sh.explicit_style_of(self.row, self.col) != id {
            let key = CellRef::new(self.row, self.col);
            match id {
                Some(i) => {
                    sh.styles.insert(key, i);
                }
                None => {
                    sh.styles.remove(&key);
                }
            }
            sh.style_edits.insert(key);
            sh.styles_dirty = true;
            sh.bump_display_style_revision();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShiftPoint<T> {
    pub row: u32,
    pub col: u32,
    pub before: T,
    pub after: T,
}

trait Point: Copy + Ord + Hash {
    fn coords(self) -> (u32, u32);
    fn point(row: u32, col: u32) -> Self;
}
impl Point for CellRef {
    fn coords(self) -> (u32, u32) {
        (self.row, self.col)
    }
    fn point(row: u32, col: u32) -> Self {
        Self::new(row, col)
    }
}
impl Point for (u32, u32) {
    fn coords(self) -> (u32, u32) {
        self
    }
    fn point(row: u32, col: u32) -> Self {
        (row, col)
    }
}

fn changes<K: Point, V: PartialEq + Clone>(
    before: &HashMap<K, V>,
    after: &HashMap<K, V>,
) -> Vec<ShiftPoint<Option<V>>> {
    if std::ptr::eq(before, after) {
        return Vec::new();
    }
    let keys: BTreeSet<_> = before.keys().chain(after.keys()).copied().collect();
    keys.into_iter()
        .filter_map(|k| {
            let (a, b) = (before.get(&k), after.get(&k));
            let (row, col) = k.coords();
            (a != b).then(|| ShiftPoint {
                row,
                col,
                before: a.cloned(),
                after: b.cloned(),
            })
        })
        .collect()
}

fn pick<'a, T>(a: &'a T, b: &'a T, after: bool) -> &'a T {
    if after { b } else { a }
}

fn map_matches<K: Point, V: PartialEq>(
    map: &HashMap<K, V>,
    items: &[ShiftPoint<Option<V>>],
    forward: bool,
) -> bool {
    items
        .iter()
        .all(|p| map.get(&K::point(p.row, p.col)) == pick(&p.before, &p.after, !forward).as_ref())
}

/// Whether the unlisted entry at `pos` can be one the shift itself left in place.
///
/// Only differences are listed, so equal neighbours leave the middle ones out. Such an entry is
/// carried to its image and replaced by an equal one from its preimage, if it has one; anything
/// else was added after the patch was recorded.
fn unlisted_entry_moves_with_shift<V: PartialEq>(
    pos: (u32, u32),
    value: &V,
    eff: &crate::transform::CoordTransform,
    inverse: &crate::transform::CoordTransform,
    live: impl Fn((u32, u32)) -> Option<V>,
    target: impl Fn((u32, u32)) -> Option<V>,
) -> bool {
    let image = eff.map_cell(pos.0, pos.1);
    image == Some(pos)
        || (image.is_none_or(|p| target(p).as_ref() == Some(value))
            && inverse
                .map_cell(pos.0, pos.1)
                .is_none_or(|p| live(p).as_ref() == Some(value)))
}

/// The value at a listed point after replaying in `forward` direction, or the live value.
fn replayed_value<V: Clone>(
    items: &BTreeMap<(u32, u32), &ShiftPoint<Option<V>>>,
    live: &HashMap<(u32, u32), V>,
    pos: (u32, u32),
    forward: bool,
) -> Option<V> {
    items.get(&pos).map_or_else(
        || live.get(&pos).cloned(),
        |p| pick(&p.before, &p.after, forward).clone(),
    )
}

fn apply_map<K: Point, V: Clone>(
    map: &mut HashMap<K, V>,
    items: &[ShiftPoint<Option<V>>],
    forward: bool,
) {
    for p in items {
        let key = K::point(p.row, p.col);
        if let Some(v) = pick(&p.before, &p.after, forward) {
            map.insert(key, v.clone());
        } else {
            map.remove(&key);
        }
    }
}

fn merge_map(sheet: &Sheet) -> HashMap<(u32, u32), Rect> {
    sheet.merges.iter().map(|&r| ((r.0, r.1), r)).collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SourceGeometry {
    at: (u32, u32),
    target: Option<String>,
    rows: u32,
    cols: u32,
    internal: Option<(String, Rect)>,
    detached: bool,
}

impl SourceGeometry {
    pub(crate) fn read(src: &Source) -> Self {
        let (kind, detached) = match &src.kind {
            Kind::Unbound(inner) => (inner.as_ref(), true),
            k => (k, false),
        };
        let internal = match kind {
            Kind::Internal { sheet, rect } => Some((sheet.clone(), *rect)),
            _ => None,
        };
        Self {
            at: src.at,
            target: src.target_sheet.clone(),
            rows: src.rows,
            cols: src.cols,
            internal,
            detached,
        }
    }

    // The local CSV path, import options, source kind, source sheet and size of
    // the imported data belong to this document. Only coordinates can travel.
    pub(crate) fn compatible(&self, src: &Source) -> bool {
        let other = Self::read(src);
        self.rows == other.rows
            && self.cols == other.cols
            && self.internal.as_ref().map(|i| &i.0) == other.internal.as_ref().map(|i| &i.0)
    }

    pub(crate) fn write(&self, src: &mut Source) {
        if !self.compatible(src) {
            return;
        }
        src.at = self.at;
        src.target_sheet.clone_from(&self.target);
        let mut kind = match &src.kind {
            Kind::Unbound(inner) => (**inner).clone(),
            k => k.clone(),
        };
        if let (Kind::Internal { rect, .. }, Some((_, next))) = (&mut kind, &self.internal) {
            *rect = *next;
        }
        src.kind = if self.detached {
            Kind::Unbound(Box::new(kind))
        } else {
            kind
        };
    }
    pub(crate) fn valid(&self) -> bool {
        valid_point(self.at.0, self.at.1)
            && self.rows <= crate::sync::MAX_ROWS
            && self.cols <= crate::sync::MAX_COLS
            && self
                .target
                .as_ref()
                .is_none_or(|n| n.len() <= crate::sync::MAX_SHORT_TEXT)
            && self
                .internal
                .as_ref()
                .is_none_or(|(n, r)| n.len() <= crate::sync::MAX_SHORT_TEXT && valid_rect(r))
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.target.as_ref().map_or(0, String::len)
            + self.internal.as_ref().map_or(0, |(n, _)| n.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameChange {
    pub name: String,
    pub scope: Option<usize>,
    pub before: String,
    pub after: String,
}

pub(crate) fn shared_name(name: &str) -> bool {
    !name.starts_with("_sc_src_") // Legacy import definitions may contain local file paths.
}

pub(crate) fn valid_defined_name(name: &str, scope: Option<usize>) -> bool {
    !name.is_empty() && name.chars().count() <= 255 && shared_name(name)
        && scope.is_none_or(|index| index < crate::sync::MAX_SHEET_INDEX)
}

pub(crate) fn valid_name_formula(text: &str) -> bool {
    text.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SourceChange {
    name: String,
    before: SourceGeometry,
    after: SourceGeometry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuleChange<T> {
    pub sheet: usize,
    pub index: usize,
    pub before: T,
    pub after: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCalcColChange {
    pub sheet: usize,
    pub table: String,
    pub column: String,
    pub before: String,
    pub after: String,
}

/// Raw series XML carries its cached label texts, one per data point.
pub(crate) const MAX_CHART_FRAGMENT_BYTES: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartSeriesRefs {
    pub name_ref: String,
    pub cat_ref: String,
    pub val_ref: String,
    pub size_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_custom_err_bars: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_ser_ext: String,
}

impl ChartSeriesRefs {
    fn valid(&self) -> bool {
        let max = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
        self.name_ref.len() <= max
            && self.cat_ref.len() <= max
            && self.val_ref.len() <= max
            && self.size_ref.len() <= max
            && self.raw_custom_err_bars.len() <= 8
            && self.raw_custom_err_bars.iter().all(|s| s.len() <= MAX_CHART_FRAGMENT_BYTES)
            && self.raw_ser_ext.len() <= MAX_CHART_FRAGMENT_BYTES
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartRefsSnapshot {
    pub part: String,
    pub source_range: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x_axis_title_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub y_axis_title_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub y2_axis_title_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_refs: Vec<String>,
    pub series: Vec<ChartSeriesRefs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_categories: Vec<usize>,
    /// Marked totals of a waterfall chart. Clients before protocol generation 15 leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waterfall_totals: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waterfall_deltas: Option<Vec<usize>>,
}

impl ChartRefsSnapshot {
    pub(crate) fn read(ch: &crate::charts::Chart) -> Self {
        let mut hidden_categories = ch.hidden_categories.clone();
        hidden_categories.sort_unstable();
        hidden_categories.dedup();
        Self {
            part: ch.part.clone(),
            source_range: ch.source_range.clone(),
            title_ref: ch.title_ref.clone(),
            x_axis_title_ref: ch.x_axis.title_ref.clone(),
            y_axis_title_ref: ch.y_axis.title_ref.clone(),
            y2_axis_title_ref: ch.y2_axis.title_ref.clone(),
            extra_refs: ch.extra_refs.clone(),
            series: ch
                .series
                .iter()
                .map(|s| ChartSeriesRefs {
                    name_ref: s.name_ref.clone(),
                    cat_ref: s.cat_ref.clone(),
                    val_ref: s.val_ref.clone(),
                    size_ref: s.size_ref.clone(),
                    raw_custom_err_bars: s.raw_custom_err_bars.clone(),
                    raw_ser_ext: s.raw_ser_ext.clone(),
                })
                .collect(),
            hidden_categories,
            waterfall_totals: (ch.kind == crate::charts::ChartKind::Waterfall)
                .then(|| ch.analytics.waterfall_totals.clone()),
            waterfall_deltas: (ch.kind == crate::charts::ChartKind::Waterfall)
                .then(|| ch.analytics.waterfall_deltas.clone()),
        }
    }

    pub(crate) fn uses_chart_filter(&self) -> bool {
        !self.hidden_categories.is_empty()
    }

    pub(crate) fn valid(&self) -> bool {
        let max = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
        self.part.len() <= crate::sync::MAX_SHORT_TEXT
            && self.source_range.len() <= max
            && self.title_ref.len() <= max
            && self.x_axis_title_ref.len() <= max
            && self.y_axis_title_ref.len() <= max
            && self.y2_axis_title_ref.len() <= max
            && self.extra_refs.len() <= 4_096
            && self.extra_refs.iter().all(|r| r.len() <= max)
            && self.series.len() <= 4_096
            && self.series.iter().all(ChartSeriesRefs::valid)
            && self.hidden_categories.len() <= crate::canvas_sync::MAX_CHART_POINTS_PER_SERIES
            && self.hidden_categories.windows(2).all(|w| w[0] < w[1])
            && self
                .hidden_categories
                .last()
                .is_none_or(|&last| last < crate::sync::MAX_ROWS as usize)
            && self.waterfall_totals.as_ref().is_none_or(|totals| {
                totals.len() <= crate::canvas_sync::MAX_CHART_POINTS_PER_SERIES
                    && totals.iter().all(|&i| i < crate::sync::MAX_ROWS as usize)
            })
            && self.waterfall_deltas.as_ref().is_none_or(|totals| {
                totals.len() <= crate::canvas_sync::MAX_CHART_POINTS_PER_SERIES
                    && totals.iter().all(|&i| i < crate::sync::MAX_ROWS as usize)
            })
    }

    pub(crate) fn matches_chart(&self, ch: &crate::charts::Chart) -> bool {
        (self.part.is_empty() || ch.part.is_empty() || self.part == ch.part)
            && self.source_range == ch.source_range
            && self.title_ref == ch.title_ref
            && self.x_axis_title_ref == ch.x_axis.title_ref
            && self.y_axis_title_ref == ch.y_axis.title_ref
            && self.y2_axis_title_ref == ch.y2_axis.title_ref
            && self.extra_refs == ch.extra_refs
            && self.hidden_categories == ch.hidden_categories
            && self.waterfall_totals.as_ref().is_none_or(|t| *t == ch.analytics.waterfall_totals)
            && self.waterfall_deltas.as_ref().is_none_or(|t| *t == ch.analytics.waterfall_deltas)
            && self.series.len() == ch.series.len()
            && self.series.iter().zip(&ch.series).all(|(a, b)| {
                a.name_ref == b.name_ref
                    && a.cat_ref == b.cat_ref
                    && a.val_ref == b.val_ref
                    && a.size_ref == b.size_ref
                    // Generation 12 peers do not send these two.
                    && (a.raw_custom_err_bars.is_empty() || a.raw_custom_err_bars == b.raw_custom_err_bars)
                    && (a.raw_ser_ext.is_empty() || a.raw_ser_ext == b.raw_ser_ext)
            })
    }

    pub(crate) fn apply_to_chart(&self, ch: &mut crate::charts::Chart) -> bool {
        if (!self.part.is_empty() && !ch.part.is_empty() && self.part != ch.part)
            || self.series.len() != ch.series.len()
            || self.extra_refs.len() != ch.extra_refs.len()
        {
            return false;
        }
        let mut changed = false;
        if ch.source_range != self.source_range {
            ch.source_range.clone_from(&self.source_range);
            changed = true;
        }
        for (from, to) in [
            (&mut ch.title_ref, &self.title_ref),
            (&mut ch.x_axis.title_ref, &self.x_axis_title_ref),
            (&mut ch.y_axis.title_ref, &self.y_axis_title_ref),
            (&mut ch.y2_axis.title_ref, &self.y2_axis_title_ref),
        ] {
            if from != to {
                ch.ref_fixes.push((from.clone(), to.clone()));
                from.clone_from(to);
                changed = true;
            }
        }
        for (from, to) in ch.extra_refs.iter_mut().zip(&self.extra_refs) {
            if from != to {
                ch.ref_fixes.push((from.clone(), to.clone()));
                from.clone_from(to);
                changed = true;
            }
        }
        if ch.hidden_categories != self.hidden_categories {
            ch.hidden_categories.clone_from(&self.hidden_categories);
            ch.content_dirty = true;
            changed = true;
        }
        if let Some(totals) = &self.waterfall_totals
            && ch.analytics.waterfall_totals != *totals
        {
            ch.analytics.waterfall_totals.clone_from(totals);
            ch.content_dirty = true;
            changed = true;
        }
        if let Some(totals) = &self.waterfall_deltas
            && ch.analytics.waterfall_deltas != *totals
        {
            ch.analytics.waterfall_deltas.clone_from(totals);
            ch.content_dirty = true;
            changed = true;
        }
        for (series, dest) in ch.series.iter_mut().zip(&self.series) {
            for (from, to) in [
                (&mut series.name_ref, &dest.name_ref),
                (&mut series.cat_ref, &dest.cat_ref),
                (&mut series.val_ref, &dest.val_ref),
                (&mut series.size_ref, &dest.size_ref),
            ] {
                if from != to {
                    ch.ref_fixes.push((from.clone(), to.clone()));
                    from.clone_from(to);
                    changed = true;
                }
            }
            // Moving cells never removes these, so "none" means that the peer does not know them.
            if !dest.raw_custom_err_bars.is_empty()
                && series.raw_custom_err_bars != dest.raw_custom_err_bars
            {
                for (old_eb, new_eb) in series
                    .raw_custom_err_bars
                    .iter()
                    .zip(&dest.raw_custom_err_bars)
                {
                    crate::charts::push_xml_fragment_ref_fixes(
                        &mut ch.ref_fixes,
                        old_eb,
                        new_eb,
                        "numRef",
                    );
                }
                series
                    .raw_custom_err_bars
                    .clone_from(&dest.raw_custom_err_bars);
                changed = true;
            }
            if !dest.raw_ser_ext.is_empty() && series.raw_ser_ext != dest.raw_ser_ext {
                if series.raw_ser_ext.contains("datalabelsRange")
                    || dest.raw_ser_ext.contains("datalabelsRange")
                {
                    crate::charts::push_xml_fragment_ref_fixes(
                        &mut ch.ref_fixes,
                        &series.raw_ser_ext,
                        &dest.raw_ser_ext,
                        "datalabelsRange",
                    );
                }
                series.raw_ser_ext.clone_from(&dest.raw_ser_ext);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.part.len()
            + self.source_range.len()
            + self.title_ref.len()
            + self.x_axis_title_ref.len()
            + self.y_axis_title_ref.len()
            + self.y2_axis_title_ref.len()
            + self.extra_refs.iter().map(String::len).sum::<usize>()
            + self.hidden_categories.capacity() * std::mem::size_of::<usize>()
            + self.waterfall_totals.as_ref().map_or(0, Vec::capacity) * std::mem::size_of::<usize>()
            + self.waterfall_deltas.as_ref().map_or(0, Vec::capacity) * std::mem::size_of::<usize>()
            + self.series.capacity() * std::mem::size_of::<ChartSeriesRefs>()
            + self
                .series
                .iter()
                .map(|s| {
                    s.name_ref.len()
                        + s.cat_ref.len()
                        + s.val_ref.len()
                        + s.size_ref.len()
                        + s.raw_custom_err_bars.iter().map(String::len).sum::<usize>()
                        + s.raw_ser_ext.len()
                })
                .sum::<usize>()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartRefChange {
    pub sheet: usize,
    pub index: usize,
    pub before: ChartRefsSnapshot,
    pub after: ChartRefsSnapshot,
}

impl ChartRefChange {
    /// Equal to `host`, apart from raw series XML that generation 12 peers do not send.
    fn is_known_part_of(&self, host: &Self) -> bool {
        let without_unsent = |mine: &ChartRefsSnapshot, full: &ChartRefsSnapshot| {
            let mut full = full.clone();
            if mine.waterfall_totals.is_none() {
                full.waterfall_totals = None;
            }
            if mine.waterfall_deltas.is_none() {
                full.waterfall_deltas = None;
            }
            for (series, sent) in full.series.iter_mut().zip(&mine.series) {
                if sent.raw_custom_err_bars.is_empty() {
                    series.raw_custom_err_bars.clear();
                }
                if sent.raw_ser_ext.is_empty() {
                    series.raw_ser_ext.clear();
                }
            }
            *mine == full
        };
        self == host
            || (self.sheet == host.sheet
                && self.index == host.index
                && without_unsent(&self.before, &host.before)
                && without_unsent(&self.after, &host.after))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextBoxLinkChange {
    pub sheet: usize,
    pub index: usize,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SparklinePointChange {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before: Option<crate::sparkline::Sparkline>,
    pub after: Option<crate::sparkline::Sparkline>,
}

fn sparkline_map(sheet: &Sheet) -> Option<HashMap<(u32, u32), crate::sparkline::Sparkline>> {
    let mut map = HashMap::with_capacity(sheet.sparklines.len());
    for sp in &sheet.sparklines {
        if map.insert((sp.r, sp.c), sp.clone()).is_some() {
            return None;
        }
    }
    Some(map)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForeignLinkChange {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before: Option<Hyperlink>,
    pub after: Option<Hyperlink>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "CellShiftPatchWire")]
pub struct CellShiftPatch {
    sheet: usize,
    sheet_names: Vec<(usize, String)>,
    pub rect: Rect,
    pub horizontal: bool,
    pub insert: bool,
    #[serde(skip_serializing)]
    pub style_palette: Arc<[ShiftStylePaletteEntry]>,
    #[serde(serialize_with = "serialize_inline_cells")]
    pub cells: Vec<ShiftCell>,
    pub notes: Vec<ShiftPoint<Option<Note>>>,
    pub threads: Vec<ShiftPoint<Option<ThreadedComment>>>,
    pub merges: Vec<ShiftPoint<Option<Rect>>>,
    merge_history: MergeHistory,
    rich: Vec<ShiftPoint<Option<Vec<RichRun>>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    vm: Vec<native::Binding>,
    links: Vec<ShiftPoint<Option<Hyperlink>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    foreign_links: Vec<ForeignLinkChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignored_errors: Vec<ShiftPoint<bool>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_dynamic: Vec<ShiftPoint<bool>>,
    // Cell ordinals for in-place rewrites (including other sheets), not another copy of formulas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stationary_dynamic: Vec<u32>,
    cf: Vec<RuleChange<crate::cf::CfBlock>>,
    dv: Vec<RuleChange<DataValidation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_cf: Option<(crate::cf::CfSheet, crate::cf::CfSheet)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_dv: Option<(Vec<DataValidation>, Vec<DataValidation>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_calc_cols: Vec<TableCalcColChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub charts: Vec<ChartRefChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub textbox_links: Vec<TextBoxLinkChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparklines: Vec<SparklinePointChange>,
    sources: Vec<SourceChange>,
    names: Vec<NameChange>,
}

#[derive(Deserialize)]
struct CellShiftPatchWire {
    sheet: usize,
    sheet_names: Vec<(usize, String)>,
    rect: Rect,
    horizontal: bool,
    insert: bool,
    #[serde(default)]
    style_palette: Vec<ShiftStylePaletteEntry>,
    cells: Vec<ShiftCell>,
    notes: Vec<ShiftPoint<Option<Note>>>,
    threads: Vec<ShiftPoint<Option<ThreadedComment>>>,
    merges: Vec<ShiftPoint<Option<Rect>>>,
    merge_history: MergeHistory,
    rich: Vec<ShiftPoint<Option<Vec<RichRun>>>>,
    #[serde(default)]
    vm: Vec<native::Binding>,
    links: Vec<ShiftPoint<Option<Hyperlink>>>,
    #[serde(default)]
    foreign_links: Vec<ForeignLinkChange>,
    #[serde(default)]
    ignored_errors: Vec<ShiftPoint<bool>>,
    #[serde(default)]
    declared_dynamic: Vec<ShiftPoint<bool>>,
    #[serde(default)]
    stationary_dynamic: Vec<u32>,
    cf: Vec<RuleChange<crate::cf::CfBlock>>,
    dv: Vec<RuleChange<DataValidation>>,
    #[serde(default)]
    target_cf: Option<(crate::cf::CfSheet, crate::cf::CfSheet)>,
    #[serde(default)]
    target_dv: Option<(Vec<DataValidation>, Vec<DataValidation>)>,
    #[serde(default)]
    table_calc_cols: Vec<TableCalcColChange>,
    #[serde(default)]
    charts: Vec<ChartRefChange>,
    #[serde(default)]
    textbox_links: Vec<TextBoxLinkChange>,
    #[serde(default)]
    sparklines: Vec<SparklinePointChange>,
    sources: Vec<SourceChange>,
    names: Vec<NameChange>,
}

impl From<CellShiftPatchWire> for CellShiftPatch {
    fn from(mut w: CellShiftPatchWire) -> Self {
        let style_palette = decode_cells_palette(&mut w.cells, w.style_palette);
        Self {
            sheet: w.sheet,
            sheet_names: w.sheet_names,
            rect: w.rect,
            horizontal: w.horizontal,
            insert: w.insert,
            style_palette,
            cells: w.cells,
            notes: w.notes,
            threads: w.threads,
            merges: w.merges,
            merge_history: w.merge_history,
            rich: w.rich,
            vm: w.vm,
            links: w.links,
            foreign_links: w.foreign_links,
            ignored_errors: w.ignored_errors,
            declared_dynamic: w.declared_dynamic,
            stationary_dynamic: w.stationary_dynamic,
            cf: w.cf,
            dv: w.dv,
            target_cf: w.target_cf,
            target_dv: w.target_dv,
            table_calc_cols: w.table_calc_cols,
            charts: w.charts,
            textbox_links: w.textbox_links,
            sparklines: w.sparklines,
            sources: w.sources,
            names: w.names,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftRequestError {
    Changed,
    NeedsUpgrade,
}

impl CellShiftPatch {
    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    pub fn target_sheet_name(&self) -> Option<&str> {
        self.sheet_names
            .iter()
            .find(|(idx, _)| *idx == self.sheet)
            .map(|(_, name)| name.as_str())
    }

    pub fn operation(&self) -> CellShift {
        let direction = if self.horizontal {
            crate::cells::Shift::Horizontal
        } else {
            crate::cells::Shift::Vertical
        };
        CellShift::new(self.rect, direction, self.insert)
    }

    pub fn needs_extended_layout(&self) -> bool {
        use crate::sync::{extended_cf, extended_cf_block};
        self.cf.iter().any(|r| extended_cf_block(&r.before) || extended_cf_block(&r.after))
            || self.target_cf.as_ref().is_some_and(|(a, b)| extended_cf(a) || extended_cf(b))
    }

    pub fn needs_native_shift(&self) -> bool {
        !self.vm.is_empty() || !self.stationary_dynamic.is_empty() || self.carries_formula_values()
    }

    /// A legacy host may omit a same-text movement, all manual caches,
    /// or the unchanged declaration of a formula outside the moving band.
    /// An incoming commit is already ordered, so it cannot be fixed locally.
    pub fn incomplete_legacy_replay(&self, wb: &Workbook) -> bool {
        if self.needs_native_shift() {
            return true;
        }
        if self.cells.iter().any(|c| {
            self.stationary_rewrite(c) && wb.sheets.get(c.sheet).is_some_and(|sh| {
                sh.is_declared_dynamic_formula(c.row, c.col)
            })
        }) {
            return true;
        }
        let (Some(sh), Some(ray)) = (wb.sheets.get(self.sheet), self.operation().moving_ray())
        else {
            return true;
        };
        if !sh.rich_vm.is_empty() && sh.rich_vm.keys().any(|k| native::inside(ray, k.row, k.col)) {
            return true;
        }
        wb.calc_manual
            && (self
                .cells
                .iter()
                .any(|c| c.before.formula.is_some() || c.after.formula.is_some())
                || sh.iter_rect_views(ray).any(|(_, v)| v.has_formula()))
    }

    fn stationary_rewrite(&self, c: &ShiftCell) -> bool {
        c.before.formula.is_some()
            && c.after.formula.is_some()
            && (self.sheet != c.sheet
                || self
                    .operation()
                    .moving_ray()
                    .is_none_or(|rect| !native::inside(rect, c.row, c.col)))
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets = BTreeSet::new();
        sheets.insert(self.sheet);
        sheets.extend(self.cells.iter().map(|c| c.sheet));
        sheets.extend(self.cf.iter().map(|c| c.sheet));
        sheets.extend(self.dv.iter().map(|c| c.sheet));
        sheets.extend(self.table_calc_cols.iter().map(|t| t.sheet));
        sheets.extend(self.charts.iter().map(|c| c.sheet));
        sheets.extend(self.textbox_links.iter().map(|t| t.sheet));
        sheets.extend(self.sparklines.iter().map(|s| s.sheet));
        sheets.extend(self.foreign_links.iter().map(|l| l.sheet));
        sheets.extend(self.names.iter().filter_map(|n| n.scope));
        sheets.into_iter().collect()
    }

    /// The wire carries formula caches only on manual shifts. Older peers reject
    /// a ShiftValue containing a formula together with its nonempty result.
    pub fn carries_formula_values(&self) -> bool {
        self.cells.iter().any(|c| [&c.before, &c.after].into_iter()
            .any(|v| v.formula.is_some() && !matches!(v.value, ValueWire::Empty)))
    }

    pub fn is_empty(&self) -> bool {
        self.entries() == 0
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut total = size_of::<Self>()
            + self.sheet_names.capacity() * size_of::<(usize, String)>()
            + self.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
            + palette_estimated_bytes(&self.style_palette)
            + self.cells.capacity().saturating_sub(self.cells.len()) * size_of::<ShiftCell>()
            + self
                .cells
                .iter()
                .map(ShiftCell::estimated_bytes)
                .sum::<usize>()
            + self.notes.capacity() * size_of::<ShiftPoint<Option<Note>>>()
            + self
                .notes
                .iter()
                .map(|p| {
                    p.before.as_ref().map_or(0, crate::undo::estimate_note_bytes)
                        + p.after.as_ref().map_or(0, crate::undo::estimate_note_bytes)
                })
                .sum::<usize>()
            + self.threads.capacity() * size_of::<ShiftPoint<Option<ThreadedComment>>>()
            + self
                .threads
                .iter()
                .map(|p| {
                    p.before
                        .as_ref()
                        .map_or(0, crate::undo::estimate_thread_bytes)
                        + p.after
                            .as_ref()
                            .map_or(0, crate::undo::estimate_thread_bytes)
                })
                .sum::<usize>()
            + self.merges.capacity() * size_of::<ShiftPoint<Option<Rect>>>()
            + self.merge_history.estimated_bytes()
            + self.stationary_dynamic.capacity() * size_of::<u32>()
            + self.vm.capacity() * size_of::<native::Binding>()
            + self.rich.capacity() * size_of::<ShiftPoint<Option<Vec<RichRun>>>>()
            + self
                .rich
                .iter()
                .map(|p| {
                    crate::undo::estimate_rich_runs_opt_bytes(&p.before)
                        + crate::undo::estimate_rich_runs_opt_bytes(&p.after)
                })
                .sum::<usize>()
            + self.links.capacity() * size_of::<ShiftPoint<Option<Hyperlink>>>()
            + self
                .links
                .iter()
                .map(|p| {
                    p.before
                        .as_ref()
                        .map_or(0, crate::undo::estimate_hyperlink_bytes)
                        + p.after
                            .as_ref()
                            .map_or(0, crate::undo::estimate_hyperlink_bytes)
                })
                .sum::<usize>()
            + self.foreign_links.capacity() * size_of::<ForeignLinkChange>()
            + self
                .foreign_links
                .iter()
                .map(|p| {
                    p.before
                        .as_ref()
                        .map_or(0, crate::undo::estimate_hyperlink_bytes)
                        + p.after
                            .as_ref()
                            .map_or(0, crate::undo::estimate_hyperlink_bytes)
                })
                .sum::<usize>()
            + self.ignored_errors.capacity() * size_of::<ShiftPoint<bool>>()
            + self.declared_dynamic.capacity() * size_of::<ShiftPoint<bool>>()
            + self.cf.capacity() * size_of::<RuleChange<crate::cf::CfBlock>>()
            + self
                .cf
                .iter()
                .map(|r| {
                    crate::undo::estimate_cf_block_bytes(&r.before)
                        + crate::undo::estimate_cf_block_bytes(&r.after)
                })
                .sum::<usize>()
            + self.dv.capacity() * size_of::<RuleChange<DataValidation>>()
            + self
                .dv
                .iter()
                .map(|r| {
                    crate::undo::estimate_dv_bytes(&r.before)
                        + crate::undo::estimate_dv_bytes(&r.after)
                })
                .sum::<usize>()
            + self.target_cf.as_ref().map_or(0, |(a, b)| {
                crate::undo::estimate_cf_sheet_bytes(a) + crate::undo::estimate_cf_sheet_bytes(b)
            })
            + self.target_dv.as_ref().map_or(0, |(a, b)| {
                crate::undo::estimate_dv_slice_bytes(a) + crate::undo::estimate_dv_slice_bytes(b)
            })
            + self.table_calc_cols.capacity() * size_of::<TableCalcColChange>()
            + self
                .table_calc_cols
                .iter()
                .map(|t| t.table.len() + t.column.len() + t.before.len() + t.after.len())
                .sum::<usize>()
            + self.charts.capacity() * size_of::<ChartRefChange>()
            + self
                .charts
                .iter()
                .map(|c| c.before.estimated_bytes() + c.after.estimated_bytes())
                .sum::<usize>()
            + self.textbox_links.capacity() * size_of::<TextBoxLinkChange>()
            + self
                .textbox_links
                .iter()
                .map(|t| t.before.len() + t.after.len())
                .sum::<usize>()
            + self.sparklines.capacity() * size_of::<SparklinePointChange>()
            + self
                .sparklines
                .iter()
                .map(|s| {
                    s.before
                        .as_ref()
                        .map_or(0, crate::undo::estimate_sparkline_bytes)
                        + s.after
                            .as_ref()
                            .map_or(0, crate::undo::estimate_sparkline_bytes)
                })
                .sum::<usize>()
            + self.sources.capacity() * size_of::<SourceChange>()
            + self
                .sources
                .iter()
                .map(|s| s.name.len() + s.before.estimated_bytes() + s.after.estimated_bytes())
                .sum::<usize>()
            + self.names.capacity() * size_of::<NameChange>()
            + self
                .names
                .iter()
                .map(|n| n.name.len() + n.before.len() + n.after.len())
                .sum::<usize>();
        if total == 0 {
            total = size_of::<Self>();
        }
        total
    }

    fn entries(&self) -> usize {
        self.cells.len()
            + self.notes.len()
            + self.threads.len()
            + self.merges.len()
            + self.merge_history.extra_entries()
            + self.rich.len()
            + self.stationary_dynamic.len()
            + self.vm.len()
            + self.links.len()
            + self.foreign_links.len()
            + self.ignored_errors.len()
            + self.declared_dynamic.len()
            + self.cf.len()
            + self.dv.len()
            + usize::from(self.target_cf.is_some())
            + usize::from(self.target_dv.is_some())
            + self.table_calc_cols.len()
            + self.charts.len()
            + self.textbox_links.len()
            + self.sparklines.len()
            + self.sources.len()
            + self.names.len()
    }

    pub fn wire_valid(&self) -> bool {
        let max_sheet = crate::sync::MAX_SHEET_INDEX;
        let valid_name = |s: &String| !s.is_empty() && s.len() <= crate::sync::MAX_SHORT_TEXT;
        self.entries() <= MAX_ENTRIES
            && valid_rect(&self.rect)
            && self.sheet < max_sheet
            && self.sheet_names.len() <= max_sheet
            && self
                .sheet_names
                .iter()
                .all(|(i, n)| *i < max_sheet && valid_name(n))
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            && valid_style_palette(&self.style_palette)
            && self.cells.iter().all(|c| {
                c.sheet < max_sheet
                    && conditional_paste::valid_cell_with_palette(c, &self.style_palette, true)
            })
            && valid_changes(&self.notes, valid_note)
            && valid_changes(&self.threads, valid_thread)
            && valid_changes(&self.merges, |r, c, v| {
                valid_rect(v) && (v.0, v.1) == (r, c)
            })
            && self.merge_history.valid(self.merges.len())
            && valid_changes(&self.links, valid_link)
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.foreign_links.len());
                self.foreign_links.iter().all(|p| {
                    p.sheet < max_sheet
                        && p.sheet != self.sheet
                        && valid_point(p.row, p.col)
                        && p.before != p.after
                        && p.before.iter().chain(&p.after).all(|v| valid_link(p.row, p.col, v))
                        && seen.insert((p.sheet, p.row, p.col))
                })
            }
            && valid_changes(&self.rich, |_, _, _| true)
            && self.stationary_dynamic.windows(2).all(|w| w[0] < w[1])
            && self.stationary_dynamic.iter().all(|&i| self.cells.get(i as usize).is_some_and(|c| self.stationary_rewrite(c)))
            && native::valid(self.sheet, &self.vm, &self.cells, self.operation().moving_ray())
            && self
                .ignored_errors
                .iter()
                .all(|p| valid_point(p.row, p.col) && p.before != p.after)
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.declared_dynamic.len());
                self.declared_dynamic.iter().all(|p| {
                    valid_point(p.row, p.col)
                        && (p.before || p.after)
                        && seen.insert((p.row, p.col))
                })
            }
            && self.cf.iter().all(|c| {
                c.sheet < max_sheet
                    && c.before
                        .ranges
                        .iter()
                        .chain(&c.after.ranges)
                        .all(valid_rect)
            })
            && self.dv.iter().all(|c| {
                c.sheet < max_sheet
                    && c.before
                        .ranges
                        .iter()
                        .chain(&c.after.ranges)
                        .all(valid_rect)
            })
            && self.target_cf.as_ref().is_none_or(|(before, after)| {
                before != after
                    && self.cf.iter().all(|c| c.sheet != self.sheet)
                    && before
                        .blocks
                        .iter()
                        .chain(&after.blocks)
                        .all(|b| b.ranges.iter().all(valid_rect))
            })
            && self.target_dv.as_ref().is_none_or(|(before, after)| {
                before != after
                    && self.dv.iter().all(|c| c.sheet != self.sheet)
                    && before
                        .iter()
                        .chain(after)
                        .all(|d| d.ranges.iter().all(valid_rect))
            })
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.table_calc_cols.len());
                self.table_calc_cols.iter().all(|t| {
                    t.sheet < max_sheet
                        && valid_excel_label(&t.table)
                        && valid_excel_label(&t.column)
                        && t.before != t.after
                        && valid_name_formula(&t.before)
                        && valid_name_formula(&t.after)
                        && seen.insert((t.sheet, t.table.to_lowercase(), t.column.to_lowercase()))
                })
            }
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.charts.len());
                self.charts.iter().all(|c| {
                    c.sheet < max_sheet
                        && c.before != c.after
                        && c.before.part == c.after.part
                        && c.before.series.len() == c.after.series.len()
                        && c.before.valid()
                        && c.after.valid()
                        && seen.insert((c.sheet, c.index))
                })
            }
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.textbox_links.len());
                self.textbox_links.iter().all(|t| {
                    t.sheet < max_sheet
                        && t.before != t.after
                        && t.before.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
                        && t.after.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
                        && seen.insert((t.sheet, t.index))
                })
            }
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.sparklines.len());
                self.sparklines.iter().all(|p| {
                    p.sheet < max_sheet
                        && valid_point(p.row, p.col)
                        && p.before != p.after
                        && p.before
                            .iter()
                            .chain(&p.after)
                            .all(|sp| (sp.r, sp.c) == (p.row, p.col) && valid_sparkline(sp))
                        && seen.insert((p.sheet, p.row, p.col))
                })
            }
            && {
                let mut seen = std::collections::HashSet::with_capacity(self.names.len());
                self.names.iter().all(|n| {
                    valid_defined_name(&n.name, n.scope)
                        && n.before != n.after
                        && valid_name_formula(&n.before)
                        && valid_name_formula(&n.after)
                        && seen.insert((n.scope, n.name.as_str()))
                })
            }
            && self
                .sources
                .iter()
                .all(|s| valid_name(&s.name) && s.before.valid() && s.after.valid())
    }

    pub fn prepare(wb: &Workbook, sheet: usize, op: CellShift) -> Option<Self> {
        use crate::participant::CoordParticipant;

        op.preflight(wb, sheet).ok()?;
        // Clone every `CoordParticipant` subsystem needed to dry-run `CellShift`.
        let mut result = CoordParticipant::clone_workbook_for_cell_shift_dry_run(wb, sheet);
        if !op.apply(&mut result, sheet) {
            return None;
        }
        let rich = changes(&wb.sheets[sheet].rich, &result.sheets[sheet].rich);
        let vm = native::between(&wb.sheets[sheet], &result.sheets[sheet], op.moving_ray())?;
        // A shift can replace only the runs of two equal text values. Carry
        // their cell clocks as well so an optimistic later edit wins on replicas.
        let rich_keys: BTreeSet<_> = rich
            .iter()
            .map(|p| CellRef::new(p.row, p.col))
            .chain(vm.iter().filter(|p| p.before != p.after).map(|p| CellRef::new(p.row, p.col)))
            .collect();
        let fwd_tx = crate::transform::CoordTransform::from_cell_shift(sheet, &op);
        let declared_dynamic = {
            let a_dyn = &wb.sheets[sheet].declared_dynamic_formulas;
            let b_dyn = &result.sheets[sheet].declared_dynamic_formulas;
            if a_dyn.is_empty() && b_dyn.is_empty() {
                Vec::new()
            } else {
                let mut keys: BTreeSet<CellRef> = BTreeSet::new();
                keys.extend(a_dyn.iter().copied());
                keys.extend(b_dyn.iter().copied());
                keys.into_iter()
                    .filter_map(|k| {
                        let before = a_dyn.contains(&k);
                        let after = b_dyn.contains(&k);
                        (before != after || fwd_tx.map_cell(k.row, k.col) != Some((k.row, k.col)))
                            .then_some(ShiftPoint {
                                row: k.row,
                                col: k.col,
                                before,
                                after,
                            })
                    })
                    .collect()
            }
        };
        let mut patch = Self {
            sheet,
            sheet_names: Vec::new(),
            rect: op.rect,
            horizontal: op.direction == crate::cells::Shift::Horizontal,
            insert: op.insert,
            style_palette: Arc::default(),
            cells: Vec::new(),
            notes: Vec::new(),
            threads: Vec::new(),
            rich,
            vm,
            links: Vec::new(),
            foreign_links: Vec::new(),
            ignored_errors: Vec::new(),
            declared_dynamic,
            stationary_dynamic: Vec::new(),
            merges: Vec::new(),
            cf: Vec::new(),
            dv: Vec::new(),
            target_cf: None,
            target_dv: None,
            table_calc_cols: Vec::new(),
            charts: Vec::new(),
            textbox_links: Vec::new(),
            sparklines: Vec::new(),
            sources: Vec::new(),
            names: Vec::new(),
            merge_history: MergeHistory::default(),
        };
        for participant in CoordParticipant::ALL {
            patch.diff_participant(participant, wb, &result, sheet, &rich_keys)?;
        }
        patch.stationary_dynamic = patch.cells.iter().enumerate()
            .filter(|(_, c)| patch.stationary_rewrite(c)
                && wb.sheet(c.sheet).is_declared_dynamic_formula(c.row, c.col))
            .map(|(i, _)| i as u32).collect();
        patch.sheet_names = patch
            .referenced_sheets()
            .into_iter()
            .map(|idx| (idx, wb.sheets[idx].name.clone()))
            .collect();
        patch.can_install(wb).then_some(patch)
    }

    /// Exhaustive per-participant diff builder invoked by [`Self::prepare`].
    fn diff_participant(
        &mut self,
        participant: crate::participant::CoordParticipant,
        wb: &Workbook,
        result: &Workbook,
        sheet: usize,
        rich_keys: &BTreeSet<CellRef>,
    ) -> Option<()> {
        use crate::participant::CoordParticipant as P;
        let (a_target, b_target) = (&wb.sheets[sheet], &result.sheets[sheet]);
        match participant {
            P::CellsAndStyles => {
                let mut palette = ShiftStylePaletteBuilder::new();
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    let mut touched = CellJournal::default();
                    a.cells().diff_into_journal(b.cells(), &mut touched);
                    a.styles.diff_into_journal(&b.styles, &mut touched);
                    if idx == sheet {
                        if wb.calc_manual {
                            for key in crate::structural::CellShift::shifted_manual_results(
                                a.cells(),
                                b,
                                self.operation().moving_ray()?,
                            ) {
                                touched.insert(key);
                                if touched.len() > MAX_ENTRIES {
                                    return None;
                                }
                            }
                        }
                        for &key in rich_keys {
                            touched.insert(key);
                        }
                        for p in &self.declared_dynamic {
                            if p.before != p.after {
                                touched.insert(CellRef::new(p.row, p.col));
                            }
                        }
                    }
                    if touched.len() > MAX_ENTRIES {
                        return None;
                    }
                    let dyn_changed_keys: BTreeSet<CellRef> = if idx == sheet {
                        self.declared_dynamic
                            .iter()
                            .filter(|p| p.before != p.after)
                            .map(|p| CellRef::new(p.row, p.col))
                            .collect()
                    } else {
                        BTreeSet::new()
                    };
                    let mut coords: Vec<_> = touched.iter().collect();
                    coords.sort_unstable();
                    for key in coords {
                        let (row, col) = (key.row, key.col);
                        let (mut before, mut after) =
                            (ShiftValue::read(a, row, col), ShiftValue::read(b, row, col));
                        if wb.calc_manual {
                            before.carry_manual_result(a, row, col);
                            after.carry_manual_result(b, row, col);
                        }
                        let (old_id, new_id) =
                            (a.explicit_style_of(row, col), b.explicit_style_of(row, col));
                        if before == after
                            && old_id == new_id
                            && !(idx == sheet
                                && (rich_keys.contains(&key) || dyn_changed_keys.contains(&key)))
                        {
                            continue;
                        }
                        let old_idx = palette.intern_before(wb, old_id);
                        let new_idx = palette.intern_after(result, new_id);
                        match (old_idx, new_idx) {
                            (Some(bi), Some(ai)) => {
                                self.cells.push(ShiftCell {
                                    sheet: idx,
                                    row,
                                    col,
                                    before,
                                    after,
                                    before_style: None,
                                    after_style: None,
                                    before_extras: None,
                                    after_extras: None,
                                    before_style_idx: bi,
                                    after_style_idx: ai,
                                    palette_ref: ShiftStylePaletteRef::default(),
                                });
                            }
                            _ => {
                                let old_style = old_id.map(|id| wb.styles.get(id).clone());
                                let new_style = new_id.map(|id| result.styles.get(id).clone());
                                let extras = |book: &Workbook, id: Option<u16>| {
                                    id.map(|id| StyleExtras::read(book, id))
                                        .filter(|e| *e != StyleExtras::default())
                                };
                                self.cells.push(ShiftCell {
                                    sheet: idx,
                                    row,
                                    col,
                                    before,
                                    after,
                                    before_style: old_style,
                                    after_style: new_style,
                                    before_extras: extras(wb, old_id),
                                    after_extras: extras(result, new_id),
                                    before_style_idx: None,
                                    after_style_idx: None,
                                    palette_ref: ShiftStylePaletteRef::default(),
                                });
                            }
                        }
                    }
                }
                self.style_palette = palette.finish(&mut self.cells);
            }
            P::CellNotesAndThreads => {
                self.notes = changes(&a_target.notes, &b_target.notes);
                self.threads = changes(&a_target.threads, &b_target.threads);
            }
            P::RichAndHyperlinks => {
                // `self.rich` was pre-diffed so `CellsAndStyles` can carry cell clocks for rich-only diffs.
                self.links = changes(&a_target.hyperlinks, &b_target.hyperlinks);
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    if idx == sheet || a.hyperlinks == b.hyperlinks {
                        continue;
                    }
                    for pt in changes(&a.hyperlinks, &b.hyperlinks) {
                        self.foreign_links.push(ForeignLinkChange {
                            sheet: idx,
                            row: pt.row,
                            col: pt.col,
                            before: pt.before,
                            after: pt.after,
                        });
                    }
                }
            }
            P::Merges => {
                if a_target.merges != b_target.merges {
                    self.merges = changes(&merge_map(a_target), &merge_map(b_target));
                    self.merge_history =
                        MergeHistory::capture(&a_target.merges, &b_target.merges, &self.merges);
                }
            }
            P::ConditionalAndValidation => {
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    if idx == sheet && a.cf.blocks.len() != b.cf.blocks.len() {
                        self.target_cf = Some((a.cf.clone(), b.cf.clone()));
                    } else {
                        for (index, (old, new)) in a.cf.blocks.iter().zip(&b.cf.blocks).enumerate()
                        {
                            if old != new {
                                self.cf.push(RuleChange {
                                    sheet: idx,
                                    index,
                                    before: old.clone(),
                                    after: new.clone(),
                                });
                            }
                        }
                    }
                    if idx == sheet && a.dv.len() != b.dv.len() {
                        self.target_dv = Some((a.dv.clone(), b.dv.clone()));
                    } else {
                        for (index, (old, new)) in a.dv.iter().zip(&b.dv).enumerate() {
                            if old != new {
                                self.dv.push(RuleChange {
                                    sheet: idx,
                                    index,
                                    before: old.clone(),
                                    after: new.clone(),
                                });
                            }
                        }
                    }
                }
            }
            P::Charts => {
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    for (index, (old, new)) in a.charts.iter().zip(b.charts.iter()).enumerate() {
                        let before = ChartRefsSnapshot::read(old);
                        let after = ChartRefsSnapshot::read(new);
                        if before != after {
                            self.charts.push(ChartRefChange {
                                sheet: idx,
                                index,
                                before,
                                after,
                            });
                        }
                    }
                    for (index, (old, new)) in
                        a.textboxes.iter().zip(b.textboxes.iter()).enumerate()
                    {
                        if old.textlink != new.textlink {
                            self.textbox_links.push(TextBoxLinkChange {
                                sheet: idx,
                                index,
                                before: old.textlink.clone(),
                                after: new.textlink.clone(),
                            });
                        }
                    }
                }
            }
            P::Sparklines => {
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    if a.sparklines != b.sparklines {
                        let before_map = sparkline_map(a)?;
                        let after_map = sparkline_map(b)?;
                        for pt in changes(&before_map, &after_map) {
                            self.sparklines.push(SparklinePointChange {
                                sheet: idx,
                                row: pt.row,
                                col: pt.col,
                                before: pt.before,
                                after: pt.after,
                            });
                        }
                    }
                }
            }
            P::DefinedNames => {
                let mut name_counts: HashMap<(Option<usize>, &str), usize> =
                    HashMap::with_capacity(wb.names.len());
                for (name, scope, _) in &wb.names {
                    *name_counts.entry((*scope, name.as_str())).or_insert(0) += 1;
                }
                for ((name, scope, before), (_, _, after)) in wb.names.iter().zip(&result.names) {
                    if shared_name(name) && before != after {
                        if name_counts.get(&(*scope, name.as_str())).copied().unwrap_or(0) != 1 {
                            return None;
                        }
                        self.names.push(NameChange {
                            name: name.clone(),
                            scope: *scope,
                            before: before.clone(),
                            after: after.clone(),
                        });
                    }
                }
            }
            P::ExternalSources => {
                for (old, new) in wb.sources.iter().zip(&result.sources) {
                    if old != new {
                        self.sources.push(SourceChange {
                            name: old.name.clone(),
                            before: SourceGeometry::read(old),
                            after: SourceGeometry::read(new),
                        });
                    }
                }
            }
            P::IgnoredErrors => {
                if a_target.ignored_errors != b_target.ignored_errors {
                    let mut keys: BTreeSet<(u32, u32)> = BTreeSet::new();
                    keys.extend(a_target.ignored_errors.iter().copied());
                    keys.extend(b_target.ignored_errors.iter().copied());
                    self.ignored_errors = keys
                        .into_iter()
                        .filter_map(|(row, col)| {
                            let before = a_target.ignored_errors.contains(&(row, col));
                            let after = b_target.ignored_errors.contains(&(row, col));
                            (before != after).then_some(ShiftPoint {
                                row,
                                col,
                                before,
                                after,
                            })
                        })
                        .collect();
                }
            }
            P::Tables => {
                for (idx, (a, b)) in wb.sheets.iter().zip(&result.sheets).enumerate() {
                    for (ta, tb) in a.tables.iter().zip(&b.tables) {
                        if ta.calculated_columns == tb.calculated_columns {
                            continue;
                        }
                        for col in &ta.columns {
                            if let (Some(before), Some(after)) = (
                                ta.calculated_columns.get(col),
                                tb.calculated_columns.get(col),
                            ) && before != after
                            {
                                self.table_calc_cols.push(TableCalcColChange {
                                    sheet: idx,
                                    table: ta.name.clone(),
                                    column: col.clone(),
                                    before: before.clone(),
                                    after: after.clone(),
                                });
                            }
                        }
                    }
                }
            }
            P::Pivots
            | P::ArraysAndSpills
            | P::AutoFilter
            | P::ScenariosAndProtectedRanges
            | P::LayoutAndPage => {}
        }
        Some(())
    }

    /// Recompute on the authoritative document before accepting a guest's first request.
    pub fn validate_forward(&self, wb: &Workbook) -> bool {
        self.canonical_forward(wb).is_some()
    }

    /// A guest may lack the host's private source configuration, names, or base-file charts.
    /// Derive those changes on the host, and verify every other field byte-for-byte.
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        self.canonical_forward_for_room(wb, true).ok()
    }

    /// A previous-generation sender cannot advertise fields it never wrote.
    /// Check what the host actually needs, before comparing the two payloads.
    pub fn canonical_forward_for_room(
        &self,
        wb: &Workbook,
        native_shift: bool,
    ) -> Result<Self, ShiftRequestError> {
        use ShiftRequestError::{Changed, NeedsUpgrade};
        if !self.wire_valid() {
            return Err(Changed);
        }
        let mut canonical = Self::prepare(wb, self.sheet, self.operation()).ok_or(Changed)?;
        if !native_shift && canonical.needs_native_shift() {
            return Err(NeedsUpgrade);
        }
        let host_sources: HashMap<_, _> = canonical.sources.iter().map(|s| (&s.name, s)).collect();
        if self.sources.len() > host_sources.len()
            || self
                .sources
                .iter()
                .any(|s| host_sources.get(&s.name) != Some(&s))
        {
            return Err(Changed);
        }
        // A guest joining without the base file may only know a subset of names or charts.
        let host_names: HashMap<_, _> = canonical
            .names
            .iter()
            .map(|n| ((n.scope, &n.name), n))
            .collect();
        if self.names.len() > host_names.len()
            || self
                .names
                .iter()
                .any(|n| host_names.get(&(n.scope, &n.name)) != Some(&n))
        {
            return Err(Changed);
        }
        let host_charts: HashMap<_, _> = canonical
            .charts
            .iter()
            .map(|c| ((c.sheet, c.index), c))
            .collect();
        if self.charts.len() > host_charts.len()
            || self
                .charts
                .iter()
                .any(|c| {
                    host_charts.get(&(c.sheet, c.index)).is_none_or(|host| !c.is_known_part_of(host))
                })
        {
            return Err(Changed);
        }
        let host_tb_links: HashMap<_, _> = canonical
            .textbox_links
            .iter()
            .map(|t| ((t.sheet, t.index), t))
            .collect();
        if self.textbox_links.len() > host_tb_links.len()
            || self
                .textbox_links
                .iter()
                .any(|t| host_tb_links.get(&(t.sheet, t.index)) != Some(&t))
        {
            return Err(Changed);
        }
        let expected_sheet_names = self
            .referenced_sheets()
            .into_iter()
            .map(|idx| wb.sheets.get(idx).map(|s| (idx, s.name.clone())))
            .collect::<Option<Vec<_>>>().ok_or(Changed)?;
        let sheet_names = std::mem::replace(&mut canonical.sheet_names, expected_sheet_names);
        let names = std::mem::replace(&mut canonical.names, self.names.clone());
        let sources = std::mem::replace(&mut canonical.sources, self.sources.clone());
        let charts = std::mem::replace(&mut canonical.charts, self.charts.clone());
        let textbox_links =
            std::mem::replace(&mut canonical.textbox_links, self.textbox_links.clone());
        // Cell equality resolves both palettes, including extensions. The
        // order of the palette itself has no bearing on the request.
        let palette = std::mem::replace(&mut canonical.style_palette, self.style_palette.clone());
        if canonical != *self {
            return Err(Changed);
        }
        canonical.style_palette = palette;
        canonical.sheet_names = sheet_names;
        canonical.sources = sources;
        canonical.names = names;
        canonical.charts = charts;
        canonical.textbox_links = textbox_links;
        Ok(canonical)
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && wb.sheets.get(self.sheet).is_some()
            && self
                .sheet_names
                .iter()
                .all(|(i, n)| wb.sheets.get(*i).is_some_and(|s| s.name == *n))
            && self.names.iter().all(|n| n.scope.is_none_or(|i| i < wb.sheets.len()))
            && self.cells.iter().all(|c| {
                wb.sheets.get(c.sheet).is_some()
                    && c.row < crate::sync::MAX_ROWS
                    && c.col < crate::sync::MAX_COLS
            })
            && self.cf.iter().all(|c| {
                wb.sheets
                    .get(c.sheet)
                    .and_then(|s| s.cf.blocks.get(c.index))
                    .is_some()
            })
            && self.dv.iter().all(|c| {
                wb.sheets
                    .get(c.sheet)
                    .and_then(|s| s.dv.get(c.index))
                    .is_some()
            })
            && self.charts.iter().all(|c| {
                wb.sheets.get(c.sheet).is_some_and(|s| {
                    s.charts.get(c.index).is_none_or(|ch| {
                        (ch.part.is_empty() || c.before.part.is_empty() || ch.part == c.before.part)
                            && ch.series.len() == c.before.series.len()
                    })
                })
            })
            && self
                .textbox_links
                .iter()
                .all(|t| wb.sheets.get(t.sheet).is_some())
            && self
                .sparklines
                .iter()
                .all(|p| wb.sheets.get(p.sheet).is_some())
            && self
                .foreign_links
                .iter()
                .all(|p| wb.sheets.get(p.sheet).is_some())
            && self.table_calc_cols.iter().all(|t| {
                wb.sheets
                    .get(t.sheet)
                    .and_then(|s| s.tables.iter().find(|tb| tb.name == t.table))
                    .is_some_and(|tb| tb.calculated_columns.contains_key(&t.column))
            })
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches_document(wb, forward, false)
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches_document(wb, forward, true)
    }

    fn effective_operation(&self, forward: bool) -> CellShift {
        let direction = if self.horizontal {
            crate::cells::Shift::Horizontal
        } else {
            crate::cells::Shift::Vertical
        };
        CellShift::new(self.rect, direction, self.insert == forward)
    }

    fn merges_complete(&self, sheet: &Sheet, effective_op: CellShift, forward: bool) -> bool {
        let Some(mut expected) = effective_op.shifted_merges(&sheet.merges) else {
            return false;
        };
        let mut actual_merges = sheet.merges.clone();
        self.merge_history
            .install_merges(&mut actual_merges, &self.merges, forward);
        let mut actual = actual_merges.to_vec();
        expected.sort_unstable();
        actual.sort_unstable();
        if self.insert || forward {
            return expected == actual;
        }
        // Undoing a delete (`!self.insert && !forward`): `actual` must contain
        // `expected` plus only deleted merges restored wholly inside `self.rect`.
        let (r1, c1, r2, c2) = self.rect;
        let inside_deleted_rect = |m: Rect| m.0 >= r1 && m.2 <= r2 && m.1 >= c1 && m.3 <= c2;
        let mut ei = 0;
        for m in actual {
            if ei < expected.len() && expected[ei] == m {
                ei += 1;
            } else if !inside_deleted_rect(m) {
                return false;
            }
        }
        ei == expected.len()
    }

    fn matches_document(&self, wb: &Workbook, forward: bool, allow_missing_sources: bool) -> bool {
        use crate::participant::CoordParticipant;

        if !self.can_install(wb) {
            return false;
        }
        let sheet = &wb.sheets[self.sheet];
        let effective_op = self.effective_operation(forward);
        if effective_op.preflight_merges(sheet).is_err()
            || effective_op.preflight_objects(wb, self.sheet).is_err()
        {
            return false;
        }
        let rich_changes: BTreeSet<_> = self.rich.iter().map(|p| (p.row, p.col)).collect();
        let eff_transform =
            crate::transform::CoordTransform::from_cell_shift(self.sheet, &effective_op);
        CoordParticipant::ALL.iter().all(|&participant| {
            self.verify_participant(
                participant,
                wb,
                forward,
                allow_missing_sources,
                &eff_transform,
                effective_op,
                &rich_changes,
            )
        })
    }

    /// The recorded shift lists every formula it rewrote. An unlisted formula that the same shift
    /// would rewrite now was written later, and replaying the list would leave it reading
    /// another cell.
    fn has_late_formula_reference(&self, wb: &Workbook) -> bool {
        let recorded = crate::transform::CoordTransform::from_cell_shift(
            self.sheet,
            &self.effective_operation(true),
        );
        let listed: std::collections::HashSet<(usize, u32, u32)> =
            self.cells.iter().map(|c| (c.sheet, c.row, c.col)).collect();
        let target = wb.sheets[self.sheet].name.as_str();
        wb.sheets.iter().enumerate().any(|(si, sh)| {
            sh.formula_cells().any(|(at, view)| {
                view.formula_ref().is_some_and(|formula| {
                    let text = formula.as_cow();
                    recorded.formula_may_be_affected(&text)
                        && !listed.contains(&(si, at.row, at.col))
                        && recorded.rewrite_formula(&text, target, &sh.name) != *text
                })
            })
        })
    }

    /// Exhaustive per-participant CAS check invoked by [`Self::matches_document`].
    #[allow(clippy::too_many_arguments)]
    fn verify_participant(
        &self,
        participant: crate::participant::CoordParticipant,
        wb: &Workbook,
        forward: bool,
        allow_missing_sources: bool,
        eff_transform: &crate::transform::CoordTransform,
        effective_op: CellShift,
        rich_changes: &BTreeSet<(u32, u32)>,
    ) -> bool {
        use crate::participant::CoordParticipant as P;
        let sheet = &wb.sheets[self.sheet];
        match participant {
            P::CellsAndStyles => {
                let cells_ok = self.cells.iter().enumerate().all(|(index,c)| {
                    let sh = &wb.sheets[c.sheet];
                    if self.stationary_rewrite(c)
                        && sh.is_declared_dynamic_formula(c.row, c.col)
                            != self
                                .stationary_dynamic
                                .binary_search(&(index as u32))
                                .is_ok()
                    {
                        return false;
                    }
                    let id = sh.explicit_style_of(c.row, c.col);
                    let extras = id
                        .map(|id| StyleExtras::read(wb, id))
                        .filter(|e| *e != StyleExtras::default());
                    let new_rich = c.before != c.after
                        && sh.rich.contains_key(&(c.row, c.col))
                        && (c.sheet != self.sheet || !rich_changes.contains(&(c.row, c.col)));
                    let (exp_st, exp_ex) = c.resolve_style(!forward, &self.style_palette);
                    !new_rich
                        && ShiftValue::read(sh, c.row, c.col).same_authored(pick(&c.before, &c.after, !forward))
                        && id.map(|i| wb.styles.get(i)) == exp_st
                        && extras.as_ref() == exp_ex
                });
                if !cells_ok {
                    return false;
                }
                if !self.declared_dynamic.iter().all(|p| {
                    sheet
                        .declared_dynamic_formulas
                        .contains(&CellRef::new(p.row, p.col))
                        == *pick(&p.before, &p.after, !forward)
                }) {
                    return false;
                }
                let listed_dyn: BTreeSet<_> = self
                    .declared_dynamic
                    .iter()
                    .map(|p| (p.row, p.col))
                    .collect();
                !sheet.declared_dynamic_formulas.iter().any(|k| {
                    !listed_dyn.contains(&(k.row, k.col))
                        && eff_transform.map_cell(k.row, k.col) != Some((k.row, k.col))
                }) && !self.has_late_formula_reference(wb)
            }
            P::CellNotesAndThreads => {
                if !map_matches(&sheet.notes, &self.notes, forward)
                    || !map_matches(&sheet.threads, &self.threads, forward)
                {
                    return false;
                }
                let listed_notes: BTreeSet<_> =
                    self.notes.iter().map(|p| (p.row, p.col)).collect();
                if sheet.notes.keys().any(|k| {
                    !listed_notes.contains(&(k.row, k.col))
                        && eff_transform.map_cell(k.row, k.col) != Some((k.row, k.col))
                }) {
                    return false;
                }
                let listed_threads: BTreeSet<_> =
                    self.threads.iter().map(|p| (p.row, p.col)).collect();
                !sheet.threads.keys().any(|k| {
                    !listed_threads.contains(&(k.row, k.col))
                        && eff_transform.map_cell(k.row, k.col) != Some((k.row, k.col))
                })
            }
            P::RichAndHyperlinks => {
                if !map_matches(&sheet.rich, &self.rich, forward)
                    || !native::matches(sheet, &self.vm, forward, effective_op.moving_ray())
                    || !map_matches(&sheet.hyperlinks, &self.links, forward)
                {
                    return false;
                }
                let inverse = crate::transform::CoordTransform::from_cell_shift(
                    self.sheet,
                    &self.effective_operation(!forward),
                );
                let listed_rich: BTreeMap<_, _> =
                    self.rich.iter().map(|p| ((p.row, p.col), p)).collect();
                if sheet.rich.iter().any(|(&pos, runs)| {
                    !listed_rich.contains_key(&pos)
                        && !unlisted_entry_moves_with_shift(
                            pos,
                            runs,
                            eff_transform,
                            &inverse,
                            |p| sheet.rich.get(&p).cloned(),
                            |p| replayed_value(&listed_rich, &sheet.rich, p, forward),
                        )
                }) {
                    return false;
                }
                // Reject if a late-added target hyperlink outside `self.links` sits in the
                // moving ray or has an internal location affected (shifted, deleted, or
                // band-crossing) by this shift.
                let listed_links: BTreeMap<_, _> =
                    self.links.iter().map(|p| ((p.row, p.col), p)).collect();
                if sheet.hyperlinks.iter().any(|(&(r, c), link)| {
                    if listed_links.contains_key(&(r, c)) {
                        return false;
                    }
                    if !link.location.is_empty()
                        && crate::transform::internal_link_location_affected(
                            &link.location,
                            &sheet.name,
                            eff_transform,
                        )
                    {
                        return true;
                    }
                    let link_rect = link.rect((r, c));
                    let mapped = eff_transform.map_rect(link_rect);
                    if mapped == Some(link_rect) {
                        return false;
                    }
                    // A rectangle that is split rather than moved or deleted cannot be replayed.
                    (mapped.is_none() && eff_transform.map_cell(r, c).is_some())
                        || !unlisted_entry_moves_with_shift(
                            (r, c),
                            link,
                            eff_transform,
                            &inverse,
                            |p| sheet.hyperlinks.get(&p).cloned(),
                            |p| replayed_value(&listed_links, &sheet.hyperlinks, p, forward),
                        )
                }) {
                    return false;
                }
                if !self.foreign_links.iter().all(|p| {
                    wb.sheets[p.sheet].hyperlinks.get(&(p.row, p.col))
                        == pick(&p.before, &p.after, !forward).as_ref()
                }) {
                    return false;
                }
                let listed_foreign_links: BTreeSet<_> = self
                    .foreign_links
                    .iter()
                    .map(|p| (p.sheet, p.row, p.col))
                    .collect();
                let target_name = sheet.name.as_str();
                for (si, sh) in wb.sheets.iter().enumerate() {
                    if si == self.sheet {
                        continue;
                    }
                    if sh.hyperlinks.iter().any(|(&(r, c), link)| {
                        !listed_foreign_links.contains(&(si, r, c))
                            && !link.external
                            && link.target.is_empty()
                            && !link.location.is_empty()
                            && crate::transform::internal_link_location_affected_for_target(
                                &link.location,
                                target_name,
                                false,
                                eff_transform,
                            )
                    }) {
                        return false;
                    }
                }
                true
            }
            P::Merges => {
                self.merge_history.matches(sheet, &self.merges, forward)
                    && self.merges_complete(sheet, effective_op, forward)
            }
            P::ConditionalAndValidation => {
                if self
                    .target_cf
                    .as_ref()
                    .is_some_and(|(b, a)| sheet.cf != *pick(b, a, !forward))
                    || self
                        .target_dv
                        .as_ref()
                        .is_some_and(|(b, a)| sheet.dv != *pick(b, a, !forward))
                {
                    return false;
                }
                if !self.cf.iter().all(|c| {
                    wb.sheets[c.sheet].cf.blocks[c.index] == *pick(&c.before, &c.after, !forward)
                }) || !self.dv.iter().all(|c| {
                    wb.sheets[c.sheet].dv[c.index] == *pick(&c.before, &c.after, !forward)
                }) {
                    return false;
                }
                // The recorded shift left every unlisted rule alone. One it would change now
                // was added later. The inverse is no test: it clips `A5:A1048576` after an insert.
                let recorded_op = self.effective_operation(true);
                let recorded =
                    crate::transform::CoordTransform::from_cell_shift(self.sheet, &recorded_op);
                let listed_cf: BTreeSet<_> = self.cf.iter().map(|c| (c.sheet, c.index)).collect();
                let listed_dv: BTreeSet<_> = self.dv.iter().map(|c| (c.sheet, c.index)).collect();
                let target_name = wb.sheets[self.sheet].name.as_str();
                for (si, sh) in wb.sheets.iter().enumerate() {
                    let own_name = sh.name.as_str();
                    for (bi, blk) in sh.cf.blocks.iter().enumerate() {
                        // A whole-list snapshot of the target sheet was compared above.
                        if (si == self.sheet && self.target_cf.is_some())
                            || listed_cf.contains(&(si, bi))
                        {
                            continue;
                        }
                        if si == self.sheet && recorded_op.moves_rule_ranges(&blk.ranges) {
                            return false;
                        }
                        if blk.rules.iter().any(|rule| {
                            let mut probe = rule.kind.clone();
                            probe.rewrite_formulas(|f| {
                                if recorded.formula_may_be_affected(f) {
                                    recorded.rewrite_formula(f, target_name, own_name)
                                } else {
                                    f.to_owned()
                                }
                            })
                        }) {
                            return false;
                        }
                    }
                    for (di, dv) in sh.dv.iter().enumerate() {
                        if (si == self.sheet && self.target_dv.is_some())
                            || listed_dv.contains(&(si, di))
                        {
                            continue;
                        }
                        if si == self.sheet && recorded_op.moves_rule_ranges(&dv.ranges) {
                            return false;
                        }
                        let f_affected = |f: &str| {
                            !f.is_empty()
                                && recorded.formula_may_be_affected(f)
                                && recorded.rewrite_formula(f, target_name, own_name) != f
                        };
                        if f_affected(&dv.f1) || f_affected(&dv.f2) {
                            return false;
                        }
                    }
                }
                true
            }
            P::Charts => self.charts_match(wb, forward, allow_missing_sources, eff_transform),
            P::Sparklines => self.sparklines_match(wb, forward, eff_transform),
            P::DefinedNames => self.names_match(wb, forward, allow_missing_sources),
            P::ExternalSources => self.source_baseline_matches(wb, forward, allow_missing_sources),
            P::IgnoredErrors => {
                if !self
                    .ignored_errors
                    .iter()
                    .all(|p| {
                        sheet.ignored_errors.contains(&(p.row, p.col))
                            == *pick(&p.before, &p.after, !forward)
                    })
                {
                    return false;
                }
                let inverse = crate::transform::CoordTransform::from_cell_shift(
                    self.sheet,
                    &self.effective_operation(!forward),
                );
                let listed: BTreeMap<_, _> =
                    self.ignored_errors.iter().map(|p| ((p.row, p.col), p)).collect();
                let live = |p| sheet.ignored_errors.contains(&p).then_some(());
                sheet.ignored_errors.iter().all(|&pos| {
                    listed.contains_key(&pos)
                        || unlisted_entry_moves_with_shift(
                            pos,
                            &(),
                            eff_transform,
                            &inverse,
                            live,
                            |p| {
                                listed.get(&p).map_or_else(
                                    || live(p),
                                    |i| pick(&i.before, &i.after, forward).then_some(()),
                                )
                            },
                        )
                })
            }
            P::Tables => {
                let mut listed: std::collections::HashSet<(usize, &str, &str)> =
                    std::collections::HashSet::with_capacity(self.table_calc_cols.len());
                for t in &self.table_calc_cols {
                    let expected = pick(&t.before, &t.after, !forward);
                    let live = wb.sheets[t.sheet]
                        .tables
                        .iter()
                        .find(|tb| tb.name == t.table)
                        .and_then(|tb| tb.calculated_columns.get(&t.column));
                    if live != Some(expected) {
                        return false;
                    }
                    listed.insert((t.sheet, t.table.as_str(), t.column.as_str()));
                }
                let recorded = crate::transform::CoordTransform::from_cell_shift(
                    self.sheet,
                    &self.effective_operation(true),
                );
                let target_name = wb.sheets[self.sheet].name.as_str();
                for (si, sh) in wb.sheets.iter().enumerate() {
                    let own_name = sh.name.as_str();
                    for tb in &sh.tables {
                        for (col, formula) in &tb.calculated_columns {
                            if listed.contains(&(si, tb.name.as_str(), col.as_str())) {
                                continue;
                            }
                            if recorded.formula_may_be_affected(formula)
                                && recorded.rewrite_formula(formula, target_name, own_name)
                                    != *formula
                            {
                                return false;
                            }
                        }
                    }
                }
                true
            }
            P::Pivots
            | P::ArraysAndSpills
            | P::AutoFilter
            | P::ScenariosAndProtectedRanges
            | P::LayoutAndPage => true,
        }
    }

    fn charts_match(
        &self,
        wb: &Workbook,
        forward: bool,
        allow_missing: bool,
        eff_transform: &crate::transform::CoordTransform,
    ) -> bool {
        let target_name = wb.sheets[self.sheet].name.as_str();
        for c in &self.charts {
            let expected = pick(&c.before, &c.after, !forward);
            match wb.sheets[c.sheet].charts.get(c.index) {
                Some(ch) => {
                    if !expected.matches_chart(ch) {
                        return false;
                    }
                }
                None => {
                    if !allow_missing {
                        return false;
                    }
                }
            }
        }
        let listed_charts: BTreeSet<_> = self.charts.iter().map(|c| (c.sheet, c.index)).collect();
        for (si, sh) in wb.sheets.iter().enumerate() {
            let own_name = sh.name.as_str();
            for (ci, ch) in sh.charts.iter().enumerate() {
                if listed_charts.contains(&(si, ci)) {
                    continue;
                }
                let ref_changes = |r: &str| {
                    !r.is_empty()
                        && eff_transform.formula_may_be_affected(r)
                        && eff_transform.rewrite_formula(r, target_name, own_name) != r
                };
                if ref_changes(&ch.source_range)
                    || ref_changes(&ch.title_ref)
                    || ref_changes(&ch.x_axis.title_ref)
                    || ref_changes(&ch.y_axis.title_ref)
                    || ref_changes(&ch.y2_axis.title_ref)
                    || ch.extra_refs.iter().any(|r| ref_changes(r))
                    || ch.series.iter().any(|s| {
                        [&s.name_ref, &s.cat_ref, &s.val_ref, &s.size_ref]
                            .into_iter()
                            .any(|r| ref_changes(r))
                            || s.raw_custom_err_bars.iter().any(|raw| {
                                crate::charts::extract_xml_fragment_formulas(raw, "numRef")
                                    .iter()
                                    .any(|f| ref_changes(f))
                            })
                            || (!s.raw_ser_ext.is_empty()
                                && s.raw_ser_ext.contains("datalabelsRange")
                                && crate::charts::extract_xml_fragment_formulas(
                                    &s.raw_ser_ext,
                                    "datalabelsRange",
                                )
                                .iter()
                                .any(|f| ref_changes(f)))
                    })
                {
                    return false;
                }
            }
        }
        for t in &self.textbox_links {
            let expected = pick(&t.before, &t.after, !forward);
            match wb.sheets[t.sheet].textboxes.get(t.index) {
                Some(tb) => {
                    if tb.textlink != *expected {
                        return false;
                    }
                }
                None => {
                    if !allow_missing {
                        return false;
                    }
                }
            }
        }
        let listed_tbs: BTreeSet<_> = self
            .textbox_links
            .iter()
            .map(|t| (t.sheet, t.index))
            .collect();
        for (si, sh) in wb.sheets.iter().enumerate() {
            let own_name = sh.name.as_str();
            for (ti, tb) in sh.textboxes.iter().enumerate() {
                if listed_tbs.contains(&(si, ti)) || tb.textlink.is_empty() {
                    continue;
                }
                if eff_transform.formula_may_be_affected(&tb.textlink)
                    && eff_transform.rewrite_formula(&tb.textlink, target_name, own_name)
                        != tb.textlink
                {
                    return false;
                }
            }
        }
        true
    }

    fn sparklines_match(
        &self,
        wb: &Workbook,
        forward: bool,
        eff_transform: &crate::transform::CoordTransform,
    ) -> bool {
        let target_name = wb.sheets[self.sheet].name.as_str();
        // Keep listed entries after a match so a second live sparkline at the
        // same coordinate is a conflict, even if its value happens to match.
        let mut listed = HashMap::with_capacity(self.sparklines.len());
        for p in &self.sparklines {
            #[cfg(test)]
            m5p2b_history::visit();
            let expected = pick(&p.before, &p.after, !forward).as_ref();
            if listed.insert((p.sheet, p.row, p.col), (expected, false)).is_some() {
                return false;
            }
        }
        for (si, sh) in wb.sheets.iter().enumerate() {
            for sp in &sh.sparklines {
                #[cfg(test)]
                m5p2b_history::visit();
                if let Some((expected, seen)) = listed.get_mut(&(si, sp.r, sp.c)) {
                    if *seen || *expected != Some(sp) {
                        return false;
                    }
                    *seen = true;
                    continue;
                }
                if si == self.sheet && eff_transform.map_cell(sp.r, sp.c) != Some((sp.r, sp.c)) {
                    return false;
                }
                let targets_sheet = (si == self.sheet && sp.source_sheet.is_none())
                    || sp
                        .source_sheet
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target_name));
                if targets_sheet
                    && eff_transform.rect_changes(crate::participant::norm_rect(sp.rect))
                {
                    return false;
                }
            }
        }
        listed.values().all(|(expected, seen)| expected.is_none() || *seen)
    }

    fn names_match(&self, wb: &Workbook, forward: bool, allow_missing: bool) -> bool {
        let mut expected: HashMap<_, _> = self
            .names
            .iter()
            .map(|n| ((n.scope, n.name.as_str()), n))
            .collect();
        let mut matched = std::collections::HashSet::with_capacity(expected.len());
        let mut shift = self.operation().reference_shift();
        shift.target_sheet.clone_from(&wb.sheets[self.sheet].name);
        if !forward {
            shift.delete = !shift.delete;
        }
        for (name, scope, text) in &wb.names {
            let key = (*scope, name.as_str());
            if matched.contains(&key) {
                return false;
            }
            if let Some(delta) = expected.remove(&key) {
                if text != pick(&delta.before, &delta.after, !forward) {
                    return false;
                }
                matched.insert(key);
            } else if shared_name(name) {
                shift.own_sheet.clear();
                if let Some(sh) = scope.and_then(|i| wb.sheets.get(i)) {
                    shift.own_sheet.push_str(&sh.name);
                }
                if crate::refs::rewrite(text, &shift) != *text {
                    return false;
                }
            }
        }
        allow_missing || expected.is_empty()
    }

    fn source_baseline_matches(&self, wb: &Workbook, forward: bool, allow_missing: bool) -> bool {
        if wb.sources.is_empty() && self.sources.is_empty() {
            return true;
        }
        let mut existing: HashMap<_, _> =
            self.sources.iter().map(|s| (s.name.as_str(), s)).collect();
        let mut shift = self.operation().reference_shift();
        if !forward {
            shift.delete = !shift.delete;
        }
        for src in &wb.sources {
            if let Some(change) = existing.remove(src.name.as_str()) {
                if SourceGeometry::read(src) != *pick(&change.before, &change.after, !forward) {
                    return false;
                }
            } else {
                // A new binding in a band being replayed has no reversible
                // delta. Reject the entire transaction if its anchor would move.
                let mut moved = src.clone();
                crate::external::remap_source_slice(
                    std::slice::from_mut(&mut moved),
                    &wb.sheets[self.sheet].name,
                    wb.sheets.len() == 1,
                    shift.axis,
                    shift.row_filter.or(shift.col_filter),
                    |a, b| shift.map_range(a, b),
                );
                if moved != *src {
                    return false;
                }
            }
        }
        allow_missing || existing.is_empty()
    }

    /// Whether replaying this patch decides the error flag of a cell on the target sheet.
    pub fn sets_ignored_error(&self, row: u32, col: u32) -> bool {
        self.ignored_errors.iter().any(|p| (p.row, p.col) == (row, col))
    }

    /// Apply a winning write. References on other sheets and outside the moving
    /// band change text in place. Their declarations do not move with the ray.
    /// The moving target's declarations are replayed by replay_metadata_for_cells.
    pub fn install_cell_input(
        &self,
        sh: &mut Sheet,
        c: &ShiftCell,
        next: Cell,
        carries_results: bool,
    ) -> bool {
        if sh.get(c.row, c.col).map_or_else(
            || next.is_blank(),
            |old| {
                old.same_input(&next)
                    && (!carries_results || next.formula.is_none() || old.value == next.value)
            },
        ) {
            return false;
        }
        let moves = c.sheet == self.sheet
            && self
                .operation()
                .moving_ray()
                .is_some_and(|(r1, c1, r2, c2)| {
                    (r1..=r2).contains(&c.row) && (c1..=c2).contains(&c.col)
                });
        let keep = !moves
            && c.before.formula.is_some()
            && c.after.formula.is_some()
            && sh.is_declared_dynamic_formula(c.row, c.col);
        sh.set(c.row, c.col, next);
        if keep {
            sh.set_dynamic_formula_declaration(c.row, c.col, true);
        }
        true
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    /// Apply an accepted transaction on a replica, regardless of locally cached inputs.
    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let carries_results = self.carries_formula_values();
        let mut interned_palette = vec![None; self.style_palette.len()];
        for c in &self.cells {
            let sh = &mut wb.sheets[c.sheet];
            let desired = pick(&c.before, &c.after, forward);
            self.install_cell_input(sh, c, desired.to_cell(), carries_results);
            c.apply_style_with_palette(wb, forward, &self.style_palette, Some(&mut interned_palette));
        }
        self.replay_metadata(wb, forward)
    }

    /// Apply just the accepted metadata and invalidate coordinate-sensitive work.
    pub fn replay_metadata(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.replay_metadata_for_cells(wb, forward, |_, _| true)
    }

    /// A newer local value takes its own formatting runs with it. Other metadata,
    /// such as comments, is independent of the value's last-writer timestamp.
    pub fn replay_metadata_for_cells(
        &self,
        wb: &mut Workbook,
        forward: bool,
        accepts_rich: impl Fn(u32, u32) -> bool,
    ) -> bool {
        use crate::participant::CoordParticipant;

        if !self.can_install(wb) {
            return false;
        }
        for participant in CoordParticipant::ALL {
            self.replay_participant_metadata(participant, wb, forward, &accepts_rich);
        }
        wb.sheets[self.sheet].coordinates_shifted();
        wb.bump_coord_epoch();
        wb.dirty = true;
        true
    }

    /// Exhaustive per-participant metadata replay invoked by [`Self::replay_metadata_for_cells`].
    fn replay_participant_metadata(
        &self,
        participant: crate::participant::CoordParticipant,
        wb: &mut Workbook,
        forward: bool,
        accepts_rich: &impl Fn(u32, u32) -> bool,
    ) {
        use crate::participant::CoordParticipant as P;
        match participant {
            // Cell values and styles are applied by `apply_committed` (or live LWW clocks on replicas).
            // Reinstall `declared_dynamic_formulas` after cell writes (`Sheet::set` clears them).
            P::CellsAndStyles => {
                if !self.declared_dynamic.is_empty() {
                    let sh = &mut wb.sheets[self.sheet];
                    for p in self.declared_dynamic.iter().filter(|p| accepts_rich(p.row, p.col)) {
                        sh.set_dynamic_formula_declaration(
                            p.row,
                            p.col,
                            *pick(&p.before, &p.after, forward),
                        );
                    }
                }
            }
            P::CellNotesAndThreads => {
                let sh = &mut wb.sheets[self.sheet];
                if !self.notes.is_empty() {
                    apply_map(&mut sh.notes, &self.notes, forward);
                    sh.notes_dirty = true;
                }
                if !self.threads.is_empty() {
                    apply_map(&mut sh.threads, &self.threads, forward);
                    sh.threads_dirty = true;
                }
            }
            P::RichAndHyperlinks => {
                let sh = &mut wb.sheets[self.sheet];
                native::install(sh, &self.vm, forward, accepts_rich);
                for p in self.rich.iter().filter(|p| accepts_rich(p.row, p.col)) {
                    apply_map(&mut sh.rich, std::slice::from_ref(p), forward);
                    sh.rich_dirty = true;
                }
                if !self.links.is_empty() {
                    apply_map(&mut sh.hyperlinks, &self.links, forward);
                    sh.hyperlinks_dirty = true;
                }
                for p in &self.foreign_links {
                    let foreign = &mut wb.sheets[p.sheet];
                    match pick(&p.before, &p.after, forward) {
                        Some(link) => {
                            foreign.hyperlinks.insert((p.row, p.col), link.clone());
                        }
                        None => {
                            foreign.hyperlinks.remove_if_present(&(p.row, p.col));
                        }
                    }
                    foreign.hyperlinks_dirty = true;
                }
            }
            P::Merges => {
                let sh = &mut wb.sheets[self.sheet];
                self.merge_history.install(sh, &self.merges, forward);
            }
            P::ConditionalAndValidation => {
                if let Some((before, after)) = &self.target_cf {
                    let sh = &mut wb.sheets[self.sheet];
                    sh.cf.clone_from(pick(before, after, forward));
                    sh.cf_dirty = true;
                }
                if let Some((before, after)) = &self.target_dv {
                    let sh = &mut wb.sheets[self.sheet];
                    sh.dv.clone_from(pick(before, after, forward));
                    sh.dv_dirty = true;
                }
                for c in &self.cf {
                    let sh = &mut wb.sheets[c.sheet];
                    sh.cf.blocks[c.index].clone_from(pick(&c.before, &c.after, forward));
                    sh.cf_dirty = true;
                }
                for c in &self.dv {
                    let sh = &mut wb.sheets[c.sheet];
                    sh.dv[c.index].clone_from(pick(&c.before, &c.after, forward));
                    sh.dv_dirty = true;
                }
            }
            P::Charts => {
                for c in &self.charts {
                    if let Some(sh) = wb.sheets.get_mut(c.sheet)
                        && let Some(ch) = sh.charts.get_mut(c.index)
                    {
                        let target = pick(&c.before, &c.after, forward);
                        if target.apply_to_chart(ch) {
                            sh.charts_dirty = true;
                        }
                    }
                }
                for t in &self.textbox_links {
                    if let Some(sh) = wb.sheets.get_mut(t.sheet)
                        && let Some(tb) = sh.textboxes.get_mut(t.index)
                    {
                        let target = pick(&t.before, &t.after, forward);
                        if tb.textlink != *target {
                            tb.textlink.clone_from(target);
                            sh.textboxes_dirty = true;
                        }
                    }
                }
            }
            P::Sparklines => {
                if !self.sparklines.is_empty() {
                    let mut desired = HashMap::with_capacity(self.sparklines.len());
                    let mut sheets = std::collections::HashSet::new();
                    for p in &self.sparklines {
                        #[cfg(test)]
                        m5p2b_history::visit();
                        sheets.insert(p.sheet);
                        desired.insert((p.sheet, p.row, p.col), pick(&p.before, &p.after, forward));
                    }
                    for si in sheets {
                        let sh = &mut wb.sheets[si];
                        // Retain survivors in place. New positions are appended in patch
                        // order below, independent of the hash table's iteration order.
                        let mut changed = false;
                        sh.sparklines.retain_mut(|sp| {
                            #[cfg(test)]
                            m5p2b_history::visit();
                            match desired.remove(&(si, sp.r, sp.c)) {
                                None => true,
                                Some(Some(next)) => {
                                    if sp != next {
                                        sp.clone_from(next);
                                        changed = true;
                                    }
                                    true
                                }
                                Some(None) => {
                                    changed = true;
                                    false
                                }
                            }
                        });
                        sh.sparklines_dirty |= changed;
                    }
                    for p in &self.sparklines {
                        #[cfg(test)]
                        m5p2b_history::visit();
                        if let Some(Some(next)) = desired.remove(&(p.sheet, p.row, p.col)) {
                            let sh = &mut wb.sheets[p.sheet];
                            sh.sparklines.push(next.clone());
                            sh.sparklines_dirty = true;
                        }
                    }
                }
            }
            P::DefinedNames => {
                if !self.names.is_empty() {
                    let positions: HashMap<_, _> = wb
                        .names
                        .iter()
                        .enumerate()
                        .map(|(i, (name, scope, _))| ((*scope, name.clone()), i))
                        .collect();
                    for change in &self.names {
                        let formula = pick(&change.before, &change.after, forward);
                        if let Some(&i) = positions.get(&(change.scope, change.name.clone())) {
                            wb.names[i].2.clone_from(formula);
                        } else {
                            wb.names
                                .push((change.name.clone(), change.scope, formula.clone()));
                        }
                    }
                    wb.names_dirty = true;
                }
            }
            P::ExternalSources => {
                for s in &self.sources {
                    if let Some(src) = wb.sources.iter_mut().find(|local| local.name == s.name) {
                        pick(&s.before, &s.after, forward).write(src);
                    }
                }
            }
            P::IgnoredErrors => {
                let sh = &mut wb.sheets[self.sheet];
                if !self.ignored_errors.is_empty() {
                    for p in &self.ignored_errors {
                        if *pick(&p.before, &p.after, forward) {
                            sh.ignored_errors.insert((p.row, p.col));
                        } else {
                            sh.ignored_errors.remove_if_present(&(p.row, p.col));
                        }
                    }
                    sh.ignored_errors_dirty = true;
                }
            }
            P::Tables => {
                for t in &self.table_calc_cols {
                    let sh = &mut wb.sheets[t.sheet];
                    if let Some(tb) = sh.tables.iter_mut().find(|tb| tb.name == t.table)
                        && let Some(slot) = tb.calculated_columns.get_mut(&t.column)
                    {
                        slot.clone_from(pick(&t.before, &t.after, forward));
                        sh.tables_dirty = true;
                    }
                }
            }
            P::Pivots
            | P::ArraysAndSpills
            | P::AutoFilter
            | P::ScenariosAndProtectedRanges
            | P::LayoutAndPage => {}
        }
    }
}

#[cfg(test)]
mod movement_tests;

#[cfg(test)]
mod palette_perf_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};

    #[test]
    fn shift_cell_palette_dedup_shrinks_wire_hydrates_legacy_apply_and_reads_inline_json() {
        let mut before = Workbook::new_blank();
        let mut bold = CellStyle::default();
        bold.bold = true;
        bold.font = "Microsoft YaHei".into();
        let sid = before.styles.intern(bold.clone());
        let mut after = before.clone();
        for r in 0..300u32 {
            after.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            after.sheets[0].set_style(r, 0, sid);
        }
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        assert_eq!(patch.style_palette.len(), 1);
        assert!(patch.cells.iter().all(|c| c.after_style.is_none() && c.after_style_idx == Some(0)));
        assert!(patch.cells.iter().all(|c| {
            std::ptr::eq(c.palette_ref.as_slice(), patch.style_palette.as_ref())
        }));
        // Keep the compact-format size regression independent of the Gen 8/9
        // transport. Both encodings contain the full patch and metadata.
        let inline_json = serde_json::to_string(&patch).unwrap();
        let mut compact = serde_json::to_value(&patch).unwrap();
        compact["cells"] = serde_json::to_value(&patch.cells).unwrap();
        compact["style_palette"] = serde_json::to_value(patch.style_palette.as_ref()).unwrap();
        let paletted_json = serde_json::to_string(&compact).unwrap();
        assert!(
            paletted_json.len() * 3 < inline_json.len(),
            "paletted JSON ({}B) should be >3x smaller than inline ({}B)",
            paletted_json.len(),
            inline_json.len()
        );
        // Deserialize paletted patch and verify per-cell ShiftCell::apply_style works without explicit palette arg.
        let decoded: ConditionalPastePatch = serde_json::from_str(&paletted_json).unwrap();
        assert!(decoded.wire_valid());
        assert_eq!(serde_json::to_string(&decoded).unwrap(), inline_json);
        let mut replica = before.clone();
        for c in &decoded.cells {
            c.apply_style(&mut replica, true);
        }
        assert!(replica.styles.get(replica.sheet(0).style_of(150, 0)).bold);
        // Legacy inline JSON still deserializes and applies identically.
        let legacy_decoded: ConditionalPastePatch = serde_json::from_str(&inline_json).unwrap();
        assert!(legacy_decoded.wire_valid());
        assert_eq!(legacy_decoded.style_palette.len(), 1);
        assert!(legacy_decoded.cells.iter().all(|c| {
            c.after_style.is_none() && c.after_style_idx == Some(0)
        }));
        let mut legacy_rep = before;
        assert!(legacy_decoded.apply(&mut legacy_rep, true));
        assert!(legacy_rep.styles.get(legacy_rep.sheet(0).style_of(150, 0)).bold);
    }

    #[test]
    fn gen8_inline_paste_preserves_replay_bytes_extras_and_undo() {
        // The pre-palette sender wrote nulls for every absent style/extra.
        // Construct its JSON independently of the current patch serializer.
        let style = CellStyle { bold: true, ..Default::default() };
        let original = concat!(
            r#"{"destination":0,"references":{"names":[],"charts":[]},"cut":false,"rich_edit":false,"#,
            r#""cells":[{"sheet":0,"row":0,"col":0,"before":{"value":"Empty","formula":null},"#,
            r#""after":{"value":{"Number":-0.0},"formula":null},"before_style":null,"#,
            r#""after_style":$style,"before_extras":null,"after_extras":{"theme":{"font":null,"#,
            r#""fill":null},"pattern":null,"quote":true}}],"sheets":[{"sheet":0,"name":"Sheet1","#,
            r#""rules":null,"merges":null,"notes":[],"threads":[],"rich":[],"widths":[]}]}"#,
        ).replace("$style", &serde_json::to_string(&style).unwrap());
        let patch: ConditionalPastePatch = serde_json::from_str(&original).unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sheet1".to_owned();
        let canonical = patch.canonical_forward(&wb).unwrap();
        assert_eq!(canonical.cells[0].after_style_idx, Some(0));
        for forward in [true, false, true] {
            assert_eq!(serde_json::to_string(&canonical).unwrap(), original);
            assert!(canonical.apply(&mut wb, forward));
            let sid = wb.sheet(0).explicit_style_of(0, 0);
            if forward {
                let id = sid.unwrap();
                assert_eq!(wb.styles.get(id), &style);
                assert!(wb.styles.quote_of(id));
            } else {
                assert_eq!(sid, None);
            }
        }
    }

    #[test]
    fn replay_interns_only_styles_written_in_the_selected_direction() {
        let before = Workbook::new_blank();
        let mut after = before.clone();
        after.sheets[0].set(0, 0, Cell { value: Value::Number(5.), formula: None });
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        let mut compact = serde_json::to_value(&patch).unwrap();
        let styles = [
            CellStyle { bold: true, ..Default::default() },
            CellStyle { italic: true, ..Default::default() },
            CellStyle { underline: true, ..Default::default() },
        ];
        compact["style_palette"] = serde_json::json!([
            [&styles[0], null], [&styles[1], null], [&styles[2], null]
        ]);
        compact["cells"][0]["before_style_idx"] = 0.into();
        compact["cells"][0]["after_style_idx"] = 1.into();
        let decoded: ConditionalPastePatch = serde_json::from_value(compact).unwrap();
        assert!(decoded.wire_valid());
        for forward in [true, false] {
            let mut replica = before.clone();
            let count = replica.styles.len();
            assert!(decoded.apply_committed(&mut replica, forward));
            assert_eq!(replica.styles.len(), count + 1);
            let id = replica.sheet(0).explicit_style_of(0, 0).unwrap();
            assert_eq!(replica.styles.get(id), &styles[usize::from(forward)]);
        }
    }

    #[test]
    fn perf_stalls_styles_resolved_once_per_patch_equal_the_cell_by_cell_result() {
        let patch = |marks: [fn(&mut CellStyle); 3]| {
            let before = Workbook::new_blank();
            let mut after = before.clone();
            for r in 0..90u32 {
                let mut style = CellStyle::default();
                marks[(r % 3) as usize](&mut style);
                let id = after.styles.intern_with_ext(style, Default::default(), None, r % 3 == 1);
                after.sheets[0].set_style(r, 0, id);
            }
            ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap()
        };
        let patches = [
            patch([|s| s.bold = true, |s| s.italic = true, |s| s.wrap = true]),
            patch([|s| s.underline = true, |s| s.locked = false, |s| s.bold = true]),
        ];
        // Two workbooks grown apart from one table, so that equal IDs mean different styles.
        let mut one = Workbook::new_blank();
        let mut other = one.clone();
        one.styles.intern(CellStyle { wrap: true, ..Default::default() });
        other.styles.intern(CellStyle { strikethrough: true, ..Default::default() });
        let mut books = [one, other];
        let mut each = books.clone();
        for forward in [true, false, true] {
            for patch in &patches {
                for (book, direct) in books.iter_mut().zip(&mut each) {
                    // A snapshot being saved shares the table when the first style arrives.
                    let snapshot = book.clone();
                    let looked_up = STYLES_INTERNED.with(|n| n.get());
                    for cell in &patch.cells {
                        cell.apply_style(book, forward);
                    }
                    assert!(STYLES_INTERNED.with(|n| n.get()) <= looked_up + 3);
                    drop(snapshot);
                    for cell in &patch.cells {
                        cell.apply_style_with_palette(direct, forward, cell.palette_ref.as_slice(), None);
                    }
                    for r in 0..90 {
                        let id = book.sheet(0).explicit_style_of(r, 0);
                        assert_eq!(id, direct.sheet(0).explicit_style_of(r, 0), "row {r}, forward {forward}");
                    }
                    assert_eq!(book.styles.len(), direct.styles.len());
                }
                // Cells of both workbooks in turn never pick up each other's IDs.
                for cell in &patch.cells {
                    for (book, direct) in books.iter_mut().zip(&mut each) {
                        cell.apply_style(book, forward);
                        cell.apply_style_with_palette(direct, forward, cell.palette_ref.as_slice(), None);
                        let id = book.sheet(0).explicit_style_of(cell.row, 0);
                        assert_eq!(id, direct.sheet(0).explicit_style_of(cell.row, 0));
                    }
                }
            }
        }
    }

    #[test]
    fn palette_replay_distinguishes_signed_zero_theme_tints_on_each_cell() {
        let before = Workbook::new_blank();
        let mut after = before.clone();
        let sid = after.styles.intern_with_ext(CellStyle::default(), Default::default(), None, true);
        for row in 0..2 {
            after.sheets[0].set_style(row, 0, sid);
        }
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        let mut wire = serde_json::to_value(&patch).unwrap();
        for (row, tint) in [0.0, -0.0].into_iter().enumerate() {
            wire["cells"][row]["after_extras"]["theme"]["font"] =
                serde_json::json!({ "idx": 1, "tint": tint });
        }
        let decoded: ConditionalPastePatch = serde_json::from_value(wire).unwrap();
        assert!(decoded.wire_valid());
        assert_eq!(decoded.style_palette.len(), 2);
        let mut changed = decoded.clone();
        changed.cells[0].after_style_idx = decoded.cells[1].after_style_idx;
        assert_ne!(decoded, changed);
        assert_ne!(serde_json::to_vec(&decoded).unwrap(), serde_json::to_vec(&changed).unwrap());
    }

    #[test]
    fn indexed_shift_rejects_dangling_or_ambiguous_styles_and_checks_palette_values() {
        let mut wb = Workbook::new_blank();
        let style = CellStyle { italic: true, ..Default::default() };
        let sid = wb.styles.intern_with_ext(style.clone(), Default::default(), None, true);
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(17.), formula: None });
        wb.sheets[0].set_style(0, 0, sid);
        let op = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
        let wire = serde_json::to_string(&patch).unwrap();
        assert!(!wire.contains("style_palette") && !wire.contains("_style_idx"));
        let decoded: CellShiftPatch = serde_json::from_str(&wire).unwrap();
        let accepted = decoded.canonical_forward(&wb).unwrap();
        assert_eq!(serde_json::to_string(&accepted).unwrap(), wire);
        let mut replica = wb.clone();
        for forward in [true, false, true] {
            assert!(accepted.apply(&mut replica, forward));
            let id = replica.sheet(0).explicit_style_of(u32::from(forward), 0).unwrap();
            assert_eq!(replica.styles.get(id), &style);
            assert!(replica.styles.quote_of(id));
        }

        let mut compact = serde_json::to_value(&patch).unwrap();
        compact["cells"] = serde_json::to_value(&patch.cells).unwrap();
        compact["style_palette"] = serde_json::to_value(patch.style_palette.as_ref()).unwrap();
        let mut wrong = compact.clone();
        wrong["style_palette"][0][1]["quote"] = false.into();
        let altered: CellShiftPatch = serde_json::from_value(wrong).unwrap();
        assert_ne!(patch.cells[0], altered.cells[0]);
        assert!(altered.canonical_forward(&wb).is_none());

        let mut dangling = compact.clone();
        dangling["cells"][0]["before_style_idx"] = 99.into();
        let mut ambiguous = compact;
        ambiguous["cells"][0]["before_style"] = serde_json::to_value(&style).unwrap();
        for bad in [dangling, ambiguous] {
            let invalid: CellShiftPatch = serde_json::from_value(bad).unwrap();
            assert!(!invalid.wire_valid());
            assert!(serde_json::to_string(&invalid).is_err());
            assert!(!invalid.apply(&mut wb, true));
            assert_eq!(wb.sheet(0).explicit_style_of(0, 0), Some(sid));
        }
    }

    #[test]
    fn ocr_h11_structural_undo_and_cell_shift_patch_track_foreign_table_calc_cols() {
        use crate::table::Table;
        use crate::undo::{UndoStack, snapshot_structure};

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let mut s2 = Sheet::new("Calc");
        let mut calc_cols = std::collections::BTreeMap::new();
        calc_cols.insert("Val".into(), "Data!A1*2".into());
        s2.tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 2, 0),
            columns: vec!["Val".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: calc_cols,
            ..Default::default()
        });
        wb.sheets.push(s2);

        // 1. Structural insert row + UndoStack tracks & restores foreign table calculated_columns.
        let mut undo = UndoStack::new();
        let op = crate::structural::Structural::InsertRows { at: 0, n: 1 };
        let snap = snapshot_structure(&wb, 0, &op);
        crate::structural::apply_structural_wb(&mut wb, 0, &op);
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Val"], "Data!A2*2");
        let after_snap = snap.capture_after(&wb);
        undo.push_structure("InsertRow", snap, after_snap, (0, 0, 0));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Val"], "Data!A1*2");
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Val"], "Data!A2*2");
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());

        // 2. CellShiftPatch captures foreign table calculated_columns, roundtrips JSON, and CAS-checks.
        let shift = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, shift).unwrap();
        assert_eq!(patch.table_calc_cols.len(), 1);
        assert_eq!(patch.table_calc_cols[0].before, "Data!A1*2");
        assert_eq!(patch.table_calc_cols[0].after, "Data!A2*2");
        let json = serde_json::to_string(&patch).unwrap();
        let decoded: CellShiftPatch = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, patch);
        assert!(decoded.apply(&mut wb, true));
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Val"], "Data!A2*2");

        // Concurrent mutation to foreign calculated_columns rejects undo CAS.
        wb.sheets[1].tables[0]
            .calculated_columns
            .insert("Val".into(), "Data!A2*9".into());
        assert!(!decoded.matches(&wb, false));
        wb.sheets[1].tables[0]
            .calculated_columns
            .insert("Val".into(), "Data!A2*2".into());
        assert!(decoded.apply(&mut wb, false));
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Val"], "Data!A1*2");
    }

    #[test]
    fn cell_shift_patch_preserves_declared_dynamic_formulas_including_adjacent_and_cas() {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(1)".into()) });
            sh.set_dynamic_formula_declaration(0, 0, true);
            sh.set(1, 0, Cell { value: Value::Empty, formula: Some("=UNIQUE(C1)".into()) });
            sh.set_dynamic_formula_declaration(1, 0, true);
            // Outside moving ray (col 3) — must stay untouched and unlisted.
            sh.set(0, 3, Cell { value: Value::Empty, formula: Some("=SEQUENCE(1)".into()) });
            sh.set_dynamic_formula_declaration(0, 3, true);
        }
        let op = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).expect("prepare");
        assert!(patch.wire_valid());
        assert_eq!(patch.declared_dynamic.len(), 3);
        let json = serde_json::to_string(&patch).unwrap();
        let decoded: CellShiftPatch = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, patch);
        assert!(decoded.canonical_forward(&wb).is_some());

        // Forward -> Undo -> Redo preserves all declarations including (1, 0) true->true!
        let mut replica = wb.clone();
        assert!(decoded.apply(&mut replica, true));
        assert!(!replica.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(1, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(2, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(0, 3));

        // Concurrent peer clearing dynamic declaration at (2, 0) rejects Undo cleanly.
        let mut diverged = replica.clone();
        diverged.sheets[0].set_dynamic_formula_declaration(2, 0, false);
        assert!(!decoded.matches(&diverged, false));

        // Late-added unlisted dynamic formula in moving ray rejects Undo cleanly.
        let mut late = replica.clone();
        late.sheets[0].set(8, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(1)".into()) });
        late.sheets[0].set_dynamic_formula_declaration(8, 0, true);
        assert!(!decoded.matches(&late, false));

        // Clean Undo -> Redo roundtrips identically.
        assert!(decoded.apply(&mut replica, false));
        assert!(replica.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(1, 0));
        assert!(!replica.sheet(0).is_declared_dynamic_formula(2, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(0, 3));

        assert!(decoded.apply(&mut replica, true));
        assert!(!replica.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(1, 0));
        assert!(replica.sheet(0).is_declared_dynamic_formula(2, 0));
    }

    #[test]
    fn cell_shift_patch_verify_rejects_unlisted_notes_threads_rich_cf_dv_in_moving_ray() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let op = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).expect("prepare");
        let mut after = wb.clone();
        assert!(patch.apply(&mut after, true));
        assert!(patch.matches(&after, false));

        // 1. Late unlisted note in moving ray -> rejected.
        let mut with_note = after.clone();
        with_note.sheets[0].notes.insert(
            CellRef::new(5, 0),
            Note { r: 5, c: 0, author: "peer".into(), text: "late".into() },
        );
        assert!(!patch.matches(&with_note, false));

        // 2. Late unlisted thread in moving ray -> rejected.
        let mut with_thread = after.clone();
        with_thread.sheets[0].threads.insert(
            CellRef::new(5, 0),
            ThreadedComment { r: 5, c: 0, entries: Vec::new(), resolved: false },
        );
        assert!(!patch.matches(&with_thread, false));

        // 3. Late unlisted rich text in moving ray -> rejected.
        let mut with_rich = after.clone();
        with_rich.sheets[0]
            .rich
            .insert((5, 0), vec![RichRun::plain("late")]);
        assert!(!patch.matches(&with_rich, false));

        // 4. Late unlisted CF block with formula referencing moving ray on foreign sheet -> rejected.
        let mut with_cf = after.clone();
        with_cf.sheets[1].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![crate::cf::CfRule {
                priority: 1,
                stop: false,
                kind: crate::cf::CfKind::Expr {
                    formula: "=Sheet1!A5>0".into(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
        assert!(!patch.matches(&with_cf, false));

        // 5. Late unlisted DV rule with formula referencing moving ray on foreign sheet -> rejected.
        let mut with_dv = after.clone();
        with_dv.sheets[1].dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: crate::dv::DvKind::Custom,
            op: crate::dv::DvOp::Between,
            f1: "=Sheet1!A5>0".into(),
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
        assert!(!patch.matches(&with_dv, false));

        // 6. Unrelated note/CF/DV outside the moving ray must still match!
        let mut unrelated = after;
        unrelated.sheets[0].notes.insert(
            CellRef::new(5, 4),
            Note { r: 5, c: 4, author: "peer".into(), text: "outside".into() },
        );
        unrelated.sheets[1].dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: crate::dv::DvKind::Custom,
            op: crate::dv::DvOp::Between,
            f1: "=Sheet1!E5>0".into(),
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
        assert!(patch.matches(&unrelated, false));
    }

    fn shifted_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        for r in 0..8u32 {
            let value = Value::Text("same".into());
            wb.sheets[0].set(r, 0, Cell { value, formula: None });
        }
        wb
    }

    #[test]
    fn cell_shift_undo_accepts_equal_neighbouring_metadata_and_rejects_later_additions() {
        let mut run = RichRun::plain("same");
        run.bold = true;
        let link = Hyperlink { target: "https://example.com".into(), external: true, ..Default::default() };
        let mut wb = shifted_wb();
        for r in 2..5u32 {
            wb.sheets[0].rich.insert((r, 0), vec![run.clone()]);
            wb.sheets[0].hyperlinks.insert((r, 0), link.clone());
            wb.sheets[0].ignored_errors.insert((r, 0));
        }
        for (insert, rect) in
            [(true, (1, 0, 1, 0)), (false, (1, 0, 1, 0)), (false, (2, 0, 2, 0)), (true, (3, 0, 4, 0))]
        {
            let op = CellShift::new(rect, crate::cells::Shift::Vertical, insert);
            let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
            let mut live = wb.clone();
            for _ in 0..2 {
                assert!(patch.apply(&mut live, true), "insert={insert} {rect:?}");
                let shifted = live.clone();
                // Equal content appended at the end of the run was not part of the shift.
                let end = shifted.sheets[0].rich.keys().map(|k| k.0).max().unwrap() + 1;
                for kind in 0..3 {
                    let mut late = shifted.clone();
                    match kind {
                        0 => drop(late.sheets[0].rich.insert((end, 0), vec![run.clone()])),
                        1 => drop(late.sheets[0].hyperlinks.insert((end, 0), link.clone())),
                        _ => {
                            late.sheets[0].ignored_errors.insert((end, 0));
                        }
                    }
                    let listed = patch.rich.iter().any(|p| (p.row, p.col) == (end, 0));
                    assert!(!patch.matches(&late, false), "kind={kind} {rect:?} listed={listed}");
                }
                assert!(patch.apply(&mut live, false), "insert={insert} {rect:?}");
                assert_eq!(live.sheets[0].rich, wb.sheets[0].rich);
                assert_eq!(live.sheets[0].hyperlinks, wb.sheets[0].hyperlinks);
                assert_eq!(live.sheets[0].ignored_errors, wb.sheets[0].ignored_errors);
            }
        }
    }

    #[test]
    fn cell_shift_undo_keeps_rules_pinned_to_the_sheet_end() {
        let mut wb = shifted_wb();
        let bottom = crate::sync::MAX_ROWS;
        wb.sheets[0].dv.push(DataValidation {
            ranges: vec![(1, 0, bottom - 1, 0)],
            kind: crate::dv::DvKind::Custom,
            f1: format!("=COUNTA($A$2:$A${bottom})>0"),
            ..Default::default()
        });
        let op = CellShift::new((3, 0, 3, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
        let mut live = wb.clone();
        assert!(patch.apply(&mut live, true));
        assert!(patch.apply(&mut live, false), "nobody touched the rule");
        assert_eq!(live.sheets[0].dv, wb.sheets[0].dv);
    }

    #[test]
    fn cell_shift_undo_rejects_later_rules_that_only_cover_the_moved_range() {
        let wb = shifted_wb();
        let op = CellShift::new((1, 0, 1, 0), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
        let mut after = wb.clone();
        assert!(patch.apply(&mut after, true));
        let with_rules = |rect: (u32, u32, u32, u32)| {
            let mut cf = after.clone();
            cf.sheets[0].cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![rect],
                rules: vec![crate::cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: crate::cf::CfKind::Expr { formula: "=TRUE".into(), dxf: 0 },
                }],
                pivot: false,
            });
            let mut dv = after.clone();
            dv.sheets[0].dv.push(DataValidation { ranges: vec![rect], ..Default::default() });
            [cf, dv]
        };
        for late in with_rules((4, 0, 4, 0)) {
            assert!(!patch.matches(&late, false), "a rule in the moving column must block undo");
        }
        // Other columns, cells above the shift and whole columns stay where they are.
        for rect in [(4, 3, 4, 3), (0, 0, 0, 0), (0, 0, crate::sync::MAX_ROWS - 1, 0)] {
            for unrelated in with_rules(rect) {
                assert!(patch.matches(&unrelated, false), "{rect:?}");
            }
        }
    }

    #[test]
    fn m5_partial_cell_shift_rewrites_foreign_sheet_hyperlinks_with_patch_cas_and_undo() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Index"));
        wb.sheets[1].hyperlinks.insert(
            (0, 0),
            crate::hyperlinks::Hyperlink {
                location: "#Data!B3:B5".into(),
                ..Default::default()
            },
        );
        wb.sheets[1].hyperlinks.insert(
            (1, 0),
            crate::hyperlinks::Hyperlink {
                location: "#Data!D3".into(),
                ..Default::default()
            },
        );

        let op = CellShift::new((1, 1, 2, 1), crate::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
        assert_eq!(patch.foreign_links.len(), 1);
        let wire = serde_json::to_string(&patch).unwrap();
        let decoded: CellShiftPatch = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());

        let mut direct = wb.clone();
        assert!(op.apply(&mut direct, 0));
        assert_eq!(direct.sheets[1].hyperlinks[&(0, 0)].location, "#Data!B5:B7");
        assert_eq!(direct.sheets[1].hyperlinks[&(1, 0)].location, "#Data!D3");
        assert!(direct.sheets[1].hyperlinks_dirty);

        let mut via_patch = wb.clone();
        assert!(decoded.apply(&mut via_patch, true));
        assert_eq!(via_patch.sheets[1].hyperlinks, direct.sheets[1].hyperlinks);

        // Concurrent edit to the foreign hyperlink must reject undo CAS.
        let mut conflicted = via_patch.clone();
        conflicted.sheets[1].hyperlinks.insert(
            (0, 0),
            crate::hyperlinks::Hyperlink {
                location: "#Data!B99".into(),
                ..Default::default()
            },
        );
        assert!(!decoded.matches(&conflicted, false));

        // Clean undo restores original foreign hyperlink.
        assert!(decoded.apply(&mut via_patch, false));
        assert_eq!(via_patch.sheets[1].hyperlinks[&(0, 0)].location, "#Data!B3:B5");
        assert_eq!(via_patch.sheets[1].hyperlinks[&(1, 0)].location, "#Data!D3");
    }
}

#[cfg(test)]
mod m5p2b_history;
