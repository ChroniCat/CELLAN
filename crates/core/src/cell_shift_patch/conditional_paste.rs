//! Reversible clipboard changes for a room. Styles and differential formats travel
//! by value because style indices belong to the workbook that interned them.
mod array_regions;
mod axis_clear;
mod broken_link;
mod moved_refs;
mod reorder;
use array_regions::ArrayRegions;
use broken_link::BrokenLink;
use reorder::ReorderGuard;
use super::*;
use crate::cf::CfSheet;
use moved_refs::{ColumnRewrite, PasteReferences, only_calculated_text_differs};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PasteSheet {
    pub sheet: usize,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_edit: Option<TableEdit>,
    pub rules: Option<(CfSheet, CfSheet)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validations: Option<(Vec<crate::dv::DataValidation>, Vec<crate::dv::DataValidation>)>,
    pub merges: Option<(Vec<Rect>, Vec<Rect>)>,
    pub notes: Vec<ShiftPoint<Option<Note>>>,
    pub threads: Vec<ShiftPoint<Option<ThreadedComment>>>,
    rich: Vec<ShiftPoint<Option<Vec<RichRun>>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    vm: Vec<native::Binding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hyperlinks: Vec<ShiftPoint<Option<Hyperlink>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    axis_clear: Option<Box<axis_clear::AxisClear>>,
    pub widths: Vec<(u32, f32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_rows_user: Vec<(u32, bool, bool)>,
    /// `(row, before, after)` with each state as `(height, auto_fitted)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_heights: Vec<(u32, (f32, bool), (f32, bool))>,
    /// Gen 13. Array formula regions that the edit replaced as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arrays: Option<ArrayRegions>,
}

/// The table and its attached filter move together with the edited cells. Tracking
/// one table by name lets independent edits to other tables survive an undo.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableEdit {
    before: crate::table::Table,
    after: crate::table::Table,
    filter: bool,
}

impl TableEdit {
    fn valid(&self) -> bool {
        let (a, b) = (&self.before, &self.after);
        let (r, c, er, ec) = a.range;
        let (nr, nc, ner, nec) = b.range;
        super::overlay::valid_table(a)
            && super::overlay::valid_table(b)
            && a.name == b.name
            && a.display == b.display
            && a.header_row == b.header_row
            && a.totals_row == b.totals_row
            && a.style_name == b.style_name
            && (a.column_ids == b.column_ids && ec == nec
                || nec == ec + 1 && b.column_ids.len() == b.columns.len()
                    && b.column_ids == b.stable_column_ids() && b.column_ids.starts_with(&a.stable_column_ids()))
            && a != b
            && (r, c) == (nr, nc)
            && ((er, ec) == (ner, nec) || (er + 1, ec) == (ner, nec) || (er, ec + 1) == (ner, nec))
            && a.columns.len() == (ec - c + 1) as usize
            && b.columns.len() == (nec - nc + 1) as usize
            && b.columns.starts_with(&a.columns)
            && (!self.filter || a.range != b.range)
    }

    fn matches(&self, sheet: &Sheet, forward: bool) -> bool {
        let baseline = pick(&self.before, &self.after, !forward);
        let next = pick(&self.before, &self.after, forward);
        sheet.tables.iter().any(|t| t == baseline)
            && sheet
                .tables
                .iter()
                .filter(|t| t.name != baseline.name)
                .all(|t| {
                    let (r, c, er, ec) = t.range;
                    er < next.range.0 || ec < next.range.1 || r > next.range.2 || c > next.range.3
                })
            && (baseline.range == next.range
                || self.filter
                    == sheet
                        .filter
                        .as_ref()
                        .is_some_and(|f| f.range == baseline.range))
    }

    fn apply(&self, sheet: &mut Sheet, forward: bool) {
        if let Some(t) = sheet.tables.iter_mut().find(|t| t.name == self.before.name) {
            let next = pick(&self.before, &self.after, forward);
            t.clone_from(next);
            sheet.tables_dirty = true;
            if self.filter
                && let Some(filter) = &mut sheet.filter
            {
                filter.range = next.range;
                sheet.filter_dirty = true;
            }
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + crate::undo::estimate_table_bytes(&self.before)
            + crate::undo::estimate_table_bytes(&self.after)
    }
}

/// Portable cut-paste / drag-move range geometry carried on a collaborative
/// `ConditionalPastePatch` so peers with open downstream workbooks propagate
/// and replay cross-book external reference shifts symmetrically.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableMoveRange {
    pub src_sheet: String,
    pub src_rect: Rect,
    pub dst_sheet: String,
    pub dr: i64,
    pub dc: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_rows: Option<Vec<u32>>,
}

impl PortableMoveRange {
    pub fn from_external_ref_change(change: crate::xlinks::ExternalRefChange) -> Option<Self> {
        let crate::xlinks::ExternalRefChange::MoveRange {
            src_sheet,
            src_rect,
            dst_sheet,
            dr,
            dc,
            rows,
            dest_rows,
        } = change
        else {
            return None;
        };
        let out = Self {
            src_sheet,
            src_rect,
            dst_sheet,
            dr,
            dc,
            rows,
            dest_rows,
        };
        out.valid().then_some(out)
    }

    pub fn valid(&self) -> bool {
        if self.src_sheet.is_empty()
            || self.src_sheet.len() > crate::sync::MAX_SHORT_TEXT
            || self.dst_sheet.is_empty()
            || self.dst_sheet.len() > crate::sync::MAX_SHORT_TEXT
            || !valid_rect(&self.src_rect)
        {
            return false;
        }
        let (sr1, sc1, sr2, sc2) = self.src_rect;
        if let Some(rows) = &self.rows {
            if rows.is_empty()
                || rows.len() > MAX_ENTRIES
                || !rows.windows(2).all(|w| w[0] < w[1])
                || rows[0] < sr1
                || *rows.last().unwrap() > sr2
            {
                return false;
            }
        }
        let n_rows = self
            .rows
            .as_ref()
            .map_or_else(|| (sr2 - sr1 + 1) as usize, Vec::len);
        if let Some(dest_rows) = &self.dest_rows {
            if dest_rows.len() != n_rows
                || dest_rows.len() > MAX_ENTRIES
                || !dest_rows.windows(2).all(|w| w[0] < w[1])
                || *dest_rows.last().unwrap() >= crate::sync::MAX_ROWS
            {
                return false;
            }
        } else {
            let Some(dst_r1) = i64::from(sr1).checked_add(self.dr) else {
                return false;
            };
            let Some(dst_r2) = dst_r1.checked_add(n_rows as i64 - 1) else {
                return false;
            };
            if dst_r1 < 0 || dst_r2 >= i64::from(crate::sync::MAX_ROWS) {
                return false;
            }
        }
        let Some(dst_c1) = i64::from(sc1).checked_add(self.dc) else {
            return false;
        };
        let Some(dst_c2) = i64::from(sc2).checked_add(self.dc) else {
            return false;
        };
        dst_c1 >= 0 && dst_c2 < i64::from(crate::sync::MAX_COLS)
    }

    pub fn to_external_ref_change(&self, forward: bool) -> Option<crate::xlinks::ExternalRefChange> {
        if !self.valid() {
            return None;
        }
        if forward {
            return Some(crate::xlinks::ExternalRefChange::MoveRange {
                src_sheet: self.src_sheet.clone(),
                src_rect: self.src_rect,
                dst_sheet: self.dst_sheet.clone(),
                dr: self.dr,
                dc: self.dc,
                rows: self.rows.clone(),
                dest_rows: self.dest_rows.clone(),
            });
        }
        let (sr1, sc1, sr2, sc2) = self.src_rect;
        let n_rows = self
            .rows
            .as_ref()
            .map_or_else(|| (sr2 - sr1 + 1) as u32, |v| v.len() as u32);
        let (dst_r1, dst_r2) = if let Some(d) = &self.dest_rows {
            (d[0], *d.last().unwrap())
        } else {
            let r1 = i64::from(sr1).checked_add(self.dr)?;
            let r2 = r1.checked_add(i64::from(n_rows) - 1)?;
            (u32::try_from(r1).ok()?, u32::try_from(r2).ok()?)
        };
        let dst_c1 = u32::try_from(i64::from(sc1).checked_add(self.dc)?).ok()?;
        let dst_c2 = u32::try_from(i64::from(sc2).checked_add(self.dc)?).ok()?;
        Some(crate::xlinks::ExternalRefChange::MoveRange {
            src_sheet: self.dst_sheet.clone(),
            src_rect: (dst_r1, dst_c1, dst_r2, dst_c2),
            dst_sheet: self.src_sheet.clone(),
            dr: i64::from(sr1) - i64::from(dst_r1),
            dc: -self.dc,
            rows: self.dest_rows.clone(),
            dest_rows: self.rows.clone(),
        })
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>()
            + self.src_sheet.len()
            + self.dst_sheet.len()
            + self.rows.as_ref().map_or(0, |v| v.capacity() * size_of::<u32>())
            + self
                .dest_rows
                .as_ref()
                .map_or(0, |v| v.capacity() * size_of::<u32>())
    }
}

/// The formulas and the identity of their [N] sources are one edit. The previous
/// format knew how to break one link, not how to attach or update sources.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AtomicLinks {
    before: Vec<crate::xlinks::ExternalBook>,
    after: Vec<crate::xlinks::ExternalBook>,
    removed_before: bool,
    removed_after: bool,
}

impl AtomicLinks {
    fn between(before: &Workbook, after: &Workbook) -> Option<Box<Self>> {
        (before.links_removed != after.links_removed || before.links != after.links).then(|| Box::new(Self {
            before: before.links.clone(),
            after: after.links.clone(),
            removed_before: before.links_removed,
            removed_after: after.links_removed,
        }))
    }
    fn valid(&self) -> bool {
        use crate::peer_meta::{external_links_cache_budget_ok, valid_external_links_list};
        valid_external_links_list(&self.before)
            && valid_external_links_list(&self.after)
            && external_links_cache_budget_ok(self.before.iter().chain(&self.after))
            && (self.removed_before != self.removed_after || self.before != self.after)
    }
    fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if forward {
            wb.links_removed == self.removed_before && wb.links == self.before
        } else {
            wb.links_removed == self.removed_after && wb.links == self.after
        }
    }
    fn apply(&self, wb: &mut Workbook, forward: bool) {
        wb.links.clone_from(if forward { &self.after } else { &self.before });
        wb.links_removed = if forward { self.removed_after } else { self.removed_before };
    }
    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.before.iter().chain(&self.after).map(|book| {
            std::mem::size_of_val(book) + book.target.len() + book.part.len()
                + book.abs.as_ref().map_or(0, String::len)
                + book.sheets.iter().map(|s| 24 + s.len()).sum::<usize>()
                + book.defined_names.iter().map(|(n,_,f)| 64 + n.len() + f.len()).sum::<usize>()
                + book.cache.values().map(|v| 64 + match v {
                    crate::model::Value::Text(t) => t.len(),
                    _ => 0,
                }).sum::<usize>()
        }).sum::<usize>()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "ConditionalPastePatchWire")]
pub struct ConditionalPastePatch {
    pub destination: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reorder: Option<ReorderGuard>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    images: crate::cell_images::Assets,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    added_images: std::collections::BTreeSet<String>,
    references: PasteReferences,
    pub cut: bool,
    pub rich_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_range: Option<Box<PortableMoveRange>>,
    #[serde(skip_serializing)]
    pub style_palette: Arc<[ShiftStylePaletteEntry]>,
    #[serde(serialize_with = "serialize_inline_cells")]
    pub cells: Vec<ShiftCell>,
    // Gen 7. Indices refer to the sorted cells above. The declaration belongs to
    // the authored input even when two formulas have identical text and cache.
    // Some([]) also marks a transaction that depends on a spill tail or a
    // retained declared row. None keeps ordinary Gen 6 request hashes stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declarations: Option<Vec<(u32, bool, bool)>>,
    // Gen 13. The external link this edit broke, together with everything that read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    broken_link: Option<Box<BrokenLink>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    atomic_links: Option<Box<AtomicLinks>>,
    pub sheets: Vec<PasteSheet>,
}

