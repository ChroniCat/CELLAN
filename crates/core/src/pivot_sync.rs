//! Wire-portable pivot table models, digests, and atomic collaborative sync patches.
//!
//! Pivot tables work identically whether local/offline, solo auto-host, multi-user
//! host, multi-user guest, or disconnected (`room_lost`). When multiple peers are
//! connected, this module provides:
//! - [`PortablePivotModel`]: deterministic, identity-free serialization of
//!   [`PivotTableModel`] used in both full join/resync snapshots (`CellShiftOverlay`)
//!   and incremental live broadcasts (`PivotSyncPatch`).
//! - [`pivots_digest`]: deterministic SHA-256 over all workbook pivot state so
//!   delegated-save and convergence checks include pivot changes.
//! - [`PivotSyncPatch`]: self-contained, wire-validated patch covering pivot
//!   create/edit/refresh/slicer/move/delete, new-sheet insertion/removal ("新工作表",
//!   report filter pages, drill-down detail sheets), rendered cells/styles/widths,
//!   linked PivotCharts, relocation references, and an automatic oversize fallback
//!   (`recompute_targets`) for very large pivot outputs.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cell_shift_patch::{
    OverlayFilter, ShiftValue, StyleExtras, valid_link, valid_note, valid_point, valid_rect,
    valid_thread,
};
use crate::charts::{ChartFormula, ChartKind, ErrorBar, LineDash, MarkerStyle, Series, Trendline};
use crate::hyperlinks::Hyperlink;
use crate::merges::MergeRect;
use crate::model::{Cell, CellRef, Sheet, Workbook};
use crate::notes::{Note, ThreadedComment};
use crate::pivot::GroupBy;
use crate::pivot_engine::{
    AxisFieldExt, PivotGridMeta, PivotSlicerSpec, PivotTableModel, PivotTableOptions,
    bump_pivot_id_past, compute_table_with_styles, write_table_styled,
};
use crate::pivot_multi::PivotSpec2;
use crate::richtext::RichRun;
use crate::style::CellStyle;
use crate::sync::{
    MAX_BATCH_ITEMS, MAX_COLS, MAX_ROWS, MAX_SHEET_INDEX, MAX_SHORT_TEXT,
    MAX_THREAD_ENTRY_TEXT_BYTES, ValueWire,
};
use crate::undo::PivotUndoEdit;

mod moved_rules;
pub use moved_rules::MovedSheetRules;

type Rect = (u32, u32, u32, u32);

/// Conservative payload cap for a single serialized `PivotSyncPatch` (24 MiB,
/// safely inside the 32 MiB `PivotSyncRequest`/`PivotSyncCommitted` JSON frame limit).
pub const MAX_PIVOT_SYNC_PAYLOAD_BYTES: usize = 24 * 1024 * 1024;
/// Cell count threshold above which [`PivotSyncPatch::from_undo_edit`] switches
/// pivot-backed outputs to [`PivotRecomputeTarget`] deterministic recomputation.
pub const MAX_PIVOT_SYNC_CELLS: usize = 50_000;
/// Maximum cell area of a single `recompute_targets[i].old_rect` (prevents OOM DoS).
pub const MAX_PIVOT_RECOMPUTE_RECT_CELLS: u64 = MAX_BATCH_ITEMS as u64;
/// Maximum combined cell area across all `recompute_targets[..].old_rect` in one patch.
pub const MAX_PIVOT_RECOMPUTE_TOTAL_CELLS: u64 = 4_000_000;
pub const MAX_PIVOT_MODELS_PER_BOOK: usize = 1_024;
pub const MAX_PIVOT_FIELDS_PER_AXIS: usize = 256;
pub const MAX_PIVOT_SLICERS_PER_PIVOT: usize = 256;
pub const MAX_PIVOT_LABEL_MERGES: usize = 65_536;
pub const MAX_PIVOT_NEW_SHEETS: usize = 256;
const MAX_AXIS_SIZE: f32 = 100_000.0;

#[inline]
fn rect_cell_area(rect: &Rect) -> u64 {
    let rows = u64::from(rect.2)
        .saturating_sub(u64::from(rect.0))
        .saturating_add(1);
    let cols = u64::from(rect.3)
        .saturating_sub(u64::from(rect.1))
        .saturating_add(1);
    rows.saturating_mul(cols)
}

fn default_true() -> bool {
    true
}

fn valid_sheet_label(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 31
        && !name
            .chars()
            .any(|c| c.is_control() || "[]:*?/\\".contains(c))
        && !name.starts_with('\'')
        && !name.ends_with('\'')
}

fn shift_value_from_cell(cell: &Cell) -> ShiftValue {
    let formula = cell.formula.as_deref().map(str::to_owned);
    let value = if formula.is_some() {
        ValueWire::Empty
    } else {
        ValueWire::from(&cell.value)
    };
    ShiftValue { value, formula }
}

