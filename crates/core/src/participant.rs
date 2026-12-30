//! Unified `CoordParticipant` subsystem table & contract.
//!
//! Every `FieldCoordPolicy::CoordBound` field on `Sheet` and `Workbook` belongs
//! to one of the 16 [`CoordParticipant`] subsystem groups declared here.
//! Preflight checks, workbook-level reference rewrites, `StructureSnapshot`
//! metadata-presence / change detection, `CellShiftPatch` dry-run cloning /
//! diffing / matching / replay, and `CellShiftOverlay` capture / apply all
//! derive from this single authoritative specification.

use crate::model::{CellRef, Sheet, Workbook};
use crate::structural::{CellShift, CellShiftConflict};
use crate::transform::CoordTransform;

/// How a coordinate-bound subsystem behaves under a partial-band `CellShift`
/// (`CoordTransform::AxisShift { band: Some(..) }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellShiftMode {
    /// Transforms cleanly under partial-band `CellShift` and participates in
    /// `CellShiftPatch` / `CellShiftOverlay` / `StructureSnapshot` parity.
    Transform,
    /// Safely rejected by `CellShift` preflight whenever the object intersects
    /// the moving ray (whole-axis `Structural` / `AxisPermute` transforms it).
    RejectOnRayOverlap,
    /// Whole-axis layout/drawing state untouched by partial-band `CellShift`
    /// (transformed only by whole-axis `Structural` / `AxisPermute` / `MultiInsert`).
    AxisOnly,
}

/// Authoritative enumeration of every coordinate-bound subsystem group across
/// `Sheet` and `Workbook`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoordParticipant {
    CellsAndStyles,
    CellNotesAndThreads,
    RichAndHyperlinks,
    Merges,
    ConditionalAndValidation,
    Charts,
    Sparklines,
    DefinedNames,
    ExternalSources,
    IgnoredErrors,
    Tables,
    Pivots,
    ArraysAndSpills,
    AutoFilter,
    ScenariosAndProtectedRanges,
    LayoutAndPage,
}

/// Context passed once per `CoordTransform::apply_workbook_references` dispatch.
pub(crate) struct WorkbookRefCtx {
    pub(crate) sheet_idx: usize,
    pub(crate) target_name: String,
    pub(crate) target_sid: u64,
    pub(crate) is_band: bool,
}

/// View over a `StructureSnapshot`'s before/after state for participant-driven
/// `cell_shift_changed_metadata` checks.
pub(crate) struct CellShiftMetaDiffView<'a> {
    pub(crate) target_before: &'a Sheet,
    pub(crate) target_after: &'a Sheet,
    pub(crate) names_before: &'a [(String, Option<usize>, String)],
    pub(crate) sources_before: &'a [crate::external::Source],
    pub(crate) wb_after: &'a Workbook,
    pub(crate) foreign_cf_changed: bool,
    pub(crate) foreign_dv_changed: bool,
    pub(crate) foreign_tables_changed: bool,
    pub(crate) foreign_charts_changed: bool,
    pub(crate) foreign_textboxes_changed: bool,
    pub(crate) foreign_sparklines_changed: bool,
    pub(crate) foreign_hyperlinks_changed: bool,
}

#[inline]
pub(crate) fn norm_rect((r1, c1, r2, c2): (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))
}