#[derive(Deserialize)]
struct ConditionalPastePatchWire {
    destination: usize,
    #[serde(default)]
    reorder: Option<ReorderGuard>,
    #[serde(default)]
    images: crate::cell_images::Assets,
    #[serde(default)]
    added_images: std::collections::BTreeSet<String>,
    references: PasteReferences,
    cut: bool,
    rich_edit: bool,
    #[serde(default)]
    move_range: Option<Box<PortableMoveRange>>,
    #[serde(default)]
    style_palette: Vec<ShiftStylePaletteEntry>,
    cells: Vec<ShiftCell>,
    #[serde(default)]
    declarations: Option<Vec<(u32, bool, bool)>>,
    #[serde(default)]
    broken_link: Option<Box<BrokenLink>>,
    #[serde(default)]
    atomic_links: Option<Box<AtomicLinks>>,
    sheets: Vec<PasteSheet>,
}

impl From<ConditionalPastePatchWire> for ConditionalPastePatch {
    fn from(mut w: ConditionalPastePatchWire) -> Self {
        let style_palette = decode_cells_palette(&mut w.cells, w.style_palette);
        Self {
            destination: w.destination,
            reorder: w.reorder,
            images: w.images,
            added_images: w.added_images,
            references: w.references,
            cut: w.cut,
            rich_edit: w.rich_edit,
            move_range: w.move_range,
            style_palette,
            cells: w.cells,
            declarations: w.declarations,
            broken_link: w.broken_link,
            atomic_links: w.atomic_links,
            sheets: w.sheets,
        }
    }
}

impl ConditionalPastePatch {
    pub(crate) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        let images_bytes: usize = self
            .images
            .iter()
            .map(|(id, asset)| {
                size_of::<(String, crate::cell_images::CellImage)>()
                    + id.len()
                    + asset.data.len()
                    + asset.alt.len()
                    + asset.ext.len()
            })
            .sum();
        let added_bytes: usize = self
            .added_images
            .iter()
            .map(|s| size_of::<String>() + s.len())
            .sum();
        size_of::<Self>()
            + self.reorder.as_ref().map_or(0, ReorderGuard::estimated_bytes)
            + self
                .move_range
                .as_deref()
                .map_or(0, PortableMoveRange::estimated_bytes)
            + self.broken_link.as_deref().map_or(0, BrokenLink::estimated_bytes)
            + self.atomic_links.as_deref().map_or(0, AtomicLinks::estimated_bytes)
            + images_bytes
            + added_bytes
            + self.references.estimated_bytes()
            + palette_estimated_bytes(&self.style_palette)
            + self.cells.capacity().saturating_sub(self.cells.len()) * size_of::<ShiftCell>()
            + self
                .cells
                .iter()
                .map(ShiftCell::estimated_bytes)
                .sum::<usize>()
            + self
                .declarations
                .as_ref()
                .map_or(0, |d| d.capacity() * size_of::<(u32, bool, bool)>())
            + self.sheets.capacity().saturating_sub(self.sheets.len()) * size_of::<PasteSheet>()
            + self
                .sheets
                .iter()
                .map(PasteSheet::estimated_bytes)
                .sum::<usize>()
    }
}

fn style_parts(
    book: &Workbook,
    sheet: usize,
    r: u32,
    c: u32,
) -> (Option<CellStyle>, Option<StyleExtras>) {
    let id = book.sheet(sheet).explicit_style_of(r, c);
    (
        id.map(|i| book.styles.get(i).clone()),
        id.map(|i| StyleExtras::read(book, i))
            .filter(|v| *v != StyleExtras::default()),
    )
}

fn valid_input(value: &ShiftValue, moving_record: bool) -> bool {
    let value_ok = match &value.value {
        ValueWire::Number(n) => n.is_finite(),
        ValueWire::Text(_) => value.value.text_payload_len() <= crate::sync::MAX_COMPACT_TEXT_BYTES,
        ValueWire::Error(e) => e.len() <= crate::sync::MAX_SHORT_TEXT,
        _ => true,
    };
    value_ok
        && value.formula.as_ref().is_none_or(|f| {
            !f.is_empty() && valid_name_formula(f) && (moving_record || matches!(value.value, ValueWire::Empty))
        })
}

pub(crate) fn valid_style(style: &CellStyle) -> bool {
    style.font.len() <= crate::sync::MAX_SHORT_TEXT
        && style.format.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
        && style.size.is_finite()
        && (0.0..=409.5).contains(&style.size)
        && style.vert_align <= 2
        && style.halign <= 5
        && style.valign <= 3
        && (-90..=90).contains(&style.rotation)
        && style.border.iter().all(|b| b.style < 14)
        && style.diagonal.as_ref().is_none_or(|v| {
            v.style.len() <= crate::sync::MAX_SHORT_TEXT
                && v.color_theme.is_none_or(|(_, t)| (-1.0..=1.0).contains(&t))
        })
}

pub(crate) fn valid_extras(extras: &StyleExtras) -> bool {
    let tint_ok = |t: f32| (-1.0..=1.0).contains(&t);
    [extras.theme.font, extras.theme.fill]
        .into_iter()
        .flatten()
        .all(|v| tint_ok(v.tint))
        && extras.pattern.as_ref().is_none_or(|p| {
            p.kind.len() <= crate::sync::MAX_SHORT_TEXT
                && [p.fg_theme, p.bg_theme]
                    .into_iter()
                    .flatten()
                    .all(|(_, t)| tint_ok(t))
        })
}

pub(crate) fn valid_cell_with_palette(
    c: &ShiftCell,
    palette: &[ShiftStylePaletteEntry],
    moving_record: bool,
) -> bool {
    valid_point(c.row, c.col)
        && valid_input(&c.before, moving_record)
        && valid_input(&c.after, moving_record)
        && c.valid_style_sources(palette)
        && c.before_style.as_ref().is_none_or(valid_style)
        && c.after_style.as_ref().is_none_or(valid_style)
        && c.before_extras.as_ref().is_none_or(valid_extras)
        && c.after_extras.as_ref().is_none_or(valid_extras)
}

pub(crate) fn runs_match_value(runs: Option<&Vec<RichRun>>, value: &ShiftValue) -> bool {
    let Some(runs) = runs else { return true };
    let ValueWire::Text(input) = &value.value else {
        return false;
    };
    let mut remaining = input.as_ref();
    if value.formula.is_some() || runs.len() > 32_767 {
        return false;
    }
    for run in runs {
        if run.vert_align > 2
            || run
                .font
                .as_ref()
                .is_some_and(|f| f.len() > crate::sync::MAX_SHORT_TEXT)
            || run
                .size
                .is_some_and(|s| !s.is_finite() || !(0.0..=409.5).contains(&s))
        {
            return false;
        }
        let Some(rest) = remaining.strip_prefix(&run.text) else {
            return false;
        };
        remaining = rest;
    }
    remaining.is_empty()
}

fn referenced_images(
    cells: &[ShiftCell],
    destination: usize,
) -> (std::collections::HashSet<String>, Vec<(u32, u32)>) {
    let mut computed = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for cell in cells.iter().filter(|c| c.sheet == destination) {
        if let Some(formula) = &cell.after.formula
            && !crate::cell_images::referenced_ids(formula, cell.row, cell.col, &mut ids)
        {
            computed.push((cell.row, cell.col));
        }
    }
    (ids, computed)
}

fn resolve_image_ids(
    book: &Workbook,
    sheet: usize,
    cells: &[(u32, u32)],
    ids: &mut std::collections::HashSet<String>,
) {
    if cells.is_empty() {
        return;
    }
    let mut calc = crate::formula::Calc::new(book);
    for &(r, c) in cells {
        calc.collect_image_ids(sheet, r, c, ids);
    }
}

impl PasteSheet {
    pub fn assigns_native_binding(&self) -> bool {
        self.vm
            .iter()
            .any(|p| p.before != p.after && p.after.is_some())
    }
    pub fn changes_native_binding(&self, r: u32, c: u32) -> bool {
        self.vm
            .binary_search_by_key(&(r, c), |p| (p.row, p.col))
            .is_ok_and(|i| self.vm[i].before != self.vm[i].after)
    }

    pub fn changes_rich_text(&self) -> bool {
        !self.rich.is_empty()
    }

    pub fn rich_positions(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.rich.iter().map(|p| (p.row, p.col))
    }

    /// Returns `true` when any rich-text edit introduces new character formatting runs
    /// that were not already present in that cell's prior rich runs (distinguishing
    /// character-formatting edits from pure content edits inside an existing rich cell).
    pub fn rich_changes_formatting(&self) -> bool {
        fn run_style_key(
            r: &RichRun,
        ) -> (bool, bool, bool, bool, u8, Option<[u8; 3]>, Option<u32>, Option<&str>) {
            (
                r.bold,
                r.italic,
                r.underline,
                r.strikethrough,
                r.vert_align,
                r.color,
                r.size.map(f32::to_bits),
                r.font.as_deref().filter(|f| !f.is_empty()),
            )
        }
        self.rich.iter().any(|p| match (&p.before, &p.after) {
            (None, Some(_)) => true,
            (Some(prev), Some(next)) => next
                .iter()
                .any(|nr| !prev.iter().any(|pr| run_style_key(pr) == run_style_key(nr))),
            (_, None) => false,
        })
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>()
            + self.name.len()
            + self.table_edit.as_ref().map_or(0, TableEdit::estimated_bytes)
            + self.rules.as_ref().map_or(0, |(a, b)| {
                crate::undo::estimate_cf_sheet_bytes(a) + crate::undo::estimate_cf_sheet_bytes(b)
            })
            + self.validations.as_ref().map_or(0, |(a, b)| {
                crate::undo::estimate_dv_slice_bytes(a) + crate::undo::estimate_dv_slice_bytes(b)
            })
            + self.merges.as_ref().map_or(0, |(a, b)| {
                (a.capacity() + b.capacity()) * size_of::<Rect>()
            })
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
            + self.hyperlinks.capacity() * size_of::<ShiftPoint<Option<Hyperlink>>>()
            + self
                .hyperlinks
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
            + self.axis_clear.as_ref().map_or(0, |a| a.estimated_bytes())
            + self.widths.capacity() * size_of::<(u32, f32, f32)>()
            + self.hidden_rows_user.capacity() * size_of::<(u32, bool, bool)>()
            + self.row_heights.capacity() * size_of::<(u32, (f32, bool), (f32, bool))>()
            + self.arrays.as_ref().map_or(0, ArrayRegions::estimated_bytes)
    }