fn valid_shift_value(v: &ShiftValue) -> bool {
    let value_ok = match &v.value {
        ValueWire::Number(n) => n.is_finite(),
        ValueWire::Text(s) => s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES,
        ValueWire::Empty | ValueWire::Bool(_) | ValueWire::Error(_) => true,
    };
    value_ok
        && v.formula
            .as_ref()
            .is_none_or(|f| f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
}

/// Names, captions and items come from cells, which hold far more than a short label.
const MAX_PIVOT_TEXT_BYTES: usize = MAX_THREAD_ENTRY_TEXT_BYTES;

/// The label of an undo step names its report, whose name may be long.
fn short_label(mut label: String) -> String {
    label.truncate(label.floor_char_boundary(MAX_SHORT_TEXT));
    label
}

fn valid_group_by(g: &GroupBy) -> bool {
    match g {
        GroupBy::None
        | GroupBy::Year
        | GroupBy::Quarter
        | GroupBy::Month
        | GroupBy::Week
        | GroupBy::Day
        | GroupBy::Hours
        | GroupBy::Minutes
        | GroupBy::Seconds
        | GroupBy::MonthOfYear
        | GroupBy::QuarterOfYear => true,
        GroupBy::DayInterval {
            start,
            end,
            step_days,
            ..
        } => start.is_finite() && end.is_finite() && *step_days > 0,
        GroupBy::DateBounds { part, start, end } => {
            !matches!(part.as_ref(), GroupBy::DateBounds { .. } | GroupBy::Manual(_))
                && valid_group_by(part)
                && [start, end].iter().all(|edge| edge.is_none_or(f64::is_finite))
        }
        GroupBy::Bucket(step) => step.is_finite() && *step > 0.0,
        GroupBy::BoundedBucket {
            start, end, step, ..
        } => start.is_finite() && end.is_finite() && step.is_finite() && *step > 0.0,
        GroupBy::Manual(map) => {
            map.len() <= 10_000
                && map
                    .iter()
                    .all(|(k, v)| k.len() <= MAX_PIVOT_TEXT_BYTES && v.len() <= MAX_PIVOT_TEXT_BYTES)
        }
    }
}

fn valid_axis_ext(ext: &AxisFieldExt) -> bool {
    let pred_ok = |p: &crate::pivot_field_filter::PivotPredicate| {
        p.rule.val.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && p.rule
                .val2
                .as_ref()
                .is_none_or(|v| v.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && p.rule
                .second
                .as_ref()
                .is_none_or(|(_, _, v)| v.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
    };
    ext.hidden_items.len() <= 100_000
        && ext
            .hidden_items
            .iter()
            .all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && ext.manual_order.len() <= 100_000
        && ext
            .manual_order
            .iter()
            .all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && ext
            .custom_caption
            .as_ref()
            .is_none_or(|s| s.len() <= MAX_PIVOT_TEXT_BYTES)
        && ext.item_captions.len() <= 100_000
        && ext
            .item_captions
            .iter()
            .all(|(k, v)| k.len() <= MAX_PIVOT_TEXT_BYTES && v.len() <= MAX_PIVOT_TEXT_BYTES)
        && ext.top_n.is_none_or(|t| t.mode.valid_threshold(t.threshold))
        && ext.label_filter.as_ref().is_none_or(pred_ok)
        && ext
            .date_filter
            .is_none_or(|d| d.first.is_none_or(f64::is_finite) && d.last.is_none_or(f64::is_finite))
        && ext
            .value_filter
            .as_ref()
            .is_none_or(|(_, p)| pred_ok(p))
        && ext.collapsed_items.len() <= 100_000
        && ext
            .collapsed_items
            .iter()
            .all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
}

fn valid_slicer(s: &PivotSlicerSpec) -> bool {
    s.col < MAX_COLS
        && s.title.len() <= MAX_PIVOT_TEXT_BYTES
        && s.pos[0].is_finite()
        && s.pos[1].is_finite()
        && s.width.is_finite()
        && s.height.is_finite()
        && s.width >= 0.0
        && s.height >= 0.0
        && s.native_name.len() <= MAX_PIVOT_TEXT_BYTES
        && s.cache_name.len() <= MAX_PIVOT_TEXT_BYTES
        && s.timeline_range
            .as_ref()
            .is_none_or(|(a, b)| a.len() <= MAX_PIVOT_TEXT_BYTES && b.len() <= MAX_PIVOT_TEXT_BYTES)
}

/// Wire-portable, process-identity-free representation of [`PivotTableModel`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortablePivotModel {
    pub id: u64,
    pub name: String,
    pub source_sheet: String,
    pub target_sheet: usize,
    pub anchor: (u32, u32),
    pub rect: Rect,
    pub spec: PivotSpec2,
    pub options: PivotTableOptions,
    /// Sheet names for `options.slicers[i].display_sheet` (replaces process-local `Sheet.identity`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slicer_display_sheets: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_part: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_cache: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(default)]
    pub modified: bool,
    /// Relative label merges owned by the report (`last_meta.label_merges`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub label_merges: Vec<MergeRect>,
    /// Rendered metadata footprint when distinct from `rect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_meta_rect: Option<Rect>,
    /// Frozen relative-date reference day captured from `last_meta.date_reference_day`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_reference_day: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_formats_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_cf_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_chart_formats_xml: Option<String>,
}

impl PortablePivotModel {
    pub fn from_model(model: &PivotTableModel, wb: &Workbook) -> Self {
        Self::from_model_with_extra_sheets(model, wb, &[])
    }

    fn from_model_with_extra_sheets(
        model: &PivotTableModel,
        wb: &Workbook,
        extra_sheets: &[(usize, Sheet)],
    ) -> Self {
        let mut options = model.options.clone();
        let mut slicer_display_sheets = Vec::with_capacity(options.slicers.len());
        let mut any_display_sheet = false;
        for slicer in &mut options.slicers {
            let name = slicer.display_sheet.and_then(|sid| {
                wb.sheets
                    .iter()
                    .find(|sh| sh.identity == sid)
                    .or_else(|| extra_sheets.iter().find(|(_, sh)| sh.identity == sid).map(|(_, sh)| sh))
                    .map(|sh| sh.name.clone())
            });
            if name.is_some() {
                any_display_sheet = true;
            }
            slicer_display_sheets.push(name);
            // Strip process-local `Sheet.identity` so wire state & digests stay deterministic.
            slicer.display_sheet = None;
        }
        if !any_display_sheet {
            slicer_display_sheets.clear();
        }
        let last_meta_rect = (model.last_meta.rect != model.rect
            && valid_rect(&model.last_meta.rect))
        .then_some(model.last_meta.rect);
        Self {
            id: model.id,
            name: model.name.clone(),
            source_sheet: model.source_sheet.clone(),
            target_sheet: model.target_sheet,
            anchor: model.anchor,
            rect: model.rect,
            spec: model.spec.clone(),
            options,
            slicer_display_sheets,
            imported_part: model.imported_part.clone(),
            imported_cache: model.imported_cache.clone(),
            source_name: model.source_name.clone(),
            modified: model.modified,
            label_merges: model.last_meta.label_merges.clone(),
            last_meta_rect,
            date_reference_day: model.last_meta.date_reference_day,
            preserved_formats_xml: model.preserved_formats_xml.clone(),
            preserved_cf_xml: model.preserved_cf_xml.clone(),
            preserved_chart_formats_xml: model.preserved_chart_formats_xml.clone(),
        }
    }

    /// Drop what a save rewrites on live models: where the parts were written and whether they
    /// are current. What remains is the definition a user can edit.
    pub(crate) fn clear_save_bookkeeping(&mut self) {
        self.imported_part = None;
        self.imported_cache = None;
        self.modified = false;
    }

    /// Reconstruct a live [`PivotTableModel`] on `wb`, bumping the process-local
    /// pivot ID counter and rehydrating `last_meta` for interactive controls.
    pub fn to_model(&self, wb: &Workbook) -> PivotTableModel {
        let mut model = self.to_model_without_meta(wb);
        self.rehydrate_meta(&mut model, wb);
        model
    }

    /// The definition alone. Callers which compute the report themselves pass
    /// its metadata to [`Self::adopt_meta`] instead of computing it twice.
    pub(crate) fn to_model_without_meta(&self, wb: &Workbook) -> PivotTableModel {
        bump_pivot_id_past(self.id);
        let src_sheet = wb
            .sheets
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(&self.source_sheet));
        let source_sheet_id = src_sheet.map(|s| s.identity);
        let last_source_rev = src_sheet.map_or(0, Sheet::cell_revision);
        let mut options = self.options.clone();
        for (i, slicer) in options.slicers.iter_mut().enumerate() {
            slicer.display_sheet = self
                .slicer_display_sheets
                .get(i)
                .and_then(|opt| opt.as_deref())
                .and_then(|name| {
                    wb.sheets
                        .iter()
                        .find(|s| s.name.eq_ignore_ascii_case(name))
                        .map(|s| s.identity)
                });
        }
        let meta_rect = self.last_meta_rect.unwrap_or(self.rect);
        let mut last_meta = PivotGridMeta::default();
        last_meta.anchor = self.anchor;
        last_meta.rect = meta_rect;
        last_meta.label_merges = self.label_merges.clone();
        last_meta.date_reference_day = self.date_reference_day;
        let mut model = PivotTableModel {
            id: self.id,
            name: self.name.clone(),
            source_sheet: self.source_sheet.clone(),
            source_sheet_id,
            target_sheet: self.target_sheet,
            anchor: self.anchor,
            rect: self.rect,
            spec: self.spec.clone(),
            options,
            last_source_rev,
            imported_part: self.imported_part.clone(),
            imported_cache: self.imported_cache.clone(),
            source_name: self.source_name.clone(),
            modified: self.modified,
            preserved_formats_xml: self.preserved_formats_xml.clone(),
            preserved_cf_xml: self.preserved_cf_xml.clone(),
            preserved_chart_formats_xml: self.preserved_chart_formats_xml.clone(),
            last_meta,
        };
        model.ensure_ext_synced();
        model
    }

    /// Recompute interactive metadata (`filter_buttons`, `collapse_buttons`,
    /// `row_kinds`, `drill_filter_at`, `written_style_ids`) against the current workbook.
    pub fn rehydrate_meta(&self, model: &mut PivotTableModel, wb: &Workbook) {
        self.install_meta(model, wb, None);
    }

    /// Same result as [`Self::rehydrate_meta`] for metadata which the caller has
    /// just computed from `model` and the current source cells of `wb`.
    pub(crate) fn adopt_meta(&self, model: &mut PivotTableModel, wb: &Workbook, meta: PivotGridMeta) {
        self.install_meta(model, wb, Some(meta));
    }

    fn install_meta(&self, model: &mut PivotTableModel, wb: &Workbook, known: Option<PivotGridMeta>) {
        let meta_rect = self.last_meta_rect.unwrap_or(self.rect);
        let src_sheet = wb.sheets.iter().find(|s| {
            model
                .source_sheet_id
                .is_some_and(|id| s.identity == id)
                || s.name.eq_ignore_ascii_case(&model.source_sheet)
        });
        let has_spec = !model.spec.rows.is_empty()
            || !model.spec.cols.is_empty()
            || !model.spec.values.is_empty()
            || !model.spec.filters.is_empty();
        if let Some(src) = src_sheet {
            model.source_sheet_id = Some(src.identity);
            model.last_source_rev = src.cell_revision();
            if has_spec {
                let mut meta = known.unwrap_or_else(|| {
                    let computed = crate::formula::with_date_system(wb.date_system, || {
                        compute_table_with_styles(src, &wb.styles, model)
                    });
                    // Rehydration restores optional controls for an already
                    // rendered report. Keep its stored range and labels even
                    // when the current source cannot be laid out again.
                    let target = wb.sheets.get(model.target_sheet);
                    computed.restored_meta(model, target)
                });
                // Always preserve the authoritative rendered footprint even when source data
                // changed without an explicit pivot refresh (or on unmodified imported pivots).
                meta.anchor = model.anchor;
                meta.rect = meta_rect;
                if self.date_reference_day.is_some() {
                    meta.date_reference_day = self.date_reference_day;
                }
                if !self.label_merges.is_empty() {
                    meta.label_merges = self.label_merges.clone();
                }
                model.last_meta = meta;
            } else {
                model.last_meta.anchor = model.anchor;
                model.last_meta.rect = meta_rect;
                model.last_meta.label_merges = self.label_merges.clone();
                model.last_meta.date_reference_day = self.date_reference_day;
            }
        } else {
            model.last_meta.anchor = model.anchor;
            model.last_meta.rect = meta_rect;
            model.last_meta.label_merges = self.label_merges.clone();
            model.last_meta.date_reference_day = self.date_reference_day;
        }
        if let Some(dst) = wb.sheets.get(model.target_sheet) {
            model.last_meta.record_written_styles(dst);
        }
    }

    pub fn item_count(&self) -> usize {
        1usize
            .saturating_add(self.spec.rows.len())
            .saturating_add(self.spec.cols.len())
            .saturating_add(self.spec.values.len())
            .saturating_add(
                self.spec
                    .filters
                    .iter()
                    .map(|f| 1usize.saturating_add(f.keep.len()))
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(self.options.slicers.len())
            .saturating_add(self.options.calc_fields.len())
            .saturating_add(self.options.calc_items.len())
            .saturating_add(self.options.collapsed_rows.len())
            .saturating_add(self.options.collapsed_cols.len())
            .saturating_add(
                self.options
                    .slicer_filters
                    .values()
                    .map(|v| 1usize.saturating_add(v.len()))
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(self.options.cell_style_overrides.len())
            .saturating_add(self.label_merges.len())
    }

    pub fn valid(&self, sheet_count: usize) -> bool {
        let max_sheet = sheet_count.min(MAX_SHEET_INDEX);
        self.target_sheet < max_sheet
            && self.name.len() <= MAX_PIVOT_TEXT_BYTES
            && self.source_sheet.len() <= MAX_PIVOT_TEXT_BYTES
            && valid_point(self.anchor.0, self.anchor.1)
            && valid_rect(&self.rect)
            && valid_rect(&self.spec.source)
            && self
                .imported_part
                .as_ref()
                .is_none_or(|p| p.len() <= MAX_PIVOT_TEXT_BYTES)
            && self
                .imported_cache
                .as_ref()
                .is_none_or(|p| p.len() <= MAX_PIVOT_TEXT_BYTES)
            && self
                .source_name
                .as_ref()
                .is_none_or(|p| p.len() <= MAX_PIVOT_TEXT_BYTES)
            && self.last_meta_rect.as_ref().is_none_or(valid_rect)
            && self.date_reference_day.is_none_or(f64::is_finite)
            && self
                .preserved_formats_xml
                .as_ref()
                .is_none_or(|s| s.len() <= 1_048_576)
            && self
                .preserved_cf_xml
                .as_ref()
                .is_none_or(|s| s.len() <= 1_048_576)
            && self
                .preserved_chart_formats_xml
                .as_ref()
                .is_none_or(|s| s.len() <= 1_048_576)
            && self.spec.rows.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.spec.cols.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.spec.values.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.spec.filters.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self
                .spec
                .rows
                .iter()
                .chain(&self.spec.cols)
                .all(|f| f.col < MAX_COLS && valid_group_by(&f.group))
            && self.spec.values.iter().all(|v| {
                v.col < MAX_COLS
                    && v.label.as_ref().is_none_or(|l| l.len() <= MAX_PIVOT_TEXT_BYTES)
                    && v.base
                        .as_ref()
                        .is_none_or(|(c, item)| *c < MAX_COLS && item.len() <= MAX_PIVOT_TEXT_BYTES)
            })
            && self.spec.filters.iter().all(|f| {
                f.col < MAX_COLS
                    && f.keep.len() <= 100_000
                    && f.keep
                        .iter()
                        .all(|item| item.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            })
            && self.options.data_caption.len() <= MAX_PIVOT_TEXT_BYTES
            && self
                .options
                .grand_total_caption
                .as_ref()
                .is_none_or(|s| s.len() <= MAX_PIVOT_TEXT_BYTES)
            && self.options.empty_cell_text.len() <= MAX_PIVOT_TEXT_BYTES
            && self
                .options
                .error_cell_text
                .as_ref()
                .is_none_or(|s| s.len() <= MAX_PIVOT_TEXT_BYTES)
            && self
                .options
                .style_name
                .as_ref()
                .is_none_or(|s| s.len() <= MAX_PIVOT_TEXT_BYTES)
            && self.options.alt_title.len() <= MAX_PIVOT_TEXT_BYTES
            && self.options.alt_desc.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.options.page_multiple.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.options.page_multiple.iter().all(|&c| c < MAX_COLS)
            && self.options.row_ext.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.options.col_ext.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.options.val_ext.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.options.row_ext.iter().all(valid_axis_ext)
            && self.options.col_ext.iter().all(valid_axis_ext)
            && self.options.val_ext.iter().all(|v| {
                v.num_format
                    .as_ref()
                    .is_none_or(|f| f.len() <= MAX_PIVOT_TEXT_BYTES)
            })
            && self.options.collapsed_rows.len() <= 100_000
            && self.options.collapsed_cols.len() <= 100_000
            && self
                .options
                .collapsed_rows
                .iter()
                .chain(&self.options.collapsed_cols)
                .all(|path| {
                    path.len() <= MAX_PIVOT_FIELDS_PER_AXIS
                        && path.iter().all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
                })
            && self.options.calc_fields.len() <= 1_024
            && self
                .options
                .calc_fields
                .iter()
                .all(|(n, f)| n.len() <= MAX_PIVOT_TEXT_BYTES && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && self.options.calc_items.len() <= 1_024
            && self
                .options
                .calc_items
                .iter()
                .all(|(n, f)| n.len() <= MAX_PIVOT_TEXT_BYTES && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && self.options.solve_order.len() <= 1_024
            && self
                .options
                .solve_order
                .iter()
                .all(|(n, _)| n.len() <= MAX_PIVOT_TEXT_BYTES)
            && self.options.slicers.len() <= MAX_PIVOT_SLICERS_PER_PIVOT
            && self.options.slicers.iter().all(valid_slicer)
            && self.slicer_display_sheets.len() <= self.options.slicers.len()
            && self
                .slicer_display_sheets
                .iter()
                .flatten()
                .all(|n| n.len() <= MAX_PIVOT_TEXT_BYTES)
            && self.options.slicer_filters.len() <= MAX_PIVOT_FIELDS_PER_AXIS
            && self.options.slicer_filters.iter().all(|(&c, items)| {
                c < MAX_COLS
                    && items.len() <= 100_000
                    && items
                        .iter()
                        .all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            })
            && self.options.cell_style_overrides.len() <= 65_536
            && self.label_merges.len() <= MAX_PIVOT_LABEL_MERGES
            && self.label_merges.iter().all(|&(r1, c1, r2, c2)| {
                r1 <= r2
                    && c1 <= c2
                    && self
                        .anchor
                        .0
                        .checked_add(r2)
                        .is_some_and(|r| r < MAX_ROWS)
                    && self
                        .anchor
                        .1
                        .checked_add(c2)
                        .is_some_and(|c| c < MAX_COLS)
            })
    }
}

/// Rehydrate interactive metadata (`filter_buttons`, `collapse_buttons`,
/// `row_kinds`, `drill_filter_at`, `written_style_ids`) for every pivot in `wb`
/// against the current cells & `wb.date_system`, preserving each pivot's
/// authoritative rendered footprint, label merges, and date reference day.
pub fn rehydrate_workbook_pivots(wb: &mut Workbook) {
    let portables: Vec<PortablePivotModel> = wb
        .pivots
        .iter()
        .map(|p| PortablePivotModel::from_model(p, wb))
        .collect();
    let mut models = std::mem::take(&mut wb.pivots);
    for (portable, model) in portables.iter().zip(&mut models) {
        portable.rehydrate_meta(model, wb);
    }
    wb.pivots = models;
}

/// Deterministic SHA-256 over all workbook pivot state (`wb.pivots`,
/// `wb.pivots_removed_parts`, `wb.pivot_calc_fields`, `wb.pivot_shifts`),
/// excluding process-local `Sheet.identity`, `last_source_rev`, and local style IDs.
pub fn pivots_digest(wb: &Workbook) -> [u8; 32] {
    pivots_digest_parts(
        &wb.pivots,
        &wb.pivots_removed_parts,
        &wb.pivot_calc_fields,
        &wb.pivot_shifts,
        wb,
        &[],
    )
}

/// Whether `wb.pivots` still is what an undo/redo step expects, apart from save bookkeeping.
///
/// A save between the edit and its undo assigns package parts and drains
/// `pivots_removed_parts`; neither is a peer's change, and [`crate::undo::PivotUndoEdit`] merges
/// the removals. [`pivots_digest`] keeps covering both, because peers must converge on them.
/// `inserted_sheets` resolves sheets the step is about to re-insert.
pub fn pivot_definitions_match(
    expected: &[PivotTableModel],
    wb: &Workbook,
    inserted_sheets: &[(usize, Sheet)],
) -> bool {
    let definition = |model: &PivotTableModel| {
        let mut portable =
            PortablePivotModel::from_model_with_extra_sheets(model, wb, inserted_sheets);
        portable.clear_save_bookkeeping();
        serde_json::to_vec(&portable).ok()
    };
    expected.len() == wb.pivots.len()
        && expected
            .iter()
            .zip(&wb.pivots)
            .all(|(e, live)| definition(e).is_some_and(|e| Some(e) == definition(live)))
}

pub fn pivots_digest_parts(
    models: &[PivotTableModel],
    removed: &[String],
    calc: &[(usize, String, String)],
    shifts: &[(String, u8, u32, u32, bool)],
    wb: &Workbook,
    extra_sheets: &[(usize, Sheet)],
) -> [u8; 32] {
    #[derive(Serialize)]
    struct DigestPayload {
        pivots: Vec<PortablePivotModel>,
        removed_parts: Vec<String>,
        calc_fields: Vec<(usize, String, String)>,
        pivot_shifts: Vec<(String, u8, u32, u32, bool)>,
    }
    let pivots: Vec<PortablePivotModel> = models
        .iter()
        .map(|p| PortablePivotModel::from_model_with_extra_sheets(p, wb, extra_sheets))
        .collect();
    let mut removed_parts = removed.to_vec();
    removed_parts.sort();
    removed_parts.dedup();
    let mut calc_fields = calc.to_vec();
    calc_fields.sort();
    let payload = DigestPayload {
        pivots,
        removed_parts,
        calc_fields,
        pivot_shifts: shifts.to_vec(),
    };
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let hash = Sha256::digest(&bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&hash);
    out
}

/// JSON-safe mirror of [`Series`] (`NaN` slots represented as `None`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortableChartSeries {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cats: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vals: Vec<Option<f64>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cat_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub val_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xv: Vec<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ChartKind>,
    #[serde(default)]
    pub secondary: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<Option<f64>>,
    #[serde(default)]
    pub smooth: bool,
    #[serde(default)]
    pub stepped: bool,
    #[serde(default)]
    pub marker: MarkerStyle,
    #[serde(default)]
    pub line_width: f32,
    #[serde(default)]
    pub dash: LineDash,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trendlines: Vec<Trendline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_bars: Option<ErrorBar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_custom_err_bars: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub point_colors: Vec<(usize, [u8; 3])>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_dpts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_dlbls: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_dlbls_ext: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_ser_ext: String,
}

impl PortableChartSeries {
    pub fn from_series(s: &Series) -> Self {
        Self::from_series_inner(s, false)
    }

    /// PivotChart-preserving variant: always carries authoritative `cats`, `vals`, `xv`, `sizes`,
    /// and `name` across collaboration patches so multi-level `row_label_cols > 1` labels,
    /// column-field headers, and sparse `NaN` slots do not degrade on Guest apply.
    pub fn from_pivot_series(s: &Series) -> Self {
        Self::from_series_inner(s, true)
    }

    fn from_series_inner(s: &Series, keep_authoritative_cache: bool) -> Self {
        let to_opt = |v: &[f64]| -> Vec<Option<f64>> {
            v.iter().map(|&n| n.is_finite().then_some(n)).collect()
        };
        let keep_cats = keep_authoritative_cache || s.cat_ref.is_empty();
        let keep_vals = keep_authoritative_cache || s.val_ref.is_empty();
        let keep_sizes = keep_authoritative_cache || s.size_ref.is_empty();
        Self {
            name: s.name.clone(),
            cats: if keep_cats { s.cats.clone() } else { Vec::new() },
            vals: if keep_vals { to_opt(&s.vals) } else { Vec::new() },
            name_ref: s.name_ref.clone(),
            cat_ref: s.cat_ref.clone(),
            val_ref: s.val_ref.clone(),
            color: s.color,
            xv: if keep_cats { to_opt(&s.xv) } else { Vec::new() },
            kind: s.kind,
            secondary: s.secondary,
            size_ref: s.size_ref.clone(),
            sizes: if keep_sizes { to_opt(&s.sizes) } else { Vec::new() },
            smooth: s.smooth,
            stepped: s.stepped,
            marker: s.marker,
            line_width: if s.line_width.is_finite() {
                s.line_width
            } else {
                0.0
            },
            dash: s.dash,
            hidden: s.hidden,
            trendlines: s.trendlines.clone(),
            error_bars: s.error_bars.clone(),
            raw_custom_err_bars: s.raw_custom_err_bars.clone(),
            point_colors: s.point_colors.clone(),
            raw_dpts: s.raw_dpts.clone(),
            raw_dlbls: s.raw_dlbls.clone(),
            raw_dlbls_ext: s.raw_dlbls_ext.clone(),
            raw_ser_ext: s.raw_ser_ext.clone(),
        }
    }

    pub fn to_series(&self) -> Series {
        let from_opt = |v: &[Option<f64>]| -> Vec<f64> {
            v.iter().map(|opt| opt.unwrap_or(f64::NAN)).collect()
        };
        Series {
            name: self.name.clone(),
            cats: self.cats.clone(),
            vals: from_opt(&self.vals),
            name_ref: self.name_ref.clone(),
            cat_ref: self.cat_ref.clone(),
            val_ref: self.val_ref.clone(),
            color: self.color,
            xv: from_opt(&self.xv),
            kind: self.kind,
            secondary: self.secondary,
            size_ref: self.size_ref.clone(),
            sizes: from_opt(&self.sizes),
            smooth: self.smooth,
            stepped: self.stepped,
            marker: self.marker,
            line_width: self.line_width,
            dash: self.dash,
            hidden: self.hidden,
            trendlines: self.trendlines.clone(),
            error_bars: self.error_bars.clone(),
            raw_custom_err_bars: self.raw_custom_err_bars.clone(),
            point_colors: self.point_colors.clone(),
            raw_dpts: self.raw_dpts.clone(),
            raw_dlbls: self.raw_dlbls.clone(),
            raw_dlbls_ext: self.raw_dlbls_ext.clone(),
            raw_ser_ext: self.raw_ser_ext.clone(),
            source_hidden: Vec::new(),
            analysis_categories: None,
        }
    }

    pub fn valid(&self) -> bool {
        let opt_ok = |v: &[Option<f64>]| {
            v.len() <= 100_000 && v.iter().all(|o| o.is_none_or(f64::is_finite))
        };
        self.name.len() <= MAX_PIVOT_TEXT_BYTES
            && self.name_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.cat_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.val_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.size_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.cats.len() <= 100_000
            && self
                .cats
                .iter()
                .all(|c| c.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && opt_ok(&self.vals)
            && opt_ok(&self.xv)
            && opt_ok(&self.sizes)
            && self.line_width.is_finite()
            && self.point_colors.len() <= 100_000
            && self.raw_dpts.len() <= 10_000
            && self.raw_dpts.iter().all(|s| s.len() <= 16_384)
            && self.raw_dlbls.len() <= 10_000
            && self.raw_dlbls.iter().all(|s| s.len() <= 16_384)
            && self.raw_dlbls_ext.len() <= 262_144
            && self.raw_ser_ext.len() <= 262_144
            && self.line_width >= 0.0
            && self.trendlines.len() <= 32
            && self.trendlines.iter().all(|t| {
                t.name.len() <= MAX_SHORT_TEXT
                    && t.forward.is_finite()
                    && t.backward.is_finite()
            })
            && self.error_bars.as_ref().is_none_or(|eb| match eb.kind {
                crate::charts::ErrorBarKind::Fixed(v)
                | crate::charts::ErrorBarKind::Percent(v)
                | crate::charts::ErrorBarKind::StdDev(v) => v.is_finite(),
                crate::charts::ErrorBarKind::StdErr => true,
            })
            && self.raw_custom_err_bars.len() <= 8
            && self.raw_custom_err_bars.iter().all(|s| s.len() <= 65_536)
    }
}

/// Wire-portable update for a PivotChart linked to a pivot table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableChartLinkPatch {
    /// Older peers did not send category changes. An explicit empty list
    /// clears a filter when no previously hidden member remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_categories: Option<Vec<usize>>,
    pub sheet: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chart_part: String,
    pub chart_index: usize,
    /// Before a chart has a package part, the previous link survives reordering
    /// and identifies the report even when a move or rename changes its link.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub previous_pivot_source: String,
    /// A digest also distinguishes an explicitly empty pre-delete link from a
    /// legacy update that carries no previous state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_chart_digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_range: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pivot_source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<PortableChartSeries>,
}

impl PortableChartLinkPatch {
    fn chart_digest(kind: ChartKind, anchor: Rect, range: &str, series: &[Series]) -> Option<[u8; 32]> {
        let series: Vec<_> = series.iter().map(PortableChartSeries::from_series).collect();
        let bytes = serde_json::to_vec(&(kind, anchor, range, series)).ok()?;
        Some(Sha256::digest(bytes).into())
    }

    fn target_index(&self, sh: &Sheet, links: &[Self]) -> Option<usize> {
        if !self.chart_part.is_empty() {
            return sh.charts.iter().position(|c| c.part == self.chart_part);
        }
        // Indices are local to the sending peer: deletion can put an unrelated
        // chart in the same slot. Older patches carry only the new pivot link.
        let link = if self.previous_pivot_source.is_empty() && self.previous_chart_digest.is_none() {
            &self.pivot_source
        } else {
            &self.previous_pivot_source
        };
        let mut candidates = sh.charts.iter().enumerate()
            .filter(|(_, c)| c.pivot_source.eq_ignore_ascii_case(link));
        let (first, _) = candidates.next()?;
        if !link.is_empty() && candidates.next().is_none()
            && !links.iter().any(|other| {
                !std::ptr::eq(self, other) && other.sheet == self.sheet
                    && other.previous_pivot_source.eq_ignore_ascii_case(link)
            })
        {
            // A local drag can change the anchor of an otherwise unique linked chart.
            return Some(first);
        }

        // Deleting a pivot clears the link but leaves the chart in place. Undo can
        // restore it only when exactly one chart matches the unlinked preimage.
        // The same check distinguishes multiple unsaved charts of one report.
        let expected = self.previous_chart_digest?;
        let mut matches = sh.charts.iter().enumerate().filter(|(_, c)| {
            c.pivot_source.eq_ignore_ascii_case(link)
                && Self::chart_digest(c.kind, c.anchor, &c.source_range, &c.series) == Some(expected)
        });
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }

    pub fn valid(&self) -> bool {
        self.sheet < MAX_SHEET_INDEX
            && self.chart_part.len() <= MAX_SHORT_TEXT
            && self.previous_pivot_source.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.source_range.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.pivot_source.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.series.len() <= 256
            && self.hidden_categories.as_ref().is_none_or(|indices| {
                indices.len() <= 100_000
                    && indices.windows(2).all(|w| w[0] < w[1])
                    && indices.last().is_none_or(|&last| self.series.iter().any(|s| last < s.cats.len().max(s.vals.len())))
            })
            && self.series.iter().all(PortableChartSeries::valid)
    }
}

/// Wire-portable relocation side effects produced when moving a pivot table.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortablePivotRelocation {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<(String, Option<usize>, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chart_formulas: Vec<(usize, String, usize, ChartFormula, String)>,
    /// Expected values for part-less charts, aligned with chart_formulas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_chart_formulas: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<(usize, u32, u32, Option<Note>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<(usize, u32, u32, Option<ThreadedComment>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<(usize, u32, u32, Option<Hyperlink>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rich: Vec<(usize, u32, u32, Option<Vec<RichRun>>)>,
    /// Protocol generation 13.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<MovedSheetRules>,
}

impl PortablePivotRelocation {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.chart_formulas.is_empty()
            && self.notes.is_empty()
            && self.threads.is_empty()
            && self.links.is_empty()
            && self.rich.is_empty()
            && self.rules.is_empty()
    }

    pub fn item_count(&self) -> usize {
        self.names
            .len()
            .saturating_add(self.chart_formulas.len())
            .saturating_add(self.notes.len())
            .saturating_add(self.threads.len())
            .saturating_add(self.links.len())
            .saturating_add(self.rich.len())
            .saturating_add(self.rules.iter().map(MovedSheetRules::item_count).sum())
    }

    pub fn valid(&self) -> bool {
        self.names.iter().all(|(name, scope, formula)| {
            !name.is_empty()
                && name.len() <= MAX_SHORT_TEXT
                && scope.is_none_or(|s| s < MAX_SHEET_INDEX)
                && formula.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        }) && self
            .chart_formulas
            .iter()
            .all(|(si, part, _, _, formula)| {
                *si < MAX_SHEET_INDEX
                    && part.len() <= MAX_SHORT_TEXT
                    && formula.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            })
            && (self.previous_chart_formulas.is_empty()
                || self.previous_chart_formulas.len() == self.chart_formulas.len())
            && self.previous_chart_formulas.iter().all(|s| s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && self.notes.iter().all(|(si, r, c, note)| {
                *si < MAX_SHEET_INDEX
                    && valid_point(*r, *c)
                    && note.as_ref().is_none_or(|n| valid_note(*r, *c, n))
            })
            && self.threads.iter().all(|(si, r, c, tc)| {
                *si < MAX_SHEET_INDEX
                    && valid_point(*r, *c)
                    && tc.as_ref().is_none_or(|t| valid_thread(*r, *c, t))
            })
            && self.links.iter().all(|(si, r, c, link)| {
                *si < MAX_SHEET_INDEX
                    && valid_point(*r, *c)
                    && link.as_ref().is_none_or(|l| valid_link(*r, *c, l))
            })
            && self.rich.iter().all(|(si, r, c, runs)| {
                *si < MAX_SHEET_INDEX
                    && valid_point(*r, *c)
                    && runs.as_ref().is_none_or(|rs| rs.len() <= 4_096)
            })
            && self.rules.iter().all(MovedSheetRules::valid)
    }
}

/// A single cell inside a newly inserted worksheet (referencing `PivotSyncPatch::style_palette`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewSheetCell {
    pub row: u32,
    pub col: u32,
    pub value: ShiftValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_idx: Option<u16>,
}

/// Wire-portable newly inserted worksheet (for "新工作表" placement, report filter
/// pages, and drill-down detail sheets).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableNewSheet {
    pub index: usize,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<NewSheetCell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_spans: Vec<(u32, u32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_spans: Vec<(u32, u32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<MergeRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<OverlayFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<(u32, u32)>,
    #[serde(default = "default_true")]
    pub show_gridlines: bool,
    #[serde(default = "default_true")]
    pub show_headings: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_color: Option<[u8; 3]>,
    #[serde(default)]
    pub hidden: bool,
}

impl PortableNewSheet {
    /// Capture a newly created sheet into a wire-portable payload using a shared palette interner.
    pub fn capture(
        index: usize,
        sheet: &Sheet,
        mut intern_style: impl FnMut(u16) -> u16,
    ) -> Self {
        let mut cell_map: BTreeMap<(u32, u32), (ShiftValue, Option<u16>)> = BTreeMap::new();
        for (k, view) in sheet.iter_views() {
            let cell = view.to_cell();
            let style_idx = sheet
                .explicit_style_of(k.row, k.col)
                .filter(|&id| id != 0)
                .map(&mut intern_style);
            cell_map.insert((k.row, k.col), (shift_value_from_cell(&cell), style_idx));
        }
        for (k, &sid) in sheet.styles.iter() {
            if sid == 0 {
                continue;
            }
            cell_map
                .entry((k.row, k.col))
                .or_insert_with(|| {
                    (
                        ShiftValue {
                            value: ValueWire::Empty,
                            formula: None,
                        },
                        Some(intern_style(sid)),
                    )
                });
        }
        let cells: Vec<NewSheetCell> = cell_map
            .into_iter()
            .map(|((row, col), (value, style_idx))| NewSheetCell {
                row,
                col,
                value,
                style_idx,
            })
            .collect();

        let col_spans: Vec<(u32, u32, f32)> = sheet
            .cols
            .spans()
            .iter()
            .filter(|sp| {
                sp.start <= sp.end
                    && sp.end < MAX_COLS
                    && sp.size.is_finite()
                    && (0.0..=MAX_AXIS_SIZE).contains(&sp.size)
            })
            .map(|sp| (sp.start, sp.end, sp.size))
            .collect();

        let row_spans: Vec<(u32, u32, f32)> = sheet
            .rows
            .spans()
            .iter()
            .filter(|sp| {
                sp.start <= sp.end
                    && sp.end < MAX_ROWS
                    && sp.size.is_finite()
                    && (0.0..=MAX_AXIS_SIZE).contains(&sp.size)
            })
            .map(|sp| (sp.start, sp.end, sp.size))
            .collect();

        let merges: Vec<MergeRect> = sheet
            .merges
            .to_vec()
            .into_iter()
            .filter(valid_rect)
            .collect();
        let filter = sheet
            .filter
            .as_ref()
            .map(OverlayFilter::capture)
            .filter(OverlayFilter::valid);

        Self {
            index,
            name: sheet.name.clone(),
            cells,
            col_spans,
            row_spans,
            merges,
            filter,
            freeze: sheet.freeze.filter(|&(r, c)| valid_point(r, c)),
            show_gridlines: sheet.show_gridlines,
            show_headings: sheet.show_headings,
            tab_color: sheet.tab_color,
            hidden: sheet.hidden,
        }
    }

    pub fn to_sheet(&self, palette_ids: &[u16]) -> Sheet {
        let mut sh = Sheet::new_blank(self.name.clone());
        for c in &self.cells {
            if c.value.formula.is_some() || !matches!(c.value.value, ValueWire::Empty) {
                sh.set(c.row, c.col, c.value.to_cell());
            }
            if let Some(idx) = c.style_idx
                && let Some(&sid) = palette_ids.get(idx as usize)
                && sid != 0
            {
                sh.set_style(c.row, c.col, sid);
            }
        }
        if !self.col_spans.is_empty() {
            sh.cols = crate::layout::Axis::from_default_and_spans(
                sh.cols.default_size(),
                self.col_spans.clone(),
            );
            sh.layout_dirty = true;
        }
        if !self.row_spans.is_empty() {
            sh.rows = crate::layout::Axis::from_default_and_spans(
                sh.rows.default_size(),
                self.row_spans.clone(),
            );
            sh.layout_dirty = true;
        }
        if !self.merges.is_empty() {
            sh.merges = self.merges.clone().into();
            sh.merges_dirty = true;
        }
        if let Some(ref flt) = self.filter {
            sh.filter = Some(flt.to_filter());
            sh.filter_dirty = true;
        }
        if self.freeze.is_some() {
            sh.freeze = self.freeze;
            sh.freeze_dirty = true;
        }
        if sh.show_gridlines != self.show_gridlines || sh.show_headings != self.show_headings {
            sh.show_gridlines = self.show_gridlines;
            sh.show_headings = self.show_headings;
            sh.view_dirty = true;
        }
        if self.tab_color.is_some() {
            sh.tab_color = self.tab_color;
            sh.tab_color_dirty = true;
        }
        if self.hidden {
            sh.hidden = true;
            sh.hidden_dirty = true;
        }
        sh.edited = true;
        sh.bump_display_style_revision();
        sh
    }

    pub fn item_count(&self) -> usize {
        1usize
            .saturating_add(self.cells.len())
            .saturating_add(self.col_spans.len())
            .saturating_add(self.row_spans.len())
            .saturating_add(self.merges.len())
            .saturating_add(self.filter.as_ref().map_or(0, OverlayFilter::item_count))
    }

    pub fn valid(&self, palette_len: usize) -> bool {
        let valid_spans = |spans: &[(u32, u32, f32)], limit: u32| {
            let mut prev_hi: Option<u32> = None;
            for &(lo, hi, sz) in spans {
                if lo > hi
                    || hi >= limit
                    || !sz.is_finite()
                    || !(0.0..=MAX_AXIS_SIZE).contains(&sz)
                {
                    return false;
                }
                if let Some(p) = prev_hi
                    && lo <= p
                {
                    return false;
                }
                prev_hi = Some(hi);
            }
            true
        };
        self.index < MAX_SHEET_INDEX
            && valid_sheet_label(&self.name)
            && self.cells.iter().all(|c| {
                valid_point(c.row, c.col)
                    && valid_shift_value(&c.value)
                    && c.style_idx.is_none_or(|i| (i as usize) < palette_len)
            })
            && valid_spans(&self.col_spans, MAX_COLS)
            && valid_spans(&self.row_spans, MAX_ROWS)
            && self.merges.len() <= MAX_PIVOT_LABEL_MERGES
            && self.merges.iter().all(valid_rect)
            && self.filter.as_ref().is_none_or(OverlayFilter::valid)
            && self.freeze.is_none_or(|(r, c)| valid_point(r, c))
    }
}

/// Target cell value + palette style update on an existing sheet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PivotCellPatch {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub value: ShiftValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_idx: Option<u16>,
}

/// Oversize fallback directive: clears `old_rect` on `old_sheet`, and when
/// `pivot_id` is `Some(id)`, deterministically recomputes & writes that pivot
/// directly from synced source cells on every peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PivotRecomputeTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivot_id: Option<u64>,
    pub old_sheet: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_rect: Option<Rect>,
}

/// The source definition stays on each machine. Only members with the same
/// source package can join a session containing external reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalReportChange {
    pub sheet: usize,
    pub part: String,
    pub rect: Rect,
    pub merges: Vec<MergeRect>,
    /// CellDelta uses 0 for both inheritance and the explicit default.
    /// Keep the indices of the latter so undo can rebuild the exact palette.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    explicit_zero: Vec<usize>,
    pub restore: bool,
    pub source: [u8; 32],
}

pub const EXTERNAL_DELETE: &str = "删除外部数据透视表";

impl ExternalReportChange {
    pub(crate) fn history_digest(&self) -> [u8;32] {
        let mut digest = Sha256::new();
        digest.update(self.source);
        digest.update(self.sheet.to_le_bytes());
        for &(a,b,c,d) in std::iter::once(&self.rect).chain(&self.merges) {
            for value in [a,b,c,d] { digest.update(value.to_le_bytes()); }
        }
        digest.finalize().into()
    }

    fn apply(&self, wb: &mut Workbook) {
        if self.restore {
            let pos = wb.retired_external_pivots.iter().position(|(p, _)| p.part == self.part).unwrap();
            let (p, _) = wb.retired_external_pivots.remove(pos);
            wb.restore_external_pivot(self.sheet, p, self.merges.clone());
        } else {
            let pos = wb.external_pivots.iter().position(|p| p.part == self.part).unwrap();
            let p = wb.external_pivots.remove(pos);
            let (a, b, c, d) = self.rect;
            wb.sheet_mut(self.sheet).unmerge_range(a, b, c, d);
            wb.retired_external_pivots.push((p, Some(self.clone())));
        }
    }
}

/// Authoritative collaborative pivot operation patch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PivotSyncPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalReportChange>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Sheet indices removed by this operation (stored strictly ascending, applied descending).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_sheets: Vec<usize>,
    /// Creation snapshots for collaborative undo, in the same order as removed_sheets.
    /// Older senders do not supply this precondition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_sheet_digests: Vec<[u8; 32]>,
    /// The last offline edit may carry rendered values from before the reconnect snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh_after_replay: bool,
    /// Newly inserted sheets (stored strictly ascending by `index`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inserted_sheets: Vec<PortableNewSheet>,
    /// Deduplicated style palette referenced by `cells` and `inserted_sheets`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_palette: Vec<(CellStyle, StyleExtras)>,
    /// Rendered cell updates on existing sheets (omitted when handled by `recompute_targets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<PivotCellPatch>,
    /// The formula at each rewritten reference before the operation, keyed by
    /// the index in cells. Computed values can change independently.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_formulas: Vec<(usize, String)>,
    /// Gen 15: sparse (cell index, before, after) declarations. The before
    /// bit distinguishes an intentional clear from a peer omitting metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dynamic_cells: Vec<(usize, bool, bool)>,
    /// (inserted_sheets index, index within that sheet's cells).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dynamic_insertions: Vec<(usize, usize)>,
    /// Column width updates `(sheet, col, width_opt)` (`None` restores sheet default).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_widths: Vec<(usize, u32, Option<f32>)>,
    /// Linked PivotChart updates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_charts: Vec<PortableChartLinkPatch>,
    /// Optional move-pivot relocation updates (defined names, chart formulas, annotations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relocation: Option<PortablePivotRelocation>,
    /// Full authoritative post-action pivot model list (`wb.pivots`).
    #[serde(default)]
    pub pivots: Vec<PortablePivotModel>,
    /// Full authoritative post-action `wb.pivots_removed_parts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pivots_removed_parts: Vec<String>,
    /// Optional authoritative post-action `wb.pivot_calc_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivot_calc_fields: Option<Vec<(usize, String, String)>>,
    /// Optional pre-action `pivots_digest(wb_before)` for host linearizability CAS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_pivots_digest: Option<[u8; 32]>,
    /// Oversize fallback recomputation/clear targets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recompute_targets: Vec<PivotRecomputeTarget>,
}