#[inline]
pub(crate) fn rects_intersect(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

#[inline]
pub(crate) fn point_in_rect((r, c): (u32, u32), rect: (u32, u32, u32, u32)) -> bool {
    r >= rect.0 && r <= rect.2 && c >= rect.1 && c <= rect.3
}

/// Compare two chart slices purely by identity/reference geometry (`part`,
/// optional `anchor`, `source_range`, and series refs), ignoring presentation
/// and cached render values. Tolerates empty-vs-assigned `part` across saves.
pub(crate) fn chart_refs_match(
    current: &[crate::charts::Chart],
    expected: &[crate::charts::Chart],
    check_anchor: bool,
) -> bool {
    current.len() == expected.len()
        && current.iter().zip(expected).all(|(a, b)| {
            (a.part.is_empty() || b.part.is_empty() || a.part == b.part)
                && (!check_anchor || a.anchor == b.anchor)
                && a.source_range == b.source_range
                && a.title_ref == b.title_ref
                && a.x_axis.title_ref == b.x_axis.title_ref
                && a.y_axis.title_ref == b.y_axis.title_ref
                && a.y2_axis.title_ref == b.y2_axis.title_ref
                && a.extra_refs == b.extra_refs
                && a.hidden_categories == b.hidden_categories
                && a.analytics.waterfall_totals == b.analytics.waterfall_totals
                && a.analytics.waterfall_deltas == b.analytics.waterfall_deltas
                && a.series.len() == b.series.len()
                && a.series.iter().zip(&b.series).all(|(s, t)| {
                    s.name_ref == t.name_ref
                        && s.cat_ref == t.cat_ref
                        && s.val_ref == t.val_ref
                        && s.size_ref == t.size_ref
                        && s.raw_custom_err_bars == t.raw_custom_err_bars
                        && s.raw_ser_ext == t.raw_ser_ext
                })
        })
}

/// Compare two textbox slices purely by formula link reference (`textlink`),
/// ignoring presentation and anchor geometry.
pub(crate) fn textbox_links_match(
    current: &[crate::textbox::TextBox],
    expected: &[crate::textbox::TextBox],
) -> bool {
    current.len() == expected.len()
        && current
            .iter()
            .zip(expected)
            .all(|(a, b)| a.textlink == b.textlink)
}

impl CoordParticipant {
    /// Canonical list of all 16 coordinate-bound subsystem groups.
    pub const ALL: [Self; 16] = [
        Self::CellsAndStyles,
        Self::CellNotesAndThreads,
        Self::RichAndHyperlinks,
        Self::Merges,
        Self::ConditionalAndValidation,
        Self::Charts,
        Self::Sparklines,
        Self::DefinedNames,
        Self::ExternalSources,
        Self::IgnoredErrors,
        Self::Tables,
        Self::Pivots,
        Self::ArraysAndSpills,
        Self::AutoFilter,
        Self::ScenariosAndProtectedRanges,
        Self::LayoutAndPage,
    ];

    /// Deterministic conflict-precedence order for `CellShift` object preflight.
    const CELL_SHIFT_PREFLIGHT_ORDER: [Self; 16] = [
        Self::CellsAndStyles,
        Self::Merges,
        Self::Tables,
        Self::Pivots,
        Self::ArraysAndSpills,
        Self::AutoFilter,
        Self::Charts,
        Self::Sparklines,
        Self::ScenariosAndProtectedRanges,
        Self::RichAndHyperlinks,
        Self::CellNotesAndThreads,
        Self::ConditionalAndValidation,
        Self::DefinedNames,
        Self::ExternalSources,
        Self::IgnoredErrors,
        Self::LayoutAndPage,
    ];

    /// How this subsystem behaves under partial-band `CellShift`.
    pub const fn cell_shift_mode(self) -> CellShiftMode {
        match self {
            Self::CellsAndStyles
            | Self::CellNotesAndThreads
            | Self::RichAndHyperlinks
            | Self::Merges
            | Self::ConditionalAndValidation
            | Self::Charts
            | Self::Sparklines
            | Self::DefinedNames
            | Self::ExternalSources
            | Self::IgnoredErrors => CellShiftMode::Transform,
            Self::Tables
            | Self::Pivots
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges => CellShiftMode::RejectOnRayOverlap,
            Self::LayoutAndPage => CellShiftMode::AxisOnly,
        }
    }

    /// Whether this subsystem requires `StructureSnapshot` promotion (beyond
    /// sparse `CellDelta`s) when mutated by a local `CellShift`.
    pub const fn tracks_cell_shift_metadata(self) -> bool {
        matches!(self.cell_shift_mode(), CellShiftMode::Transform)
            && !matches!(self, Self::CellsAndStyles)
    }

    /// Whether this subsystem participates in partial-band `CellShiftPatch`.
    pub const fn participates_in_cell_shift_patch(self) -> bool {
        matches!(self.cell_shift_mode(), CellShiftMode::Transform)
    }

    /// Whether this subsystem can be mutated by a partial-band `CellShift`.
    pub const fn mutated_by_cell_shift(self) -> bool {
        matches!(self.cell_shift_mode(), CellShiftMode::Transform)
    }

    /// Whether this subsystem can be mutated by a whole-axis `AxisPermute`.
    pub const fn mutated_by_axis_permute(self) -> bool {
        match self {
            Self::CellsAndStyles
            | Self::CellNotesAndThreads
            | Self::RichAndHyperlinks
            | Self::Merges
            | Self::ConditionalAndValidation
            | Self::Charts
            | Self::Sparklines
            | Self::DefinedNames
            | Self::ExternalSources
            | Self::IgnoredErrors
            | Self::Tables
            | Self::Pivots
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => true,
        }
    }

    /// Whether this subsystem is captured & restored by `TxOverlay` (`CellShiftOverlay`).
    ///
    /// Contract invariant: every participant with
    /// `mutated_by_axis_permute() || mutated_by_cell_shift()` MUST return `true`
    /// and have non-empty `capture_participant` / `apply_participant` arms in
    /// `cell_shift_patch/overlay.rs`.
    pub const fn captured_in_tx_overlay(self) -> bool {
        match self {
            Self::CellsAndStyles
            | Self::CellNotesAndThreads
            | Self::RichAndHyperlinks
            | Self::Merges
            | Self::ConditionalAndValidation
            | Self::Charts
            | Self::Sparklines
            | Self::DefinedNames
            | Self::ExternalSources
            | Self::IgnoredErrors
            | Self::Tables
            | Self::Pivots
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => true,
        }
    }

    /// Whether this subsystem runs a workbook-wide reference pass in
    /// `CoordTransform::apply_workbook_references`.
    pub const fn participates_in_workbook_refs(self) -> bool {
        matches!(
            self,
            Self::CellsAndStyles
                | Self::RichAndHyperlinks
                | Self::ConditionalAndValidation
                | Self::Charts
                | Self::Sparklines
                | Self::DefinedNames
                | Self::ExternalSources
                | Self::Pivots
        )
    }

    /// Per-participant preflight validation for any [`CoordTransform`].
    pub fn preflight(self, wb: &Workbook, tx: &CoordTransform) -> Result<(), CellShiftConflict> {
        let sheet_idx = tx.target_sheet();
        let Some(sheet) = wb.sheets.get(sheet_idx) else {
            return Err(CellShiftConflict::InvalidTarget);
        };
        if let Some(op) = tx.as_cell_shift() {
            return self.preflight_cell_shift(wb, sheet_idx, sheet, &op, tx);
        }
        self.preflight_whole_axis_insert(wb, sheet_idx, sheet, tx)
    }

    fn preflight_cell_shift(
        self,
        wb: &Workbook,
        sheet_idx: usize,
        sheet: &Sheet,
        op: &CellShift,
        tx: &CoordTransform,
    ) -> Result<(), CellShiftConflict> {
        let Some(ray) = op.moving_ray() else {
            return Err(CellShiftConflict::InvalidTarget);
        };
        let target_name = sheet.name.as_str();
        let target_sid = sheet.identity;

        match self {
            Self::CellsAndStyles => {
                let n = op.count();
                if op.insert && crate::cells::insert_would_overflow(sheet, op.rect, op.direction, n)
                {
                    return Err(CellShiftConflict::Overflow);
                }
                Ok(())
            }
            Self::Merges => preflight_merges_for_shift(sheet, op),
            Self::Tables => {
                if sheet
                    .tables
                    .iter()
                    .any(|t| rects_intersect(norm_rect(t.range), ray))
                {
                    Err(CellShiftConflict::Table)
                } else {
                    Ok(())
                }
            }
            Self::Pivots => {
                let pivot_hit = wb.pivots.iter().any(|p| {
                    let is_src = p.source_sheet_id == Some(target_sid)
                        || p.source_sheet.eq_ignore_ascii_case(target_name);
                    (is_src && rects_intersect(norm_rect(p.spec.source), ray))
                        || (p.target_sheet == sheet_idx
                            && (rects_intersect(norm_rect(p.rect), ray)
                                || point_in_rect(p.anchor, ray)))
                }) || wb
                    .external_pivots
                    .iter()
                    .any(|p| p.sheet_id == target_sid && rects_intersect(norm_rect(p.rect), ray));
                if pivot_hit {
                    Err(CellShiftConflict::Pivot)
                } else {
                    Ok(())
                }
            }
            Self::ArraysAndSpills => {
                let array_or_spill_hit = sheet.arrays.iter().any(|&(anchor, rect)| {
                    point_in_rect((anchor.row, anchor.col), ray)
                        || rects_intersect(norm_rect(rect), ray)
                }) || sheet.spill_shapes.iter().any(|(&anchor, &(h, w))| {
                    let spill_rect = (
                        anchor.row,
                        anchor.col,
                        anchor.row.saturating_add(h.saturating_sub(1)),
                        anchor.col.saturating_add(w.saturating_sub(1)),
                    );
                    rects_intersect(spill_rect, ray)
                }) || sheet.spilled.iter().any(|k| point_in_rect((k.row, k.col), ray))
                    || (!sheet.spilled.is_empty()
                        && sheet.spill_shapes.is_empty()
                        && sheet.formula_cells().any(|(k, _)| {
                            point_in_rect((k.row, k.col), ray)
                                && (k
                                    .row
                                    .checked_add(1)
                                    .is_some_and(|r| sheet.spilled.contains(&CellRef::new(r, k.col)))
                                    || k.col.checked_add(1).is_some_and(|c| {
                                        sheet.spilled.contains(&CellRef::new(k.row, c))
                                    }))
                        }));
                if array_or_spill_hit {
                    Err(CellShiftConflict::ArrayOrSpill)
                } else {
                    Ok(())
                }
            }
            Self::AutoFilter => {
                if sheet.filters().any(|f| rects_intersect(norm_rect(f.range), ray))
                {
                    Err(CellShiftConflict::AutoFilter)
                } else {
                    Ok(())
                }
            }
            // Charts: partial-band `CellShift` safely rewrites series references &
            // `source_range` across all sheets via `Chart::rewrite_with_transform`
            // without moving floating anchors.
            Self::Charts => Ok(()),
            Self::Sparklines => preflight_sparklines_for_shift(wb, sheet_idx, op, tx, ray),
            Self::ScenariosAndProtectedRanges => {
                if sheet
                    .protected_ranges
                    .iter()
                    .any(|pr| pr.sqref.iter().any(|&sq| rects_intersect(norm_rect(sq), ray)))
                {
                    return Err(CellShiftConflict::ProtectedRange);
                }
                let scenario_hit = sheet
                    .scenarios
                    .iter()
                    .any(|sc| sc.cells.iter().any(|&(pos, _)| point_in_rect(pos, ray)))
                    || sheet.scenario_settings.sqref.as_deref().is_some_and(|sq| {
                        crate::scenarios::sqref_rects(sq)
                            .into_iter()
                            .any(|r| rects_intersect(r, ray))
                    });
                if scenario_hit {
                    return Err(CellShiftConflict::Scenario);
                }
                Ok(())
            }
            Self::RichAndHyperlinks => preflight_hyperlinks_for_shift(sheet, op, ray),
            Self::ConditionalAndValidation => tx.preflight_band_rules(sheet),
            Self::CellNotesAndThreads
            | Self::DefinedNames
            | Self::ExternalSources
            | Self::IgnoredErrors
            | Self::LayoutAndPage => Ok(()),
        }
    }

    /// Tail-occupancy overflow validation for whole-axis `AxisShift { band: None, delete: false }`
    /// and `MultiInsert` across all 16 `CoordParticipant` groups.
    fn preflight_whole_axis_insert(
        self,
        wb: &Workbook,
        sheet_idx: usize,
        sheet: &Sheet,
        tx: &CoordTransform,
    ) -> Result<(), CellShiftConflict> {
        let Some(tail_start) = insert_tail_start(tx) else {
            return Ok(());
        };
        if self.sheet_insert_overflows(sheet, tx, tail_start) {
            return Err(CellShiftConflict::Overflow);
        }
        let rows = tx.axis() == crate::refs::Axis::Row;
        let last_valid = tx.axis_limit() - 1;
        let overflows = |pos: u32| pos >= tail_start;
        let rect_overflows = |rect: (u32, u32, u32, u32)| {
            let norm = norm_rect(rect);
            overflows(if rows { norm.2 } else { norm.3 })
        };
        let rect_axis_span = |rect: (u32, u32, u32, u32)| {
            let norm = norm_rect(rect);
            if rows { (norm.0, norm.2) } else { (norm.1, norm.3) }
        };
        let full_axis_rect = |rect: (u32, u32, u32, u32)| {
            let (lo, hi) = rect_axis_span(rect);
            lo == 0 && hi == last_valid
        };
        let target_name = sheet.name.as_str();
        let target_sid = sheet.identity;

        let wb_overflow = match self {
            Self::Sparklines => wb.sheets.iter().any(|sh| {
                sh.sparklines.iter().any(|sp| {
                    sp.source_sheet
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
                        && !full_axis_rect(sp.rect)
                        && rect_overflows(sp.rect)
                })
            }),
            Self::ExternalSources => wb.sources.iter().any(|src| {
                if matches!(src.kind, crate::external::Kind::Unbound(_)) {
                    return false;
                }
                let target_hit = src
                    .target_sheet
                    .as_deref()
                    .is_none_or(|n| n.eq_ignore_ascii_case(target_name))
                    && rect_overflows(src.destination_rect());
                let internal_hit = matches!(
                    &src.kind,
                    crate::external::Kind::Internal { sheet: s, rect }
                        if s.eq_ignore_ascii_case(target_name)
                            && !full_axis_rect(*rect)
                            && rect_overflows(*rect)
                );
                target_hit || internal_hit
            }),
            Self::Pivots => {
                wb.pivots.iter().any(|p| {
                    let is_src = p.source_sheet_id == Some(target_sid)
                        || p.source_sheet.eq_ignore_ascii_case(target_name);
                    let (src_lo, src_hi) = rect_axis_span(p.spec.source);
                    // Whole-axis pivot sources (e.g. `$A:$H`) stay whole-axis on insert,
                    // and edge-pinned sources (e.g. `$A$2:$H$1048576`) stay pinned when
                    // inserting strictly inside below the header.
                    let src_range_pinned_ok = src_hi == last_valid
                        && (src_lo == 0 || tx.map_index(src_lo) == Some(src_lo));
                    let src_hit = is_src
                        && ((!src_range_pinned_ok && overflows(src_hi))
                            || (!rows
                                && (p.spec.rows.iter().any(|f| overflows(f.col))
                                    || p.spec.cols.iter().any(|f| overflows(f.col))
                                    || p.spec.values.iter().any(|f| {
                                        overflows(f.col)
                                            || f.base.as_ref().is_some_and(|(bc, _)| overflows(*bc))
                                    })
                                    || p.spec.filters.iter().any(|f| overflows(f.col))
                                    || p.options.slicers.iter().any(|s| overflows(s.col)))));
                    let dst_hit = p.target_sheet == sheet_idx
                        && (rect_overflows(p.rect)
                            || overflows(if rows { p.anchor.0 } else { p.anchor.1 }));
                    src_hit || dst_hit
                })
            }
            Self::CellsAndStyles
            | Self::CellNotesAndThreads
            | Self::RichAndHyperlinks
            | Self::Merges
            | Self::ConditionalAndValidation
            | Self::Charts
            | Self::DefinedNames
            | Self::IgnoredErrors
            | Self::Tables
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => false,
        };
        if wb_overflow {
            Err(CellShiftConflict::Overflow)
        } else {
            Ok(())
        }
    }

    fn sheet_insert_overflows(self, sheet: &Sheet, tx: &CoordTransform, tail_start: u32) -> bool {
        let rows = tx.axis() == crate::refs::Axis::Row;
        let limit = tx.axis_limit();
        let last_valid = limit - 1;
        let overflows = |pos: u32| pos >= tail_start;
        let rect_overflows = |rect: (u32, u32, u32, u32)| {
            let norm = norm_rect(rect);
            overflows(if rows { norm.2 } else { norm.3 })
        };

        let rect_axis_span = |rect: (u32, u32, u32, u32)| {
            let norm = norm_rect(rect);
            if rows { (norm.0, norm.2) } else { (norm.1, norm.3) }
        };
        let full_axis_rect = |rect: (u32, u32, u32, u32)| {
            let (lo, hi) = rect_axis_span(rect);
            lo == 0 && hi == last_valid
        };
        let edge_pinned_rect_overflows = |rect: (u32, u32, u32, u32)| {
            let (lo, hi) = rect_axis_span(rect);
            if hi == last_valid && (lo == 0 || !overflows(lo)) {
                false
            } else {
                overflows(hi)
            }
        };

        match self {
            Self::CellsAndStyles => {
                let cells_hit = sheet
                    .used_bounds()
                    .is_some_and(|b| overflows(if rows { b.2 } else { b.3 }));
                let styles_hit = cell_styles_tail_overflows(sheet, tx, rows, tail_start, last_valid);
                let axis_styles_hit = if rows {
                    axis_styles_tail_overflows(&sheet.row_styles, tx, tail_start, last_valid)
                } else {
                    axis_styles_tail_overflows(&sheet.col_styles, tx, tail_start, last_valid)
                };
                cells_hit || styles_hit || axis_styles_hit
            }
            Self::CellNotesAndThreads => sheet
                .notes
                .keys()
                .chain(sheet.threads.keys())
                .any(|k| overflows(if rows { k.row } else { k.col })),
            Self::RichAndHyperlinks => {
                sheet
                    .rich
                    .keys()
                    .any(|&(r, c)| overflows(if rows { r } else { c }))
                    || sheet.hyperlinks.iter().any(|(&(r, c), link)| {
                        let end = if rows {
                            r.saturating_add(link.span.0)
                        } else {
                            c.saturating_add(link.span.1)
                        };
                        overflows(end)
                    })
            }
            Self::Merges => sheet.merges.iter().any(|&m| rect_overflows(m)),
            // Excel & WPS never block whole-axis row/column insertion for CF or DV rules:
            // full-axis rules remain full-axis, and edge-pinned/trailing rules clamp at
            // `last_valid` (or drop cleanly if shifted completely past the grid limit).
            Self::ConditionalAndValidation => false,
            Self::Charts => sheet.charts.iter().any(|ch| rect_overflows(ch.anchor)),
            Self::Sparklines => sheet.sparklines.iter().any(|sp| {
                overflows(if rows { sp.r } else { sp.c })
                    || (sp.source_sheet.is_none()
                        && !full_axis_rect(sp.rect)
                        && rect_overflows(sp.rect))
            }),
            Self::IgnoredErrors => sheet
                .ignored_errors
                .iter()
                .any(|&(r, c)| overflows(if rows { r } else { c })),
            Self::Tables => sheet.tables.iter().any(|t| {
                let (r1, c1, r2, c2) = norm_rect(t.range);
                if rows {
                    // Row insertion immediately after a totals-less table expands its end row too.
                    match tx {
                        CoordTransform::AxisShift {
                            at,
                            n,
                            delete: false,
                            band: None,
                            ..
                        } => {
                            if *at <= r1 || *at <= r2.saturating_add(u32::from(!t.totals_row)) {
                                r2.checked_add(*n).is_none_or(|e| e >= limit)
                            } else {
                                false
                            }
                        }
                        CoordTransform::MultiInsert { positions, .. } => {
                            let cutoff = r2.saturating_add(u32::from(!t.totals_row));
                            let added = positions.partition_point(|&r| r <= cutoff) as u32;
                            r2.checked_add(added).is_none_or(|e| e >= limit)
                        }
                        _ => overflows(r2),
                    }
                } else {
                    let _ = c1;
                    overflows(c2)
                }
            }),
            Self::ArraysAndSpills => {
                sheet.arrays.iter().any(|&(anchor, rect)| {
                    overflows(if rows { anchor.row } else { anchor.col }) || rect_overflows(rect)
                }) || sheet
                    .spilled
                    .iter()
                    .any(|k| overflows(if rows { k.row } else { k.col }))
                    || sheet
                        .declared_dynamic_formulas
                        .iter()
                        .any(|k| overflows(if rows { k.row } else { k.col }))
                    || sheet.spill_shapes.iter().any(|(&anchor, &(h, w))| {
                        let end = if rows {
                            anchor.row.saturating_add(h.saturating_sub(1))
                        } else {
                            anchor.col.saturating_add(w.saturating_sub(1))
                        };
                        overflows(end)
                    })
            }
            Self::AutoFilter => sheet.filters().any(|f| {
                let range_hit = if rows {
                    edge_pinned_rect_overflows(f.range)
                } else {
                    let (lo, hi) = rect_axis_span(f.range);
                    let pinned_ok = hi == last_valid && (lo == 0 || tx.map_index(lo) == Some(lo));
                    !pinned_ok && overflows(hi)
                };
                range_hit
                    || (!rows
                        && (f.allows.keys().any(|&c| overflows(c))
                            || f.criteria.keys().any(|&c| overflows(c))
                            || f.date_groups.keys().any(|&c| overflows(c))
                            || f.color_filters.keys().any(|&c| overflows(c))
                            || f.multi_color_filters.keys().any(|&c| overflows(c))
                            || f.top_filters.keys().any(|&c| overflows(c))
                            || f.dynamic_filters.keys().any(|&c| overflows(c))))
            }),
            Self::ScenariosAndProtectedRanges => {
                sheet
                    .protected_ranges
                    .iter()
                    .any(|pr| pr.sqref.iter().any(|&sq| edge_pinned_rect_overflows(sq)))
                    || sheet.scenarios.iter().any(|sc| {
                        sc.cells
                            .iter()
                            .any(|&((r, c), _)| overflows(if rows { r } else { c }))
                    })
                    || sheet.scenario_settings.sqref.as_deref().is_some_and(|sq| {
                        crate::scenarios::sqref_rects(sq)
                            .into_iter()
                            .any(rect_overflows)
                    })
            }
            Self::LayoutAndPage => {
                let axis_hit = if rows {
                    axis_sizes_tail_overflows(&sheet.rows, tx, tail_start, last_valid)
                        || hidden_tail_overflows(&sheet.hidden_rows, tx, tail_start, last_valid)
                        || hidden_tail_overflows(
                            &sheet.hidden_rows_user,
                            tx,
                            tail_start,
                            last_valid,
                        )
                        || sheet.row_levels.keys().any(|&r| overflows(r))
                } else {
                    axis_sizes_tail_overflows(&sheet.cols, tx, tail_start, last_valid)
                        || hidden_tail_overflows(&sheet.hidden_cols, tx, tail_start, last_valid)
                        || sheet.col_levels.keys().any(|&c| overflows(c))
                };
                let freeze_hit = sheet.freeze.is_some_and(|(fr, fc)| {
                    let v = if rows { fr } else { fc };
                    match tx {
                        CoordTransform::AxisShift {
                            at,
                            n,
                            delete: false,
                            band: None,
                            ..
                        } => v > *at && v.checked_add(*n).is_none_or(|nv| nv >= limit),
                        CoordTransform::MultiInsert { positions, .. } => {
                            let added = positions.partition_point(|&at| at < v) as u32;
                            v.checked_add(added).is_none_or(|nv| nv >= limit)
                        }
                        _ => false,
                    }
                });
                let drawings_hit = sheet.pictures.iter().any(|p| rect_overflows(p.rect))
                    || sheet.textboxes.iter().any(|tb| {
                        let (a, b) = if rows {
                            (tb.from.2, tb.to.2)
                        } else {
                            (tb.from.0, tb.to.0)
                        };
                        overflows(a) || overflows(b)
                    });
                let page_hit = sheet.page.print_area.is_some_and(edge_pinned_rect_overflows)
                    || if rows {
                        sheet
                            .page
                            .title_rows
                            .is_some_and(|(a, b)| overflows(a.max(b)))
                            || sheet.page.row_breaks.iter().any(|&b| overflows(b))
                    } else {
                        sheet
                            .page
                            .title_cols
                            .is_some_and(|(a, b)| overflows(a.max(b)))
                            || sheet.page.col_breaks.iter().any(|&b| overflows(b))
                    };
                axis_hit || freeze_hit || drawings_hit || page_hit
            }
            Self::DefinedNames | Self::ExternalSources | Self::Pivots => false,
        }
    }

    /// Run complete preflight across geometry bounds and every [`CoordParticipant`].
    pub fn preflight_all(wb: &Workbook, tx: &CoordTransform) -> Result<(), CellShiftConflict> {
        let sheet_idx = tx.target_sheet();
        if wb.sheets.get(sheet_idx).is_none() {
            return Err(CellShiftConflict::InvalidTarget);
        }
        let limit = tx.axis_limit();
        match tx {
            CoordTransform::AxisShift {
                band: Some(_), ..
            } => {
                let Some(op) = tx.as_cell_shift() else {
                    return Err(CellShiftConflict::InvalidTarget);
                };
                if op.count() == 0 {
                    return Err(CellShiftConflict::InvalidTarget);
                }
                for participant in Self::CELL_SHIFT_PREFLIGHT_ORDER {
                    participant.preflight(wb, tx)?;
                }
                Ok(())
            }
            CoordTransform::AxisShift {
                at,
                n,
                delete,
                band: None,
                axis,
                ..
            } => {
                if *at >= limit {
                    return Err(CellShiftConflict::InvalidTarget);
                }
                if *delete && *axis == crate::refs::Axis::Col && *n > 0 {
                    // Only the union of the two sets of rows is persisted. If
                    // deleting an active table criterion could unhide rows, we
                    // cannot infer which of them the Advanced Filter also hid.
                    let sh = wb.sheet(sheet_idx);
                    let end = at.saturating_add(*n).min(limit);
                    if sh.ordinary_filter().is_none() && !sh.hidden_rows.is_empty()
                        && sh.filters().any(|f| {
                            let cols = (*at).max(f.range.1)..end.min(f.range.3.saturating_add(1));
                            cols.into_iter().any(|col| f.has_col(col))
                        })
                    {
                        let table_rows = wb.filtered_rows_for_sheet(sheet_idx);
                        if !table_rows.is_empty() && table_rows != sh.hidden_rows {
                            return Err(CellShiftConflict::CombinedFilters);
                        }
                    }
                }
                if !*delete {
                    if *n > limit - *at {
                        return Err(CellShiftConflict::Overflow);
                    }
                    if *n > 0 {
                        for participant in Self::ALL {
                            participant.preflight(wb, tx)?;
                        }
                    }
                }
                Ok(())
            }
            CoordTransform::AxisPermute { from, n, at, .. } => {
                if *n == 0 || *from == *at {
                    return Err(CellShiftConflict::InvalidTarget);
                }
                let Some(from_end) = from.checked_add(*n) else {
                    return Err(CellShiftConflict::Overflow);
                };
                let Some(at_end) = at.checked_add(*n) else {
                    return Err(CellShiftConflict::Overflow);
                };
                if from_end > limit || at_end > limit {
                    return Err(CellShiftConflict::Overflow);
                }
                wb.sheets.get(sheet_idx).map_or(Ok(()), |sheet| {
                    crate::structural::preflight_moved_merges(sheet, tx.axis(), *from, *n, *at)
                })
            }
            CoordTransform::MultiInsert {
                sheet_idx,
                axis,
                positions,
            } => {
                if positions.len() >= limit as usize {
                    return Err(CellShiftConflict::Overflow);
                }
                if positions.iter().any(|&p| p >= limit) {
                    return Err(CellShiftConflict::InvalidTarget);
                }
                if positions.is_empty() {
                    return Ok(());
                }
                let sorted_tx;
                let effective = if positions.windows(2).all(|w| w[0] <= w[1]) {
                    tx
                } else {
                    sorted_tx = CoordTransform::from_multi_insert(*sheet_idx, *axis, positions.clone());
                    &sorted_tx
                };
                if let CoordTransform::MultiInsert { positions: sorted, .. } = effective
                    && sorted
                        .iter()
                        .enumerate()
                        .any(|(i, &p)| u64::from(p) + i as u64 >= u64::from(limit))
                {
                    return Err(CellShiftConflict::Overflow);
                }
                for participant in Self::ALL {
                    participant.preflight(wb, effective)?;
                }
                Ok(())
            }
        }
    }

    /// Run object-level preflight (all non-overflow, non-merge participants) for `CellShift`.
    pub(crate) fn preflight_cell_shift_objects(
        wb: &Workbook,
        sheet_idx: usize,
        op: &CellShift,
    ) -> Result<(), CellShiftConflict> {
        if wb.sheets.get(sheet_idx).is_none() || op.count() == 0 {
            return Err(CellShiftConflict::InvalidTarget);
        }
        let tx = CoordTransform::from_cell_shift(sheet_idx, op);
        for participant in Self::CELL_SHIFT_PREFLIGHT_ORDER {
            if matches!(participant, Self::CellsAndStyles | Self::Merges) {
                continue;
            }
            participant.preflight(wb, &tx)?;
        }
        Ok(())
    }

    /// Run merge-only preflight for `CellShift`.
    pub(crate) fn preflight_cell_shift_merges(
        sheet: &Sheet,
        op: &CellShift,
    ) -> Result<(), CellShiftConflict> {
        preflight_merges_for_shift(sheet, op)
    }

    /// Apply this participant's workbook-level reference rewrite step.
    pub(crate) fn apply_workbook_refs(
        self,
        wb: &mut Workbook,
        tx: &CoordTransform,
        ctx: &WorkbookRefCtx,
    ) {
        match self {
            Self::ExternalSources => {
                crate::external::remap_sources(
                    wb,
                    ctx.sheet_idx,
                    tx.axis(),
                    tx.band(),
                    |lo, hi| tx.map_range(lo, hi),
                );
            }
            Self::RichAndHyperlinks => {
                if ctx.is_band {
                    let target = &mut wb.sheets[ctx.sheet_idx];
                    crate::transform::rewrite_target_hyperlink_locations(target, tx);
                }
                for (si, sheet) in wb.sheets.iter_mut().enumerate() {
                    if si != ctx.sheet_idx {
                        crate::transform::rewrite_foreign_hyperlink_locations(
                            sheet,
                            &ctx.target_name,
                            tx,
                        );
                    }
                }
            }
            Self::CellsAndStyles => {
                for sheet in &mut wb.sheets {
                    tx.rewrite_sheet_cell_formulas_for_source(
                        sheet, &ctx.target_name, wb.biff8_source.is_some(),
                    );
                }
            }
            Self::ConditionalAndValidation => {
                for sheet in &mut wb.sheets {
                    tx.rewrite_sheet_cf_dv(sheet, &ctx.target_name);
                }
            }
            Self::Charts => {
                for sheet in &mut wb.sheets {
                    let own_name = sheet.name.clone();
                    for ch in sheet.charts.iter_mut() {
                        if ch.rewrite_with_transform(tx, &ctx.target_name, &own_name) {
                            sheet.charts_dirty = true;
                        }
                    }
                    for tb in sheet.textboxes.iter_mut() {
                        if tb.rewrite_textlink(|r| tx.rewrite_formula(r, &ctx.target_name, &own_name))
                        {
                            sheet.textboxes_dirty = true;
                        }
                    }
                }
            }
            Self::Sparklines => {
                if ctx.is_band {
                    tx.remap_band_sparklines(wb, ctx.sheet_idx, &ctx.target_name);
                } else {
                    for sheet in &mut wb.sheets {
                        tx.remap_sheet_qualified_sparklines(sheet, &ctx.target_name);
                    }
                }
            }
            Self::DefinedNames => {
                for (_, scope, text) in &mut wb.names {
                    let own_name = scope
                        .and_then(|i| wb.sheets.get(i))
                        .map(|s| s.name.as_str())
                        .unwrap_or("");
                    let rewritten = tx.rewrite_formula(text, &ctx.target_name, own_name);
                    if rewritten != *text {
                        *text = rewritten;
                        wb.names_dirty = true;
                    }
                }
            }
            Self::Pivots => {
                if !ctx.is_band {
                    tx.record_pivot_shifts(wb, &ctx.target_name);
                    tx.remap_pivots(wb, ctx.sheet_idx, ctx.target_sid, &ctx.target_name);
                }
            }
            Self::CellNotesAndThreads
            | Self::Merges
            | Self::IgnoredErrors
            | Self::Tables
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => {}
        }
    }

    /// Dispatch workbook-level reference updates across all participants.
    pub(crate) fn apply_all_workbook_refs(wb: &mut Workbook, tx: &CoordTransform) {
        if tx.is_noop() {
            return;
        }
        let sheet_idx = tx.target_sheet();
        let Some(target_name) = wb.sheets.get(sheet_idx).map(|s| s.name.clone()) else {
            return;
        };
        let target_sid = wb.sheets[sheet_idx].identity;
        let ctx = WorkbookRefCtx {
            sheet_idx,
            target_name,
            target_sid,
            is_band: tx.band().is_some(),
        };
        wb.bump_coord_epoch();
        if !wb.sources.is_empty() {
            crate::external::project_links_before_rewrite(wb, tx);
        }
        for participant in Self::ALL {
            if participant.participates_in_workbook_refs() {
                participant.apply_workbook_refs(wb, tx, &ctx);
            }
        }
    }

    /// Whether this participant currently has metadata that a partial `CellShift`
    /// could mutate, requiring a `StructureSnapshot` before applying the shift.
    pub fn has_cell_shift_metadata(self, wb: &Workbook, target_sheet: usize) -> bool {
        let Some(target) = wb.sheets.get(target_sheet) else {
            return false;
        };
        match self {
            Self::CellNotesAndThreads => !target.notes.is_empty() || !target.threads.is_empty(),
            Self::RichAndHyperlinks => {
                !target.rich.is_empty()
                    || !target.rich_vm.is_empty()
                    || wb.sheets.iter().any(|sh| !sh.hyperlinks.is_empty())
            }
            Self::Merges => !target.merges.is_empty(),
            Self::IgnoredErrors => !target.ignored_errors.is_empty(),
            Self::ConditionalAndValidation => wb.sheets.iter().any(|sh| {
                !sh.cf.blocks.is_empty()
                    || !sh.dv.is_empty()
                    || sh.tables.iter().any(|t| !t.calculated_columns.is_empty())
            }),
            Self::Charts => wb.sheets.iter().any(|sh| {
                !sh.charts.is_empty() || sh.textboxes.iter().any(|tb| !tb.textlink.is_empty())
            }),
            Self::Sparklines => wb.sheets.iter().any(|sh| !sh.sparklines.is_empty()),
            Self::DefinedNames => !wb.names.is_empty(),
            Self::ExternalSources => !wb.sources.is_empty(),
            Self::CellsAndStyles
            | Self::Tables
            | Self::Pivots
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => false,
        }
    }

    /// True if any metadata-tracking participant has state on `wb`.
    pub fn any_cell_shift_metadata(wb: &Workbook, target_sheet: usize) -> bool {
        wb.sheets.get(target_sheet).is_some()
            && Self::ALL
                .iter()
                .any(|p| p.tracks_cell_shift_metadata() && p.has_cell_shift_metadata(wb, target_sheet))
    }

    /// Whether this participant's metadata actually changed during a `CellShift`.
    pub(crate) fn cell_shift_metadata_changed(self, view: &CellShiftMetaDiffView<'_>) -> bool {
        match self {
            Self::CellNotesAndThreads => {
                view.target_before.notes != view.target_after.notes
                    || view.target_before.threads != view.target_after.threads
            }
            Self::RichAndHyperlinks => {
                view.target_before.rich != view.target_after.rich
                    || view.target_before.rich_vm != view.target_after.rich_vm
                    || view.target_before.hyperlinks != view.target_after.hyperlinks
                    || view.foreign_hyperlinks_changed
            }
            Self::Merges => view.target_before.merges != view.target_after.merges,
            Self::IgnoredErrors => {
                view.target_before.ignored_errors != view.target_after.ignored_errors
            }
            Self::ConditionalAndValidation => {
                view.target_before.cf != view.target_after.cf
                    || view.target_before.dv != view.target_after.dv
                    || view.target_before.tables != view.target_after.tables
                    || view.foreign_cf_changed
                    || view.foreign_dv_changed
                    || view.foreign_tables_changed
            }
            Self::Charts => {
                !chart_refs_match(&view.target_before.charts, &view.target_after.charts, false)
                    || view.foreign_charts_changed
                    || !textbox_links_match(
                        &view.target_before.textboxes,
                        &view.target_after.textboxes,
                    )
                    || view.foreign_textboxes_changed
            }
            Self::Sparklines => {
                view.target_before.sparklines != view.target_after.sparklines
                    || view.foreign_sparklines_changed
            }
            Self::DefinedNames => view.names_before != view.wb_after.names.as_slice(),
            Self::ExternalSources => view.sources_before != view.wb_after.sources.as_slice(),
            Self::CellsAndStyles
            | Self::Tables
            | Self::Pivots
            | Self::ArraysAndSpills
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => false,
        }
    }

    /// True if any metadata-tracking participant changed during a `CellShift`.
    pub(crate) fn any_cell_shift_metadata_changed(view: &CellShiftMetaDiffView<'_>) -> bool {
        Self::ALL
            .iter()
            .any(|p| p.tracks_cell_shift_metadata() && p.cell_shift_metadata_changed(view))
    }

    /// Clone a single participant's sheet-level state into a `CellShiftPatch::prepare`
    /// dry-run sheet copy, keeping `prepare` strictly synchronized with `CoordParticipant::ALL`.
    pub(crate) fn clone_sheet_for_cell_shift_dry_run(
        self,
        src: &Sheet,
        dst: &mut Sheet,
        is_target: bool,
    ) {
        match self {
            // `search_snapshot()` already shares cells, styles, row_styles, col_styles.
            Self::CellsAndStyles => {
                if is_target {
                    dst.declared_dynamic_formulas = src.declared_dynamic_formulas.clone();
                }
            }
            Self::CellNotesAndThreads => {
                if is_target {
                    dst.notes = src.notes.clone();
                    dst.threads = src.threads.clone();
                }
            }
            Self::RichAndHyperlinks => {
                if is_target {
                    dst.rich = src.rich.clone();
                }
                dst.hyperlinks = src.hyperlinks.clone();
            }
            Self::Merges => {
                if is_target {
                    dst.merges = src.merges.clone();
                }
            }
            Self::ConditionalAndValidation => {
                dst.cf = src.cf.clone();
                dst.dv = src.dv.clone();
            }
            Self::Charts => {
                dst.charts = src.charts.clone();
                if src.textboxes.iter().any(|tb| !tb.textlink.is_empty()) {
                    dst.textboxes = src.textboxes.clone();
                }
            }
            Self::Sparklines => {
                dst.sparklines = src.sparklines.clone();
            }
            Self::IgnoredErrors => {
                if is_target {
                    dst.ignored_errors = src.ignored_errors.clone();
                }
            }
            Self::ArraysAndSpills => {
                if is_target {
                    dst.spilled = src.spilled.clone();
                }
            }
            Self::Tables => {
                dst.tables = src.tables.clone();
            }
            Self::DefinedNames
            | Self::ExternalSources
            | Self::Pivots
            | Self::AutoFilter
            | Self::ScenariosAndProtectedRanges
            | Self::LayoutAndPage => {}
        }
    }

    /// Build a lightweight CoW workbook clone containing every participant needed
    /// to dry-run `CellShift::apply` inside `CellShiftPatch::prepare`.
    pub(crate) fn clone_workbook_for_cell_shift_dry_run(
        wb: &Workbook,
        target_sheet: usize,
    ) -> Workbook {
        Workbook {
            styles: wb.styles.clone(),
            names: wb.names.clone(),
            sources: wb.sources.clone(),
            sheets: wb
                .sheets
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let mut copy = s.search_snapshot();
                    let is_target = i == target_sheet;
                    for participant in Self::ALL {
                        participant.clone_sheet_for_cell_shift_dry_run(s, &mut copy, is_target);
                    }
                    copy
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// Return the smallest 0-based coordinate along `tx.axis()` whose mapped
/// destination would leave the grid (`>= MAX_ROWS` / `>= MAX_COLS`) under a
/// whole-axis non-deleting insert (`AxisShift { band: None, delete: false }`
/// or `MultiInsert`).
fn insert_tail_start(tx: &CoordTransform) -> Option<u32> {
    let limit = tx.axis_limit();
    match tx {
        CoordTransform::AxisShift {
            at,
            n,
            delete: false,
            band: None,
            ..
        } => {
            if *n == 0 || *at >= limit {
                return None;
            }
            if *n >= limit - *at {
                return Some(*at);
            }
            Some((limit - *n).max(*at))
        }
        CoordTransform::MultiInsert { positions, .. } => {
            if positions.is_empty() {
                return None;
            }
            let (mut lo, mut hi) = (0u32, limit);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if tx.map_index(mid).is_none() {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            (lo < limit).then_some(lo)
        }
        _ => None,
    }
}

/// Return the smallest pre-image coordinate for `[tail_start, limit)` when NO
/// newly inserted blank lands inside `[tail_start, limit)`.
fn uniform_tail_pre_start(tx: &CoordTransform, tail_start: u32) -> Option<u32> {
    match tx {
        CoordTransform::AxisShift {
            at,
            n,
            delete: false,
            band: None,
            ..
        } => {
            if u64::from(*at) + u64::from(*n) <= u64::from(tail_start) {
                tail_start.checked_sub(*n)
            } else {
                None
            }
        }
        CoordTransform::MultiInsert { positions, .. } => {
            let last_p = *positions.last()?;
            let k = u32::try_from(positions.len()).ok()?;
            let last_inserted = u64::from(last_p) + u64::from(k - 1);
            if last_inserted < u64::from(tail_start) {
                tail_start.checked_sub(k)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Inverse of `tx.map_index` for non-deleting whole-axis inserts: returns
/// `Some(src)` iff `tx.map_index(src) == Some(pos)`, or `None` if `pos` is a
/// newly inserted blank slot.
fn insert_pre_image(tx: &CoordTransform, pos: u32) -> Option<u32> {
    match tx {
        CoordTransform::AxisShift {
            at,
            n,
            delete: false,
            band: None,
            ..
        } => {
            if pos < *at {
                Some(pos)
            } else if u64::from(pos) >= u64::from(*at) + u64::from(*n) {
                Some(pos - *n)
            } else {
                None
            }
        }
        CoordTransform::MultiInsert { positions, .. } => {
            let (mut lo, mut hi) = (0u32, pos);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let mapped = u64::from(mid) + positions.partition_point(|&p| p <= mid) as u64;
                if mapped < u64::from(pos) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            (tx.map_index(lo) == Some(pos)).then_some(lo)
        }
        _ => None,
    }
}

/// Slab-level tail style overflow check: inspects `StyleColumn::Uniform` runs in O(1)
/// instead of decompressing `1,048,576 * n` cells.
fn cell_styles_tail_overflows(
    sheet: &Sheet,
    tx: &CoordTransform,
    rows: bool,
    tail_start: u32,
    last_valid: u32,
) -> bool {
    if sheet.styles.is_empty() {
        return false;
    }
    let tail_rect = if rows {
        (tail_start, 0, last_valid, crate::sync::MAX_COLS - 1)
    } else {
        (0, tail_start, crate::sync::MAX_ROWS - 1, last_valid)
    };
    let mut hit = false;
    if !rows {
        let mut pre_cache: Option<(u32, Option<u32>)> = None;
        let row_styles_empty = sheet.row_styles.is_empty();
        let mut ok_pages = std::collections::HashSet::<usize>::new();
        let p1 = tail_rect.0 / crate::store::PAGE_ROWS;
        let p2 = tail_rect.2 / crate::store::PAGE_ROWS;
        for (pi, page) in sheet.styles.iter_pages_in(p1, p2) {
            let page_ptr = std::sync::Arc::as_ptr(page) as usize;
            if row_styles_empty && ok_pages.contains(&page_ptr) {
                continue;
            }
            let base = pi * crate::store::PAGE_ROWS;
            for col in page.iter_nonempty_cols(tail_rect.1, tail_rect.3) {
                let Some(slab) = page.get_col(col) else {
                    continue;
                };
                let pre = match pre_cache {
                    Some((c, p)) if c == col => p,
                    _ => {
                        let p = insert_pre_image(tx, col);
                        pre_cache = Some((col, p));
                        p
                    }
                };
                match slab.as_ref() {
                    crate::store::StyleColumn::Uniform(sid) => {
                        let ok = match pre {
                            Some(src_col) => {
                                sheet.is_col_rect_uniform_style(base, base + crate::store::PAGE_ROWS - 1, src_col, *sid)
                            }
                            None => {
                                if row_styles_empty {
                                    *sid == 0
                                } else {
                                    let mut covered = base;
                                    let end = base + crate::store::PAGE_ROWS - 1;
                                    let mut all_match = true;
                                    for sp in sheet.row_styles.spans_in_range(base, end) {
                                        if sp.start > covered && *sid != 0 {
                                            all_match = false;
                                            break;
                                        }
                                        if sp.style_id != *sid {
                                            all_match = false;
                                            break;
                                        }
                                        if sp.end >= end {
                                            covered = end.saturating_add(1);
                                            break;
                                        }
                                        covered = sp.end + 1;
                                    }
                                    if all_match && covered <= end && *sid != 0 {
                                        all_match = false;
                                    }
                                    all_match
                                }
                            }
                        };
                        if !ok {
                            return true;
                        }
                    }
                    sparse => {
                        for (k, &sid) in sparse.iter_entries_in(pi, col, 0, crate::store::PAGE_ROWS - 1) {
                            let after_sid = match pre {
                                Some(src_col) => sheet.style_of(k.row, src_col),
                                None => sheet.row_styles.get(&k.row).copied().unwrap_or(0),
                            };
                            if sid != after_sid {
                                return true;
                            }
                        }
                    }
                }
            }
            if row_styles_empty {
                ok_pages.insert(page_ptr);
            }
        }
        return false;
    }

    sheet.styles.visit_rect_style_runs(tail_rect, |col, r1, r2, sid| {
        if r1 == r2 {
            let after_sid = match insert_pre_image(tx, r1) {
                Some(src) => sheet.style_of(src, col),
                None => sheet.col_styles.get(&col).copied().unwrap_or(0),
            };
            if sid != after_sid {
                hit = true;
                return std::ops::ControlFlow::Break(());
            }
            return std::ops::ControlFlow::Continue(());
        }
        if let CoordTransform::AxisShift {
            at,
            n,
            delete: false,
            band: None,
            ..
        } = tx
        {
            let blank_end = at.saturating_add(*n);
            let col_default = sheet.col_styles.get(&col).copied().unwrap_or(0);
            // Sub-run 1: rows < at (unshifted; never happens when at <= tail_start, handled cleanly anyway)
            if r1 < *at {
                let s_hi = r2.min(at - 1);
                if !sheet.is_col_rect_uniform_style(r1, s_hi, col, sid) {
                    hit = true;
                    return std::ops::ControlFlow::Break(());
                }
            }
            // Sub-run 2: newly inserted blank slots [at .. at + n)
            let b_lo = r1.max(*at);
            let b_hi = r2.min(blank_end.saturating_sub(1));
            if b_lo <= b_hi && blank_end > *at && sid != col_default {
                hit = true;
                return std::ops::ControlFlow::Break(());
            }
            // Sub-run 3: shifted rows >= at + n
            let sh_lo = r1.max(blank_end);
            if sh_lo <= r2 {
                if !sheet.is_col_rect_uniform_style(sh_lo - *n, r2 - *n, col, sid) {
                    hit = true;
                    return std::ops::ControlFlow::Break(());
                }
            }
            return std::ops::ControlFlow::Continue(());
        }
        // MultiInsert fallback (small segment count per 256-row run)
        for r in r1..=r2 {
            let after_sid = match insert_pre_image(tx, r) {
                Some(src) => sheet.style_of(src, col),
                None => sheet.col_styles.get(&col).copied().unwrap_or(0),
            };
            if sid != after_sid {
                hit = true;
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    hit
}

fn axis_styles_tail_overflows(
    styles: &crate::layout::AxisStyles,
    tx: &CoordTransform,
    tail_start: u32,
    last_valid: u32,
) -> bool {
    let Some(last) = styles.spans().last() else {
        return false;
    };
    if last.end < tail_start {
        return false;
    }
    !(last.end == last_valid
        && uniform_tail_pre_start(tx, tail_start).is_some_and(|pre| last.start <= pre))
}

fn axis_sizes_tail_overflows(
    axis: &crate::layout::Axis,
    tx: &CoordTransform,
    tail_start: u32,
    last_valid: u32,
) -> bool {
    let Some(last) = axis.spans().last() else {
        return false;
    };
    if last.end < tail_start {
        return false;
    }
    !(last.end == last_valid
        && uniform_tail_pre_start(tx, tail_start).is_some_and(|pre| last.start <= pre))
}

fn hidden_tail_overflows(
    hidden: &crate::layout::HiddenIndices,
    tx: &CoordTransform,
    tail_start: u32,
    last_valid: u32,
) -> bool {
    let Some(&(lo, hi)) = hidden.intervals().last() else {
        return false;
    };
    if hi < tail_start {
        return false;
    }
    !(hi == last_valid
        && uniform_tail_pre_start(tx, tail_start).is_some_and(|pre| lo <= pre))
}

fn preflight_merges_for_shift(sheet: &Sheet, op: &CellShift) -> Result<(), CellShiftConflict> {
    let Some(ray) = op.moving_ray() else {
        return Err(CellShiftConflict::InvalidTarget);
    };
    let (r1, c1, r2, c2) = op.rect;
    for &raw in sheet.merges.iter() {
        let m = norm_rect(raw);
        if !rects_intersect(m, ray) {
            continue;
        }
        let supported = match op.direction {
            crate::cells::Shift::Vertical => {
                m.1 >= c1
                    && m.3 <= c2
                    && if op.insert {
                        m.0 >= r1
                    } else {
                        (m.0 >= r1 && m.2 <= r2) || m.0 > r2
                    }
            }
            crate::cells::Shift::Horizontal => {
                m.0 >= r1
                    && m.2 <= r2
                    && if op.insert {
                        m.1 >= c1
                    } else {
                        (m.1 >= c1 && m.3 <= c2) || m.1 > c2
                    }
            }
        };
        if !supported {
            return Err(CellShiftConflict::PartialMerge);
        }
    }
    Ok(())
}

fn preflight_hyperlinks_for_shift(
    sheet: &Sheet,
    op: &CellShift,
    ray: (u32, u32, u32, u32),
) -> Result<(), CellShiftConflict> {
    let (r1, c1, r2, c2) = op.rect;
    for (&(hr, hc), link) in sheet.hyperlinks.iter() {
        if link.span == (0, 0) {
            continue;
        }
        let rect = (
            hr,
            hc,
            hr.saturating_add(link.span.0),
            hc.saturating_add(link.span.1),
        );
        if !rects_intersect(rect, ray) {
            continue;
        }
        let supported = match op.direction {
            crate::cells::Shift::Vertical => {
                rect.1 >= c1
                    && rect.3 <= c2
                    && if op.insert {
                        rect.0 >= r1
                    } else {
                        (rect.0 >= r1 && rect.2 <= r2) || rect.0 > r2
                    }
            }
            crate::cells::Shift::Horizontal => {
                rect.0 >= r1
                    && rect.2 <= r2
                    && if op.insert {
                        rect.1 >= c1
                    } else {
                        (rect.1 >= c1 && rect.3 <= c2) || rect.1 > c2
                    }
            }
        };
        if !supported {
            return Err(CellShiftConflict::PartialHyperlink);
        }
    }
    Ok(())
}

fn preflight_sparklines_for_shift(
    wb: &Workbook,
    sheet_idx: usize,
    op: &CellShift,
    tx: &CoordTransform,
    ray: (u32, u32, u32, u32),
) -> Result<(), CellShiftConflict> {
    let target_name = wb.sheets[sheet_idx].name.as_str();
    let band = tx.band();
    for (si, sh) in wb.sheets.iter().enumerate() {
        for sp in &sh.sparklines {
            // 1. Target-sheet anchor check: insert overflow fails with Overflow;
            //    delete of anchor drops the sparkline cleanly (skip data-rect check).
            if si == sheet_idx && point_in_rect((sp.r, sp.c), ray) {
                if op.insert {
                    if tx.map_cell(sp.r, sp.c).is_none() {
                        return Err(CellShiftConflict::Overflow);
                    }
                } else if tx.map_cell(sp.r, sp.c).is_none() {
                    continue;
                }
            }

            // 2. Data-rect check for same-sheet and cross-sheet sparklines targeting `sheet_idx`.
            let targets_sheet = (si == sheet_idx && sp.source_sheet.is_none())
                || sp
                    .source_sheet
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target_name));
            if !targets_sheet {
                continue;
            }
            let rect = norm_rect(sp.rect);
            if !rects_intersect(rect, ray) {
                continue;
            }
            if tx.map_rect(rect).is_none() {
                // Distinguish clean grid overflow of a wholly-in-band rect on insert
                // from a partial band-straddle / split / emptied data range.
                let wholly_in_band = band.is_some_and(|(lo, hi)| match tx.axis() {
                    crate::refs::Axis::Row => rect.1 >= lo && rect.3 <= hi,
                    crate::refs::Axis::Col => rect.0 >= lo && rect.2 <= hi,
                });
                if op.insert && wholly_in_band {
                    return Err(CellShiftConflict::Overflow);
                }
                return Err(CellShiftConflict::Sparkline);
            }
        }
    }
    Ok(())
}