    /// Array formula regions that the edit adds or removes.
    pub fn changed_array_ranges(&self) -> impl Iterator<Item = Rect> + '_ {
        self.arrays.iter().flat_map(ArrayRegions::rects)
    }

    pub fn changed_format_ranges(&self) -> Vec<Rect> {
        let mut ranges = Vec::new();
        if let Some((before, after)) = &self.rules {
            for i in 0..before.blocks.len().max(after.blocks.len()) {
                let a = before.blocks.get(i);
                let b = after.blocks.get(i);
                if a != b
                    || a.is_some_and(|block| {
                        block
                            .rules
                            .iter()
                            .filter_map(|r| r.kind.dxf_id())
                            .any(|i| before.dxfs.get(i) != after.dxfs.get(i))
                    })
                {
                    ranges.extend(
                        a.into_iter()
                            .chain(b)
                            .flat_map(|v| v.ranges.iter().copied()),
                    );
                }
            }
        }
        if let Some((a, b)) = &self.merges {
            let old: BTreeSet<_> = a.iter().copied().collect();
            let new: BTreeSet<_> = b.iter().copied().collect();
            ranges.extend(old.symmetric_difference(&new).copied());
        }
        ranges.sort_unstable();
        ranges.dedup();
        ranges
    }

    pub fn changed_validation_ranges(&self) -> Vec<Rect> {
        let mut ranges = Vec::new();
        if let Some((before, after)) = &self.validations {
            let pre = before
                .iter()
                .zip(after)
                .take_while(|(a, b)| a == b)
                .count();
            let b_rem = &before[pre..];
            let a_rem = &after[pre..];
            let suf = b_rem
                .iter()
                .rev()
                .zip(a_rem.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let b_mid = &b_rem[..b_rem.len() - suf];
            let a_mid = &a_rem[..a_rem.len() - suf];
            if b_mid.is_empty() || a_mid.is_empty() {
                for rule in b_mid.iter().chain(a_mid) {
                    ranges.extend(rule.ranges.iter().copied());
                }
            } else {
                // Multiset-match identical rules across the middle slices in O(N) while
                // flagging any matched pairs whose relative order inverted (e.g. [R1, R2] -> [R2, R1]).
                // This avoids false lock conflicts on simultaneous head-delete + tail-append
                // while still catching duplicates, removals, additions, edits, and order swaps.
                let mut after_positions: std::collections::HashMap<
                    &crate::dv::DataValidation,
                    std::collections::VecDeque<usize>,
                > = std::collections::HashMap::with_capacity(a_mid.len());
                for (j, rule) in a_mid.iter().enumerate() {
                    after_positions.entry(rule).or_default().push_back(j);
                }
                let mut matched_after = vec![false; a_mid.len()];
                let mut pairs: Vec<(usize, usize)> = Vec::with_capacity(b_mid.len().min(a_mid.len()));
                for (i, rule) in b_mid.iter().enumerate() {
                    if let Some(j) = after_positions.get_mut(rule).and_then(|q| q.pop_front()) {
                        matched_after[j] = true;
                        pairs.push((i, j));
                    } else {
                        ranges.extend(rule.ranges.iter().copied());
                    }
                }
                for (j, rule) in a_mid.iter().enumerate() {
                    if !matched_after[j] {
                        ranges.extend(rule.ranges.iter().copied());
                    }
                }
                // Any paired rule with a larger matched `j` before it or a smaller matched `j`
                // after it participated in a relative order inversion and must be reported.
                let mut inverted = vec![false; pairs.len()];
                let mut max_j: Option<usize> = None;
                for (k, &(_, j)) in pairs.iter().enumerate() {
                    if max_j.is_some_and(|m| j < m) {
                        inverted[k] = true;
                    }
                    max_j = Some(max_j.map_or(j, |m| m.max(j)));
                }
                let mut min_j: Option<usize> = None;
                for (k, &(_, j)) in pairs.iter().enumerate().rev() {
                    if min_j.is_some_and(|m| j > m) {
                        inverted[k] = true;
                    }
                    min_j = Some(min_j.map_or(j, |m| m.min(j)));
                }
                for (k, &(i, _)) in pairs.iter().enumerate() {
                    if inverted[k] {
                        ranges.extend(b_mid[i].ranges.iter().copied());
                    }
                }
            }
        }
        ranges.sort_unstable();
        ranges.dedup();
        ranges
    }
}
pub(crate) fn valid_rules(cf: &CfSheet) -> bool {
    cf.dxfs.len() <= MAX_ENTRIES
        && cf.blocks.len() <= MAX_ENTRIES
        && cf.blocks.iter().all(|b| {
            b.ranges.iter().all(valid_rect)
                && b.rules
                    .iter()
                    .all(|r| r.kind.dxf_id().is_none_or(|i| i < cf.dxfs.len()))
        })
}
pub(crate) fn valid_validations(rules: &[crate::dv::DataValidation]) -> bool {
    let mut total_ranges = 0usize;
    rules.len() <= MAX_ENTRIES
        && rules.iter().all(|d| {
            total_ranges = total_ranges.saturating_add(d.ranges.len());
            !d.ranges.is_empty()
                && total_ranges <= MAX_ENTRIES
                && d.ranges.iter().all(valid_rect)
                && d.f1.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES
                && d.f2.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES
                && d.prompt_title.len() <= crate::sync::MAX_SHORT_TEXT
                && d.prompt_msg.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
                && d.error_title.len() <= crate::sync::MAX_SHORT_TEXT
                && d.error_msg.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
        })
}

impl ConditionalPastePatch {
    pub fn between(
        before: &Workbook,
        after: &Workbook,
        destination: usize,
        cut: bool,
        rich_edit: bool,
    ) -> Option<Self> {
        Self::between_with_cut_targets(before, after, destination, cut, rich_edit, [])
    }

    pub fn between_with_cut_targets(
        before: &Workbook,
        after: &Workbook,
        destination: usize,
        cut: bool,
        rich_edit: bool,
        cut_targets: impl IntoIterator<Item = (u32, u32)>,
    ) -> Option<Self> {
        Self::between_states(before, after, destination, cut, rich_edit, cut_targets, None)
    }

    /// `after` is `before` with the link at `link_idx` broken by [`crate::xlinks::break_link`].
    pub fn between_broken_link(
        before: &Workbook,
        after: &Workbook,
        destination: usize,
        link_idx: usize,
    ) -> Option<Self> {
        let broken = BrokenLink::between(before, after, link_idx)?;
        Self::between_states(before, after, destination, false, false, [], Some(Box::new(broken)))
    }