/// Summary returned by [`PivotSyncPatch::apply_to_workbook`] so callers (`net.rs` /
/// `main.rs`) can keep `Peer`, `BaselineBook`, `LockTable`, and render caches in lockstep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PivotSyncApplyResult {
    /// All `(sheet, row, col)` coordinates written or cleared (including inserted sheets & recompute fallback).
    pub touched_cells: Vec<(usize, u32, u32)>,
    /// Sheet indices removed (in ascending order; apply to `Peer`/`LockTable` in descending order!).
    pub removed_sheets: Vec<usize>,
    /// Sheet indices inserted (in ascending order; apply to `Peer`/`LockTable` in ascending order!).
    pub inserted_sheets: Vec<usize>,
    /// Whether `wb.names` changed (requiring formula dependency invalidation & recalc).
    pub names_changed: bool,
    /// Whether sheet count/indices changed (bumping structural revision & coord epoch).
    pub sheets_changed: bool,
}

struct PaletteBuilder<'a> {
    wb: &'a Workbook,
    palette: Vec<(CellStyle, StyleExtras)>,
    map: HashMap<u16, u16>,
}

impl<'a> PaletteBuilder<'a> {
    fn new(wb: &'a Workbook) -> Self {
        Self {
            wb,
            palette: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn intern(&mut self, style_id: u16) -> u16 {
        if let Some(&idx) = self.map.get(&style_id) {
            return idx;
        }
        let idx = self.palette.len() as u16;
        self.palette.push((
            self.wb.styles.get(style_id).clone(),
            StyleExtras::read(self.wb, style_id),
        ));
        self.map.insert(style_id, idx);
        idx
    }
}

/// A pivot-created sheet can be removed only while it still matches the original
/// portable sheet. Content outside that format (e.g. notes added by a peer)
/// cannot be restored by redo, so refuse deletion when any is present.
pub fn pivot_sheet_removal_digest(wb: &Workbook, index: usize, sh: &Sheet) -> Option<[u8; 32]> {
    if !sh.notes.is_empty() || !sh.threads.is_empty() || !sh.rich.is_empty()
        || !sh.hyperlinks.is_empty() || !sh.charts.is_empty() || !sh.pictures.is_empty()
        || !sh.textboxes.is_empty() || !sh.sparklines.is_empty() || !sh.tables.is_empty()
        || !sh.dv.is_empty() || !sh.cf.blocks.is_empty() || !sh.arrays.is_empty()
        || !sh.row_styles.is_empty() || !sh.col_styles.is_empty() || !sh.scenarios.is_empty()
        || !sh.hidden_rows_user.is_empty() || !sh.hidden_cols.is_empty()
        || !sh.row_levels.is_empty() || !sh.col_levels.is_empty() || sh.protection.is_some()
        || !sh.protected_ranges.is_empty() || sh.very_hidden
        || sh.page != crate::page::PageSetup::default()
    {
        return None;
    }
    // Assign palette indices in coordinate order, independent of process-local style IDs
    // and the iteration order of the sparse style map.
    let mut portable = PortableNewSheet::capture(index, sh, |sid| sid);
    let mut styles = PaletteBuilder::new(wb);
    for cell in &mut portable.cells {
        cell.style_idx = cell.style_idx.map(|sid| styles.intern(sid));
    }
    portable.merges.sort_unstable();
    let dynamic = portable
        .cells
        .iter()
        .enumerate()
        .filter_map(|(i, c)| sh.is_declared_dynamic_formula(c.row, c.col).then_some(i))
        .collect::<Vec<_>>();
    let bytes = if dynamic.is_empty() {
        serde_json::to_vec(&(portable, styles.palette)).ok()?
    } else {
        serde_json::to_vec(&(portable, styles.palette, dynamic)).ok()?
    };
    Some(Sha256::digest(bytes).into())
}

impl PivotUndoEdit {
    // A report move can rewrite references outside the report's own ranges.
    // Multiple deltas at a coordinate form a chain. Check the initial input
    // in replay order, not intermediate states, and ignore cached values.
    fn rewritten_inputs(&self, forward: bool) -> BTreeMap<(usize, u32, u32), (&str, bool)> {
        let mut inputs = BTreeMap::new();
        for i in 0..self.deltas.len() {
            let d = &self.deltas[if forward { i } else { self.deltas.len() - 1 - i }];
            let (Some(before), Some(after)) = (d.before.formula.as_deref(), d.after.formula.as_deref()) else {
                continue;
            };
            let (was, now) = d.dynamic.unwrap_or_default();
            let initial = if forward { (before, was) } else { (after, now) };
            inputs.entry((d.sheet, d.row, d.col)).or_insert(initial);
        }
        inputs
    }

    /// Check both the authored formula and its explicit array declaration
    /// before removing an entry from a collaborative undo or redo stack.
    pub fn rewritten_formulas_match(&self, wb: &Workbook, forward: bool) -> bool {
        self.rewritten_inputs(forward).into_iter().all(|((sheet, row, col), (text, dynamic))| {
            wb.sheets.get(sheet).is_some_and(|sh| {
                sh.formula_of(row, col) == Some(text)
                    && sh.is_declared_dynamic_formula(row, col) == dynamic
            })
        })
    }
}

impl PivotSyncPatch {
    pub fn external_delete_edit(wb: &Workbook, sheet: usize, part: &str) -> Result<PivotUndoEdit, &'static str> {
        let sh = wb.sheets.get(sheet).ok_or("找不到原工作表")?;
        let p = wb.external_pivots.iter().find(|p| p.sheet_id == sh.identity && p.part == part)
            .ok_or("找不到原外部透视表")?;
        if !valid_rect(&p.rect) || rect_cell_area(&p.rect) > MAX_PIVOT_RECOMPUTE_RECT_CELLS {
            return Err("外部透视表范围超出安全撤销上限");
        }
        let (a, b, c, d) = p.rect;
        let intersects = |m: Rect| m.0 <= c && m.2 >= a && m.1 <= d && m.3 >= b;
        if sh.arrays.iter().any(|(_,r)| intersects(*r))
            || wb.pivots.iter().any(|v| v.target_sheet == sheet && intersects(v.rect))
            || wb.external_pivots.iter().any(|v| v.sheet_id == sh.identity && v.part != part && intersects(v.rect))
        {
            return Err("外部透视表区域与其他透视表或数组公式重叠，已保留原表");
        }
        let mut deltas = Vec::new();
        for row in a..=c {
            for col in b..=d {
                let before_style = sh.explicit_style_of(row, col);
                let state = sh.input_state(row, col);
                if state.is_spill_tail() || sh.rich_vm.contains_key(&CellRef::new(row,col)) || sh.rich.contains_key(&(row,col)) {
                    return Err("外部透视表区域包含溢出或富文本内容，已保留原表");
                }
                let before = state.input.map(|v| v.into_owned()).unwrap_or_default();
                if before.is_blank() && before_style.is_none() { continue; }
                if deltas.len() >= MAX_PIVOT_SYNC_CELLS {
                    return Err("外部透视表内容超出安全撤销上限");
                }
                deltas.push(crate::undo::CellDelta {
                    sheet, row, col, before, before_style: before_style.unwrap_or(0), after: Cell::default(), after_style: 0,
                    dynamic: state.declared_dynamic.then_some((true, false)),
                });
            }
        }
        let mut removed_after = wb.pivots_removed_parts.clone();
        removed_after.push(part.to_owned());
        Ok(PivotUndoEdit {
            target_sheet: sheet, deltas, removed_before: wb.pivots_removed_parts.clone(), removed_after,
            relocation: None, inserted_sheets: vec![], linked_charts: vec![], col_widths: vec![],
            // External history owns just its package part. Existing native reports
            // must not be replayed or snapshotted as part of this operation.
            pivots_before: Vec::new(), pivots_after: Vec::new(),
        })
    }

    fn external_source(&self) -> Result<[u8;32], &'static str> {
        let bytes = serde_json::to_vec(&(&self.cells, &self.style_palette, &self.dynamic_cells))
            .map_err(|_| "无法核对外部透视表原始内容")?;
        Ok(Sha256::digest(bytes).into())
    }