    fn between_states(
        before: &Workbook,
        after: &Workbook,
        destination: usize,
        cut: bool,
        rich_edit: bool,
        cut_targets: impl IntoIterator<Item = (u32, u32)>,
        broken_link: Option<Box<BrokenLink>>,
    ) -> Option<Self> {
        let rewrite = Self::column_rewrite_of(cut, broken_link.is_some());
        // The destination may already contain the value being moved. Its lease and
        // input still have to match before the host is allowed to clear the source.
        let mut target_cells = CellJournal::default();
        if cut {
            for (row, col) in cut_targets {
                target_cells.insert(CellRef::new(row, col));
            }
        }
        let references = PasteReferences::between(before, after, rewrite);
        let reference_sheets: BTreeSet<_> = references.affected_sheets().collect();
        let mut style_palette = ShiftStylePaletteBuilder::new();
        let mut cells = Vec::new();
        let mut declarations = None;
        let mut sheets = Vec::new();
        for (sheet, (a, b)) in before.sheets.iter().zip(&after.sheets).enumerate() {
            let axis_clear = if a.row_styles != b.row_styles || a.col_styles != b.col_styles {
                Some(Box::new(axis_clear::AxisClear::between(before, a, b)?))
            } else {
                None
            };
            let table_edit = if a.tables == b.tables {
                None
            } else {
                if a.tables.len() != b.tables.len() {
                    return None;
                }
                let mut changes = a.tables.iter().zip(&b.tables)
                    .filter(|(x, y)| x != y && !only_calculated_text_differs(x, y, rewrite));
                let edited = changes.next();
                if changes.next().is_some() {
                    return None;
                }
                edited.map(|(old, new)| TableEdit {
                    before: old.clone(),
                    after: new.clone(),
                    filter: old.range != new.range
                        && a.filter.as_ref().is_some_and(|f| f.range == old.range)
                        && b.filter.as_ref().is_some_and(|f| f.range == new.range),
                })
            };
            let rich = changes(&a.rich, &b.rich);
            let vm = native::between(a, b, None)?;
            let hyperlinks = changes(&a.hyperlinks, &b.hyperlinks);
            let mut touched = if sheet == destination {
                std::mem::take(&mut target_cells)
            } else {
                CellJournal::default()
            };
            a.cells().diff_into_journal(b.cells(), &mut touched);
            a.styles.diff_into_journal(&b.styles, &mut touched);
            let old = a.dynamic_formula_declarations();
            let new = b.dynamic_formula_declarations();
            if !old.ptr_eq(new) {
                for &k in old.symmetric_difference(new) {
                    touched.insert(k);
                }
            }
            if !a.spilled.ptr_eq(&b.spilled) {
                for &k in a.spilled.symmetric_difference(&b.spilled) {
                    if a.authored_input(k.row, k.col).is_some() || b.authored_input(k.row, k.col).is_some() {
                        touched.insert(k);
                    }
                }
            }
            for p in &rich {
                touched.insert(CellRef::new(p.row, p.col));
            }
            for p in &vm {
                touched.insert(CellRef::new(p.row, p.col));
            }
            if touched.len().saturating_add(cells.len()) > MAX_ENTRIES {
                return None;
            }
            let mut keys: Vec<_> = touched.iter().collect();
            keys.sort_unstable();
            let start = cells.len();
            for k in keys {
                let (r, c) = (k.row, k.col);
                let flags = (old.contains(&k), new.contains(&k));
                if flags.0 || flags.1 {
                    declarations.get_or_insert_with(Vec::new).push((cells.len() as u32, flags.0, flags.1));
                } else if a.spilled.contains(&k) || b.spilled.contains(&k) {
                    declarations.get_or_insert_with(Vec::new);
                }
                let before_id = a.explicit_style_of(r, c);
                let after_id = b.explicit_style_of(r, c);
                let bi = style_palette.intern_before(before, before_id);
                let ai = style_palette.intern_after(after, after_id);
                match (bi, ai) {
                    (Some(before_style_idx), Some(after_style_idx)) => {
                        cells.push(ShiftCell {
                            sheet,
                            row: r,
                            col: c,
                            before: ShiftValue::read_authored(a, r, c),
                            after: ShiftValue::read_authored(b, r, c),
                            before_style: None,
                            after_style: None,
                            before_extras: None,
                            after_extras: None,
                            before_style_idx,
                            after_style_idx,
                            palette_ref: ShiftStylePaletteRef::default(),
                        });
                    }
                    _ => {
                        let (before_style, before_extras) = style_parts(before, sheet, r, c);
                        let (after_style, after_extras) = style_parts(after, sheet, r, c);
                        cells.push(ShiftCell {
                            sheet,
                            row: r,
                            col: c,
                            before: ShiftValue::read_authored(a, r, c),
                            after: ShiftValue::read_authored(b, r, c),
                            before_style,
                            after_style,
                            before_extras,
                            after_extras,
                            before_style_idx: None,
                            after_style_idx: None,
                            palette_ref: ShiftStylePaletteRef::default(),
                        });
                    }
                }
            }
            let notes = changes(&a.notes, &b.notes);
            let threads = changes(&a.threads, &b.threads);
            let rules = (a.cf != b.cf).then(|| (a.cf.clone(), b.cf.clone()));
            let validations = (a.dv != b.dv).then(|| (a.dv.clone(), b.dv.clone()));
            let merges = (a.merges != b.merges).then(|| (a.merges.to_vec(), b.merges.to_vec()));
            let widths = if a.cols != b.cols {
                (0..crate::sync::MAX_COLS)
                    .filter_map(|c| {
                        let (x, y) = (a.cols.size(c), b.cols.size(c));
                        (x != y).then_some((c, x, y))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let arrays = ArrayRegions::between(a, b);
            if sheet == destination
                || arrays.is_some()
                || table_edit.is_some()
                || reference_sheets.contains(&sheet)
                || start != cells.len()
                || rules.is_some()
                || validations.is_some()
                || merges.is_some()
                || !notes.is_empty()
                || !threads.is_empty()
                || !rich.is_empty()
                || !hyperlinks.is_empty()
                || !widths.is_empty()
                || axis_clear.is_some()
            {
                sheets.push(PasteSheet {
                    sheet,
                    name: a.name.clone(),
                    table_edit,
                    rules,
                    validations,
                    merges,
                    notes,
                    threads,
                    rich,
                    vm,
                    hyperlinks,
                    axis_clear,
                    widths,
                    hidden_rows_user: Vec::new(),
                    row_heights: Vec::new(),
                    arrays,
                });
            }
        }
        let images: crate::cell_images::Assets = if after.cell_images.is_empty() {
            Default::default()
        } else {
            let (mut ids, computed) = referenced_images(&cells, destination);
            resolve_image_ids(after, destination, &computed, &mut ids);
            ids.into_iter().filter_map(|id| after.cell_images.get(&id).map(|asset| (id, asset.clone()))).collect()
        };
        let palette = style_palette.finish(&mut cells);
        let mut patch = Self {
            added_images: images.keys().filter(|id| !before.cell_image_catalog.contains(*id)).cloned().collect(),
            images,
            destination,
            reorder: None,
            references,
            cut,
            rich_edit,
            move_range: None,
            style_palette: palette,
            cells,
            declarations,
            atomic_links: if broken_link.is_none() { AtomicLinks::between(before, after) } else { None },
            broken_link,
            sheets,
        };
        if patch.keeps_formula_values() {
            patch.carry_manual_formula_values(before, after);
        }
        patch.wire_valid().then_some(patch)
    }

    fn column_rewrite_of(cut: bool, broken_link: bool) -> ColumnRewrite {
        match (cut, broken_link) {
            (_, true) => ColumnRewrite::BrokenLink,
            (true, false) => ColumnRewrite::Cut,
            (false, false) => ColumnRewrite::None,
        }
    }

    fn column_rewrite(&self) -> ColumnRewrite {
        Self::column_rewrite_of(self.cut, self.broken_link.is_some())
    }

    /// Whether formula inputs may carry the result that a manual workbook keeps showing.
    fn keeps_formula_values(&self) -> bool {
        self.cut || self.reorder.is_some() || self.broken_link.is_some()
    }

    // Manual workbooks retain the last calculated result when a formula moves.
    // Put that result on the same LWW op as the formula, including snapshot replay.
    fn carry_manual_formula_values(&mut self, before: &Workbook, after: &Workbook) {
        if before.calc_manual {
            for cell in &mut self.cells {
                for (input, book) in [(&mut cell.before, before), (&mut cell.after, after)] {
                    input.carry_manual_result(book.sheet(cell.sheet), cell.row, cell.col);
                }
            }
        }
    }

    pub fn with_move_range(mut self, move_range: Option<PortableMoveRange>) -> Option<Self> {
        if let Some(m) = move_range {
            if !self.cut || !m.valid() {
                return None;
            }
            self.move_range = Some(Box::new(m));
        } else {
            self.move_range = None;
        }
        Some(self)
    }

    /// Carry the listed rows' height changes on the destination sheet, so they are accepted,
    /// refused and undone together with the cells.
    pub fn with_row_heights(mut self, before: &Workbook, after: &Workbook, rows: &[u32]) -> Option<Self> {
        let (a, b) = (before.sheet(self.destination), after.sheet(self.destination));
        let mut rows = rows.to_vec();
        rows.sort_unstable();
        rows.dedup();
        let changes: Vec<_> = rows
            .into_iter()
            .map(|r| {
                (
                    r,
                    (a.rows.size(r), a.auto_row_heights.contains(&r)),
                    (b.rows.size(r), b.auto_row_heights.contains(&r)),
                )
            })
            .filter(|(_, x, y)| x != y)
            .collect();
        if changes.is_empty() {
            return Some(self);
        }
        let destination = self.destination;
        self.sheets.iter_mut().find(|s| s.sheet == destination)?.row_heights = changes;
        self.wire_valid().then_some(self)
    }

    pub fn move_range(&self) -> Option<&PortableMoveRange> {
        self.move_range.as_deref()
    }

    pub fn external_ref_change(&self, forward: bool) -> Option<crate::xlinks::ExternalRefChange> {
        self.move_range
            .as_deref()
            .and_then(|m| m.to_external_ref_change(forward))
    }

    /// True when a client below [`crate::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS`] would drop
    /// a part of this patch.
    pub fn needs_arrays_links_gen13(&self) -> bool {
        self.broken_link.is_some() || self.sheets.iter().any(|s| s.arrays.is_some())
    }

    /// A delayed local binding is meaningful only for the accepted source table.
    pub fn source_state_installed(&self, wb: &Workbook) -> bool {
        self.atomic_links.as_deref().is_none_or(|links| links.matches(wb, false))
    }

    pub fn changes_source(&self, index: usize) -> bool {
        let Some(slot) = index.checked_sub(1) else { return false };
        self.atomic_links.as_ref().is_some_and(|a| a.before.get(slot) != a.after.get(slot))
    }

    pub fn needs_atomic_xlinks(&self) -> bool {
        self.atomic_links.is_some()
    }

    pub fn needs_native_shift(&self) -> bool {
        self.sheets.iter().any(|s| !s.vm.is_empty())
    }

    fn native_guard(&self, si: usize) -> Option<Rect> {
        self.reorder
            .as_ref()
            .filter(|_| self.destination == si)
            .map(|g| g.rect)
    }

    pub fn breaks_link(&self) -> bool {
        self.broken_link.is_some()
    }

    /// `s` without the rule texts that only follow the cells moved by this cut. Those need no
    /// permission on a protected sheet; whatever remains does.
    pub fn beyond_move<'a>(&self, s: &'a PasteSheet) -> std::borrow::Cow<'a, PasteSheet> {
        use std::borrow::Cow;
        if s.rules.is_none() && s.validations.is_none() {
            return Cow::Borrowed(s);
        }
        let Some(change) = self.external_ref_change(true) else {
            return Cow::Borrowed(s);
        };
        let mut rest = s.clone();
        if let Some((before, after)) = &mut rest.rules {
            crate::undo::MoveReferences::rewrite_cf_sheet(before, &s.name, &change);
            if before == after {
                rest.rules = None;
            }
        }
        if let Some((before, after)) = &mut rest.validations {
            crate::undo::MoveReferences::rewrite_dv_rules(before, &s.name, &change);
            if before == after {
                rest.validations = None;
            }
        }
        Cow::Owned(rest)
    }

    pub fn needs_dynamic_array_sync(&self) -> bool {
        self.declarations.is_some()
    }

    fn declared_inputs(&self) -> &[(u32, bool, bool)] {
        self.declarations.as_deref().unwrap_or_default()
    }

    pub fn declaration_at(&self, index: usize, forward: bool) -> bool {
        let declarations = self.declared_inputs();
        declarations.binary_search_by_key(&index, |entry| entry.0 as usize)
            .is_ok_and(|i| {
                let (_, before, after) = declarations[i];
                if forward { after } else { before }
            })
    }

    pub fn carries_formula_values(&self) -> bool {
        self.cells.iter().any(|c| [&c.before, &c.after].into_iter()
            .any(|v| v.formula.is_some() && !matches!(v.value, ValueWire::Empty)))
    }

    pub fn affects_metadata(&self, si: usize, r: u32, c: u32) -> bool {
        let Some(s) = self.sheets.iter().find(|s| s.sheet == si) else {
            return false;
        };
        let covers = |&(r1, c1, r2, c2): &Rect| (r1..=r2).contains(&r) && (c1..=c2).contains(&c);
        self.reorder.as_ref().is_some_and(|g| si == self.destination && covers(&g.rect))
            || s.hyperlinks.iter().any(|p| {
                p.before.iter().chain(&p.after).any(|link| {
                    covers(&(p.row, p.col, p.row + link.span.0, p.col + link.span.1))
                })
            })
            || s.table_edit.as_ref()
            .is_some_and(|t| covers(&t.before.range) || covers(&t.after.range))
            || s.notes.iter().any(|p| (p.row, p.col) == (r, c))
            || s.threads.iter().any(|p| (p.row, p.col) == (r, c))
            || s.vm.iter().any(|p| (p.row, p.col) == (r, c))
            || s.clears_axis_at(r, c)
            || s.widths.iter().any(|(col, ..)| *col == c)
            || s.hidden_rows_user.iter().any(|&(row, ..)| row == r)
            || s.row_heights.iter().any(|&(row, ..)| row == r)
            || s.changed_array_ranges().any(|rect| covers(&rect))
            || s.changed_format_ranges().iter().any(covers)
            || s.changed_validation_ranges().iter().any(covers)
    }
    pub fn uses_table_or_image(&self) -> bool {
        !self.images.is_empty() || self.sheets.iter().any(|s| s.table_edit.is_some())
    }
    pub fn uses_validations(&self) -> bool {
        self.sheets.iter().any(|s| s.validations.is_some())
    }
    pub fn uses_cf(&self) -> bool {
        self.sheets.iter().any(|s| s.rules.is_some())
    }
    pub fn image_assets(&self) -> impl Iterator<Item = (&String, &crate::cell_images::CellImage)> {
        self.images.iter()
    }

    pub fn adds_images(&self) -> bool {
        !self.images.is_empty()
    }

    pub fn references_allowed(&self, wb: &Workbook) -> bool {
        self.references.allowed(wb, self.external_ref_change(true).as_ref())
    }
    pub fn target_sheet(&self) -> usize {
        self.destination
    }
    pub fn referenced_sheets(&self) -> Vec<usize> {
        self.sheets.iter().map(|s| s.sheet).collect()
    }
    pub fn wire_valid(&self) -> bool {
        let ordered = self.sheets.windows(2).all(|ss| ss[0].sheet < ss[1].sheet);
        ordered
            && self.reorder.as_ref().is_none_or(|g| valid_rect(&g.rect) && !self.cut && !self.rich_edit)
            && self.move_range.as_deref().is_none_or(|m| self.cut && m.valid())
            && self.references.valid(self.column_rewrite())
            && self.atomic_links.as_deref().is_none_or(|links| self.broken_link.is_none() && links.valid()
                && (!self.cells.is_empty() || !self.no_metadata_changes()))
            && self.broken_link.as_deref().is_none_or(|link| {
                !self.cut && !self.rich_edit && self.reorder.is_none() && link.valid()
            })
            && self.images.len() <= MAX_ENTRIES
            && self.added_images.iter().all(|id| self.images.contains_key(id))
            && self
                .images
                .iter()
                .all(|(id, asset)| crate::cell_images::valid_asset(id, asset))
            && (self.images.is_empty() || {
                let (referenced, computed) = referenced_images(&self.cells, self.destination);
                !computed.is_empty() || self.images.keys().all(|id| referenced.contains(id))
            })
            && self
                .references
                .affected_sheets()
                .all(|si| self.sheets.binary_search_by_key(&si, |s| s.sheet).is_ok())
            && self.sheets.len() <= crate::sync::MAX_SHEET_INDEX + 1
            && self.sheets.iter().any(|s| s.sheet == self.destination)
            && self.sheets.iter().fold(self.cells.len(), |n, s| n.saturating_add(s.vm.len())) <= MAX_ENTRIES
            && self.declared_inputs().len() <= self.cells.len()
            && self.declared_inputs().windows(2).all(|pair| pair[0].0 < pair[1].0)
            && self.declared_inputs().iter().all(|&(i, before, after)| {
                (before || after) && self.cells.get(i as usize).is_some_and(|c| {
                    (!before || c.before.formula.is_some()) && (!after || c.after.formula.is_some())
                })
            })
            && self
                .cells
                .windows(2)
                .all(|v| (v[0].sheet, v[0].row, v[0].col) < (v[1].sheet, v[1].row, v[1].col))
            && valid_style_palette(&self.style_palette)
            && self.cells.iter().all(|c| {
                self.sheets
                    .binary_search_by_key(&c.sheet, |s| s.sheet)
                    .is_ok()
                    && valid_cell_with_palette(c, &self.style_palette, self.keeps_formula_values())
            })
            && self.sheets.iter().all(|s| {
                s.sheet < crate::sync::MAX_SHEET_INDEX
                    && s.table_edit.as_ref().is_none_or(TableEdit::valid)
                    && !s.name.is_empty()
                    && s.name.len() <= crate::sync::MAX_SHORT_TEXT
                    && s.rules
                        .as_ref()
                        .is_none_or(|(a, b)| valid_rules(a) && valid_rules(b))
                    && s.validations
                        .as_ref()
                        .is_none_or(|(a, b)| valid_validations(a) && valid_validations(b))
                    && s.merges.as_ref().is_none_or(|(a, b)| {
                        a.len() <= MAX_ENTRIES
                            && b.len() <= MAX_ENTRIES
                            && a.iter().chain(b).all(valid_rect)
                            && crate::merges::are_disjoint(a)
                            && crate::merges::are_disjoint(b)
                    })
                    && s.hyperlinks.len() <= MAX_ENTRIES
                    && s.hyperlinks.windows(2).all(|w| (w[0].row, w[0].col) < (w[1].row, w[1].col))
                    && valid_changes(&s.hyperlinks, valid_link)
                    && valid_changes(&s.notes, valid_note)
                    && valid_changes(&s.threads, valid_thread)
                    && native::valid(s.sheet, &s.vm, &self.cells, self.native_guard(s.sheet))
                    && s.rich
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.rich.iter().all(|p| {
                        self.cells
                            .binary_search_by_key(&(s.sheet, p.row, p.col), |c| {
                                (c.sheet, c.row, c.col)
                            })
                            .is_ok_and(|i| {
                                let c = &self.cells[i];
                                runs_match_value(p.before.as_ref(), &c.before)
                                    && runs_match_value(p.after.as_ref(), &c.after)
                            })
                    })
                    && s.notes
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.threads
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.axis_clear.as_ref().is_none_or(|a| a.valid())
                    && s.widths.iter().all(|&(c, a, b)| {
                        c < crate::sync::MAX_COLS
                            && [a, b].iter().all(|x| x.is_finite() && *x >= 0.)
                    })
                    && s.hidden_rows_user.len() <= MAX_ENTRIES
                    && s.hidden_rows_user.windows(2).all(|w| w[0].0 < w[1].0)
                    && s.hidden_rows_user
                        .iter()
                        .all(|&(r, a, b)| r < crate::sync::MAX_ROWS && a != b)
                    && s.arrays.as_ref().is_none_or(ArrayRegions::valid)
                    && s.row_heights.len() <= MAX_ENTRIES
                    && s.row_heights.windows(2).all(|w| w[0].0 < w[1].0)
                    && s.row_heights.iter().all(|&(r, a, b)| {
                        r < crate::sync::MAX_ROWS
                            && a != b
                            && [a.0, b.0].iter().all(|h| h.is_finite() && *h >= 0.)
                    })
            })
    }
    // A computed DISPIMG id depends on other cells, including cells updated in this
    // same patch. Validate new bytes against the resulting sheet before installing.
    fn image_references_match(&self, wb: &Workbook) -> bool {
        if self.images.is_empty() { return true; }
        let (mut ids, computed) = referenced_images(&self.cells, self.destination);
        if self.images.keys().all(|id| ids.contains(id) || wb.cell_image_catalog.contains(id)) {
            return true;
        }
        if computed.is_empty() { return false; }
        let mut projected = wb.clone();
        for cell in &self.cells {
            let Some(sheet) = projected.sheets.get_mut(cell.sheet) else { return false };
            sheet.apply_collab_cell(cell.row, cell.col, cell.after.to_cell());
        }
        projected.cell_images.extend(self.images.clone());
        resolve_image_ids(&projected, self.destination, &computed, &mut ids);
        self.images.keys().all(|id| ids.contains(id) || wb.cell_image_catalog.contains(id))
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self.references.can_install(wb)
            && self.image_references_match(wb)
            && self
                .images
                .iter()
                .all(|(id, asset)| wb.cell_images.get(id).is_none_or(|old| old == asset))
            && self.sheets.iter().all(|s| {
                s.table_edit.as_ref().is_none_or(|t| {
                    wb.sheets
                        .get(s.sheet)
                        .is_some_and(|sh| sh.tables.iter().any(|v| v.name == t.before.name))
                })
            })
            && self
                .sheets
                .iter()
                .all(|s| wb.sheets.get(s.sheet).is_some_and(|sh| sh.name == s.name))
    }
    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        self.can_install(wb)
            && self.reorder.as_ref().is_none_or(|g| g.matches(wb, self.destination, forward))
            && self.references.matches(wb, forward)
            && self.atomic_links.as_deref().is_none_or(|links| links.matches(wb, forward))
            && self.broken_link.as_deref().is_none_or(|link| link.matches(wb, forward))
            && self.cells.iter().enumerate().all(|(i, c)| {
                // A newly spilled value can equal the requested literal. Legacy
                // replay would treat that write as a no-op, so require a retry.
                if !self.needs_dynamic_array_sync()
                    && wb.sheet(c.sheet).spilled.contains(&CellRef::new(c.row, c.col))
                {
                    return false;
                }
                if c.before != c.after
                    && wb
                        .sheet(c.sheet)
                        .rich_vm
                        .contains_key(&CellRef::new(c.row, c.col))
                    && !self
                        .sheets
                        .binary_search_by_key(&c.sheet, |s| s.sheet)
                        .is_ok_and(|i| self.sheets[i].changes_native_binding(c.row, c.col))
                {
                    return false; // newer local picture over the same error value
                }
                let sh = wb.sheet(c.sheet);
                // An input replacement drops old rich runs. Missing patch
                // metadata means that the old input was plain in both directions.
                // Explicit rich edits are compared by map_matches below.
                if c.changes_input()
                    && sh.rich.contains_key(&(c.row, c.col))
                    && !self
                        .sheets
                        .binary_search_by_key(&c.sheet, |s| s.sheet)
                        .is_ok_and(|idx| {
                            self.sheets[idx]
                                .rich
                                .binary_search_by_key(&(c.row, c.col), |p| (p.row, p.col))
                                .is_ok()
                        })
                {
                    return false;
                }
                let id = sh.explicit_style_of(c.row, c.col);
                let (exp_st, exp_ex) = c.resolve_style(!forward, &self.style_palette);
                let actual = ShiftValue::read_authored(wb.sheet(c.sheet), c.row, c.col);
                let expected = pick(&c.before, &c.after, !forward);
                (actual.formula == expected.formula && (actual.formula.is_some() || actual.value == expected.value))
                    && wb.sheet(c.sheet).is_declared_dynamic_formula(c.row, c.col) == self.declaration_at(i, !forward)
                    && id.map(|sid| wb.styles.get(sid)) == exp_st
                    && id
                        .map(|sid| StyleExtras::read(wb, sid))
                        .filter(|e| *e != StyleExtras::default())
                        .as_ref()
                        == exp_ex
            })
            && self.sheets.iter().all(|s| {
                let sh = wb.sheet(s.sheet);
                s.table_edit.as_ref().is_none_or(|t| t.matches(sh, forward))
                    && s.rules
                        .as_ref()
                        .is_none_or(|(a, b)| &sh.cf == pick(a, b, !forward))
                    && s.validations
                        .as_ref()
                        .is_none_or(|(a, b)| &sh.dv == pick(a, b, !forward))
                    && s.merges.as_ref().is_none_or(|(a, b)| {
                        sh.merges.as_slice() == pick(a, b, !forward).as_slice()
                    })
                    && s.arrays.as_ref().is_none_or(|regions| regions.matches(sh, forward))
                    && map_matches(&sh.hyperlinks, &s.hyperlinks, forward)
                    && map_matches(&sh.notes, &s.notes, forward)
                    && map_matches(&sh.threads, &s.threads, forward)
                    && map_matches(&sh.rich, &s.rich, forward)
                    && native::matches(sh, &s.vm, forward, self.native_guard(s.sheet))
                    && s.axis_clear.as_ref().is_none_or(|a| a.matches(wb, sh, forward))
                    && s.widths
                        .iter()
                        .all(|(c, a, b)| sh.cols.size(*c) == *pick(a, b, !forward))
                    && s.hidden_rows_user.iter().all(|&(r, a, b)| {
                        sh.hidden_rows_user.contains(&r) == *pick(&a, &b, !forward)
                    })
                    && s.row_heights.iter().all(|(r, a, b)| {
                        let &(height, auto) = pick(a, b, !forward);
                        (sh.rows.size(*r) - height).abs() < 0.02
                            && sh.auto_row_heights.contains(r) == auto
                    })
            })
            && self.keeps_late_dependencies(wb, forward)
            && self.keeps_link_numbers(wb, forward)
    }

    /// The edit rewrites only the formulas it recorded. One written later must not be left with
    /// the number of another workbook.
    fn keeps_link_numbers(&self, wb: &Workbook, forward: bool) -> bool {
        let Some(link) = self.broken_link.as_deref() else { return true };
        let mut projected = wb.clone();
        self.apply_committed(&mut projected, forward)
            && !link.leaves_stale_number(wb, &projected, forward)
    }

    fn keeps_late_dependencies(&self, wb: &Workbook, forward: bool) -> bool {
        let Some(links) = self.atomic_links.as_deref() else { return true };
        let retained = if forward { links.after.len() } else { links.before.len() };
        if retained >= wb.links.len() { return true; }
        // Only the inverse of an attachment normally takes this path. Do not
        // treat consumers removed by the *same* undo as late dependencies.
        let mut projected = wb.clone();
        self.apply_committed(&mut projected, forward)
            && !crate::xlinks::uses_removed_sources(wb, &projected)
    }
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        // Reject bindings absent from the shared book. Inverse replay can restore
        // the only occurrence from the original transaction, so check only Forward.
        let mut unverified: BTreeSet<u32> = self
            .sheets
            .iter()
            .flat_map(|s| &s.vm)
            .filter(|p| p.before != p.after)
            .filter_map(|p| p.after)
            .collect();
        if !unverified.is_empty() {
            for sh in &wb.sheets {
                for id in sh.rich_vm.values() {
                    unverified.remove(id);
                    if unverified.is_empty() { break; }
                }
                if unverified.is_empty() { break; }
            }
            if !unverified.is_empty() {
                return None;
            }
        }
        self.matches(wb, true).then(|| {
            let mut accepted = self.clone();
            accepted.added_images = accepted.images.keys().filter(|id| !wb.cell_image_catalog.contains(*id)).cloned().collect();
            accepted
        })
    }
    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }
    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }
    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let carries_formula_values = self.carries_formula_values();
        let mut interned_palette = vec![None; self.style_palette.len()];
        for c in &self.cells {
            let sh = wb.sheet_mut(c.sheet);
            let value = pick(&c.before, &c.after, forward);
            // A Gen 6 host can include a cached spill result as an unchanged
            // cell. Match its comparison so that result never becomes a literal.
            let current = if self.needs_dynamic_array_sync() {
                ShiftValue::read_authored(sh, c.row, c.col)
            } else {
                ShiftValue::read(sh, c.row, c.col)
            };
            if current != *value
                || (carries_formula_values && value.formula.is_some()
                    && ValueWire::from(&sh.value(c.row, c.col)) != value.value)
            {
                sh.apply_collab_cell(c.row, c.col, value.to_cell());
            }
            c.apply_style_with_palette(wb, forward, &self.style_palette, Some(&mut interned_palette));
        }
        self.apply_metadata(wb, forward, |_, _, _| true);
        true
    }
    pub fn apply_metadata(
        &self,
        wb: &mut Workbook,
        forward: bool,
        accepts: impl Fn(usize, u32, u32) -> bool,
    ) {
        // A later cell edit wins over the entire input, including its declaration.
        for &(index, before, after) in self.declared_inputs() {
            let c = &self.cells[index as usize];
            if accepts(c.sheet, c.row, c.col) {
                wb.sheet_mut(c.sheet).set_dynamic_formula_declaration(
                    c.row, c.col, if forward { after } else { before },
                );
            }
        }
        if forward {
            for (id, asset) in &self.images {
                wb.retired_cell_images.remove(id);
                wb.cell_image_catalog.insert(id.clone());
                wb.cell_images.entry(id.clone()).or_insert_with(|| asset.clone());
            }
        } else {
            crate::cell_images::undo_image_additions(wb, self.added_images.iter().cloned());
        }
        for s in &self.sheets {
            if let Some(edit) = &s.table_edit {
                let had_adv = wb
                    .sheets
                    .get(s.sheet)
                    .is_some_and(crate::Sheet::has_active_in_place_advanced_filter);
                let sh = wb.sheet_mut(s.sheet);
                edit.apply(sh, forward);
                if edit.before.filter != edit.after.filter || edit.filter {
                    sh.filter_dirty = true;
                    // The cells travel without results. The filter needs those of the new row.
                    let new: Vec<_> = self.cells.iter()
                        .filter(|c| forward && c.sheet == s.sheet && c.after.formula.is_some())
                        .map(|c| (c.sheet, c.row, c.col))
                        .collect();
                    if !had_adv && crate::formula::eval_new_formulas(wb, &new) {
                        wb.refresh_table_filter_rows_unchecked(s.sheet);
                    }
                }
            }
            if let Some(axis) = &s.axis_clear {
                axis.apply(wb, s.sheet, forward);
            }
            let sh = wb.sheet_mut(s.sheet);
            if let Some((a, b)) = &s.rules {
                sh.cf.clone_from(pick(a, b, forward));
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
            if let Some((a, b)) = &s.validations {
                sh.dv.clone_from(pick(a, b, forward));
                sh.dv_dirty = true;
            }
            if let Some(regions) = &s.arrays {
                regions.apply(sh, forward);
            }
            if let Some((a, b)) = &s.merges {
                sh.merges = pick(a, b, forward).clone().into();
                sh.merges_dirty = true;
            }
            if !s.notes.is_empty() {
                apply_map(&mut sh.notes, &s.notes, forward);
                sh.notes_dirty = true;
            }
            if !s.hyperlinks.is_empty() {
                apply_map(&mut sh.hyperlinks, &s.hyperlinks, forward);
                sh.hyperlinks_dirty = true;
                sh.bump_display_style_revision();
            }
            if !s.threads.is_empty() {
                apply_map(&mut sh.threads, &s.threads, forward);
                sh.threads_dirty = true;
            }
            for p in s.rich.iter().filter(|p| accepts(s.sheet, p.row, p.col)) {
                apply_map(&mut sh.rich, std::slice::from_ref(p), forward);
                sh.rich_dirty = true;
            }
            native::install(sh, &s.vm, forward, |r, c| accepts(s.sheet, r, c));
            if !s.widths.is_empty() {
                sh.cols
                    .set_many(s.widths.iter().map(|(c, a, b)| (*c, *pick(a, b, forward))));
                sh.layout_dirty = true;
            }
            if !s.hidden_rows_user.is_empty() {
                for &(r, a, b) in &s.hidden_rows_user {
                    if *pick(&a, &b, forward) {
                        sh.hidden_rows_user.insert(r);
                    } else {
                        sh.hidden_rows_user.remove(&r);
                    }
                }
                sh.layout_dirty = true;
                sh.bump_display_style_revision();
            }
            if !s.row_heights.is_empty() {
                let updates: Vec<_> = s
                    .row_heights
                    .iter()
                    .map(|(r, a, b)| {
                        let &(height, auto) = pick(a, b, forward);
                        (*r, height, auto)
                    })
                    .collect();
                wb.apply_row_height_changes(s.sheet, &updates);
            }
        }
        self.references.apply(wb, forward);
        if let Some(links) = self.atomic_links.as_deref() { links.apply(wb, forward); }
        if let Some(link) = self.broken_link.as_deref() {
            link.apply(wb, forward);
        }
        wb.dirty = true;
    }
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.no_metadata_changes()
    }

    /// Only ordinary cell values, formulas or cell styles. A cut, reorder,
    /// declaration or object update has its own acknowledgement requirements.
    pub fn is_plain_cell_edit(&self) -> bool {
        !self.cells.is_empty()
            && !self.cut
            && !self.rich_edit
            && self.reorder.is_none()
            && self.move_range.is_none()
            && !self.needs_dynamic_array_sync()
            && !self.needs_atomic_xlinks()
            && self.no_metadata_changes()
    }

    fn no_metadata_changes(&self) -> bool {
        self.images.is_empty()
            && !self.needs_arrays_links_gen13()
            && self.references.is_empty()
            && !self.sheets.iter().any(PasteSheet::clears_axis_styles)
            && self.sheets.iter().all(|s| {
                s.table_edit.is_none()
                    && s.rules.is_none()
                    && s.validations.is_none()
                    && s.merges.is_none()
                    && s.notes.is_empty()
                    && s.threads.is_empty()
                    && s.hyperlinks.is_empty()
                    && s.rich.is_empty()
                    && s.vm.is_empty()
                    && s.widths.is_empty()
                    && s.hidden_rows_user.is_empty()
                    && s.row_heights.is_empty()
            })
    }
    pub fn label(&self) -> &'static str {
        if self.sheets.iter().any(PasteSheet::clears_axis_styles) {
            "清除全部"
        } else if let Some(g) = &self.reorder {
            if g.dedup { "删除重复" } else { "排序" }
        } else if self.breaks_link() {
            "断开外部链接"
        } else if !self.images.is_empty() {
            "插入单元格图片"
        } else if self.sheets.iter().any(|s| s.table_edit.is_some()) {
            "编辑表格"
        } else if self.rich_edit {
            "编辑富文本"
        } else if self.cut {
            "剪切粘贴"
        } else if self.cells.is_empty()
            && self.sheets.iter().any(|s| s.validations.is_some())
            && self.sheets.iter().all(|s| {
                s.rules.is_none()
                    && s.merges.is_none()
                    && s.notes.is_empty()
                    && s.threads.is_empty()
                    && s.hyperlinks.is_empty()
                    && s.rich.is_empty()
                    && s.vm.is_empty()
                    && s.widths.is_empty()
                    && s.hidden_rows_user.is_empty()
                    && s.row_heights.is_empty()
            })
        {
            "数据验证"
        } else if self.cells.is_empty()
            && self.sheets.iter().any(|s| s.rules.is_some())
            && self.sheets.iter().all(|s| {
                s.validations.is_none()
                    && s.merges.is_none()
                    && s.notes.is_empty()
                    && s.threads.is_empty()
                    && s.hyperlinks.is_empty()
                    && s.rich.is_empty()
                    && s.vm.is_empty()
                    && s.widths.is_empty()
                    && s.hidden_rows_user.is_empty()
                    && s.row_heights.is_empty()
            })
        {
            "条件格式"
        } else {
            "粘贴"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_input_replacement_cannot_overwrite_new_or_changed_character_runs_in_either_direction()
    {
        use crate::Value;
        let text = |s: &str| Cell {
            value: Value::text(s),
            formula: None,
        };
        let runs = |a: &str, b: &str, bold: bool| {
            vec![
                RichRun {
                    bold,
                    italic: !bold,
                    ..RichRun::plain(a)
                },
                RichRun::plain(b),
            ]
        };
        for original_rich in [false, true] {
            let mut before = Workbook::new_blank();
            let sh = before.sheet_mut(0);
            sh.set(0, 0, text("甲乙"));
            sh.set(0, 1, text("unchanged"));
            if original_rich {
                sh.rich.insert((0, 0), runs("甲", "乙", false));
            }
            let mut after = before.clone();
            let sh = after.sheet_mut(0);
            sh.set(0, 0, text("乙丙"));
            sh.set(0, 1, text("changed"));
            sh.rich.remove(&(0, 0));
            let made = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
            let bytes = serde_json::to_vec(&made).unwrap();
            let patch: ConditionalPastePatch = serde_json::from_slice(&bytes).unwrap();
            let mut copy = before.clone();
            for forward in [true, false, true] {
                let clean = if forward { &before } else { &after };
                let matching = if forward { &after } else { &before };
                let mut conflict = clean.clone();
                let styled = if forward {
                    runs("甲", "乙", true)
                } else {
                    runs("乙", "丙", true)
                };
                conflict.sheet_mut(0).rich.insert((0, 0), styled.clone());
                conflict.dirty = false;
                assert!(!patch.matches(&conflict, forward));
                assert!(!patch.matches_replica(&conflict, forward));
                if forward {
                    assert!(patch.canonical_forward(&conflict).is_none());
                }
                assert!(!patch.apply(&mut conflict, forward));
                assert_eq!(conflict.sheet(0).value(0, 0), clean.sheet(0).value(0, 0));
                assert_eq!(conflict.sheet(0).value(0, 1), clean.sheet(0).value(0, 1));
                assert_eq!(conflict.sheet(0).rich.get(&(0, 0)), Some(&styled));
                assert!(!conflict.dirty);
                assert!(patch.matches(&copy, forward));
                assert!(patch.apply(&mut copy, forward));
                assert_eq!(copy.sheet(0).value(0, 0), matching.sheet(0).value(0, 0));
                assert_eq!(copy.sheet(0).value(0, 1), matching.sheet(0).value(0, 1));
                assert_eq!(copy.sheet(0).rich, matching.sheet(0).rich);
            }
        }
    }

    #[test]
    fn style_only_paste_preserves_concurrent_character_runs_without_requiring_plain_text() {
        let mut before = Workbook::new_blank();
        before.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: crate::Value::text("甲乙"),
                formula: None,
            },
        );
        let mut after = before.clone();
        let style = after.styles.intern(crate::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        after.sheet_mut(0).set_style(0, 0, style);
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        let rich = vec![
            RichRun {
                bold: true,
                ..RichRun::plain("甲")
            },
            RichRun::plain("乙"),
        ];
        let mut copy = before;
        copy.sheet_mut(0).rich.insert((0, 0), rich.clone());
        for apply in [true, false] {
            assert!(patch.apply(&mut copy, apply));
            assert_eq!(copy.sheet(0).rich.get(&(0, 0)), Some(&rich));
            assert_eq!(copy.styles.get(copy.sheet(0).style_of(0, 0)).wrap, apply);
        }
    }

    #[test]
    fn declared_inputs_round_trip_and_reject_invalid_or_stale_declarations() {
        let mut before = Workbook::new_blank();
        let formula = |s: &str| Cell { value: crate::Value::Number(2.), formula: Some(s.into()) };
        let sh = before.sheet_mut(0);
        sh.set_with_dynamic_declaration(0, 0, formula("=1+1"), true);
        sh.set_with_dynamic_declaration(1, 0, formula("=1+1"), false);
        sh.set_with_dynamic_declaration(2, 0, formula("=1+1"), true);
        let mut after = before.clone();
        let sh = after.sheet_mut(0);
        sh.set_dynamic_formula_declaration(0, 0, false);
        sh.set_dynamic_formula_declaration(1, 0, true);
        sh.set_with_dynamic_declaration(2, 0, formula("=2+0"), true);
        sh.set(3, 0, Cell { value: crate::Value::Number(3.), formula: None });
        let p = ConditionalPastePatch::between(&before, &after, 0, true, false).unwrap();
        let patch: ConditionalPastePatch = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert_eq!(patch.declared_inputs(), [(0, true, false), (1, false, true), (2, true, true)]);
        let mut peer = before.clone();
        for forward in [true, false, true] {
            assert!(patch.apply(&mut peer, forward));
            let expected = if forward { &after } else { &before };
            assert_eq!(peer.sheet(0).dynamic_formula_declarations(), expected.sheet(0).dynamic_formula_declarations());
            assert_eq!(peer.sheet(0).formula_of(2, 0), expected.sheet(0).formula_of(2, 0));
        }
        for entries in [
            vec![(4, true, false)], vec![(1, false, true), (1, false, true)],
            vec![(1, true, false), (0, false, true)], vec![(3, false, true)], vec![(0, false, false)],
        ] {
            let mut invalid = patch.clone();
            invalid.declarations = Some(entries);
            assert!(!invalid.wire_valid());
        }
        let mut old = patch.clone();
        old.declarations = None;
        assert!(serde_json::to_value(&old).unwrap().get("declarations").is_none());
        assert!(!old.matches(&before, true));
        let mut newer = before.clone();
        newer.sheet_mut(0).set_dynamic_formula_declaration(0, 0, false);
        assert!(!patch.matches(&newer, true));
        patch.apply_metadata(&mut before, true, |_, r, _| r != 0);
        assert!(before.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(before.sheet(0).is_declared_dynamic_formula(1, 0));
    }

    #[test]
    fn legacy_unchanged_spill_cache_stays_derived_but_new_literal_blocks_the_spill() {
        let mut before = Workbook::new_blank();
        before.sheet_mut(0).set(0, 0, Cell {
            value: crate::Value::Empty, formula: Some("=SEQUENCE(3,1)".into()),
        });
        crate::formula::recalc_all_force(&mut before);
        let mut after = before.clone();
        after.sheet_mut(0).set(1, 0, Cell { value: crate::Value::Number(2.), formula: None });
        let patch = ConditionalPastePatch::between(&before, &after, 0, true, false).unwrap();
        assert_eq!(patch.cells.len(), 1);
        assert!(patch.needs_dynamic_array_sync() && patch.declared_inputs().is_empty());
        assert_eq!(patch.cells[0].before.value, ValueWire::Empty);
        let mut legacy = patch.clone();
        legacy.declarations = None;
        assert!(!legacy.matches(&before, true));
        legacy.cells[0].before = legacy.cells[0].after.clone();
        let mut replica = before.clone();
        assert!(!legacy.matches(&replica, true));
        assert!(legacy.apply_committed(&mut replica, true));
        assert!(replica.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        for forward in [true, false] {
            assert!(patch.apply(&mut replica, forward));
            crate::formula::recalc_all_force(&mut replica);
            let sh = replica.sheet(0);
            assert_eq!(sh.spilled.contains(&CellRef::new(1, 0)), !forward);
            assert_eq!(crate::formula::is_cached_spill_error(&sh.value(0, 0)), forward);
        }
    }

    #[test]
    fn reorder_rejects_declaration_changes_in_an_unchanged_row() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: crate::Value::Number(7.), formula: None });
        sh.set(2, 0, Cell { value: crate::Value::Number(9.), formula: Some("=3*3".into()) });
        let mut after = wb.clone();
        after.sheet_mut(0).set(0, 0, Cell::default());
        let p = ConditionalPastePatch::between_reorder(&wb, &after, 0, (0, 0, 2, 0), false).unwrap();
        assert!(p.matches(&wb, true));
        wb.sheet_mut(0).set_dynamic_formula_declaration(2, 0, true);
        assert!(!p.matches(&wb, true));
        assert!(!p.needs_dynamic_array_sync());
        after.sheet_mut(0).set_dynamic_formula_declaration(2, 0, true);
        let guarded = ConditionalPastePatch::between_reorder(&wb, &after, 0, (0, 0, 2, 0), false).unwrap();
        assert!(guarded.needs_dynamic_array_sync());
        assert!(guarded.declared_inputs().is_empty());
        assert!(guarded.matches(&wb, true));
    }

    #[test]
    fn manual_cut_keeps_cached_formula_results_on_wire_and_through_undo() {
        let mut before = Workbook::new_blank();
        before.calc_manual = true;
        let cached = Cell { value: crate::Value::Number(78.), formula: Some("1+2".into()) };
        before.sheet_mut(0).set(0, 0, cached.clone());
        let mut after = before.clone();
        after.sheet_mut(0).set(0, 0, Cell::default());
        after.sheet_mut(0).set(0, 1, cached.clone());
        let generated = ConditionalPastePatch::between(&before, &after, 0, true, false).unwrap();
        let patch: ConditionalPastePatch = serde_json::from_slice(&serde_json::to_vec(&generated).unwrap()).unwrap();
        assert!(patch.carries_formula_values());
        let mut peer = before.clone();
        for forward in [true, false, true] {
            assert!(patch.apply(&mut peer, forward));
            assert_eq!(peer.sheet(0).get(0, u32::from(forward)).as_deref(), Some(&cached));
            assert_eq!(peer.sheet(0).value(0, u32::from(!forward)), crate::Value::Empty);
        }
        // An earlier sender left formula results empty. Its original input-only
        // patch still validates and can be applied to the same workbook.
        let mut legacy = patch;
        for c in &mut legacy.cells {
            for v in [&mut c.before, &mut c.after] {
                if v.formula.is_some() { v.value = ValueWire::Empty; }
            }
        }
        assert!(!legacy.carries_formula_values());
        assert!(legacy.apply(&mut before, true));
        assert_eq!(before.sheet(0).formula_of(0,1), Some("1+2"));
    }

    #[test]
    fn conditional_paste_wire_binds_runs_to_their_cell_input_and_validates_styles() {
        let mut before = Workbook::new_blank();
        before.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: crate::Value::Text("金额".into()),
                formula: None,
            },
        );
        let mut after = before.clone();
        let mut run = RichRun::plain("金额");
        run.italic = true;
        after.sheet_mut(0).rich.insert((0, 0), vec![run]);
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, true).unwrap();
        assert!(patch.matches(&before, true));
        let mut wrong = patch.clone();
        wrong.sheets[0].rich[0].after.as_mut().unwrap()[0].text = "另一格".into();
        assert!(!wrong.wire_valid());
        let mut wrong = patch.clone();
        wrong.sheets[0].rich[0].row = 1;
        assert!(!wrong.wire_valid());
        let mut wrong = patch.clone();
        wrong.cells[0].after_style = Some(CellStyle {
            size: f32::INFINITY,
            ..Default::default()
        });
        assert!(!wrong.wire_valid());
        let mut wrong = patch;
        wrong.cells[0].before.formula = Some("1+2".into());
        assert!(!wrong.wire_valid());
    }

    #[test]
    fn portable_move_range_roundtrip_validation_and_inversion() {
        let ext = crate::refs::ExternalBookMatcher {
            indices: vec![1],
            file_names: vec!["booka.xlsx".into()],
            ..Default::default()
        };
        // 1. Contiguous move across sheets
        let mr = PortableMoveRange {
            src_sheet: "Sheet1".into(),
            src_rect: (1, 0, 3, 1),
            dst_sheet: "Sheet2".into(),
            dr: 4,
            dc: 2,
            rows: None,
            dest_rows: None,
        };
        assert!(mr.valid());
        let fwd = mr.to_external_ref_change(true).unwrap();
        let inv = mr.to_external_ref_change(false).unwrap();
        let f0 = "=SUM([1]Sheet1!A2:B4)";
        let f1 = match &fwd {
            crate::xlinks::ExternalRefChange::MoveRange {
                src_sheet, src_rect, dst_sheet, dr, dc, rows, dest_rows,
            } => crate::refs::relocate_external_moved_range(
                f0, src_sheet, *src_rect, dst_sheet, *dr, *dc, rows.as_deref(), dest_rows.as_deref(), &ext,
            ),
            _ => unreachable!(),
        };
        assert_eq!(f1, "=SUM([1]Sheet2!C6:D8)");
        let f2 = match &inv {
            crate::xlinks::ExternalRefChange::MoveRange {
                src_sheet, src_rect, dst_sheet, dr, dc, rows, dest_rows,
            } => crate::refs::relocate_external_moved_range(
                &f1, src_sheet, *src_rect, dst_sheet, *dr, *dc, rows.as_deref(), dest_rows.as_deref(), &ext,
            ),
            _ => unreachable!(),
        };
        assert_eq!(f2, f0);

        // 2. Filtered non-contiguous rows -> filtered dest_rows roundtrip inversion
        let filt = PortableMoveRange {
            src_sheet: "Sheet1".into(),
            src_rect: (1, 0, 5, 0),
            dst_sheet: "Sheet1".into(),
            dr: 9,
            dc: 1,
            rows: Some(vec![1, 3, 5]),
            dest_rows: Some(vec![10, 12, 15]),
        };
        assert!(filt.valid());
        let fwd_f = filt.to_external_ref_change(true).unwrap();
        let inv_f = filt.to_external_ref_change(false).unwrap();
        let s0 = "=[1]Sheet1!A2+[1]Sheet1!A4+[1]Sheet1!A6";
        let s1 = match &fwd_f {
            crate::xlinks::ExternalRefChange::MoveRange {
                src_sheet, src_rect, dst_sheet, dr, dc, rows, dest_rows,
            } => crate::refs::relocate_external_moved_range(
                s0, src_sheet, *src_rect, dst_sheet, *dr, *dc, rows.as_deref(), dest_rows.as_deref(), &ext,
            ),
            _ => unreachable!(),
        };
        assert_eq!(s1, "=[1]Sheet1!B11+[1]Sheet1!B13+[1]Sheet1!B16");
        let s2 = match &inv_f {
            crate::xlinks::ExternalRefChange::MoveRange {
                src_sheet, src_rect, dst_sheet, dr, dc, rows, dest_rows,
            } => crate::refs::relocate_external_moved_range(
                &s1, src_sheet, *src_rect, dst_sheet, *dr, *dc, rows.as_deref(), dest_rows.as_deref(), &ext,
            ),
            _ => unreachable!(),
        };
        assert_eq!(s2, s0);

        // 3. Invalid geometries rejected
        let mut bad = filt.clone();
        bad.dest_rows = Some(vec![10, 12]);
        assert!(!bad.valid());
        let mut bad_oob = mr.clone();
        bad_oob.dc = -1;
        assert!(!bad_oob.valid());

        // 4. Patch serialization omits move_range when None, preserves when Some(cut=true)
        let mut before = Workbook::new_blank();
        before.sheet_mut(0).set(1, 0, Cell { value: crate::Value::Number(10.), formula: None });
        let mut after = before.clone();
        after.sheet_mut(0).set(1, 0, Cell::default());
        after.sheet_mut(0).set(5, 2, Cell { value: crate::Value::Number(10.), formula: None });
        let plain = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        assert!(serde_json::to_value(&plain).unwrap().get("move_range").is_none());
        assert!(plain.with_move_range(Some(mr.clone())).is_none(), "non-cut patch must reject move_range");
        let cut_patch = ConditionalPastePatch::between(&before, &after, 0, true, false)
            .unwrap()
            .with_move_range(Some(mr.clone()))
            .unwrap();
        let decoded: ConditionalPastePatch =
            serde_json::from_slice(&serde_json::to_vec(&cut_patch).unwrap()).unwrap();
        assert_eq!(decoded.move_range(), Some(&mr));
        assert!(decoded.wire_valid());
    }
}