    pub fn external_patch(wb: &Workbook, edit: &PivotUndoEdit, restore: bool) -> Result<Self, &'static str> {
        let sheet = edit.target_sheet;
        let part = edit.removed_after.iter().find(|p| !edit.removed_before.contains(p))
            .ok_or("缺少原外部透视表定义")?;
        let sh = wb.sheets.get(sheet).ok_or("找不到原工作表")?;
        let previous = if restore {
            if !wb.pivots_removed_parts.contains(part) {
                return Err("删除已保存，无法从当前共享原件恢复外部透视表，请使用删除前的版本");
            }
            Some(wb.retired_external_pivots.iter().find(|(p, _)| p.part == *part)
                .and_then(|(_, change)| change.as_ref()).ok_or("外部透视表原始定义已失效，无法撤销")?)
        } else {
            None
        };
        let mut explicit_zero = Vec::new();
        let mut palette = PaletteBuilder::new(wb);
        let mut inverse = Self {
            label: EXTERNAL_DELETE.to_owned(),
            pivots_removed_parts: wb.pivots_removed_parts.clone(),
            ..Default::default()
        };
        for (index, d) in edit.deltas.iter().enumerate() {
            if d.dynamic.is_some_and(|(before,_)| before) {
                inverse.dynamic_cells.push((index, false, true));
            }
            let explicit = if d.before_style != 0 {
                true
            } else if let Some(record) = previous {
                record.explicit_zero.binary_search(&index).is_ok()
            } else if sh.explicit_style_of(d.row, d.col) == Some(0) {
                explicit_zero.push(index);
                true
            } else {
                false
            };
            inverse.cells.push(PivotCellPatch {
                sheet, row: d.row, col: d.col, value: shift_value_from_cell(&d.before),
                style_idx: explicit.then(|| palette.intern(d.before_style)),
            });
        }
        inverse.style_palette = palette.palette;
        let source = inverse.external_source()?;
        if !inverse.fits_wire_limit() {
            return Err("外部透视表内容超出安全撤销上限");
        }
        let mut patch = inverse;
        let mut change = if let Some(previous) = previous {
            patch.pivots_removed_parts.retain(|p| p != part);
            previous.clone()
        } else {
            patch.style_palette.clear();
            for c in &mut patch.cells {
                c.style_idx = None;
                c.value = shift_value_from_cell(&Cell::default());
            }
            for (_, before, after) in &mut patch.dynamic_cells {
                std::mem::swap(before, after);
            }
            patch.pivots_removed_parts.push(part.clone());
            let rect = wb.external_pivots.iter().find(|p| p.part == *part).ok_or("外部透视表已移除")?.rect;
            let mut merges: Vec<_> = sh.merges.iter().copied().filter(|m| {
                m.0 <= rect.2 && m.2 >= rect.0 && m.1 <= rect.3 && m.3 >= rect.1
            }).collect();
            merges.sort_unstable();
            ExternalReportChange { sheet, part: part.clone(), rect, merges, explicit_zero, restore, source }
        };
        if change.sheet != sheet || change.source != source {
            return Err("原表内容已变化，无法安全撤销");
        }
        change.restore = restore;
        patch.base_pivots_digest = Some(pivots_digest(wb));
        patch.external = Some(change);
        if !patch.wire_valid() || !patch.fits_wire_limit() {
            return Err("外部透视表包含跨区域合并或超过同步上限，已保留原表");
        }
        Ok(patch)
    }

    pub fn check_external_report(&self, wb: &Workbook) -> Result<(), &'static str> {
        self.check_external_against(wb, false)
    }

    fn check_external_against(&self, wb: &Workbook, committed: bool) -> Result<(), &'static str> {
        let Some(e) = &self.external else {
            if wb.external_pivots.iter().any(|p| self.pivots_removed_parts.contains(&p.part)) {
                return Err("请升级客户端后再删除外部透视表");
            }
            return Ok(());
        };
        let changed = "外部透视表或原区域已变化，已保留当前内容";
        let sh = wb.sheets.get(e.sheet).ok_or(changed)?;
        // A guest does not adopt the host's OOXML save receipt. A committed
        // change can therefore retire earlier removals, never introduce a
        // removal of another report. Requests still require an exact match.
        let mut removed = wb.pivots_removed_parts.clone();
        if e.restore {
            removed.retain(|v| *v != e.part);
        } else {
            removed.push(e.part.clone());
        }
        if self.pivots_removed_parts != removed
            && (!committed || self.pivots_removed_parts.iter().any(|p| !removed.contains(p)))
        {
            return Err(changed);
        }
        if !e.restore {
            let live = Self::external_delete_edit(wb, e.sheet, &e.part)?;
            let mut expected = Self::external_patch(wb, &live, false)?;
            if committed {
                expected.base_pivots_digest = self.base_pivots_digest;
                expected.pivots_removed_parts.clone_from(&self.pivots_removed_parts);
            }
            if &expected != self { return Err(changed); }
            return Ok(());
        }
        let (p, record) = wb.retired_external_pivots.iter().find(|(p,_)| p.part == e.part)
            .ok_or("已没有原外部透视表定义，无法撤销")?;
        let (a,b,c,d) = e.rect;
        let intersects = |m: &Rect| m.0 <= c && m.2 >= a && m.1 <= d && m.3 >= b;
        if p.sheet_id != sh.identity || p.rect != e.rect
            || !wb.pivots_removed_parts.contains(&e.part)
            || self.external_source()? != e.source
            || record.as_ref().is_some_and(|r| r.source != e.source || r.merges != e.merges
                || r.sheet != e.sheet || r.explicit_zero != e.explicit_zero)
            || sh.arrays.iter().any(|(_, rect)| intersects(rect))
            || sh.merges.iter().any(intersects)
            || wb.pivots.iter().any(|v| v.target_sheet == e.sheet && intersects(&v.rect))
            || wb.external_pivots.iter().any(|v| v.sheet_id == sh.identity && intersects(&v.rect))
            || (a..=c).any(|r| (b..=d).any(|col|
                sh.occupied_for_summary(r,col) || sh.rich.contains_key(&(r,col)) || sh.explicit_style_of(r,col).is_some()))
        { return Err(changed); }
        Ok(())
    }

    /// The pivot model digest does not cover formulas in other cells.
    pub fn previous_formulas_match(&self, wb: &Workbook) -> bool {
        self.previous_formulas.iter().all(|(i, expected)| {
            let Some(c) = self.cells.get(*i) else { return false };
            self.map_post_sheet_to_pre(c.sheet)
                .and_then(|si| wb.sheets.get(si))
                .is_some_and(|sh| sh.formula_of(c.row, c.col) == Some(expected.as_str()))
        })
    }

    fn inserted_declarations(
        book: &Workbook,
        inserted: &[PortableNewSheet],
    ) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        for (i, item) in inserted.iter().enumerate() {
            if let Some(sh) = book.sheets.get(item.index)
                && !sh.dynamic_formula_declarations().is_empty()
            {
                found.extend(item.cells.iter().enumerate().filter_map(|(j, c)| {
                    sh.is_declared_dynamic_formula(c.row, c.col)
                        .then_some((i, j))
                }));
            }
        }
        found
    }

    pub fn needs_pivot_dynamic(&self) -> bool {
        !self.dynamic_cells.is_empty() || !self.dynamic_insertions.is_empty()
    }

    fn declaration(&self, i: usize) -> (bool, bool) {
        self.dynamic_cells
            .binary_search_by_key(&i, |entry| entry.0)
            .map(|at| (self.dynamic_cells[at].1, self.dynamic_cells[at].2))
            .unwrap_or_default()
    }

    pub fn declarations_match(&self, wb: &Workbook) -> bool {
        self.cells.iter().enumerate().all(|(i, c)| {
            let Some(pre) = self.map_post_sheet_to_pre(c.sheet) else { return true };
            wb.sheets.get(pre).is_some_and(|sh| {
                sh.is_declared_dynamic_formula(c.row, c.col) == self.declaration(i).0
            })
        })
    }

    /// Number of cell payloads directly embedded in this patch (for `first_ts` range bounds).
    pub fn cell_op_count(&self) -> usize {
        self.cells.len().saturating_add(
            self.inserted_sheets
                .iter()
                .map(|s| s.cells.len())
                .fold(0usize, usize::saturating_add),
        )
    }

    /// Whether this patch inserts or removes any worksheet.
    pub fn changes_sheets(&self) -> bool {
        !self.removed_sheets.is_empty() || !self.inserted_sheets.is_empty()
    }

    /// Map a post-patch sheet index back to its pre-patch sheet index, returning
    /// `None` if `post_sheet` is one of `self.inserted_sheets`.
    pub fn map_post_sheet_to_pre(&self, post_sheet: usize) -> Option<usize> {
        let mut si = post_sheet;
        for ins in self.inserted_sheets.iter().rev() {
            if si == ins.index {
                return None;
            }
            if si > ins.index {
                si -= 1;
            }
        }
        for &rem in &self.removed_sheets {
            if rem <= si {
                si += 1;
            }
        }
        Some(si)
    }

    /// Map a pre-patch sheet index forward to its post-patch sheet index, returning
    /// `None` if `pre_sheet` is removed by `self.removed_sheets`.
    pub fn map_pre_sheet_to_post(&self, pre_sheet: usize) -> Option<usize> {
        if self.removed_sheets.contains(&pre_sheet) {
            return None;
        }
        let mut si = pre_sheet
            .saturating_sub(self.removed_sheets.iter().filter(|&&r| r < pre_sheet).count());
        for ins in &self.inserted_sheets {
            if ins.index <= si {
                si += 1;
            }
        }
        Some(si)
    }

    /// Build a [`PivotSyncPatch`] representing a newly inserted detail/drill-down sheet
    /// (with no pivot model change, just preserving current `wb.pivots`).
    pub fn for_inserted_sheet(label: impl Into<String>, index: usize, wb_after: &Workbook) -> Option<Self> {
        let sheet = wb_after.sheets.get(index)?;
        let mut pb = PaletteBuilder::new(wb_after);
        let portable = PortableNewSheet::capture(index, sheet, |sid| pb.intern(sid));
        let pivots = wb_after
            .pivots
            .iter()
            .map(|p| PortablePivotModel::from_model(p, wb_after))
            .collect();
        let patch = Self {
            label: short_label(label.into()),
            removed_sheets: Vec::new(),
            removed_sheet_digests: Vec::new(),
            refresh_after_replay: false,
            external: None,
            dynamic_cells: Vec::new(),
            dynamic_insertions: Self::inserted_declarations(
                wb_after,
                std::slice::from_ref(&portable),
            ),
            inserted_sheets: vec![portable],
            style_palette: pb.palette,
            previous_formulas: Vec::new(),
            cells: Vec::new(),
            col_widths: Vec::new(),
            linked_charts: Vec::new(),
            relocation: None,
            pivots,
            pivots_removed_parts: wb_after.pivots_removed_parts.clone(),
            pivot_calc_fields: Some(wb_after.pivot_calc_fields.clone()),
            base_pivots_digest: None,
            recompute_targets: Vec::new(),
        };
        patch.fits_wire_limit().then_some(patch)
    }

    /// Build a [`PivotSyncPatch`] from a [`PivotUndoEdit`] and the post-action workbook
    /// `wb_after` (`forward = true` for initial action / Redo; `forward = false` for Undo).
    ///
    /// Automatically switches pivot-backed outputs exceeding [`MAX_PIVOT_SYNC_CELLS`]
    /// to [`PivotRecomputeTarget`] deterministic recomputation so arbitrarily large
    /// pivot tables never exceed the wire frame limit.
    pub fn from_undo_edit(
        label: impl Into<String>,
        edit: &PivotUndoEdit,
        wb_after: &Workbook,
        forward: bool,
    ) -> Self {
        let mut pb = PaletteBuilder::new(wb_after);
        let mut removed_sheets = Vec::new();
        let mut inserted_sheets = Vec::new();
        if forward {
            for (idx, fallback_sh) in &edit.inserted_sheets {
                let sh = wb_after.sheets.get(*idx).unwrap_or(fallback_sh);
                inserted_sheets.push(PortableNewSheet::capture(*idx, sh, |sid| pb.intern(sid)));
            }
            inserted_sheets.sort_by_key(|s| s.index);
        } else {
            for (idx, _) in &edit.inserted_sheets {
                removed_sheets.push(*idx);
            }
            removed_sheets.sort_unstable();
            removed_sheets.dedup();
        }

        // Deduplicate cell deltas in exact replay order (forward for redo, reverse for undo).
        let mut dedup_cells: BTreeMap<(usize, u32, u32), (ShiftValue, Option<u16>, bool, bool)> =
            BTreeMap::new();
        let mut record_delta = |d: &crate::undo::CellDelta| {
            let (cell, style_id) = if forward {
                (&d.after, d.after_style)
            } else {
                (&d.before, d.before_style)
            };
            let style_idx = (style_id != 0).then(|| pb.intern(style_id));
            let (was, now) = d.dynamic.unwrap_or_default();
            let (before, after) = if forward { (was, now) } else { (now, was) };
            let key = (d.sheet, d.row, d.col);
            let initial = dedup_cells.get(&key).map_or(before, |v| v.2);
            dedup_cells.insert(
                key,
                (shift_value_from_cell(cell), style_idx, initial, after),
            );
        };
        if forward {
            edit.deltas.iter().for_each(&mut record_delta);
        } else {
            edit.deltas.iter().rev().for_each(&mut record_delta);
        }
        let mut dynamic_cells = Vec::new();
        let cells: Vec<PivotCellPatch> = dedup_cells
            .into_iter()
            .enumerate()
            .map(
                |(i, ((sheet, row, col), (value, style_idx, before, after)))| {
                    if before || after {
                        dynamic_cells.push((i, before, after));
                    }
                    PivotCellPatch {
                        sheet,
                        row,
                        col,
                        value,
                        style_idx,
                    }
                },
            )
            .collect();

        let col_widths = if edit.inserted_sheets.is_empty() {
            edit.col_widths
                .iter()
                .map(|&(c, before, after)| (edit.target_sheet, c, if forward { after } else { before }))
                .collect()
        } else {
            Vec::new()
        };

        let mut linked_charts = Vec::new();
        for ch in &edit.linked_charts {
            if let Some((si, sh)) = wb_after
                .sheets
                .iter()
                .enumerate()
                .find(|(_, s)| s.identity == ch.sheet_id)
                && let Some((ci, chart)) = sh
                    .charts
                    .iter()
                    .enumerate()
                    .find(|(_, c)| c.uid.raw() == ch.chart_id)
            {
                let (range, series, link) = if forward { &ch.after } else { &ch.before };
                let previous = if forward { &ch.before } else { &ch.after };
                let previous_chart_digest = if chart.part.is_empty() {
                    PortableChartLinkPatch::chart_digest(chart.kind, chart.anchor, &previous.0, &previous.1)
                } else {
                    None
                };
                linked_charts.push(PortableChartLinkPatch {
                    hidden_categories: ch.hidden_categories.as_ref().map(|(before, after)|
                        if forward { after.clone() } else { before.clone() }),
                    sheet: si,
                    chart_part: chart.part.clone(),
                    chart_index: ci,
                    previous_pivot_source: previous.2.clone(),
                    previous_chart_digest,
                    source_range: range.clone(),
                    pivot_source: link.clone(),
                    series: series.iter().map(PortableChartSeries::from_pivot_series).collect(),
                });
            }
        }

        let relocation = edit.relocation.as_ref().and_then(|moved| {
            let mut rel = PortablePivotRelocation::default();
            for (name, scope, before, after) in moved.references.name_edits() {
                let target = if forward { after } else { before };
                rel.names.push((name.clone(), *scope, target.clone()));
            }
            for (sheet_id, chart_id, field, before, after) in moved.references.chart_edits() {
                if let Some((si, sh)) = wb_after
                    .sheets
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.identity == *sheet_id)
                    && let Some((ci, chart)) = sh
                        .charts
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.uid.raw() == *chart_id)
                {
                    let target = if forward { after } else { before };
                    rel.chart_formulas
                        .push((si, chart.part.clone(), ci, *field, target.clone()));
                    let previous = if forward { before } else { after };
                    rel.previous_chart_formulas.push(if chart.part.is_empty() {
                        previous.clone()
                    } else {
                        String::new()
                    });
                }
            }
            for &(si, (r, c), ref before, ref after) in &moved.annotations.notes {
                rel.notes
                    .push((si, r, c, if forward { after.clone() } else { before.clone() }));
            }
            for &(si, (r, c), ref before, ref after) in &moved.annotations.threads {
                rel.threads
                    .push((si, r, c, if forward { after.clone() } else { before.clone() }));
            }
            for &(si, (r, c), ref before, ref after) in &moved.annotations.links {
                rel.links
                    .push((si, r, c, if forward { after.clone() } else { before.clone() }));
            }
            for &(si, (r, c), ref before, ref after) in &moved.annotations.rich {
                rel.rich
                    .push((si, r, c, if forward { after.clone() } else { before.clone() }));
            }
            rel.rules = moved.references.portable_rules(wb_after, forward);
            (!rel.is_empty()).then_some(rel)
        });

        let pivots: Vec<PortablePivotModel> = wb_after
            .pivots
            .iter()
            .map(|p| PortablePivotModel::from_model(p, wb_after))
            .collect();

        let (before_models, before_removed) = if forward {
            (&edit.pivots_before, &edit.removed_before)
        } else {
            (&edit.pivots_after, &edit.removed_after)
        };
        let mut before_calc_fields = wb_after.pivot_calc_fields.clone();
        if forward {
            let mut ins_indices: Vec<usize> = edit.inserted_sheets.iter().map(|(i, _)| *i).collect();
            ins_indices.sort_unstable();
            for idx in ins_indices.into_iter().rev() {
                for entry in &mut before_calc_fields {
                    if entry.0 > idx {
                        entry.0 -= 1;
                    }
                }
            }
        } else {
            let mut ins_indices: Vec<usize> = edit.inserted_sheets.iter().map(|(i, _)| *i).collect();
            ins_indices.sort_unstable();
            for idx in ins_indices {
                for entry in &mut before_calc_fields {
                    if entry.0 >= idx {
                        entry.0 += 1;
                    }
                }
            }
        }
        let base_pivots_digest = Some(pivots_digest_parts(
            before_models,
            before_removed,
            &before_calc_fields,
            &wb_after.pivot_shifts,
            wb_after,
            &edit.inserted_sheets,
        ));

        let removed_sheet_digests = removed_sheets.iter().map(|&index| {
            edit.inserted_sheets.iter().find(|(i, _)| *i == index)
                .and_then(|(_, sh)| pivot_sheet_removal_digest(wb_after, index, sh))
                .unwrap_or_default()
        }).collect();
        let inputs = edit.rewritten_inputs(forward);
        let previous_formulas = if inputs.is_empty() {
            Vec::new()
        } else {
            cells.iter().enumerate().filter_map(|(i, c)| {
                let (text, _) = inputs.get(&(c.sheet, c.row, c.col))?;
                c.value.formula.as_ref().map(|_| (i, (*text).to_owned()))
            }).collect()
        };
        let mut patch = Self {
            label: short_label(label.into()),
            external: None,
            removed_sheets,
            removed_sheet_digests,
            refresh_after_replay: false,
            dynamic_insertions: Self::inserted_declarations(wb_after, &inserted_sheets),
            dynamic_cells,
            inserted_sheets,
            style_palette: pb.palette,
            previous_formulas,
            cells,
            col_widths,
            linked_charts,
            relocation,
            pivots,
            pivots_removed_parts: wb_after.pivots_removed_parts.clone(),
            pivot_calc_fields: Some(wb_after.pivot_calc_fields.clone()),
            base_pivots_digest,
            recompute_targets: Vec::new(),
        };

        // Oversize fallback: replace large pivot cell payloads with deterministic recompute targets.
        // Always enforce the serialized payload bound even when `total_cells <= 4_096` so large
        // cell strings/styles cannot emit 32–48 MiB frames that exceed `max_json_frame_bytes_for_tag`.
        let total_cells = patch.cell_op_count();
        let too_large = total_cells > MAX_PIVOT_SYNC_CELLS
            || json_exceeds_limit(&patch, MAX_PIVOT_SYNC_PAYLOAD_BYTES);
        if too_large {
            // Recomputing cannot recover rewritten inputs or their array declarations.
            if !patch.previous_formulas.is_empty() || patch.needs_pivot_dynamic() {
                return patch;
            }
            let old_reports = if forward {
                &edit.pivots_before
            } else {
                &edit.pivots_after
            };
            let new_reports = &wb_after.pivots;
            // Moving an existing report is a literal cut. Re-rendering from
            // today's source can grow beyond the approved destination, and
            // cannot reproduce rewritten formulas outside the report.
            if edit.deltas.iter().any(|d| d.before != d.after || d.before_style != d.after_style)
                && new_reports.iter().any(|next| old_reports.iter().any(|old| {
                    old.id == next.id && (old.anchor != next.anchor
                        || patch.map_pre_sheet_to_post(old.target_sheet) != Some(next.target_sheet))
                }))
            {
                return patch;
            }
            let mut targets = Vec::new();
            let mut covered_sheets: HashSet<usize> = HashSet::new();
            // New or modified pivots -> clear old rect (if any, mapped to post-change sheet index) and recompute.
            for np in new_reports {
                let prev = old_reports.iter().find(|op| op.id == np.id);
                let changed = prev.is_none_or(|op| {
                    patch.map_pre_sheet_to_post(op.target_sheet) != Some(np.target_sheet)
                        || op.anchor != np.anchor
                        || op.rect != np.rect
                        || op.spec != np.spec
                        || op.options != np.options
                });
                if changed || patch.cells.iter().any(|c| c.sheet == np.target_sheet) {
                    covered_sheets.insert(np.target_sheet);
                    let mapped_old = prev.and_then(|op| {
                        patch
                            .map_pre_sheet_to_post(op.target_sheet)
                            .map(|sh| (sh, op.rect))
                    });
                    if let Some((old_sh, _)) = mapped_old {
                        covered_sheets.insert(old_sh);
                    }
                    targets.push(PivotRecomputeTarget {
                        pivot_id: Some(np.id),
                        old_sheet: mapped_old.map_or(np.target_sheet, |(sh, _)| sh),
                        old_rect: mapped_old.map(|(_, r)| r),
                    });
                }
            }
            // Deleted pivots -> clear old rect (mapped to post-change sheet index) without recomputing.
            for op in old_reports {
                if !new_reports.iter().any(|np| np.id == op.id)
                    && let Some(mapped_sh) = patch.map_pre_sheet_to_post(op.target_sheet)
                {
                    covered_sheets.insert(mapped_sh);
                    targets.push(PivotRecomputeTarget {
                        pivot_id: None,
                        old_sheet: mapped_sh,
                        old_rect: Some(op.rect),
                    });
                }
            }
            if !targets.is_empty() {
                patch.cells.clear();
                for ins in &mut patch.inserted_sheets {
                    if covered_sheets.contains(&ins.index) {
                        ins.cells.clear();
                    }
                }
                if patch.cells.is_empty()
                    && patch.inserted_sheets.iter().all(|s| s.cells.is_empty())
                {
                    patch.style_palette.clear();
                }
                patch.recompute_targets = targets;
            }
        }
        patch
    }

    /// Zero-allocation wire payload size check (early-aborts as soon as serialized bytes exceed
    /// `MAX_PIVOT_SYNC_PAYLOAD_BYTES`).
    pub fn fits_wire_limit(&self) -> bool {
        !json_exceeds_limit(self, MAX_PIVOT_SYNC_PAYLOAD_BYTES)
    }

    pub fn wire_valid(&self) -> bool {
        if let Some(e) = &self.external {
            let r = e.rect;
            if !valid_rect(&r) || e.part.is_empty() || e.part.len() > MAX_SHORT_TEXT
                || e.sheet >= MAX_SHEET_INDEX || self.changes_sheets()
                || !self.recompute_targets.is_empty() || self.relocation.is_some()
                || !self.pivots.is_empty() || self.pivot_calc_fields.is_some()
                || !self.previous_formulas.is_empty() || self.refresh_after_replay
                || self.base_pivots_digest.is_none()
                || !self.col_widths.is_empty() || !self.linked_charts.is_empty()
                || self.pivots_removed_parts.contains(&e.part) == e.restore
                || e.explicit_zero.last().is_some_and(|&i| i >= self.cells.len())
                || e.explicit_zero.windows(2).any(|w| w[0] >= w[1])
                || (u64::from(r.2-r.0)+1)*(u64::from(r.3-r.1)+1) > MAX_PIVOT_RECOMPUTE_RECT_CELLS
                || self.cells.len() > MAX_PIVOT_SYNC_CELLS
                || self.cells.iter().any(|c| c.sheet != e.sheet
                    || !(r.0..=r.2).contains(&c.row) || !(r.1..=r.3).contains(&c.col))
                || e.merges.len() > MAX_PIVOT_LABEL_MERGES
                || e.merges.iter().any(|m| !valid_rect(m) || m.0 < r.0 || m.1 < r.1 || m.2 > r.2 || m.3 > r.3)
            {
                return false;
            }
        }
        if self.label.len() > MAX_SHORT_TEXT
            || self.dynamic_cells.len() > self.cells.len()
            || self
                .dynamic_cells
                .windows(2)
                .any(|pair| pair[0].0 >= pair[1].0)
            || self.dynamic_cells.iter().any(|&(i, before, after)| {
                (!before && !after) || self.cells.get(i)
                    .is_none_or(|c| after && c.value.formula.as_ref().is_none_or(|f| f.is_empty()))
            })
            || self
                .dynamic_insertions
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || self.dynamic_insertions.iter().any(|&(i, j)| {
                self.inserted_sheets
                    .get(i)
                    .and_then(|s| s.cells.get(j))
                    .is_none_or(|c| c.value.formula.as_ref().is_none_or(|f| f.is_empty()))
            })
            || self.removed_sheets.len() > MAX_PIVOT_NEW_SHEETS
            || (!self.removed_sheet_digests.is_empty()
                && self.removed_sheet_digests.len() != self.removed_sheets.len())
            || self.inserted_sheets.len() > MAX_PIVOT_NEW_SHEETS
            || self.style_palette.len() > u16::MAX as usize
            || self.pivots.len() > MAX_PIVOT_MODELS_PER_BOOK
            || self.pivots_removed_parts.len() > MAX_PIVOT_MODELS_PER_BOOK
            || self.recompute_targets.len() > MAX_PIVOT_MODELS_PER_BOOK
            || self.linked_charts.len() > 256
        {
            return false;
        }
        if self.previous_formulas.len() > self.cells.len()
            || self.previous_formulas.windows(2).any(|w| w[0].0 >= w[1].0)
            || self.previous_formulas.iter().any(|(index, text)| {
                text.is_empty() || text.len() > MAX_THREAD_ENTRY_TEXT_BYTES
                    || self.cells.get(*index).is_none_or(|c| c.value.formula.is_none())
            })
        {
            return false;
        }
        // Removed sheet indices must be strictly ascending and in bounds.
        if self.removed_sheets.iter().any(|&s| s >= MAX_SHEET_INDEX)
            || self.removed_sheets.windows(2).any(|w| w[0] >= w[1])
        {
            return false;
        }
        // Inserted sheets must have strictly ascending indices and unique valid names.
        if self
            .inserted_sheets
            .windows(2)
            .any(|w| w[0].index >= w[1].index)
        {
            return false;
        }
        let mut ins_names = HashSet::with_capacity(self.inserted_sheets.len());
        for ins in &self.inserted_sheets {
            if !ins.valid(self.style_palette.len())
                || !ins_names.insert(ins.name.to_ascii_lowercase())
            {
                return false;
            }
        }
        let mut total_items = self
            .cells
            .len()
            .saturating_add(self.previous_formulas.len())
            .saturating_add(self.dynamic_cells.len())
            .saturating_add(self.dynamic_insertions.len())
            .saturating_add(self.col_widths.len())
            .saturating_add(self.linked_charts.len())
            .saturating_add(self.recompute_targets.len())
            .saturating_add(
                self.relocation
                    .as_ref()
                    .map_or(0, PortablePivotRelocation::item_count),
            );
        for ins in &self.inserted_sheets {
            total_items = total_items.saturating_add(ins.item_count());
        }
        for p in &self.pivots {
            total_items = total_items.saturating_add(p.item_count());
        }
        if total_items > MAX_BATCH_ITEMS {
            return false;
        }
        let mut total_recompute_area = 0u64;
        for t in &self.recompute_targets {
            if t.old_sheet >= MAX_SHEET_INDEX {
                return false;
            }
            if let Some(ref rect) = t.old_rect {
                if !valid_rect(rect) {
                    return false;
                }
                let area = rect_cell_area(rect);
                if area > MAX_PIVOT_RECOMPUTE_RECT_CELLS {
                    return false;
                }
                total_recompute_area = total_recompute_area.saturating_add(area);
                if total_recompute_area > MAX_PIVOT_RECOMPUTE_TOTAL_CELLS {
                    return false;
                }
            }
        }
        self.cells.iter().all(|c| {
            c.sheet < MAX_SHEET_INDEX
                && valid_point(c.row, c.col)
                && valid_shift_value(&c.value)
                && c.style_idx
                    .is_none_or(|i| (i as usize) < self.style_palette.len())
        }) && self.col_widths.iter().all(|&(s, c, w)| {
            s < MAX_SHEET_INDEX
                && c < MAX_COLS
                && w.is_none_or(|v| v.is_finite() && (0.0..=MAX_AXIS_SIZE).contains(&v))
        }) && self.linked_charts.iter().all(PortableChartLinkPatch::valid)
            && self
                .relocation
                .as_ref()
                .is_none_or(PortablePivotRelocation::valid)
            && self.pivots.iter().all(|p| p.valid(MAX_SHEET_INDEX))
            && self
                .pivots_removed_parts
                .iter()
                .all(|p| p.len() <= MAX_SHORT_TEXT)
            && self.pivot_calc_fields.as_ref().is_none_or(|cfs| {
                cfs.len() <= 10_000
                    && cfs.iter().all(|(si, n, f)| {
                        *si < MAX_SHEET_INDEX
                            && n.len() <= MAX_SHORT_TEXT
                            && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
                    })
            })
    }

    /// Atomically validate sheet preconditions and apply this patch to `wb`.
    ///
    /// Returns `Err` without mutating `wb` if the patch is malformed or if its
    /// sheet removals/insertions do not match the workbook's current sheet count/names.
    pub fn apply_to_workbook(&self, wb: &mut Workbook) -> Result<PivotSyncApplyResult, &'static str> {
        if !self.wire_valid() {
            return Err("invalid pivot sync patch");
        }
        self.check_external_against(wb, true)?;
        if !self.previous_formulas_match(wb) {
            return Err("pivot reference formula has changed");
        }
        // 1. Validate all structural preconditions before mutating `wb`.
        if self.removed_sheets.len() >= wb.sheets.len()
            || self.removed_sheets.iter().any(|&idx| idx >= wb.sheets.len())
        {
            return Err("pivot sync sheet removal out of bounds");
        }
        let mut simulated_names: Vec<String> = wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.removed_sheets.contains(i))
            .map(|(_, s)| s.name.to_ascii_lowercase())
            .collect();
        for ins in &self.inserted_sheets {
            if ins.index > simulated_names.len() {
                return Err("pivot sync sheet insertion index out of bounds");
            }
            let lower = ins.name.to_ascii_lowercase();
            if simulated_names.contains(&lower) {
                return Err("pivot sync sheet insertion name collision");
            }
            simulated_names.insert(ins.index, lower);
        }
        let final_sheets = simulated_names.len();
        if self.cells.iter().any(|c| c.sheet >= final_sheets)
            || self.col_widths.iter().any(|&(s, _, _)| s >= final_sheets)
            || self.linked_charts.iter().any(|c| c.sheet >= final_sheets)
            || self.pivots.iter().any(|p| p.target_sheet >= final_sheets)
            || self
                .recompute_targets
                .iter()
                .any(|t| t.old_sheet >= final_sheets)
        {
            return Err("pivot sync sheet index out of bounds");
        }
        if !self.moved_rules_match(wb) {
            return Err("pivot sync rules changed meanwhile");
        }
        if !self.declarations_match(wb) {
            return Err("pivot sync formula declarations changed meanwhile");
        }

        // A fallback render depends on the post-change sheets and can fail
        // after clearing old ranges or rendering a previous report. Only this
        // path needs an isolated copy. Direct cell patches keep their fast path.
        if self.recompute_targets.iter().any(|t| t.pivot_id.is_some())
            || self.style_palette.len() > (u16::MAX as usize).saturating_sub(wb.styles.len())
        {
            let mut staged = wb.clone();
            let result = self.apply_validated(&mut staged)?;
            if staged.styles.allocation_failures() != wb.styles.allocation_failures() {
                return Err("样式数量已达上限，透视表未更改");
            }
            *wb = staged;
            Ok(result)
        } else {
            self.apply_validated(wb)
        }
    }

    fn apply_validated(&self, wb: &mut Workbook) -> Result<PivotSyncApplyResult, &'static str> {
        let mut result = PivotSyncApplyResult {
            touched_cells: Vec::with_capacity(self.cell_op_count()),
            removed_sheets: self.removed_sheets.clone(),
            inserted_sheets: self.inserted_sheets.iter().map(|s| s.index).collect(),
            names_changed: false,
            sheets_changed: self.changes_sheets(),
        };

        // 2. Remove old label merges from pivots that are changing or being removed.
        let old_pivots_for_recalc: Vec<PivotTableModel> = if !result.sheets_changed && self.external.is_none() {
            wb.pivots.clone()
        } else {
            Vec::new()
        };
        let old_pivots_snapshot: Vec<(u64, usize, (u32, u32), Vec<MergeRect>)> = wb
            .pivots
            .iter()
            .filter(|_| self.external.is_none())
            .map(|p| (p.id, p.target_sheet, p.anchor, p.last_meta.label_merges.clone()))
            .collect();
        for p in wb.pivots.iter().filter(|_| self.external.is_none()) {
            if p.last_meta.label_merges.is_empty() {
                continue;
            }
            let unchanged = self.pivots.iter().any(|q| {
                q.id == p.id
                    && q.target_sheet == p.target_sheet
                    && q.anchor == p.anchor
                    && q.label_merges == p.last_meta.label_merges
            });
            if !unchanged && let Some(sheet) = wb.sheets.get_mut(p.target_sheet) {
                p.last_meta.remove_label_merges(sheet);
            }
        }

        // 3. Remove sheets in descending order (mirrors `PivotUndoEdit::apply`).
        for &idx in self.removed_sheets.iter().rev() {
            wb.sheets.remove(idx);
            if crate::sheet_ops::shift_removed_sheet_indices(wb, idx) {
                result.names_changed = true;
            }
            wb.bump_coord_epoch();
        }

        // 4. Intern shared style palette.
        let palette_ids: Vec<u16> = self
            .style_palette
            .iter()
            .map(|(style, extras)| {
                wb.styles.intern_with_ext(
                    style.clone(),
                    extras.theme,
                    extras.pattern.clone(),
                    extras.quote,
                )
            })
            .collect();

        // 5. Insert new sheets in ascending index order.
        let mut declarations = self.dynamic_insertions.iter().peekable();
        for (i, ins) in self.inserted_sheets.iter().enumerate() {
            let mut sh = ins.to_sheet(&palette_ids);
            while let Some(&(_, j)) = declarations.next_if(|entry| entry.0 == i) {
                let c = &ins.cells[j];
                sh.set_with_dynamic_declaration(c.row, c.col, c.value.to_cell(), true);
            }
            if !crate::sheet_ops::insert_sheet(wb, ins.index, sh) {
                return Err("failed to insert pivot sheet");
            }
            for c in &ins.cells {
                result.touched_cells.push((ins.index, c.row, c.col));
            }
        }

        // 6. Apply cell & explicit style patches on existing sheets.
        let mut styled_sheets: HashSet<usize> = HashSet::new();
        for (i, c) in self.cells.iter().enumerate() {
            if let Some(sh) = wb.sheets.get_mut(c.sheet) {
                sh.set_with_dynamic_declaration(
                    c.row,
                    c.col,
                    c.value.to_cell(),
                    self.declaration(i).1,
                );
                let target_sid = c.style_idx.map(|idx| palette_ids[idx as usize]);
                if sh.explicit_style_of(c.row, c.col) != target_sid {
                    let key = CellRef::new(c.row, c.col);
                    match target_sid {
                        Some(sid) if sid != 0 || self.external.is_some() => {
                            sh.styles.insert(key, sid);
                        }
                        _ => {
                            sh.styles.remove(&key);
                        }
                    }
                    sh.style_edits.insert(key);
                    sh.styles_dirty = true;
                }
                styled_sheets.insert(c.sheet);
                result.touched_cells.push((c.sheet, c.row, c.col));
            }
        }
        for si in styled_sheets {
            if let Some(sh) = wb.sheets.get_mut(si) {
                sh.bump_display_style_revision();
            }
        }

        if let Some(change) = &self.external {
            change.apply(wb);
            wb.pivots_removed_parts.clone_from(&self.pivots_removed_parts);
            return Ok(result);
        }

        // 7. Apply column widths.
        let mut width_sheets: HashSet<usize> = HashSet::new();
        for &(si, col, width_opt) in &self.col_widths {
            if let Some(sh) = wb.sheets.get_mut(si) {
                let def = sh.cols.default_size();
                sh.cols.set(col, width_opt.unwrap_or(def));
                sh.layout_dirty = true;
                width_sheets.insert(si);
            }
        }
        for si in width_sheets {
            if let Some(sh) = wb.sheets.get_mut(si) {
                sh.bump_display_style_revision();
            }
        }

        // 8. Apply linked PivotChart updates.
        let mut linked_chart_targets: Vec<(usize, usize)> = Vec::new();
        for patch in &self.linked_charts {
            if let Some(sh) = wb.sheets.get_mut(patch.sheet) {
                if let Some(target_idx) = patch.target_index(sh, &self.linked_charts)
                    && let Some(ch) = sh.charts.get_mut(target_idx)
                {
                    if let Some(hidden) = &patch.hidden_categories {
                        ch.hidden_categories.clone_from(hidden);
                    }
                    ch.pivot_source.clone_from(&patch.pivot_source);
                    ch.source_range.clone_from(&patch.source_range);
                    ch.series = patch
                        .series
                        .iter()
                        .map(PortableChartSeries::to_series)
                        .collect();
                    ch.content_dirty = true;
                    sh.charts_dirty = true;
                    linked_chart_targets.push((patch.sheet, target_idx));
                }
            }
        }
        for (si, ci) in linked_chart_targets {
            if let Some(mut ch) = wb.sheets.get_mut(si).and_then(|sh| sh.charts.get(ci).cloned()) {
                crate::charts::refresh_chart_from_sheets(
                    &mut ch,
                    &wb.sheets,
                    si,
                    Some(&wb.styles),
                    wb.date_system,
                );
                if let Some(slot) = wb.sheets.get_mut(si).and_then(|sh| sh.charts.get_mut(ci)) {
                    *slot = ch;
                }
            }
        }

        // 9. Apply relocation side effects (names, chart formulas, rules, annotations).
        if let Some(rel) = &self.relocation {
            for rules in &rel.rules {
                if let Some(sh) = wb.sheets.get_mut(rules.sheet) {
                    rules.apply(sh);
                }
            }
            for (name, scope, formula) in &rel.names {
                if let Some((_, _, text)) = wb
                    .names
                    .iter_mut()
                    .find(|(n, s, _)| n == name && s == scope)
                {
                    if text != formula {
                        text.clone_from(formula);
                        wb.names_dirty = true;
                        result.names_changed = true;
                    }
                }
            }
            for (i, (si, part, ci, field, formula)) in rel.chart_formulas.iter().enumerate() {
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    let target_idx = if !part.is_empty() {
                        sh.charts.iter().position(|c| c.part == *part)
                    } else {
                        rel.previous_chart_formulas.get(i).and_then(|previous| {
                            let ch = sh.charts.get(*ci)?;
                            (field.get(ch)? == previous).then_some(*ci)
                        })
                    };
                    if let Some(ch) = target_idx.and_then(|idx| sh.charts.get_mut(idx)) {
                        let _ = field.set(ch, formula);
                        sh.charts_dirty = true;
                    }
                }
            }
            for (si, r, c, note) in &rel.notes {
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    let k = CellRef::new(*r, *c);
                    match note {
                        Some(n) => {
                            sh.notes.insert(k, n.clone());
                        }
                        None => {
                            sh.notes.remove(&k);
                        }
                    }
                    sh.notes_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
            for (si, r, c, tc) in &rel.threads {
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    let k = CellRef::new(*r, *c);
                    match tc {
                        Some(t) => {
                            sh.threads.insert(k, t.clone());
                        }
                        None => {
                            sh.threads.remove(&k);
                        }
                    }
                    sh.threads_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
            for (si, r, c, link) in &rel.links {
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    match link {
                        Some(l) => {
                            sh.hyperlinks.insert((*r, *c), l.clone());
                        }
                        None => {
                            sh.hyperlinks.remove(&(*r, *c));
                        }
                    }
                    sh.hyperlinks_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
            for (si, r, c, runs) in &rel.rich {
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    match runs {
                        Some(rs) if !rs.is_empty() => {
                            sh.rich.insert((*r, *c), rs.clone());
                        }
                        _ => {
                            sh.rich.remove(&(*r, *c));
                        }
                    }
                    sh.rich_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
        }

        // 10. Install authoritative pivot models, removed parts, and calc fields.
        let rendering: HashSet<_> = self.recompute_targets.iter().filter_map(|t| t.pivot_id).collect();
        wb.pivots = self.pivots.iter().map(|p| {
            if rendering.contains(&p.id) {
                p.to_model_without_meta(wb)
            } else {
                p.to_model(wb)
            }
        }).collect();
        // The removed package part owns the external GETPIVOTDATA model too.
        // Drop it before the receiving side recalculates dependent formulas.
        if !self.pivots_removed_parts.is_empty() && !wb.external_pivots.is_empty() {
            let removed: HashSet<_> = self.pivots_removed_parts.iter().map(String::as_str).collect();
            wb.external_pivots.retain(|p| !removed.contains(p.part.as_str()));
        }
        wb.pivots_removed_parts.clone_from(&self.pivots_removed_parts);
        if let Some(calc_fields) = &self.pivot_calc_fields {
            wb.pivot_calc_fields.clone_from(calc_fields);
        }

        // 11. Oversize fallback (two passes):
        //     Pass 1 clears every `old_rect` sparsely (existing cells, explicit styles, merges)
        //     before any pivot is rendered, so overlapping multi-pivot recomputes cannot erase
        //     each other and sparse rects never spin over empty coordinates.
        //     Pass 2 deterministically recomputes and renders every `pivot_id`.
        for target in &self.recompute_targets {
            if let Some(rect @ (r1, c1, r2, c2)) = target.old_rect
                && let Some(sh) = wb.sheets.get_mut(target.old_sheet)
            {
                let old_merges = sh.merges.len();
                sh.merges.retain(|&(mr1, mc1, mr2, mc2)| {
                    !(mr1 >= r1 && mc1 >= c1 && mr2 <= r2 && mc2 <= c2)
                });
                if sh.merges.len() != old_merges {
                    sh.merges_dirty = true;
                }
                let cell_coords: Vec<CellRef> =
                    sh.iter_rect_views(rect).map(|(k, _)| k).collect();
                let style_coords: Vec<CellRef> =
                    sh.styles.iter_rect(rect).map(|(k, _)| k).collect();
                for k in cell_coords {
                    sh.remove(k.row, k.col);
                    result.touched_cells.push((target.old_sheet, k.row, k.col));
                }
                for k in style_coords {
                    if sh.styles.remove(&k).is_some() {
                        sh.style_edits.insert(k);
                        sh.styles_dirty = true;
                        result.touched_cells.push((target.old_sheet, k.row, k.col));
                    }
                }
                sh.bump_display_style_revision();
            }
        }
        let mut recomputed_ids: HashSet<u64> = HashSet::new();
        for target in &self.recompute_targets {
            if let Some(pid) = target.pivot_id
                && let Some(pos) = wb.pivots.iter().position(|p| p.id == pid)
            {
                let src_idx = wb.sheets.iter().position(|s| {
                    wb.pivots[pos]
                        .source_sheet_id
                        .is_some_and(|id| s.identity == id)
                        || s.name.eq_ignore_ascii_case(&wb.pivots[pos].source_sheet)
                });
                let dst_idx = wb.pivots[pos].target_sheet;
                if let Some(si) = src_idx
                    && dst_idx < wb.sheets.len()
                {
                    let model_clone = wb.pivots[pos].clone();
                    let computed = crate::formula::with_date_system(wb.date_system, || {
                        compute_table_with_styles(&wb.sheets[si], &wb.styles, &model_clone)
                    });
                    computed.check_capacity().map_err(|_| "pivot layout exceeds capacity")?;
                    let src_rev = wb.sheets[si].cell_revision();
                    let new_rect = write_table_styled(
                        &mut wb.sheets[dst_idx],
                        &mut wb.styles,
                        model_clone.anchor,
                        &computed,
                        &model_clone,
                    );
                    wb.pivots[pos].rect = new_rect;
                    wb.pivots[pos].last_meta = computed.meta;
                    wb.pivots[pos].last_meta.rect = new_rect;
                    wb.pivots[pos]
                        .last_meta
                        .record_written_styles(&wb.sheets[dst_idx]);
                    wb.pivots[pos].last_source_rev = src_rev;
                    wb.sheets[dst_idx].styles_dirty = true;
                    wb.sheets[dst_idx].bump_display_style_revision();
                    recomputed_ids.insert(pid);
                    for r in new_rect.0..=new_rect.2 {
                        for c in new_rect.1..=new_rect.3 {
                            result.touched_cells.push((dst_idx, r, c));
                        }
                    }
                }
            }
        }

        // 12. Install new label merges for newly added/changed non-recomputed pivots
        //     (recomputed pivots already had their label merges installed by `write_table_styled`).
        for p in &wb.pivots {
            if p.last_meta.label_merges.is_empty() || recomputed_ids.contains(&p.id) {
                continue;
            }
            let existed_unchanged = old_pivots_snapshot.iter().any(|(id, ts, anc, merges)| {
                *id == p.id
                    && *ts == p.target_sheet
                    && *anc == p.anchor
                    && *merges == p.last_meta.label_merges
            });
            if !existed_unchanged && let Some(sheet) = wb.sheets.get_mut(p.target_sheet) {
                sheet.merge_ranges(p.last_meta.label_merge_ranges());
            }
        }

        if !result.sheets_changed {
            // GETPIVOTDATA watches the pivot's previous output rect. Remote filter/refresh/move
            // patches can add items exclusively outside that footprint or alter metadata without
            // modifying cells inside the previously watched rect, so seed changed pivot anchors.
            let mut push_anchor = |p: &PivotTableModel| {
                if p.target_sheet < wb.sheets.len() {
                    result
                        .touched_cells
                        .push((p.target_sheet, p.anchor.0, p.anchor.1));
                    if (p.rect.0, p.rect.1) != p.anchor {
                        result
                            .touched_cells
                            .push((p.target_sheet, p.rect.0, p.rect.1));
                    }
                }
            };
            for p in &old_pivots_for_recalc {
                if !wb.pivots.iter().any(|q| q == p) {
                    push_anchor(p);
                }
            }
            for p in &wb.pivots {
                if !old_pivots_for_recalc.iter().any(|q| q == p) {
                    push_anchor(p);
                }
            }
        }
        if !result.sheets_changed || !self.recompute_targets.is_empty() {
            result.touched_cells.sort_unstable();
            result.touched_cells.dedup();
        }

        wb.dirty = true;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::{Chart, ChartKind, ChartUid, ErrorBar, ErrorBarDir, ErrorBarKind, Trendline, TrendlineKind};
    use crate::model::Value;
    use crate::pivot::Agg;
    use crate::pivot_engine::{
        FieldSortMode, PivotStyleKey, PivotStyleTheme, ReportLayout, SubtotalMode,
        SubtotalPos, TopNFilter, TopNKind, ValuesAxis, next_pivot_id,
    };
    use crate::pivot_field_filter::PivotPredicate;
    use crate::pivot_field_filter::date::{DateFilter, DateFilterKind};
    use crate::pivot_multi::{AxisField, FilterField, PivotLayout, ShowAs, ValueField};
    use crate::sort_filter::{CmpOp, Filter};
    use crate::undo::{CellDelta, MoveReferences, NoteUndoEdit, PivotChartData, PivotMoveEdit};
    use std::sync::Arc;

    #[test]
    fn external_report_history_preserves_inherited_and_explicit_zero_styles() {
        let mut wb = Workbook::new_blank();
        let part = "xl/pivotTables/pivotTable1.xml";
        let axis = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
        let sh = &mut wb.sheets[0];
        sh.set_col_style(1, axis);
        for row in [1, 2] {
            sh.set(row, 1, Cell { value: Value::Number(42.0), formula: None });
        }
        sh.set_style(1, 1, 0);
        sh.set_style(3, 1, 0);
        let report = crate::pivot_parse::external::ExternalPivot::stub_for_test(
            sh.identity, "Source".into(), part.into(), (1, 1, 3, 1),
        );
        wb.external_pivots.push(report);
        let edit = PivotSyncPatch::external_delete_edit(&wb, 0, part).unwrap();
        let wire = |patch: PivotSyncPatch| -> PivotSyncPatch {
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap()
        };
        for _ in 0..2 {
            let delete = wire(PivotSyncPatch::external_patch(&wb, &edit, false).unwrap());
            delete.apply_to_workbook(&mut wb).unwrap();
            for row in 1..=3 {
                assert_eq!(wb.sheet(0).explicit_style_of(row, 1), None);
            }
            let restore = wire(PivotSyncPatch::external_patch(&wb, &edit, true).unwrap());
            let mut conflict = wb.clone();
            conflict.sheet_mut(0).set_style(2, 1, 0);
            assert!(restore.apply_to_workbook(&mut conflict).is_err());
            assert_eq!(conflict.sheet(0).explicit_style_of(2, 1), Some(0));
            assert!(conflict.external_pivots.is_empty());
            restore.apply_to_workbook(&mut wb).unwrap();
            assert_eq!(wb.sheet(0).explicit_style_of(1, 1), Some(0));
            assert_eq!(wb.sheet(0).explicit_style_of(2, 1), None);
            assert_eq!(wb.sheet(0).explicit_style_of(3, 1), Some(0));
            assert_eq!(wb.sheet(0).style_of(1, 1), 0);
            assert_eq!(wb.sheet(0).style_of(2, 1), axis);
            assert_eq!(wb.sheet(0).value(1, 1), Value::Number(42.0));
        }
    }

    fn sample_source_workbook() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sales".into();
        let rows: &[(&str, &str, f64)] = &[
            ("华东", "手机", 100.0),
            ("华东", "电脑", 250.0),
            ("华北", "手机", 180.0),
            ("华北", "电脑", 90.0),
        ];
        wb.sheets[0].set(0, 0, Cell { value: Value::text("区域"), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::text("品类"), formula: None });
        wb.sheets[0].set(0, 2, Cell { value: Value::text("金额"), formula: None });
        for (i, &(r, p, v)) in rows.iter().enumerate() {
            let row = (i + 1) as u32;
            wb.sheets[0].set(row, 0, Cell { value: Value::text(r), formula: None });
            wb.sheets[0].set(row, 1, Cell { value: Value::text(p), formula: None });
            wb.sheets[0].set(row, 2, Cell { value: Value::Number(v), formula: None });
        }
        wb
    }

    fn build_rendered_pivot(wb: &mut Workbook, target_sheet: usize, anchor: (u32, u32)) -> PivotTableModel {
        let src_id = wb.sheets[0].identity;
        let spec = PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField::plain(1)],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: Some("销售总额".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "PivotTable1".into(),
            "Sales".into(),
            Some(src_id),
            target_sheet,
            anchor,
            spec,
        );
        let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
        let src_rev = wb.sheets[0].cell_revision();
        let rect = write_table_styled(
            &mut wb.sheets[target_sheet],
            &mut wb.styles,
            anchor,
            &computed,
            &model,
        );
        model.rect = rect;
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        model.last_meta.record_written_styles(&wb.sheets[target_sheet]);
        model.last_source_rev = src_rev;
        model
    }

    #[test]
    fn pivot_types_serde_roundtrip_all_variants() {
        let mut wb = sample_source_workbook();
        let mut model = build_rendered_pivot(&mut wb, 0, (0, 5));
        let mut manual = BTreeMap::new();
        manual.insert("华东".into(), "东部区".into());
        model.spec.rows[0].group = GroupBy::Manual(Arc::new(manual));
        model.spec.cols.push(AxisField {
            col: 2,
            group: GroupBy::BoundedBucket {
                start: 0.0,
                end: 1000.0,
                step: 100.0,
                auto_start: false,
                auto_end: true,
            },
        });
        model.spec.filters.push(FilterField {
            col: 0,
            keep: vec!["华东".into()],
        });
        model.ensure_ext_synced();
        model.options.report_layout = ReportLayout::Outline;
        model.options.subtotal_pos = SubtotalPos::Top;
        model.options.style_theme = PivotStyleTheme::Green;
        model.options.values_axis = ValuesAxis::Row;
        model.options.page_multiple.insert(0);
        model.options.row_ext[0].sort = FieldSortMode::ValueDesc(0);
        model.options.row_ext[0].subtotal_mode = SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]);
        model.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 5, 0));
        model.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Begins, "华"));
        model.options.row_ext[0].date_filter = Some(DateFilter {
            kind: DateFilterKind::Between,
            first: Some(45000.0),
            last: Some(45365.0),
        });
        model.options.calc_fields.push(("毛利".into(), "=金额*0.2".into()));
        model.options.calc_items.push(("合计项".into(), "=华东+华北".into()));
        model.options.solve_order.push(("合计项".into(), 1));
        model.options.slicer_filters.insert(1, vec!["手机".into()]);
        model.options.cell_style_overrides.insert(
            PivotStyleKey::DataCell {
                row_path: vec!["华东".into()],
                col_path: vec!["手机".into()],
                row_kind: 3,
                val_idx: Some(0),
                is_grand_col: false,
                is_sub_col: false,
            },
            CellStyle {
                bold: true,
                fill: Some([255, 240, 200]),
                ..CellStyle::default()
            },
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: 77,
            col: 0,
            title: "区域切片器".into(),
            display_sheet: Some(wb.sheets[0].identity),
            ..PivotSlicerSpec::default()
        });

        let portable = PortablePivotModel::from_model(&model, &wb);
        assert!(portable.valid(wb.sheets.len()));
        assert_eq!(portable.options.slicers[0].display_sheet, None);
        assert_eq!(portable.slicer_display_sheets, vec![Some("Sales".into())]);

        let json = serde_json::to_string(&portable).expect("serialize PortablePivotModel");
        let decoded: PortablePivotModel =
            serde_json::from_str(&json).expect("deserialize PortablePivotModel");
        assert_eq!(decoded, portable);
    }

    #[test]
    fn portable_pivot_model_resolves_identities_bumps_id_and_rehydrates_meta() {
        let mut host_wb = sample_source_workbook();
        let mut model = build_rendered_pivot(&mut host_wb, 0, (0, 5));
        model.id = 900_000;
        model.options.slicers.push(PivotSlicerSpec {
            id: 12,
            col: 1,
            title: "品类".into(),
            display_sheet: Some(host_wb.sheets[0].identity),
            ..PivotSlicerSpec::default()
        });
        host_wb.pivots.push(model.clone());

        let portable = PortablePivotModel::from_model(&model, &host_wb);
        let bytes = serde_json::to_vec(&portable).unwrap();
        let wire: PortablePivotModel = serde_json::from_slice(&bytes).unwrap();

        // Guest workbook has a distinct runtime `Sheet.identity`.
        let mut guest_wb = sample_source_workbook();
        assert_ne!(guest_wb.sheets[0].identity, host_wb.sheets[0].identity);
        // Copy rendered target cells & styles so `record_written_styles` observes them.
        for r in model.rect.0..=model.rect.2 {
            for c in model.rect.1..=model.rect.3 {
                if let Some(cell) = host_wb.sheets[0].get(r, c) {
                    guest_wb.sheets[0].set(r, c, cell.into_owned());
                }
                let sid = host_wb.sheets[0].style_of(r, c);
                if sid != 0 {
                    let gsid = guest_wb.styles.intern(host_wb.styles.get(sid).clone());
                    guest_wb.sheets[0].set_style(r, c, gsid);
                }
            }
        }

        let restored = wire.to_model(&guest_wb);
        assert_eq!(restored.source_sheet_id, Some(guest_wb.sheets[0].identity));
        assert_eq!(
            restored.options.slicers[0].display_sheet,
            Some(guest_wb.sheets[0].identity)
        );
        assert!(next_pivot_id() > 900_000, "bump_pivot_id_past must prevent ID collisions");
        assert!(!restored.last_meta.filter_buttons.is_empty());
        assert!(!restored.last_meta.row_kinds.is_empty());
        assert!(!restored.last_meta.written_style_ids.is_empty());
    }

    #[test]
    fn pivots_digest_is_deterministic_across_identities_and_set_orders() {
        let mut wb1 = sample_source_workbook();
        let mut p1 = build_rendered_pivot(&mut wb1, 0, (0, 5));
        p1.id = 42;
        p1.options.page_multiple.insert(2);
        p1.options.page_multiple.insert(0);
        p1.options.slicers.push(PivotSlicerSpec {
            id: 1,
            col: 0,
            title: "S".into(),
            display_sheet: Some(wb1.sheets[0].identity),
            ..Default::default()
        });
        wb1.pivots.push(p1);
        wb1.pivots_removed_parts = vec!["xl/pivotTables/pivotTable2.xml".into(), "xl/pivotTables/pivotTable1.xml".into()];
        wb1.pivot_calc_fields = vec![(0, "B".into(), "=2".into()), (0, "A".into(), "=1".into())];

        let mut wb2 = sample_source_workbook();
        assert_ne!(wb1.sheets[0].identity, wb2.sheets[0].identity);
        let mut p2 = build_rendered_pivot(&mut wb2, 0, (0, 5));
        p2.id = 42;
        p2.options.page_multiple.insert(0);
        p2.options.page_multiple.insert(2);
        p2.options.slicers.push(PivotSlicerSpec {
            id: 1,
            col: 0,
            title: "S".into(),
            display_sheet: Some(wb2.sheets[0].identity),
            ..Default::default()
        });
        wb2.pivots.push(p2);
        wb2.pivots_removed_parts = vec!["xl/pivotTables/pivotTable1.xml".into(), "xl/pivotTables/pivotTable2.xml".into()];
        wb2.pivot_calc_fields = vec![(0, "A".into(), "=1".into()), (0, "B".into(), "=2".into())];

        let d1 = pivots_digest(&wb1);
        let d2 = pivots_digest(&wb2);
        assert_eq!(d1, d2);

        wb2.pivots[0].options.banded_rows = !wb2.pivots[0].options.banded_rows;
        assert_ne!(d1, pivots_digest(&wb2));
    }

    #[test]
    fn pivot_sync_patch_existing_sheet_create_and_undo_converge() {
        let mut host = sample_source_workbook();
        let mut guest = sample_source_workbook();

        let before_sh = host.sheets[0].clone();
        let model = build_rendered_pivot(&mut host, 0, (0, 5));
        let rect = model.rect;
        host.pivots.push(model.clone());

        let mut deltas = Vec::new();
        for r in rect.0..=rect.2 {
            for c in rect.1..=rect.3 {
                let before = before_sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
                let after = host.sheets[0].get(r, c).map(|v| v.into_owned()).unwrap_or_default();
                let bs = before_sh.style_of(r, c);
                let as_ = host.sheets[0].style_of(r, c);
                if !before.same_input(&after) || bs != as_ {
                    deltas.push(CellDelta {
                        dynamic: None,
                        sheet: 0,
                        row: r,
                        col: c,
                        before,
                        after,
                        before_style: bs,
                        after_style: as_,
                    });
                }
            }
        }
        let undo_edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            deltas,
            col_widths: vec![(5, None, Some(128.0))],
            linked_charts: Vec::new(),
            pivots_before: Vec::new(),
            pivots_after: host.pivots.clone(),
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        host.sheets[0].cols.set(5, 128.0);

        let patch = PivotSyncPatch::from_undo_edit("插入透视表", &undo_edit, &host, true);
        assert!(patch.wire_valid());
        let wire: PivotSyncPatch =
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        let res = wire.apply_to_workbook(&mut guest).expect("apply create patch");
        assert!(!res.touched_cells.is_empty());
        assert!(!res.sheets_changed);
        assert_eq!(guest.pivots.len(), 1);
        assert_eq!(pivots_digest(&host), pivots_digest(&guest));
        assert!((guest.sheets[0].cols.size(5) - 128.0).abs() < 0.05);
        for r in rect.0..=rect.2 {
            for c in rect.1..=rect.3 {
                assert_eq!(guest.sheets[0].value(r, c), host.sheets[0].value(r, c));
            }
        }

        // Now undo on host and sync undo patch (`forward = false`) to guest.
        let mut undo_copy = undo_edit.clone();
        let _ = undo_copy.apply(&mut host, "撤销透视表", (0, 0, 0), false);
        let undo_patch = PivotSyncPatch::from_undo_edit("撤销透视表", &undo_edit, &host, false);
        assert!(undo_patch.wire_valid());
        let undo_wire: PivotSyncPatch =
            serde_json::from_slice(&serde_json::to_vec(&undo_patch).unwrap()).unwrap();
        undo_wire.apply_to_workbook(&mut guest).expect("apply undo patch");
        assert!(guest.pivots.is_empty());
        assert_eq!(pivots_digest(&host), pivots_digest(&guest));
        for r in rect.0..=rect.2 {
            for c in rect.1..=rect.3 {
                assert_eq!(guest.sheets[0].value(r, c), Value::Empty);
            }
        }
    }

    #[test]
    fn pivot_sync_patch_new_sheet_insert_chart_nan_relocation_and_undo_remove() {
        let mut host = sample_source_workbook();
        host.names.push(("LocalName".into(), Some(0), "=Sales!$A$1:$C$5".into()));
        let chart_uid = ChartUid::next();
        host.sheets[0].charts.push(Chart {
            uid: chart_uid,
            kind: ChartKind::Column,
            part: "xl/charts/chart1.xml".into(),
            source_range: "Sales!$A$1:$C$5".into(),
            pivot_source: String::new(),
            series: vec![Series {
                name: "旧系列".into(),
                cats: vec!["A".into(), "B".into()],
                vals: vec![1.0, f64::NAN],
                val_ref: "Sales!$C$2:$C$3".into(),
                trendlines: vec![Trendline {
                    kind: TrendlineKind::Linear,
                    name: "趋势".into(),
                    ..Trendline::default()
                }],
                error_bars: Some(ErrorBar {
                    kind: ErrorBarKind::Fixed(1.5),
                    dir: ErrorBarDir::Both,
                    color: None,
                }),
                ..Series::default()
            }],
            ..Chart::default()
        });
        let mut guest = sample_source_workbook();
        guest.names.push(("LocalName".into(), Some(0), "=Sales!$A$1:$C$5".into()));
        guest.sheets[0].charts.push(Chart {
            uid: ChartUid::next(),
            kind: ChartKind::Column,
            part: "xl/charts/chart1.xml".into(),
            source_range: "Sales!$A$1:$C$5".into(),
            ..Chart::default()
        });

        // Insert new sheet at index 0 (shifting "Sales" to index 1).
        let mut new_sh = Sheet::new("透视表1");
        new_sh.filter = Some(Filter::new(0, 0, 3, 2));
        new_sh.cols.set(0, 140.0);
        assert!(crate::sheet_ops::insert_sheet(&mut host, 0, new_sh));
        let src_id = host.sheets[1].identity;
        let spec = PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("P_New".into(), "Sales".into(), Some(src_id), 0, (0, 0), spec);
        let computed = compute_table_with_styles(&host.sheets[1], &host.styles, &model);
        let rect = write_table_styled(&mut host.sheets[0], &mut host.styles, (0, 0), &computed, &model);
        model.rect = rect;
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        model.last_meta.record_written_styles(&host.sheets[0]);
        host.pivots.push(model);

        let updated_series = vec![Series {
            name: "销售总额".into(),
            cats: vec!["华北".into(), "华东".into()],
            vals: vec![270.0, f64::NAN],
            ..Series::default()
        }];
        let before_series = host.sheets[1].charts[0].series.clone();
        host.sheets[1].charts[0].source_range = "'透视表1'!$A$1:$B$4".into();
        host.sheets[1].charts[0].pivot_source = "[Book]透视表1!P_New".into();
        host.sheets[1].charts[0].series = updated_series.clone();

        let mut note_edit = NoteUndoEdit::default();
        note_edit.notes.push((
            1,
            (0, 0),
            None,
            Some(Note { r: 0, c: 0, author: "Alice".into(), text: "moved".into() }),
        ));
        let mut refs = MoveReferences::plan(&host, false, true, |s, _| s.replace("$A$1:$C$5", "$A$1:$C$6"));
        refs.replay(&mut host, true);

        let edit = PivotUndoEdit {
            relocation: Some(Box::new(PivotMoveEdit {
                references: refs,
                annotations: note_edit,
            })),
            target_sheet: 0,
            inserted_sheets: vec![(0, host.sheets[0].clone())],
            deltas: Vec::new(),
            col_widths: Vec::new(),
            linked_charts: vec![PivotChartData {
                hidden_categories: None,
                sheet_id: host.sheets[1].identity,
                chart_id: chart_uid.raw(),
                before: ("Sales!$A$1:$C$5".into(), before_series, String::new()),
                after: ("'透视表1'!$A$1:$B$4".into(), updated_series, "[Book]透视表1!P_New".into()),
            }],
            pivots_before: Vec::new(),
            pivots_after: host.pivots.clone(),
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };

        let patch = PivotSyncPatch::from_undo_edit("新建透视工作表", &edit, &host, true);
        assert!(patch.wire_valid());
        let wire: PivotSyncPatch =
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        let res = wire.apply_to_workbook(&mut guest).expect("apply new-sheet patch");
        assert!(res.sheets_changed);
        assert_eq!(res.inserted_sheets, vec![0]);
        assert!(res.names_changed);
        assert_eq!(guest.sheets.len(), 2);
        assert_eq!(guest.sheets[0].name, "透视表1");
        assert_eq!(guest.sheets[1].name, "Sales");
        assert_eq!(guest.names[0].1, Some(1));
        assert_eq!(guest.names[0].2, "=Sales!$A$1:$C$6");
        assert!(guest.sheets[0].filter.is_some());
        assert!((guest.sheets[0].cols.size(0) - 140.0).abs() < 0.05);
        assert_eq!(guest.sheets[1].charts[0].pivot_source, "[Book]透视表1!P_New");
        assert!(guest.sheets[1].charts[0].series[0].vals[1].is_nan());
        assert_eq!(
            guest.sheets[1].notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("moved")
        );
        assert_eq!(pivots_digest(&host), pivots_digest(&guest));

        // Undo removing inserted sheet 0.
        let mut edit_undo = edit.clone();
        let _ = edit_undo.apply(&mut host, "撤销新建透视工作表", (0, 0, 0), false);
        let undo_patch = PivotSyncPatch::from_undo_edit("撤销新建透视工作表", &edit, &host, false);
        assert_eq!(undo_patch.removed_sheets, vec![0]);
        let undo_res = undo_patch.apply_to_workbook(&mut guest).expect("apply sheet removal undo");
        assert!(undo_res.sheets_changed);
        assert_eq!(undo_res.removed_sheets, vec![0]);
        assert_eq!(guest.sheets.len(), 1);
        assert_eq!(guest.sheets[0].name, "Sales");
        assert_eq!(guest.names[0].1, Some(0));
        assert!(guest.pivots.is_empty());
    }

    #[test]
    fn pivot_sync_chart_patches_follow_links_and_never_overwrite_a_replacement_chart() {
        let mut wb = sample_source_workbook();
        let plain = Chart {
            title: "Ordinary".into(),
            part: "xl/charts/chart2.xml".into(),
            source_range: "Sales!$C$1:$C$4".into(),
            ..Chart::default()
        };
        let old_link = "[Book]Sales!OldReport";
        let new_link = "[Book]Sales!NewReport";
        let mut patch = PivotSyncPatch {
            linked_charts: vec![PortableChartLinkPatch {
                hidden_categories: None,
                sheet: 0,
                chart_part: "xl/charts/chart1.xml".into(),
                chart_index: 0,
                previous_pivot_source: old_link.into(),
                previous_chart_digest: None,
                pivot_source: new_link.into(),
                source_range: "Sales!$H$1:$I$4".into(),
                series: Vec::new(),
            }],
            relocation: Some(PortablePivotRelocation {
                chart_formulas: vec![
                    (0, "xl/charts/chart1.xml".into(), 0, ChartFormula::Source, "Sales!$E$1:$E$4".into()),
                    (0, String::new(), 0, ChartFormula::Source, "Sales!$F$1:$F$4".into()),
                ],
                previous_chart_formulas: vec![String::new(), "Sales!$A$1:$A$4".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        wb.sheets[0].charts.push(plain.clone());
        patch.apply_to_workbook(&mut wb).unwrap();
        assert_eq!(wb.sheets[0].charts[0], plain, "deleted part must not fall back to its old index");

        patch.linked_charts[0].chart_part.clear();
        patch.apply_to_workbook(&mut wb).unwrap();
        assert_eq!(wb.sheets[0].charts[0], plain, "unlinked chart occupies the old slot");
        wb.sheets[0].charts.push(Chart {
            pivot_source: old_link.into(),
            ..Chart::default()
        });
        patch.apply_to_workbook(&mut wb).unwrap();
        assert_eq!(wb.sheets[0].charts[0], plain);
        assert_eq!(wb.sheets[0].charts[1].pivot_source, new_link);
        assert_eq!(wb.sheets[0].charts[1].source_range, "Sales!$H$1:$I$4");
    }

    #[test]
    fn pivot_sync_unsaved_twin_charts_relink_on_undo_without_touching_plain_chart() {
        let mut host = sample_source_workbook();
        let mut guest = sample_source_workbook();
        let link = "[Book]Sales!Report";
        let mut changes = Vec::new();
        for row in [1, 20] {
            let chart = Chart {
                anchor: (row, 5, row + 10, 12),
                pivot_source: link.into(),
                source_range: "Sales!$E$1:$F$4".into(),
                series: vec![Series { vals: vec![1.0, 2.0], ..Default::default() }],
                ..Chart::default()
            };
            changes.push(PivotChartData {
                hidden_categories: None,
                sheet_id: host.sheets[0].identity,
                chart_id: chart.uid.raw(),
                before: (chart.source_range.clone(), chart.series.clone(), link.into()),
                after: (chart.source_range.clone(), chart.series.clone(), String::new()),
            });
            host.sheets[0].charts.push(chart.clone());
            guest.sheets[0].charts.insert(0, chart);
        }
        let ordinary = Chart {
            anchor: host.sheets[0].charts[0].anchor,
            source_range: "Sales!$A$1:$A$4".into(),
            ..Chart::default()
        };
        guest.sheets[0].charts.insert(0, ordinary.clone());
        let mut edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: vec![],
            deltas: vec![],
            col_widths: vec![],
            linked_charts: changes,
            pivots_before: vec![],
            pivots_after: vec![],
            removed_before: vec![],
            removed_after: vec![],
        };
        for forward in [true, false, true] {
            edit.apply(&mut host, "删除透视表", (0, 0, 0), forward);
            let patch = PivotSyncPatch::from_undo_edit("删除透视表", &edit, &host, forward);
            let wire: PivotSyncPatch = serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
            wire.apply_to_workbook(&mut guest).unwrap();
            assert_eq!(guest.sheets[0].charts[0], ordinary);
            for i in [1, 2] {
                let chart = &guest.sheets[0].charts[i];
                assert_eq!(chart.pivot_source, if forward { "" } else { link });
                assert_eq!(chart.anchor, host.sheets[0].charts[2 - i].anchor);
            }
        }
    }

    #[test]
    fn rejected_recompute_keeps_cells_styles_and_model_from_before_the_patch() {
        let mut host = sample_source_workbook();
        let mut guest = sample_source_workbook();
        let first = build_rendered_pivot(&mut host, 0, (0, 5));
        let mut second = build_rendered_pivot(&mut host, 0, (0, 12));
        second.name = "LastRow".into();
        second.anchor = (MAX_ROWS - 1, 12);
        second.rect = (MAX_ROWS - 1, 12, MAX_ROWS - 1, 15);
        second.last_meta.anchor = second.anchor;
        second.last_meta.rect = second.rect;
        let mut local = build_rendered_pivot(&mut guest, 0, (0, 5));
        local.name = "Kept".into();
        guest.pivots.push(local);
        guest.sheets[0].set(0, 6, Cell { value: Value::text("Keep"), formula: None });
        let before = (
            guest.dirty, guest.styles.len(), guest.sheets[0].cell_revision(),
            guest.sheets[0].display_style_revision(), guest.pivots[0].id,
        );
        let patch = PivotSyncPatch {
            label: "refresh both".into(),
            pivots: vec![
                PortablePivotModel::from_model(&first, &host),
                PortablePivotModel::from_model(&second, &host),
            ],
            recompute_targets: [first, second].iter().map(|model| PivotRecomputeTarget {
                pivot_id: Some(model.id),
                old_sheet: 0,
                old_rect: Some(model.rect),
            }).collect(),
            ..PivotSyncPatch::default()
        };
        assert!(patch.wire_valid());
        assert!(matches!(patch.apply_to_workbook(&mut guest), Err("pivot layout exceeds capacity")));
        assert_eq!(guest.sheets[0].value(0, 6), Value::text("Keep"));
        assert_eq!(guest.pivots.len(), 1);
        assert_eq!(guest.pivots[0].name, "Kept");
        assert_eq!(
            (guest.dirty, guest.styles.len(), guest.sheets[0].cell_revision(),
             guest.sheets[0].display_style_revision(), guest.pivots[0].id),
            before,
        );
    }

    #[test]
    fn pivot_sync_patch_oversize_recompute_and_clear_targets() {
        let mut host = sample_source_workbook();
        let mut guest = sample_source_workbook();
        // Put stale values at destination so we confirm `old_rect` clear works.
        guest.sheets[0].set(0, 6, Cell { value: Value::text("STALE"), formula: None });

        let model = build_rendered_pivot(&mut host, 0, (0, 5));
        host.pivots.push(model.clone());

        // Construct an oversize-fallback patch (empty cells, recompute_targets populated).
        let patch = PivotSyncPatch {
            label: "大透视表刷新".into(),
            pivots: vec![PortablePivotModel::from_model(&model, &host)],
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: Some(model.id),
                old_sheet: 0,
                old_rect: Some((0, 5, 1, 7)),
            }],
            ..PivotSyncPatch::default()
        };
        assert!(patch.wire_valid());
        let res = patch.apply_to_workbook(&mut guest).expect("apply recompute patch");
        assert!(!res.touched_cells.is_empty());
        assert_eq!(guest.pivots.len(), 1);
        assert_eq!(guest.sheets[0].value(0, 5), host.sheets[0].value(0, 5));
        assert_eq!(guest.pivots[0].rect, model.rect);

        // Now test clear-only fallback (`pivot_id: None`) when deleting an oversize pivot.
        let del_patch = PivotSyncPatch {
            label: "删除大透视表".into(),
            pivots: Vec::new(),
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some(model.rect),
            }],
            ..PivotSyncPatch::default()
        };
        assert!(del_patch.wire_valid());
        del_patch.apply_to_workbook(&mut guest).expect("apply clear-only patch");
        assert!(guest.pivots.is_empty());
        for r in model.rect.0..=model.rect.2 {
            for c in model.rect.1..=model.rect.3 {
                assert_eq!(guest.sheets[0].value(r, c), Value::Empty);
            }
        }
    }

    #[test]
    fn pivot_sync_patch_rejects_hostile_and_mismatched_payloads() {
        let mut wb = sample_source_workbook();
        let model = build_rendered_pivot(&mut wb, 0, (0, 5));
        let valid_p = PortablePivotModel::from_model(&model, &wb);

        // NaN bucket width rejected.
        let mut bad_nan = valid_p.clone();
        bad_nan.spec.rows[0].group = GroupBy::Bucket(f64::NAN);
        assert!(!bad_nan.valid(1));

        // Zero bucket width rejected.
        let mut bad_zero = valid_p.clone();
        bad_zero.spec.rows[0].group = GroupBy::Bucket(0.0);
        assert!(!bad_zero.valid(1));

        // Non-ascending removed_sheets rejected.
        let bad_rem = PivotSyncPatch {
            removed_sheets: vec![2, 1],
            ..PivotSyncPatch::default()
        };
        assert!(!bad_rem.wire_valid());

        // Invalid sheet name rejected.
        let bad_sheet = PivotSyncPatch {
            inserted_sheets: vec![PortableNewSheet {
                index: 1,
                name: "Bad:Sheet?".into(),
                cells: Vec::new(),
                col_spans: Vec::new(),
                row_spans: Vec::new(),
                merges: Vec::new(),
                filter: None,
                freeze: None,
                show_gridlines: true,
                show_headings: true,
                tab_color: None,
                hidden: false,
            }],
            ..PivotSyncPatch::default()
        };
        assert!(!bad_sheet.wire_valid());

        // Out-of-range style palette index rejected.
        let bad_style = PivotSyncPatch {
            cells: vec![PivotCellPatch {
                sheet: 0,
                row: 0,
                col: 0,
                value: ShiftValue { value: ValueWire::Number(1.0), formula: None },
                style_idx: Some(9),
            }],
            ..PivotSyncPatch::default()
        };
        assert!(!bad_style.wire_valid());

        // Attempting to remove the last remaining sheet fails cleanly without mutating wb.
        let remove_last = PivotSyncPatch {
            removed_sheets: vec![0],
            ..PivotSyncPatch::default()
        };
        assert!(remove_last.wire_valid());
        assert!(remove_last.apply_to_workbook(&mut wb).is_err());
        assert_eq!(wb.sheets.len(), 1);
    }

    #[test]
    fn pivot_sync_sheet_index_mapping_helpers_roundtrip() {
        let make_ins = |index: usize, name: &str| PortableNewSheet {
            index,
            name: name.into(),
            cells: Vec::new(),
            col_spans: Vec::new(),
            row_spans: Vec::new(),
            merges: Vec::new(),
            filter: None,
            freeze: None,
            show_gridlines: true,
            show_headings: true,
            tab_color: None,
            hidden: false,
        };
        // Pre sheets: [0:A, 1:B, 2:C, 3:D]
        // Remove [1] -> [0:A, 1:C, 2:D]
        // Insert at [0:"X", 2:"Y"] -> [0:X, 1:A, 2:Y, 3:C, 4:D]
        let patch = PivotSyncPatch {
            removed_sheets: vec![1],
            inserted_sheets: vec![make_ins(0, "X"), make_ins(2, "Y")],
            ..PivotSyncPatch::default()
        };
        assert_eq!(patch.map_pre_sheet_to_post(0), Some(1));
        assert_eq!(patch.map_pre_sheet_to_post(1), None);
        assert_eq!(patch.map_pre_sheet_to_post(2), Some(3));
        assert_eq!(patch.map_pre_sheet_to_post(3), Some(4));

        assert_eq!(patch.map_post_sheet_to_pre(0), None);
        assert_eq!(patch.map_post_sheet_to_pre(1), Some(0));
        assert_eq!(patch.map_post_sheet_to_pre(2), None);
        assert_eq!(patch.map_post_sheet_to_pre(3), Some(2));
        assert_eq!(patch.map_post_sheet_to_pre(4), Some(3));

        // Multiple insertions (Filter Pages): [0:Sales] + insert [1:North, 2:South]
        let fp = PivotSyncPatch {
            inserted_sheets: vec![make_ins(1, "North"), make_ins(2, "South")],
            ..PivotSyncPatch::default()
        };
        assert_eq!(fp.map_pre_sheet_to_post(0), Some(0));
        assert_eq!(fp.map_post_sheet_to_pre(0), Some(0));
        assert_eq!(fp.map_post_sheet_to_pre(1), None);
        assert_eq!(fp.map_post_sheet_to_pre(2), None);
    }

    #[test]
    fn pivot_sync_1904_date_system_overlay_and_recompute_parity() {
        use crate::cell_shift_patch::CellShiftOverlay;
        use crate::model::DateSystem;

        let make_date_wb = |ds: DateSystem| {
            let mut wb = Workbook::new_blank();
            wb.date_system = ds;
            wb.sheets[0].name = "Dates".into();
            wb.sheets[0].set(0, 0, Cell { value: Value::text("Date"), formula: None });
            wb.sheets[0].set(0, 1, Cell { value: Value::text("Amount"), formula: None });
            // Serial 10.0 is 1904-01-11 in D1904 vs 1900-01-10 in D1900.
            wb.sheets[0].set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            wb.sheets[0].set(1, 1, Cell { value: Value::Number(120.0), formula: None });
            wb.sheets[0].set(2, 0, Cell { value: Value::Number(400.0), formula: None });
            wb.sheets[0].set(2, 1, Cell { value: Value::Number(80.0), formula: None });
            wb
        };

        let mut host = make_date_wb(DateSystem::D1904);
        let src_id = host.sheets[0].identity;
        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField {
                col: 0,
                group: GroupBy::Year,
            }],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "DatePivot".into(),
            "Dates".into(),
            Some(src_id),
            0,
            (0, 4),
            spec,
        );
        let computed = crate::formula::with_date_system(host.date_system, || {
            compute_table_with_styles(&host.sheets[0], &host.styles, &model)
        });
        let rect = write_table_styled(
            &mut host.sheets[0],
            &mut host.styles,
            model.anchor,
            &computed,
            &model,
        );
        model.rect = rect;
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        model.last_meta.record_written_styles(&host.sheets[0]);
        host.pivots.push(model.clone());
        // Host renders 1904 (not 1900!).
        assert_eq!(host.sheets[0].value(1, 4), Value::text("1904"));

        // 1) CellShiftOverlay capture on D1904 host -> apply onto fresh D1900 guest must apply
        //    `date_system_1904` BEFORE pivot rehydration so `drill_filter_at` uses D1904!
        let overlay = CellShiftOverlay::capture(&host);
        let mut guest_join = make_date_wb(DateSystem::D1900);
        // Copy rendered cells as snapshot would.
        for r in model.rect.0..=model.rect.2 {
            for c in model.rect.1..=model.rect.3 {
                if let Some(cell) = host.sheets[0].get(r, c) {
                    guest_join.sheets[0].set(r, c, cell.into_owned());
                }
            }
        }
        assert!(overlay.apply_to_adopting_sheets(&mut guest_join));
        assert_eq!(guest_join.date_system, DateSystem::D1904);
        assert_eq!(guest_join.pivots.len(), 1);
        assert!(
            host.pivots[0].last_meta.drill_filter_at(1, 5).is_some(),
            "host data cell must carry 1904 drill filter"
        );
        assert_eq!(
            guest_join.pivots[0].last_meta.drill_filter_at(1, 5),
            host.pivots[0].last_meta.drill_filter_at(1, 5),
            "overlay pivot rehydration must run under host's D1904 date system"
        );

        // 2) Oversize `recompute_targets` patch applied onto D1904 guest must compute "1904" (not "1900")!
        let mut guest_recompute = make_date_wb(DateSystem::D1904);
        let patch = PivotSyncPatch {
            label: "1904大透视表重算".into(),
            pivots: vec![PortablePivotModel::from_model(&model, &host)],
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: Some(model.id),
                old_sheet: 0,
                old_rect: None,
            }],
            ..PivotSyncPatch::default()
        };
        patch.apply_to_workbook(&mut guest_recompute).expect("apply D1904 recompute");
        assert_eq!(
            guest_recompute.sheets[0].value(1, 4),
            Value::text("1904"),
            "oversize recompute_targets must compute under wb.date_system (D1904)"
        );
        assert_eq!(
            guest_recompute.sheets[0].value(2, 4),
            Value::text("1905"),
        );
    }

    #[test]
    fn pivot_sync_oversize_recompute_targets_remap_across_sheet_changes() {
        let mut host = sample_source_workbook();
        let old_model = build_rendered_pivot(&mut host, 0, (0, 5));
        host.pivots.push(old_model.clone());
        let mut guest = host.clone();

        // Move pivot from sheet 0 (Sales) to newly inserted sheet at index 0 ("透视表1"),
        // shifting Sales from pre-index 0 to post-index 1!
        let pivots_before = host.pivots.clone();
        let new_sheet = Sheet::new("透视表1");
        crate::sheet_ops::insert_sheet(&mut host, 0, new_sheet);
        // Clear old pivot cells on Sales (now sheet 1).
        for r in old_model.rect.0..=old_model.rect.2 {
            for c in old_model.rect.1..=old_model.rect.3 {
                host.sheets[1].set(r, c, Cell::default());
            }
        }
        let mut moved = old_model.clone();
        moved.target_sheet = 0;
        moved.anchor = (0, 0);
        let computed = compute_table_with_styles(&host.sheets[1], &host.styles, &moved);
        let rect = write_table_styled(
            &mut host.sheets[0],
            &mut host.styles,
            moved.anchor,
            &computed,
            &moved,
        );
        moved.rect = rect;
        moved.last_meta = computed.meta;
        moved.last_meta.rect = rect;
        moved.last_meta.record_written_styles(&host.sheets[0]);
        host.pivots = vec![moved.clone()];

        // Force oversize fallback (> MAX_PIVOT_SYNC_CELLS deltas).
        let huge_deltas: Vec<crate::undo::CellDelta> = (0..=(MAX_PIVOT_SYNC_CELLS as u32))
            .map(|i| crate::undo::CellDelta {
                dynamic: None,
                sheet: 1,
                row: i,
                col: 10,
                before: Cell::default(),
                after: Cell::default(),
                before_style: 0,
                after_style: 0,
            })
            .collect();
        let edit = crate::undo::PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: vec![(0, host.sheets[0].clone())],
            linked_charts: Vec::new(),
            deltas: huge_deltas,
            col_widths: Vec::new(),
            pivots_before,
            pivots_after: host.pivots.clone(),
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };

        let patch = PivotSyncPatch::from_undo_edit("移动大透视表至新工作表", &edit, &host, true);
        assert!(patch.wire_valid());
        assert_eq!(patch.recompute_targets.len(), 1);
        assert_eq!(
            patch.recompute_targets[0].old_sheet, 1,
            "old_sheet must be remapped from pre-index 0 to post-index 1 after inserting sheet 0"
        );
        assert_eq!(patch.recompute_targets[0].old_rect, Some(old_model.rect));
        assert!(patch.cells.is_empty());

        let wire: PivotSyncPatch =
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        wire.apply_to_workbook(&mut guest)
            .expect("apply oversize cross-sheet move");
        assert_eq!(guest.sheets.len(), 2);
        assert_eq!(guest.sheets[0].name, "透视表1");
        assert_eq!(guest.sheets[1].name, "Sales");
        // Old rect on Sales (post-index 1) must be cleared, and new sheet 0 must have the recomputed pivot!
        for r in old_model.rect.0..=old_model.rect.2 {
            for c in old_model.rect.1..=old_model.rect.3 {
                assert_eq!(
                    guest.sheets[1].value(r, c),
                    Value::Empty,
                    "old pivot cell on shifted sheet 1 must be cleared"
                );
            }
        }
        assert_eq!(guest.sheets[0].value(0, 0), host.sheets[0].value(0, 0));
        assert_eq!(pivots_digest(&guest), pivots_digest(&host));

        // Now test Forward + Undo of a huge new-sheet pivot where the pivot's own sheet is inserted then removed!
        let mut undo_host = sample_source_workbook();
        crate::sheet_ops::insert_sheet(&mut undo_host, 0, Sheet::new("透视表_大"));
        let mut p_on_new = old_model.clone();
        p_on_new.target_sheet = 0;
        p_on_new.anchor = (0, 0);
        let comp2 = compute_table_with_styles(&undo_host.sheets[1], &undo_host.styles, &p_on_new);
        let rect2 = write_table_styled(
            &mut undo_host.sheets[0],
            &mut undo_host.styles,
            (0, 0),
            &comp2,
            &p_on_new,
        );
        p_on_new.rect = rect2;
        p_on_new.last_meta = comp2.meta;
        p_on_new.last_meta.rect = rect2;
        // Add >MAX_PIVOT_SYNC_CELLS cells onto the new sheet to trigger oversize fallback on Forward.
        for i in 0..=(MAX_PIVOT_SYNC_CELLS as u32) {
            undo_host.sheets[0].set(i + 20, 0, Cell { value: Value::Number(i as f64), formula: None });
        }
        undo_host.pivots = vec![p_on_new.clone()];
        let undo_edit = crate::undo::PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: vec![(0, undo_host.sheets[0].clone())],
            linked_charts: Vec::new(),
            deltas: Vec::new(),
            col_widths: Vec::new(),
            pivots_before: Vec::new(),
            pivots_after: vec![p_on_new],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let fwd_huge_patch = PivotSyncPatch::from_undo_edit("新建大透视表", &undo_edit, &undo_host, true);
        assert!(fwd_huge_patch.wire_valid());
        assert_eq!(fwd_huge_patch.inserted_sheets.len(), 1);
        assert!(fwd_huge_patch.inserted_sheets[0].cells.is_empty());
        assert_eq!(fwd_huge_patch.recompute_targets.len(), 1);
        assert_eq!(fwd_huge_patch.recompute_targets[0].old_rect, None);

        // After undo, sheet 0 ("透视表_大") is removed and wb_post_undo has only Sales at sheet 0.
        let wb_post_undo = sample_source_workbook();
        let undo_patch = PivotSyncPatch::from_undo_edit("撤销新建大透视表", &undo_edit, &wb_post_undo, false);
        assert!(undo_patch.wire_valid());
        assert_eq!(undo_patch.removed_sheets, vec![0]);
        assert!(
            undo_patch.recompute_targets.is_empty(),
            "deleted pivot on a removed sheet must not emit a bogus recompute target onto surviving sheet 0"
        );
    }

    #[test]
    fn pivot_sync_bounded_size_check_matches_serde_json_exact_len() {
        // Build a representative non-trivial PivotSyncPatch.
        let mut wb = sample_source_workbook();
        let placed = build_rendered_pivot(&mut wb, 0, (0, 5));
        let rect = placed.rect;
        wb.pivots = vec![placed.clone()];

        let mut deltas = Vec::new();
        for r in rect.0..=rect.2 {
            for c in rect.1..=rect.3 {
                let after = wb.sheets[0].get(r, c).map(|c| c.into_owned()).unwrap_or_default();
                let after_style = wb.sheets[0].style_of(r, c);
                deltas.push(crate::undo::CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: c,
                    before: Cell::default(),
                    after,
                    before_style: 0,
                    after_style,
                });
            }
        }
        let edit = crate::undo::PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas,
            col_widths: Vec::new(),
            pivots_before: Vec::new(),
            pivots_after: vec![placed],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let patch = PivotSyncPatch::from_undo_edit("透视表长度核验", &edit, &wb, true);
        let exact_bytes = serde_json::to_vec(&patch).expect("serialize PivotSyncPatch");
        let exact_len = exact_bytes.len();
        assert!(exact_len > 128);

        // Exact boundary checks: limit == exact_len passes; limit == exact_len - 1 exceeds.
        assert!(!json_exceeds_limit(&patch, exact_len));
        assert!(!json_exceeds_limit(&patch, exact_len + 1));
        assert!(json_exceeds_limit(&patch, exact_len - 1));
        assert!(json_exceeds_limit(&patch, 0));
        assert!(json_exceeds_limit(&patch, 1));
        assert_eq!(patch.fits_wire_limit(), exact_len <= MAX_PIVOT_SYNC_PAYLOAD_BYTES);

        // Verify BoundedCountWriter records exact_len when within limit and aborts early when exceeded.
        let mut w_ok = BoundedCountWriter::new(exact_len);
        serde_json::to_writer(&mut w_ok, &patch).expect("within exact limit");
        assert_eq!(w_ok.count, exact_len);
        assert!(!w_ok.exceeded);

        let small_limit = 64usize;
        let mut w_early = BoundedCountWriter::new(small_limit);
        let err = serde_json::to_writer(&mut w_early, &patch);
        assert!(err.is_err());
        assert!(w_early.exceeded);
        assert!(w_early.count > small_limit);
        assert!(
            w_early.count < exact_len,
            "BoundedCountWriter must abort early instead of serializing entire payload: count={} vs exact={}",
            w_early.count,
            exact_len
        );
    }

    #[test]
    fn getpivotdata_refreshes_on_pivot_undo_remote_unhide_and_cross_sheet_move() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Dest"));
        wb.sheets[0].set(0, 0, Cell { value: Value::text("Region"), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::text("Sales"), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::text("North"), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::text("South"), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(200.0), formula: None });

        let src_id = wb.sheets[0].identity;
        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("Sales".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout {
                grand_totals: false,
                ..PivotLayout::default()
            },
        };
        let mut model_both = PivotTableModel::new(
            "PivotTable1".into(),
            "Data".into(),
            Some(src_id),
            0,
            (0, 4),
            spec,
        );
        model_both.options.col_grand_totals = false;
        model_both.options.row_grand_totals = false;
        let computed_both = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model_both);
        let rect_both = write_table_styled(
            &mut wb.sheets[0],
            &mut wb.styles,
            model_both.anchor,
            &computed_both,
            &model_both,
        );
        model_both.rect = rect_both;
        model_both.last_meta = computed_both.meta;
        model_both.last_meta.rect = rect_both;
        model_both.last_meta.record_written_styles(&wb.sheets[0]);
        model_both.last_source_rev = wb.sheets[0].cell_revision();
        wb.pivots = vec![model_both.clone()];

        // Formula watching the pivot at E1 for "South".
        wb.sheets[0].set(
            0,
            7,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=GETPIVOTDATA("Sales",$E$1,"Region","South")"#.into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        let deps = crate::formula::deps::Deps::build(&wb);
        assert_eq!(wb.sheets[0].value(0, 7), Value::Number(200.0));

        // Hide "South" so pivot shrinks to Header + North only (rect rows 0..=1; row 2 is cleared).
        let mut model_hidden = model_both.clone();
        model_hidden.options.row_ext[0].hidden_items.push("South".into());
        let computed_hidden = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model_hidden);

        let before_cells: Vec<((u32, u32), Cell, u16)> = (rect_both.0..=rect_both.2)
            .flat_map(|r| (rect_both.1..=rect_both.3).map(move |c| (r, c)))
            .map(|(r, c)| {
                let cell = wb.sheets[0].get(r, c).map(|x| x.into_owned()).unwrap_or_default();
                let sid = wb.sheets[0].style_of(r, c);
                ((r, c), cell, sid)
            })
            .collect();

        wb.sheets[0].clear_cells_rect(rect_both.0, rect_both.1, rect_both.2, rect_both.3);
        wb.sheets[0].set_style_rect(rect_both.0, rect_both.1, rect_both.2, rect_both.3, 0);
        let rect_hidden = write_table_styled(
            &mut wb.sheets[0],
            &mut wb.styles,
            model_hidden.anchor,
            &computed_hidden,
            &model_hidden,
        );
        assert!(
            rect_hidden.2 < rect_both.2,
            "hiding South without grand totals must shrink pivot rect: {rect_hidden:?} vs {rect_both:?}"
        );
        model_hidden.rect = rect_hidden;
        model_hidden.last_meta = computed_hidden.meta;
        model_hidden.last_meta.rect = rect_hidden;
        model_hidden.last_meta.record_written_styles(&wb.sheets[0]);
        wb.pivots = vec![model_hidden.clone()];

        // Record ONLY the cells that actually changed (exclusively outside `rect_hidden`!).
        let mut hide_deltas = Vec::new();
        for ((r, c), before, before_style) in before_cells {
            let after = wb.sheets[0].get(r, c).map(|x| x.into_owned()).unwrap_or_default();
            let after_style = wb.sheets[0].style_of(r, c);
            if before != after || before_style != after_style {
                hide_deltas.push(CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: c,
                    before,
                    after,
                    before_style,
                    after_style,
                });
            }
        }
        assert!(
            hide_deltas.iter().all(|d| d.row > rect_hidden.2),
            "only cells outside the shrunken pivot footprint should change: {hide_deltas:?}"
        );

        let mut hide_edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas: hide_deltas,
            col_widths: Vec::new(),
            pivots_before: vec![model_both.clone()],
            pivots_after: vec![model_hidden.clone()],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };

        // Recalculate after hiding "South": GETPIVOTDATA -> #REF! and watches ONLY `rect_hidden`.
        let hide_commit = crate::tx::TxCommit::from_pivot("隐藏 South", (0, 0, 4), hide_edit.clone());
        let crate::tx::RecalcScope::Cells(hide_seeds) = hide_commit.effects.recalc else {
            panic!("expected RecalcScope::Cells for pivot filter");
        };
        crate::formula::recalc_dirty(&mut wb, &deps, &hide_seeds);
        assert_eq!(
            wb.sheets[0].value(0, 7),
            Value::Error(crate::formula::ErrKind::Ref),
            "hiding South must turn GETPIVOTDATA into #REF!"
        );

        // Clone the hidden-state workbook + deps for the remote PivotSyncPatch unhide check.
        let mut remote_wb = wb.clone();
        let remote_deps = deps.fork_isolated();

        // 1) Local Undo via `PivotUndoEdit::apply`: unhides South exclusively outside `rect_hidden`.
        let applied_undo = hide_edit.apply(&mut wb, "撤销隐藏 South", (0, 0, 4), false);
        assert!(
            applied_undo.touched.contains(&(0, 0, 4)),
            "PivotUndoEdit::apply must seed changed pivot anchor into touched"
        );
        crate::formula::recalc_dirty(&mut wb, &deps, &applied_undo.touched);
        assert_eq!(
            wb.sheets[0].value(0, 7),
            Value::Number(200.0),
            "GETPIVOTDATA must recover to 200 after local PivotUndoEdit Undo"
        );

        // Build remote unhide PivotSyncPatch from the inverse PivotUndoEdit on the unhidden `wb`.
        let unhide_edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas: hide_edit
                .deltas
                .iter()
                .map(|d| CellDelta {
                    dynamic: d.dynamic.map(|(a, b)| (b, a)),
                    sheet: d.sheet,
                    row: d.row,
                    col: d.col,
                    before: d.after.clone(),
                    after: d.before.clone(),
                    before_style: d.after_style,
                    after_style: d.before_style,
                })
                .collect(),
            col_widths: Vec::new(),
            pivots_before: vec![model_hidden.clone()],
            pivots_after: vec![model_both.clone()],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let remote_unhide_patch =
            PivotSyncPatch::from_undo_edit("远端取消隐藏 South", &unhide_edit, &wb, true);

        // 2) Remote unhide via `PivotSyncPatch::apply_to_workbook` + `recalc_dirty`.
        let apply_res = remote_unhide_patch
            .apply_to_workbook(&mut remote_wb)
            .expect("apply remote unhide patch");
        assert!(
            apply_res.touched_cells.contains(&(0, 0, 4)),
            "PivotSyncPatch::apply_to_workbook must seed changed pivot anchor into touched_cells"
        );
        crate::formula::recalc_dirty(&mut remote_wb, &remote_deps, &apply_res.touched_cells);
        assert_eq!(
            remote_wb.sheets[0].value(0, 7),
            Value::Number(200.0),
            "GETPIVOTDATA must recover to 200 after remote PivotSyncPatch unhide"
        );

        // 3) Local Redo via `PivotUndoEdit::apply`: hides South again -> #REF!.
        let applied_redo = hide_edit.apply(&mut wb, "重做隐藏 South", (0, 0, 4), true);
        assert!(applied_redo.touched.contains(&(0, 0, 4)));
        crate::formula::recalc_dirty(&mut wb, &deps, &applied_redo.touched);
        assert_eq!(
            wb.sheets[0].value(0, 7),
            Value::Error(crate::formula::ErrKind::Ref),
            "GETPIVOTDATA must return to #REF! after Redo"
        );

        // 4) Cross-sheet move: `TxCommit::from_pivot` must seed anchors from BOTH old and new sheets.
        let mut moved_model = model_both.clone();
        moved_model.target_sheet = 1;
        moved_model.anchor = (2, 1);
        moved_model.rect = (2, 1, 4, 2);
        let move_edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 1,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas: Vec::new(),
            col_widths: Vec::new(),
            pivots_before: vec![model_both],
            pivots_after: vec![moved_model],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let move_commit = crate::tx::TxCommit::from_pivot("跨表移动透视表", (1, 2, 1), move_edit);
        let crate::tx::RecalcScope::Cells(move_seeds) = move_commit.effects.recalc else {
            panic!("expected RecalcScope::Cells for cross-sheet pivot move");
        };
        assert!(
            move_seeds.contains(&(0, 0, 4)),
            "cross-sheet move must seed old sheet pivot anchor (0, 0, 4): {move_seeds:?}"
        );
        assert!(
            move_seeds.contains(&(1, 2, 1)),
            "cross-sheet move must seed new sheet pivot anchor (1, 2, 1): {move_seeds:?}"
        );
    }

    #[test]
    fn pivot_sync_sheet_removal_decrements_biff8_row_ops_hidden_names_and_calc_pending() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("PivotOut"));
        wb.sheets.push(Sheet::new("Trailing"));
        wb.biff8_row_ops.push(crate::model::BiffRowOp::InsertRows { sheet_idx: 2, at: 1, count: 2 });
        wb.biff8_row_ops.push(crate::model::BiffRowOp::DeleteRows { sheet_idx: 1, at: 0, count: 1 });
        wb.names.push(("TrailName".into(), Some(2), "=1".into()));
        wb.hidden_names.insert(("TrailHidden".into(), Some(2)));
        wb.hidden_names.insert(("PivotHidden".into(), Some(1)));
        wb.pivot_calc_fields.push((2, "CF".into(), "=1+1".into()));
        wb.calc_pending_sheets.insert(1);
        wb.calc_pending_sheets.insert(2);

        let patch = PivotSyncPatch {
            label: "撤销透视表".into(),
            removed_sheets: vec![1],
            ..Default::default()
        };
        let res = patch
            .apply_to_workbook(&mut wb)
            .expect("apply pivot sheet removal");
        assert!(res.names_changed);
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(wb.biff8_row_ops.len(), 1);
        assert_eq!(wb.biff8_row_ops[0].span().0, 1);
        assert_eq!(wb.names, vec![("TrailName".into(), Some(1), "=1".into())]);
        assert!(wb.hidden_names.contains(&("TrailHidden".into(), Some(1))));
        assert!(!wb.hidden_names.iter().any(|(n, _)| n == "PivotHidden"));
        assert_eq!(wb.pivot_calc_fields, vec![(1, "CF".into(), "=1+1".into())]);
        assert!(wb.calc_pending_sheets.contains(&1));
        assert!(!wb.calc_pending_sheets.contains(&2));
    }

    #[test]
    fn h6_pivot_sync_enforces_payload_cap_for_inserted_sheet_and_small_cell_count_undo() {
        assert!(
            MAX_PIVOT_SYNC_PAYLOAD_BYTES
                < crate::sync::max_json_frame_bytes_for_tag("PivotSyncRequest") - 4096,
            "MAX_PIVOT_SYNC_PAYLOAD_BYTES must sit strictly below the 32 MiB wire decode cap"
        );

        // 1) `for_inserted_sheet` must return None instead of producing a >24 MiB patch.
        let mut wb = sample_source_workbook();
        let mut huge_sheet = Sheet::new("DetailHuge");
        let big_text = "x".repeat(60_000);
        // 450 * ~60 KiB ≈ 27 MiB > MAX_PIVOT_SYNC_PAYLOAD_BYTES (24 MiB), well under 4,096 cells.
        for r in 0..450u32 {
            huge_sheet.set(r, 0, Cell { value: Value::text(big_text.as_str()), formula: None });
        }
        wb.sheets.push(huge_sheet);
        assert!(
            PivotSyncPatch::for_inserted_sheet("钻取明细", 1, &wb).is_none(),
            "for_inserted_sheet must reject sheets exceeding MAX_PIVOT_SYNC_PAYLOAD_BYTES"
        );

        // 2) `from_undo_edit` with <= 4,096 cells but > 24 MiB serialized JSON must switch
        //    to `recompute_targets` rather than skipping the byte cap check.
        let mut wb2 = sample_source_workbook();
        let model = build_rendered_pivot(&mut wb2, 0, (0, 4));
        wb2.pivots.push(model.clone());
        let mut deltas = Vec::with_capacity(450);
        for r in 0..450u32 {
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 4,
                before: Cell::default(),
                after: Cell { value: Value::text(big_text.as_str()), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }
        let edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas,
            col_widths: Vec::new(),
            pivots_before: Vec::new(),
            pivots_after: vec![model],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let patch = PivotSyncPatch::from_undo_edit("新建大字符串透视表", &edit, &wb2, true);
        assert!(
            !patch.recompute_targets.is_empty(),
            "from_undo_edit must switch to recompute_targets even when cell_count <= 4096 if payload > 24 MiB"
        );
        assert!(patch.cells.is_empty());
        assert!(patch.fits_wire_limit());
        assert!(patch.wire_valid());
    }

    #[test]
    fn h11_recompute_targets_rejects_oversize_old_rect_and_two_pass_preserves_overlapping_pivots() {
        // 1) Crafted 200-byte full-sheet old_rect must be rejected by wire_valid() before apply.
        let oom_patch = PivotSyncPatch {
            label: "dos".into(),
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some((0, 0, MAX_ROWS - 1, MAX_COLS - 1)),
            }],
            ..Default::default()
        };
        assert!(!oom_patch.wire_valid(), "full-sheet old_rect must fail wire_valid()");

        // 2) Multiple targets whose combined area exceeds MAX_PIVOT_RECOMPUTE_TOTAL_CELLS fail wire_valid().
        let multi_oom = PivotSyncPatch {
            label: "dos-total".into(),
            recompute_targets: vec![
                PivotRecomputeTarget { pivot_id: None, old_sheet: 0, old_rect: Some((0, 0, 199_999, 9)) }, // 2M
                PivotRecomputeTarget { pivot_id: None, old_sheet: 0, old_rect: Some((200_000, 0, 399_999, 9)) }, // 2M
                PivotRecomputeTarget { pivot_id: None, old_sheet: 0, old_rect: Some((400_000, 0, 400_000, 0)) }, // +1 > 4M
            ],
            ..Default::default()
        };
        assert!(!multi_oom.wire_valid(), "combined old_rect area > 4M must fail wire_valid()");

        // 3) Valid sparse 1,000,000-cell old_rect clears only existing cells & styles quickly without bloating touched_cells.
        let mut sparse_wb = sample_source_workbook();
        sparse_wb.sheets[0].set(500, 10, Cell { value: Value::Number(42.0), formula: None });
        let styled_id = sparse_wb.styles.intern(CellStyle { bold: true, ..Default::default() });
        sparse_wb.sheets[0].set_style(600, 12, styled_id);
        let sparse_patch = PivotSyncPatch {
            label: "sparse-clear".into(),
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some((100, 5, 100_099, 14)), // 1,000,000 cells area, only 2 occupied
            }],
            ..Default::default()
        };
        assert!(sparse_patch.wire_valid());
        let sparse_res = sparse_patch.apply_to_workbook(&mut sparse_wb).expect("apply sparse clear");
        assert_eq!(sparse_wb.sheets[0].value(500, 10), Value::Empty);
        assert_eq!(sparse_wb.sheets[0].explicit_style_of(600, 12), None);
        assert_eq!(
            sparse_res.touched_cells,
            vec![(0, 500, 10), (0, 600, 12)],
            "sparse old_rect clear must touch only actually occupied/styled cells"
        );

        // 4) Two-pass step 12: target[0] moves INTO target[1]'s old_rect while target[1] moves elsewhere.
        //    Pass 1 must clear both old_rects BEFORE Pass 2 renders target[0] and target[1],
        //    so target[1].old_rect NEVER erases target[0]'s newly rendered cells or merges.
        let mut wb = sample_source_workbook();
        let mut p1 = build_rendered_pivot(&mut wb, 0, (0, 4)); // initially at col 4..
        p1.id = next_pivot_id();
        let mut p2 = build_rendered_pivot(&mut wb, 0, (10, 4)); // initially at row 10..
        p2.id = next_pivot_id();
        p2.name = "PivotTable2".into();
        let p1_old_rect = p1.rect;
        let p2_old_rect = p2.rect;
        wb.pivots = vec![p1.clone(), p2.clone()];

        // Move p1 to p2's old anchor (10, 4), and move p2 to (22, 4).
        let mut p1_after = p1.clone();
        p1_after.anchor = (10, 4);
        let mut p2_after = p2.clone();
        p2_after.anchor = (22, 4);

        let swap_patch = PivotSyncPatch {
            label: "重排双透视表".into(),
            pivots: vec![
                PortablePivotModel::from_model(&p1_after, &wb),
                PortablePivotModel::from_model(&p2_after, &wb),
            ],
            recompute_targets: vec![
                PivotRecomputeTarget {
                    pivot_id: Some(p1.id),
                    old_sheet: 0,
                    old_rect: Some(p1_old_rect),
                },
                PivotRecomputeTarget {
                    pivot_id: Some(p2.id),
                    old_sheet: 0,
                    old_rect: Some(p2_old_rect),
                },
            ],
            ..Default::default()
        };
        assert!(swap_patch.wire_valid());
        swap_patch.apply_to_workbook(&mut wb).expect("apply two-pass swap");
        // p1's old rect (0, 4) is now cleared, while p1's new rect at (10, 4) (overlapping p2_old_rect!)
        // AND p2's new rect at (22, 4) are BOTH intact and populated.
        assert_eq!(wb.sheets[0].value(0, 4), Value::Empty, "p1 old anchor must be cleared");
        assert_ne!(
            wb.sheets[0].value(10, 4),
            Value::Empty,
            "p1 newly rendered cells inside p2's old_rect must NOT be erased by target[1] clear"
        );
        assert_ne!(
            wb.sheets[0].value(22, 4),
            Value::Empty,
            "p2 newly rendered cells at new anchor must be populated"
        );
    }
}

struct BoundedCountWriter {
    count: usize,
    limit: usize,
    exceeded: bool,
}

impl BoundedCountWriter {
    #[inline]
    fn new(limit: usize) -> Self {
        Self { count: 0, limit, exceeded: false }
    }
}

impl std::io::Write for BoundedCountWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.count.saturating_add(buf.len());
        self.count = next;
        if next > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::other("pivot sync payload size limit exceeded"));
        }
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn json_exceeds_limit<T: Serialize>(value: &T, limit: usize) -> bool {
    let mut writer = BoundedCountWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => writer.count > limit,
        Err(_) => writer.exceeded,
    }
}

#[cfg(test)]
mod m5p2d_sync;