#[test]
fn table_edit_compares_the_affected_table_and_preserves_independent_filters() {
    use crate::{sort_filter::Filter, table::Table};
    let mut before = Workbook::new_blank();
    let sh = before.sheet_mut(0);
    let table = Table {
        name: "Qty".into(),
        display: "Qty".into(),
        columns: vec!["Q".into()],
        range: (2, 1, 6, 1),
        ..Default::default()
    };
    sh.filter = Some(Filter {
        range: table.range,
        ..Default::default()
    });
    sh.tables.push(table);
    let mut after = before.clone();
    after.sheet_mut(0).tables[0].range.2 = 7;
    after.sheet_mut(0).filter.as_mut().unwrap().range.2 = 7;
    let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
    let mut concurrent = before.clone();
    concurrent.sheet_mut(0).tables[0].style_name = "TableStyleLight1".into();
    assert!(!patch.apply(&mut concurrent, true));
    assert_eq!(concurrent.sheet(0).filter.as_ref().unwrap().range.2, 6);
    let mut replica = before;
    replica
        .sheet_mut(0)
        .filter
        .as_mut()
        .unwrap()
        .allows
        .insert(1, ["Y".to_string()].into());
    assert!(patch.apply(&mut replica, true));
    assert!(patch.apply(&mut replica, false));
    let filter = replica.sheet(0).filter.as_ref().unwrap();
    assert_eq!(filter.range.2, 6);
    assert!(filter.allows.get(&1).unwrap().contains("Y"));
}

#[test]
fn snapshots_exclude_undone_images_and_edits_recognize_excel_formula_spelling() {
    use crate::cell_images::CellImage;
    let mut book = Workbook::new_blank();
    let asset=CellImage {data: std::sync::Arc::new(vec![1,2]), width:1,height:1,ext:"png".into(),alt:"test".into()};
    book.cell_images.insert("ID_keep".into(),asset.clone());
    book.cell_images.insert("ID_undone".into(),asset);
    let blank = book.clone();
    book.sheet_mut(0).set(2,1,Cell {value: crate::Value::Empty,formula:Some("=DISPIMG(\"ID_keep\", 1)".into())});
    let patch=ConditionalPastePatch::between(&blank,&book,0,false,false).unwrap();
    assert!(patch.adds_images());
    let overlay=super::overlay::CellShiftOverlay::capture(&book);
    let mut guest=Workbook::new_blank();
    assert!(overlay.apply_to_adopting_sheets(&mut guest));
    assert!(guest.cell_images.contains_key("ID_keep"));
    assert!(!guest.cell_images.contains_key("ID_undone"));
    assert!(!super::overlay::CellShiftOverlay::capture(&blank).has_cell_images());
}

#[test]
fn image_snapshots_resolve_dynamic_ids_without_exporting_undo_history() {
    use crate::cell_images::{CellImage, used_assets};
    let mut book = Workbook::new_blank();
    let asset = CellImage {
        data: std::sync::Arc::new(vec![1, 2]), width: 1, height: 1,
        ext: "png".into(), alt: "visible".into(),
    };
    for id in ["ID_active", "ID_alternate", "ID_private"] {
        book.cell_images.insert(id.into(), asset.clone());
    }
    book.sheet_mut(0).set(0, 0, Cell { value: crate::Value::Text("ID_active".into()), formula: None });
    let blank = book.clone();
    book.sheet_mut(0).set(0, 1, Cell {
        value: crate::Value::Empty,
        formula: Some(r#"=LET(photo,A1,IF(TRUE,DISPIMG(photo,1),DISPIMG("ID_alternate",1)))"#.into()),
    });
    book.sheet_mut(0).set(1, 1, Cell { value: crate::Value::Empty, formula: Some("=DISPIMG(".into()) });
    let assets = used_assets(&book);
    assert_eq!(assets.len(), 2);
    assert!(assets.contains_key("ID_active") && assets.contains_key("ID_alternate"));

    let mut two = blank.clone();
    two.sheet_mut(0).set(0, 1, Cell {
        value: crate::Value::Empty,
        formula: Some(r#"=IF(TRUE,DISPIMG("ID_active",1),DISPIMG("ID_alternate",1))"#.into()),
    });
    let patch = ConditionalPastePatch::between(&blank, &two, 0, false, false).unwrap();
    assert_eq!(patch.images.len(), 2);
    assert!(patch.wire_valid());
}


#[test]
fn image_transactions_resolve_staged_dynamic_inputs_and_reject_unreferenced_new_bytes() {
    use crate::{Value, cell_images::CellImage};
    let original = Workbook::new_blank();
    let mut edited = original.clone();
    let asset = CellImage {
        data: std::sync::Arc::new(vec![1, 2]),
        width: 1,
        height: 1,
        ext: "png".into(),
        alt: "选中".into(),
    };
    edited.cell_images.insert("ID_pick".into(), asset.clone());
    edited.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("ID_pick".into()),
            formula: None,
        },
    );
    edited.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=LET(key,A1,DISPIMG(key,1))".into()),
        },
    );
    let patch = ConditionalPastePatch::between(&original, &edited, 0, false, false).unwrap();
    assert_eq!(patch.images.keys().collect::<Vec<_>>(), vec!["ID_pick"]);
    let mut replica = original.clone();
    let mut invalid = patch.clone();
    invalid.images.insert("ID_unrelated".into(), asset);
    assert!(!invalid.can_install(&replica));
    assert!(patch.apply(&mut replica, true));
    assert!(replica.cell_image_catalog.contains("ID_pick"));
    assert!(patch.apply(&mut replica, false));
    assert!(replica.cell_images.is_empty() && replica.cell_image_catalog.is_empty());
    assert!(patch.apply(&mut replica, true));
    assert!(replica.cell_images.contains_key("ID_pick"));
}

#[test]
fn image_package_keeps_inactive_selector_assets_after_save_and_snapshot() {
    use crate::{
        Value,
        cell_images::{CellImage, resolve, used_assets},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.xlsx");
    let mut book = Workbook::new_blank();
    for (col, id) in [(0, "PhotoA"), (1, "PhotoB"), (2, "UndoOnly")] {
        book.cell_images.insert(
            id.into(),
            CellImage {
                data: std::sync::Arc::new(vec![col as u8 + 1]),
                width: 1,
                height: 1,
                ext: "png".into(),
                alt: id.into(),
            },
        );
        if col < 2 {
            book.cell_image_catalog.insert(id.into());
            book.sheet_mut(0).set(
                0,
                col,
                Cell {
                    value: Value::Text(id.into()),
                    formula: None,
                },
            );
        }
    }
    crate::cell_images::undo_image_additions(&mut book, std::iter::once("UndoOnly".into()));
    assert!(!book.cell_images.contains_key("UndoOnly"));
    let lookup = "=DISPIMG(IF(D1,A1,B1),1)";
    book.sheet_mut(0).set(
        0,
        3,
        Cell {
            value: Value::Bool(true),
            formula: None,
        },
    );
    book.sheet_mut(0).set(
        0,
        4,
        Cell {
            value: Value::Empty,
            formula: Some(lookup.into()),
        },
    );
    crate::xlsx::save_atomic(&path, &book).unwrap();
    let mut host = crate::xlsx::load(&path).unwrap();
    assert_eq!(
        host.cell_image_catalog
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["PhotoA", "PhotoB"]
    );
    let encrypted = dir.path().join("protected-catalog.xlsx");
    let mut protected = host.clone();
    protected.encryption = Some(crate::crypto::EncryptionSettings { password: "test".into(), spin: 5 });
    crate::xlsx::save_atomic(&encrypted,&protected).unwrap();
    let mut reopened = crate::xlsx::load_with_password(&encrypted,"test").unwrap();
    assert_eq!(reopened.cell_image_catalog, host.cell_image_catalog);

    // Overwriting the source removes just the retired addition, even if another
    // live photo is being written in the same save.
    reopened.encryption = None;
    reopened.sheet_mut(0).set(0,4,Cell::default());
    crate::cell_images::undo_image_additions(&mut reopened, std::iter::once("PhotoA".into()));
    let replacement = reopened.cell_images["PhotoB"].clone();
    reopened.cell_images.insert("PhotoC".into(),replacement);
    reopened.cell_image_catalog.insert("PhotoC".into());
    let plain = dir.path().join("pruned.xlsx");
    crate::xlsx::save_atomic(&plain,&reopened).unwrap();
    let pruned = crate::xlsx::load(&plain).unwrap();
    assert_eq!(pruned.cell_image_catalog.iter().map(String::as_str).collect::<Vec<_>>(), ["PhotoB","PhotoC"]);

    let mut guest = host.clone();
    guest.cell_images.clear();
    guest.cell_image_catalog.clear();
    assert!(super::overlay::CellShiftOverlay::capture(&host).apply_to_adopting_sheets(&mut guest));
    for replica in [&mut host, &mut guest] {
        replica.sheet_mut(0).set(
            0,
            3,
            Cell {
                value: Value::Bool(false),
                formula: None,
            },
        );
        let selected = resolve(replica, 0, 0, 4, lookup).unwrap();
        assert_eq!(selected.source, "PhotoB");
        assert_eq!(replica.cell_images[&selected.source].alt, "PhotoB");
        assert!(!used_assets(replica).contains_key("UndoOnly"));
    }
}

#[test]
fn validations_patch_round_trips_validates_and_reverts() {
    use crate::dv::{DataValidation, DvKind};
    let mut before = Workbook::new_blank();
    let base_rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };
    before.sheet_mut(0).dv.push(base_rule.clone());
    let mut after = before.clone();
    let pasted_rule = DataValidation {
        ranges: vec![(12, 14, 14, 14)],
        ..base_rule.clone()
    };
    after.sheet_mut(0).dv.push(pasted_rule.clone());

    let generated = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
    let patch: ConditionalPastePatch =
        serde_json::from_slice(&serde_json::to_vec(&generated).unwrap()).unwrap();
    assert!(patch.uses_validations());
    assert!(!patch.is_empty());
    assert_eq!(patch.label(), "数据验证");
    assert_eq!(patch.sheets[0].changed_validation_ranges(), [(12, 14, 14, 14)]);
    assert!(patch.affects_metadata(0, 13, 14));
    assert!(!patch.affects_metadata(0, 11, 14));

    let mut invalid = patch.clone();
    invalid.sheets[0].validations.as_mut().unwrap().1[1].ranges.clear();
    assert!(!invalid.wire_valid());

    let mut concurrent = before.clone();
    concurrent.sheet_mut(0).dv[0].f1 = r#""已修改""#.into();
    assert!(!patch.apply(&mut concurrent, true));

    let mut replica = before.clone();
    assert!(patch.apply(&mut replica, true));
    assert_eq!(replica.sheet(0).dv, [base_rule.clone(), pasted_rule.clone()]);
    assert!(patch.apply(&mut replica, false));
    assert_eq!(replica.sheet(0).dv, [base_rule.clone()]);
    assert!(patch.apply(&mut replica, true));
    assert_eq!(replica.sheet(0).dv, [base_rule, pasted_rule]);
}

#[test]
fn changed_validation_ranges_handles_duplicates_swaps_and_large_rule_lists() {
    use crate::dv::{DataValidation, DvKind};
    let rule = |r: u32, f1: &str| DataValidation {
        ranges: vec![(r, 0, r, 0)],
        kind: DvKind::List,
        f1: f1.into(),
        ..Default::default()
    };
    let make_sheet = |before: Vec<DataValidation>, after: Vec<DataValidation>| PasteSheet {
        sheet: 0,
        name: "Sheet1".into(),
        table_edit: None,
        rules: None,
        validations: Some((before, after)),
        merges: None,
        notes: Vec::new(),
        threads: Vec::new(),
        rich: Vec::new(),
        vm: Vec::new(),
        hyperlinks: Vec::new(),
        axis_clear: None,
        widths: Vec::new(),
        hidden_rows_user: Vec::new(),
        row_heights: Vec::new(),
        arrays: None,
    };

    // Duplicates: [R, R] -> [R] must report R's range instead of empty.
    let dup = rule(5, r#""甲,乙""#);
    assert_eq!(
        make_sheet(vec![dup.clone(), dup.clone()], vec![dup.clone()]).changed_validation_ranges(),
        vec![(5, 0, 5, 0)]
    );

    // Order swap: [R1, R2] -> [R2, R1] must report both ranges.
    let r1 = rule(1, r#""甲""#);
    let r2 = rule(2, r#""乙""#);
    assert_eq!(
        make_sheet(vec![r1.clone(), r2.clone()], vec![r2, r1]).changed_validation_ranges(),
        vec![(1, 0, 1, 0), (2, 0, 2, 0)]
    );

    // >256 rules: deleting rule 0 shifts all remaining indices; suffix trim must report ONLY rule 0.
    let base: Vec<DataValidation> = (0..300u32).map(|i| rule(i, r#""A,B""#)).collect();
    let deleted_first = base[1..].to_vec();
    assert_eq!(
        make_sheet(base.clone(), deleted_first).changed_validation_ranges(),
        vec![(0, 0, 0, 0)]
    );

    // >256 rules: appending rule 300 reports ONLY rule 300.
    let mut appended = base.clone();
    appended.push(rule(300, r#""C,D""#));
    assert_eq!(
        make_sheet(base.clone(), appended).changed_validation_ranges(),
        vec![(300, 0, 300, 0)]
    );

    // >256 rules: carving rule 0 in-place AND appending rule 300 reports ONLY rule 0 + rule 300.
    let mut carved_and_appended = base.clone();
    carved_and_appended[0].ranges = vec![(0, 1, 0, 1)];
    carved_and_appended.push(rule(300, r#""C,D""#));
    assert_eq!(
        make_sheet(base.clone(), carved_and_appended).changed_validation_ranges(),
        vec![(0, 0, 0, 0), (0, 1, 0, 1), (300, 0, 300, 0)]
    );

    // >256 rules: simultaneous head-delete (rule 0 removed) + tail-append (rule 300 added)
    // shifts all 299 untouched middle rules; multiset-matching must report ONLY rule 0 + rule 300.
    let mut head_del_tail_add = base[1..].to_vec();
    head_del_tail_add.push(rule(300, r#""C,D""#));
    assert_eq!(
        make_sheet(base.clone(), head_del_tail_add).changed_validation_ranges(),
        vec![(0, 0, 0, 0), (300, 0, 300, 0)]
    );

    // Simultaneous head-delete + interior swap + tail-append reports head, swapped pair, and tail only.
    let mut head_del_swap_tail_add = base[1..].to_vec();
    head_del_swap_tail_add.swap(50, 51); // rules originally at rows 51 and 52
    head_del_swap_tail_add.push(rule(300, r#""C,D""#));
    assert_eq!(
        make_sheet(base, head_del_swap_tail_add).changed_validation_ranges(),
        vec![(0, 0, 0, 0), (51, 0, 51, 0), (52, 0, 52, 0), (300, 0, 300, 0)]
    );
}

#[cfg(test)]
mod linked_input_tests {
    use super::ConditionalPastePatch;
    use crate::{Workbook, Cell, Value};
    use crate::xlinks::ExternalBook;

    #[test]
    fn copied_link_and_formula_roundtrip_together_or_reject_stale_link_state() {
        let before = Workbook::new_blank();
        let mut draft = before.clone();
        let mut price = ExternalBook {
            index: 1, target: "Prices.xlsx".into(), sheets: vec!["Prices".into()],
            ..Default::default()
        };
        price.cache.insert((0,0,0), Value::Number(371.0));
        draft.links.push(price);
        draft.sheet_mut(0).set(0, 2, Cell {
            formula: Some("=[1]Prices!$A$1".into()), ..Default::default()
        });
        let patch = ConditionalPastePatch::between(&before, &draft, 0, false, false).unwrap();
        let patch: ConditionalPastePatch = serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        let mut host = before.clone();
        host.links.push(ExternalBook { index: 1, target: "Different.xlsx".into(), ..Default::default() });
        assert!(!patch.apply(&mut host, true), "a reused link index must not retarget the formula");
        assert!(host.sheet(0).get(0,2).is_none());
        assert_eq!(host.links[0].target, "Different.xlsx");

        let mut accepted = before.clone();
        assert!(patch.apply(&mut accepted, true));
        assert_eq!(accepted.links, draft.links);
        assert_eq!(accepted.sheet(0).get(0,2).unwrap().formula, draft.sheet(0).get(0,2).unwrap().formula);
        let mut model14 = serde_json::to_value(&patch).unwrap();
        assert!(model14.as_object_mut().unwrap().remove("atomic_links").is_some());
        let old_fields: ConditionalPastePatch = serde_json::from_value(model14).unwrap();
        assert!(old_fields.wire_valid());
        let mut incomplete = before.clone();
        assert!(old_fields.apply(&mut incomplete, true));
        assert!(incomplete.links.is_empty() && incomplete.sheet(0).formula_of(0,2).is_some());
        let mut late = accepted.clone();
        late.sheet_mut(0).set(2, 1, Cell { formula: Some("=[1]Prices!$A$1+1".into()), ..Default::default() });
        assert!(!patch.apply(&mut late, false), "undo cannot drop a source used by a later cell");
        assert_eq!(late.links, accepted.links);
        let mut late_name = accepted.clone();
        late_name.names.push(("LateRate".into(), None, "=[1]Prices!A1".into()));
        assert!(!patch.apply(&mut late_name, false));
        assert_eq!(late_name.links, accepted.links);
        let mut newer = accepted.clone();
        newer.links[0].cache.insert((0,0,0), Value::Number(719.0));
        assert!(!patch.apply(&mut newer, false));
        assert_eq!(newer.links[0].cache.get(&(0,0,0)), Some(&Value::Number(719.0)));
        assert!(patch.apply(&mut accepted, false));
        assert!(accepted.links.is_empty());
        assert!(patch.apply(&mut accepted, true));
        assert_eq!(accepted.links, draft.links);
    }
}
