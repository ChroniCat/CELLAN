//! Unified coordinate transformation engine (`CoordTransform`), compile-time
//! exhaustive field-coverage guards for `Sheet` and `Workbook`, and the single
//! authoritative workbook reference/subsystem dispatcher.
//!
//! All four coordinate-mutating operations route through this module:
//! - Whole-axis structural insert/delete (`Structural` -> `AxisShift { band: None }`)
//! - Partial band cell shift (`CellShift` -> `AxisShift { band: Some((lo, hi)) }`)
//! - Contiguous axis block move (`move_rows_wb` / `move_cols_wb` -> `AxisPermute`)
//! - Batch sorted insertions (`insert_subtotal_rows` -> `MultiInsert`)

use crate::model::{Sheet, Workbook};
use crate::refs::{Axis, AxisMove, MappedShift, Shift, permute_index};
use crate::structural::{CellShift, CellShiftConflict, Structural};

pub use crate::participant::{CellShiftMode, CoordParticipant};

/// Compile-time classification of every field on `Sheet` and `Workbook`.
///
/// Used exclusively by `verify_sheet_field_coverage` and
/// `verify_workbook_field_coverage` (which destructure every field with NO `..`
/// wildcard) so adding any new field to `Sheet` or `Workbook` without declaring
/// its coordinate policy fails compilation immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldCoordPolicy {
    /// Holds grid coordinates or cell/range references and MUST participate in
    /// unified coordinate transformation (or explicit `CellShift` preflight guards).
    CoordBound,
    /// Derived cache, dirty flag, revision counter, or save journal maintained
    /// alongside mutations rather than independently coordinate-transformed.
    DerivedOrDirty,
    /// Identity, view setting, protection password, or workbook option carrying
    /// no grid coordinates.
    CoordFree,
}

#[inline]
fn assert_field_policy<T>(_field: &T, _policy: FieldCoordPolicy) {}

#[inline]
fn assert_field_participant<T>(_field: &T, _participant: CoordParticipant) {}

/// Compile-time exhaustive field-coverage guard for `crate::model::Sheet`.
/// Adding a field to `Sheet` without classifying it here is a hard compile error.
#[allow(dead_code)]
pub(crate) fn verify_sheet_field_coverage(sheet: &Sheet) {
    let Sheet {
        // ---- CoordFree: identity, view settings & non-coordinate flags ----
        name,
        identity,
        biff8_origin,
        biff8_imports,
        audit_sheet_idx,
        source_part,
        source_needs_dom_repair,
        loading,
        outline_summary_below,
        outline_summary_right,
        outline_symbols,
        tab_color,
        protection,
        hidden,
        very_hidden,
        zoom_scale,
        show_gridlines,
        show_headings,
        open_active_cell,
        open_top_left,
        in_place_advanced_filter,

        // ---- DerivedOrDirty: caches, revisions, dirty flags & save journals ----
        shared_lookup,
        saved_cells,
        source_cells,
        display_style_revision,
        displayed_precision_rev,
        coordinate_revision,
        reconciliation,
        formula_revision,
        removed_spill_requires_recalc,
        spill_tail_overwritten,
        cleared,
        pictures_dirty,
        edited,
        styles_dirty,
        style_edits,
        col_styles_dirty,
        row_styles_dirty,
        merges_dirty,
        cf_dirty,
        dv_dirty,
        notes_dirty,
        threads_dirty,
        freeze_dirty,
        layout_dirty,
        scenarios_dirty,
        ignored_errors_dirty,
        outline_pr_dirty,
        filter_dirty,
        page_dirty,
        charts_dirty,
        deleted_charts,
        tab_color_dirty,
        tables_dirty,
        protect_dirty,
        protected_ranges_dirty,
        rich_dirty,
        biff8_source_rich,
        hyperlinks_dirty,
        sparklines_dirty,
        textboxes_dirty,
        foreign_anchors_dirty,
        hidden_dirty,
        view_dirty,

        // ---- CoordBound: coordinate-bearing storage, metadata & references ----
        cells,
        spilled,
        spill_shapes,
        declared_dynamic_formulas,
        arrays,
        tables,
        pictures,
        merges,
        cols,
        rows,
        auto_row_heights,
        styles,
        col_styles,
        row_styles,
        cf,
        dv,
        notes,
        threads,
        freeze,
        filter,
        hidden_rows,
        hidden_rows_user,
        hidden_cols,
        scenarios,
        scenario_settings,
        ignored_errors,
        row_levels,
        col_levels,
        page,
        charts,
        protected_ranges,
        rich,
        rich_vm,
        native_images: _, // 引用到内容的字典，坐标只属于 rich_vm。
        overwritten_vm: _, // dropped by `coordinates_shifted`
        hyperlinks,
        sparklines,
        textboxes,
        display_shapes,
        foreign_anchors,
        link_projections,
    } = sheet;

    // CoordFree
    assert_field_policy(name, FieldCoordPolicy::CoordFree);
    assert_field_policy(identity, FieldCoordPolicy::CoordFree);
    assert_field_policy(biff8_origin, FieldCoordPolicy::CoordFree);
    assert_field_policy(biff8_imports, FieldCoordPolicy::CoordFree);
    assert_field_policy(audit_sheet_idx, FieldCoordPolicy::CoordFree);
    assert_field_policy(source_part, FieldCoordPolicy::CoordFree);
    assert_field_policy(source_needs_dom_repair, FieldCoordPolicy::CoordFree);
    assert_field_policy(loading, FieldCoordPolicy::CoordFree);
    assert_field_policy(outline_summary_below, FieldCoordPolicy::CoordFree);
    assert_field_policy(outline_summary_right, FieldCoordPolicy::CoordFree);
    assert_field_policy(outline_symbols, FieldCoordPolicy::CoordFree);
    assert_field_policy(tab_color, FieldCoordPolicy::CoordFree);
    assert_field_policy(protection, FieldCoordPolicy::CoordFree);
    assert_field_policy(hidden, FieldCoordPolicy::CoordFree);
    assert_field_policy(very_hidden, FieldCoordPolicy::CoordFree);
    assert_field_policy(zoom_scale, FieldCoordPolicy::CoordFree);
    assert_field_policy(show_gridlines, FieldCoordPolicy::CoordFree);
    assert_field_policy(show_headings, FieldCoordPolicy::CoordFree);
    assert_field_policy(in_place_advanced_filter, FieldCoordPolicy::CoordFree);
    assert_field_policy(open_active_cell, FieldCoordPolicy::CoordFree);
    assert_field_policy(open_top_left, FieldCoordPolicy::CoordFree);

    // DerivedOrDirty
    assert_field_policy(shared_lookup, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(saved_cells, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(source_cells, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(display_style_revision, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(displayed_precision_rev, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(coordinate_revision, FieldCoordPolicy::DerivedOrDirty);
    // Never transform session-only ownership. coordinates_shifted retires it.
    assert_field_policy(reconciliation, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(formula_revision, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(removed_spill_requires_recalc, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(spill_tail_overwritten, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(cleared, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(pictures_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(edited, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(styles_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(style_edits, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(col_styles_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(row_styles_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(merges_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(cf_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(dv_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(notes_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(threads_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(freeze_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(layout_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(scenarios_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(ignored_errors_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(outline_pr_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(filter_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(page_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(charts_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(deleted_charts, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(tab_color_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(tables_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(protect_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(protected_ranges_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(rich_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(biff8_source_rich, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(hyperlinks_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(sparklines_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(textboxes_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(foreign_anchors_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(hidden_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(view_dirty, FieldCoordPolicy::DerivedOrDirty);

    // CoordBound (every coordinate-bound field explicitly bound to its CoordParticipant)
    assert_field_policy(cells, FieldCoordPolicy::CoordBound);
    assert_field_participant(cells, CoordParticipant::CellsAndStyles);
    assert_field_policy(spilled, FieldCoordPolicy::CoordBound);
    assert_field_participant(spilled, CoordParticipant::ArraysAndSpills);
    assert_field_policy(spill_shapes, FieldCoordPolicy::CoordBound);
    assert_field_participant(spill_shapes, CoordParticipant::ArraysAndSpills);
    assert_field_policy(declared_dynamic_formulas, FieldCoordPolicy::CoordBound);
    assert_field_participant(declared_dynamic_formulas, CoordParticipant::ArraysAndSpills);
    assert_field_policy(arrays, FieldCoordPolicy::CoordBound);
    assert_field_participant(arrays, CoordParticipant::ArraysAndSpills);
    assert_field_policy(tables, FieldCoordPolicy::CoordBound);
    assert_field_participant(tables, CoordParticipant::Tables);
    assert_field_policy(pictures, FieldCoordPolicy::CoordBound);
    assert_field_participant(pictures, CoordParticipant::LayoutAndPage);
    assert_field_policy(merges, FieldCoordPolicy::CoordBound);
    assert_field_participant(merges, CoordParticipant::Merges);
    assert_field_policy(cols, FieldCoordPolicy::CoordBound);
    assert_field_participant(cols, CoordParticipant::LayoutAndPage);
    assert_field_policy(rows, FieldCoordPolicy::CoordBound);
    assert_field_participant(rows, CoordParticipant::LayoutAndPage);
    assert_field_policy(auto_row_heights, FieldCoordPolicy::CoordBound);
    assert_field_participant(auto_row_heights, CoordParticipant::LayoutAndPage);
    assert_field_policy(styles, FieldCoordPolicy::CoordBound);
    assert_field_participant(styles, CoordParticipant::CellsAndStyles);
    assert_field_policy(col_styles, FieldCoordPolicy::CoordBound);
    assert_field_participant(col_styles, CoordParticipant::CellsAndStyles);
    assert_field_policy(row_styles, FieldCoordPolicy::CoordBound);
    assert_field_participant(row_styles, CoordParticipant::CellsAndStyles);
    assert_field_policy(cf, FieldCoordPolicy::CoordBound);
    assert_field_participant(cf, CoordParticipant::ConditionalAndValidation);
    assert_field_policy(dv, FieldCoordPolicy::CoordBound);
    assert_field_participant(dv, CoordParticipant::ConditionalAndValidation);
    assert_field_policy(notes, FieldCoordPolicy::CoordBound);
    assert_field_participant(notes, CoordParticipant::CellNotesAndThreads);
    assert_field_policy(threads, FieldCoordPolicy::CoordBound);
    assert_field_participant(threads, CoordParticipant::CellNotesAndThreads);
    assert_field_policy(freeze, FieldCoordPolicy::CoordBound);
    assert_field_participant(freeze, CoordParticipant::LayoutAndPage);
    assert_field_policy(filter, FieldCoordPolicy::CoordBound);
    assert_field_participant(filter, CoordParticipant::AutoFilter);
    assert_field_policy(hidden_rows, FieldCoordPolicy::CoordBound);
    assert_field_participant(hidden_rows, CoordParticipant::LayoutAndPage);
    assert_field_policy(hidden_rows_user, FieldCoordPolicy::CoordBound);
    assert_field_participant(hidden_rows_user, CoordParticipant::LayoutAndPage);
    assert_field_policy(hidden_cols, FieldCoordPolicy::CoordBound);
    assert_field_participant(hidden_cols, CoordParticipant::LayoutAndPage);
    assert_field_policy(scenarios, FieldCoordPolicy::CoordBound);
    assert_field_participant(scenarios, CoordParticipant::ScenariosAndProtectedRanges);
    assert_field_policy(scenario_settings, FieldCoordPolicy::CoordBound);
    assert_field_participant(scenario_settings, CoordParticipant::ScenariosAndProtectedRanges);
    assert_field_policy(ignored_errors, FieldCoordPolicy::CoordBound);
    assert_field_participant(ignored_errors, CoordParticipant::IgnoredErrors);
    assert_field_policy(row_levels, FieldCoordPolicy::CoordBound);
    assert_field_participant(row_levels, CoordParticipant::LayoutAndPage);
    assert_field_policy(col_levels, FieldCoordPolicy::CoordBound);
    assert_field_participant(col_levels, CoordParticipant::LayoutAndPage);
    assert_field_policy(page, FieldCoordPolicy::CoordBound);
    assert_field_participant(page, CoordParticipant::LayoutAndPage);
    assert_field_policy(charts, FieldCoordPolicy::CoordBound);
    assert_field_participant(charts, CoordParticipant::Charts);
    assert_field_policy(protected_ranges, FieldCoordPolicy::CoordBound);
    assert_field_participant(protected_ranges, CoordParticipant::ScenariosAndProtectedRanges);
    assert_field_policy(rich, FieldCoordPolicy::CoordBound);
    assert_field_participant(rich, CoordParticipant::RichAndHyperlinks);
    assert_field_policy(rich_vm, FieldCoordPolicy::CoordBound);
    assert_field_participant(rich_vm, CoordParticipant::CellsAndStyles);
    assert_field_policy(hyperlinks, FieldCoordPolicy::CoordBound);
    assert_field_participant(hyperlinks, CoordParticipant::RichAndHyperlinks);
    assert_field_policy(sparklines, FieldCoordPolicy::CoordBound);
    assert_field_participant(sparklines, CoordParticipant::Sparklines);
    assert_field_policy(textboxes, FieldCoordPolicy::CoordBound);
    assert_field_participant(textboxes, CoordParticipant::LayoutAndPage);
    assert_field_policy(display_shapes, FieldCoordPolicy::CoordBound);
    assert_field_participant(display_shapes, CoordParticipant::LayoutAndPage);
    assert_field_policy(foreign_anchors, FieldCoordPolicy::CoordBound);
    assert_field_participant(foreign_anchors, CoordParticipant::LayoutAndPage);
    assert_field_policy(link_projections, FieldCoordPolicy::CoordBound);
    assert_field_participant(link_projections, CoordParticipant::ExternalSources);
}

/// Compile-time exhaustive field-coverage guard for `crate::model::Workbook`.
/// Adding a field to `Workbook` without classifying it here is a hard compile error.
#[allow(dead_code)]
pub(crate) fn verify_workbook_field_coverage(wb: &Workbook) {
    let Workbook {
        // ---- CoordFree: package/path/calc/encryption/protection/audit ----
        load_incomplete,
        cell_images,
        cell_image_catalog,
        retired_cell_images,
        has_vba,
        links,
        pivot_cache_base,
        pivot_session,
        pivot_calc_fields,
        styles,
        path,
        draft_title,
        base_package,
        decrypted,
        date_system,
        compatibility_version,
        calc_manual,
        precision_as_displayed,
        calc_iterate,
        calc_max_iterations,
        calc_max_change,
        encryption,
        source_encryption,
        host_has_open_password,
        package_revision,
        xlsb_source,
        xlsb_baseline,
        biff8_source,
        biff8_unmodeled_objects,
        biff8_source_file_sharing,
        document_signature_source,
        office_source,
        file_sharing,
        protection,
        audit,
        active_sheet,

        // ---- DerivedOrDirty: dirty flags, recalc state & save journals ----
        biff8_row_ops,
        names_dirty,
        cell_images_dirty,
        save_compaction,
        dropped_pic_anchors,
        links_removed,
        committed_shifts,
        pivots_removed_parts,
        calc_pending,
        calc_pending_sheets,
        runtime_cycle_cells,
        runtime_cycle_cells_valid,
        recalc_cell_revs,
        protection_dirty,
        file_sharing_dirty,
        active_sheet_dirty,
        dirty,
        chart_edits,
        coord_epoch,

        // ---- CoordBound: coordinate-bearing workbook registries & sheets ----
        names,
        hidden_names,
        sources,
        pivot_shifts,
        pivots,
        external_pivots,
        retired_external_pivots,
        sheets,
    } = wb;

    // CoordFree
    assert_field_policy(load_incomplete, FieldCoordPolicy::CoordFree);
    assert_field_policy(cell_images, FieldCoordPolicy::CoordFree);
    assert_field_policy(cell_image_catalog, FieldCoordPolicy::CoordFree);
    assert_field_policy(retired_cell_images, FieldCoordPolicy::CoordFree);
    assert_field_policy(has_vba, FieldCoordPolicy::CoordFree);
    assert_field_policy(links, FieldCoordPolicy::CoordFree);
    assert_field_policy(pivot_cache_base, FieldCoordPolicy::CoordFree);
    assert_field_policy(pivot_session, FieldCoordPolicy::CoordFree);
    assert_field_policy(pivot_calc_fields, FieldCoordPolicy::CoordFree);
    assert_field_policy(styles, FieldCoordPolicy::CoordFree);
    assert_field_policy(path, FieldCoordPolicy::CoordFree);
    assert_field_policy(draft_title, FieldCoordPolicy::CoordFree);
    assert_field_policy(base_package, FieldCoordPolicy::CoordFree);
    assert_field_policy(decrypted, FieldCoordPolicy::CoordFree);
    assert_field_policy(date_system, FieldCoordPolicy::CoordFree);
    assert_field_policy(compatibility_version, FieldCoordPolicy::CoordFree);
    assert_field_policy(precision_as_displayed, FieldCoordPolicy::CoordFree);
    assert_field_policy(calc_manual, FieldCoordPolicy::CoordFree);
    assert_field_policy(calc_iterate, FieldCoordPolicy::CoordFree);
    assert_field_policy(calc_max_iterations, FieldCoordPolicy::CoordFree);
    assert_field_policy(calc_max_change, FieldCoordPolicy::CoordFree);
    assert_field_policy(encryption, FieldCoordPolicy::CoordFree);
    assert_field_policy(source_encryption, FieldCoordPolicy::CoordFree);
    assert_field_policy(host_has_open_password, FieldCoordPolicy::CoordFree);
    assert_field_policy(package_revision, FieldCoordPolicy::CoordFree);
    assert_field_policy(xlsb_source, FieldCoordPolicy::CoordFree);
    assert_field_policy(xlsb_baseline, FieldCoordPolicy::CoordFree);
    assert_field_policy(biff8_unmodeled_objects, FieldCoordPolicy::CoordFree);
    assert_field_policy(biff8_source_file_sharing, FieldCoordPolicy::CoordFree);
    assert_field_policy(biff8_source, FieldCoordPolicy::CoordFree);
    assert_field_policy(document_signature_source, FieldCoordPolicy::CoordFree);
    assert_field_policy(office_source, FieldCoordPolicy::CoordFree);
    assert_field_policy(file_sharing, FieldCoordPolicy::CoordFree);
    assert_field_policy(protection, FieldCoordPolicy::CoordFree);
    assert_field_policy(audit, FieldCoordPolicy::CoordFree);
    assert_field_policy(active_sheet, FieldCoordPolicy::CoordFree);

    // DerivedOrDirty
    assert_field_policy(biff8_row_ops, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(names_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(cell_images_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(save_compaction, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(dropped_pic_anchors, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(links_removed, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(committed_shifts, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(pivots_removed_parts, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(calc_pending, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(calc_pending_sheets, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(runtime_cycle_cells, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(runtime_cycle_cells_valid, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(recalc_cell_revs, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(protection_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(file_sharing_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(active_sheet_dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(dirty, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(chart_edits, FieldCoordPolicy::DerivedOrDirty);
    assert_field_policy(coord_epoch, FieldCoordPolicy::DerivedOrDirty);

    // CoordBound (every workbook-level coordinate-bound field bound to its CoordParticipant)
    assert_field_policy(names, FieldCoordPolicy::CoordBound);
    assert_field_participant(names, CoordParticipant::DefinedNames);
    assert_field_policy(hidden_names, FieldCoordPolicy::CoordBound);
    assert_field_participant(hidden_names, CoordParticipant::DefinedNames);
    assert_field_policy(sources, FieldCoordPolicy::CoordBound);
    assert_field_participant(sources, CoordParticipant::ExternalSources);
    assert_field_policy(pivot_shifts, FieldCoordPolicy::CoordBound);
    assert_field_participant(pivot_shifts, CoordParticipant::Pivots);
    assert_field_policy(external_pivots, FieldCoordPolicy::CoordBound);
    assert_field_participant(external_pivots, CoordParticipant::Pivots);
    assert_field_policy(retired_external_pivots, FieldCoordPolicy::CoordBound);
    assert_field_participant(retired_external_pivots, CoordParticipant::Pivots);
    assert_field_policy(pivots, FieldCoordPolicy::CoordBound);
    assert_field_participant(pivots, CoordParticipant::Pivots);
    assert_field_policy(sheets, FieldCoordPolicy::CoordBound);
    assert_field_participant(sheets, CoordParticipant::CellsAndStyles);
}

/// Unified coordinate transformation geometry covering every workbook
/// coordinate-mutating operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordTransform {
    /// Whole-axis structural insert/delete (`band: None`) or partial-band cell
    /// shift (`band: Some((lo, hi))`).
    ///
    /// For `axis == Axis::Row`, `band` is the inclusive column range `(c1, c2)`.
    /// For `axis == Axis::Col`, `band` is the inclusive row range `(r1, r2)`.
    AxisShift {
        sheet_idx: usize,
        axis: Axis,
        at: u32,
        n: u32,
        delete: bool,
        band: Option<(u32, u32)>,
    },
    /// Contiguous block permutation moving `[from, from + n)` to final starting
    /// coordinate `at` along `axis`.
    AxisPermute {
        sheet_idx: usize,
        axis: Axis,
        from: u32,
        n: u32,
        at: u32,
    },
    /// Batch sorted non-decreasing single-row/col insertions along `axis`,
    /// where each entry is expressed in pre-insertion coordinates.
    MultiInsert {
        sheet_idx: usize,
        axis: Axis,
        positions: Vec<u32>,
    },
}

impl CoordTransform {
    /// Construct from a whole-axis `Structural` operation.
    pub fn from_structural(sheet_idx: usize, op: &Structural) -> Self {
        let (axis, at, n, delete) = match *op {
            Structural::InsertRows { at, n } => (Axis::Row, at, n, false),
            Structural::DeleteRows { at, n } => (Axis::Row, at, n, true),
            Structural::InsertCols { at, n } => (Axis::Col, at, n, false),
            Structural::DeleteCols { at, n } => (Axis::Col, at, n, true),
        };
        Self::AxisShift {
            sheet_idx,
            axis,
            at,
            n,
            delete,
            band: None,
        }
    }

    /// Construct from a partial-band `CellShift` operation.
    pub fn from_cell_shift(sheet_idx: usize, op: &CellShift) -> Self {
        let (r1, c1, r2, c2) = op.rect;
        let n = op.count();
        match op.direction {
            crate::cells::Shift::Vertical => Self::AxisShift {
                sheet_idx,
                axis: Axis::Row,
                at: r1,
                n,
                delete: !op.insert,
                band: Some((c1, c2)),
            },
            crate::cells::Shift::Horizontal => Self::AxisShift {
                sheet_idx,
                axis: Axis::Col,
                at: c1,
                n,
                delete: !op.insert,
                band: Some((r1, r2)),
            },
        }
    }

    /// Construct from a UI drop-line axis move (`move_rows_wb` / `move_cols_wb`).
    pub fn from_axis_move(
        sheet_idx: usize,
        axis: Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Option<Self> {
        let mv = AxisMove::from_drop(axis, from, n, drop)?;
        Some(Self::from_raw_axis_move(sheet_idx, mv))
    }

    /// Construct from a validated final-destination axis permutation `[from, from+n) -> [at, at+n)`.
    pub fn from_axis_permute(
        sheet_idx: usize,
        axis: Axis,
        from: u32,
        n: u32,
        at: u32,
    ) -> Option<Self> {
        let limit = axis_limit(axis);
        let from_end = from.checked_add(n)?;
        let at_end = at.checked_add(n)?;
        if n == 0 || from == at || from_end > limit || at_end > limit {
            return None;
        }
        Some(Self::AxisPermute {
            sheet_idx,
            axis,
            from,
            n,
            at,
        })
    }

    pub(crate) fn from_raw_axis_move(sheet_idx: usize, mv: AxisMove) -> Self {
        Self::AxisPermute {
            sheet_idx,
            axis: mv.axis,
            from: mv.from,
            n: mv.n,
            at: mv.at,
        }
    }

    /// Bridge for undo/reference scanning where `(Shift, Option<AxisMove>)` is stored.
    pub(crate) fn from_shift_and_move(
        sheet_idx: usize,
        shift: &Shift,
        movement: Option<AxisMove>,
    ) -> Self {
        if let Some(mv) = movement {
            return Self::from_raw_axis_move(sheet_idx, mv);
        }
        let band = match shift.axis {
            Axis::Row => shift.col_filter,
            Axis::Col => shift.row_filter,
        };
        Self::AxisShift {
            sheet_idx,
            axis: shift.axis,
            at: shift.at,
            n: shift.n,
            delete: shift.delete,
            band,
        }
    }

    /// Construct a batch insertion transform; `positions` are sorted ascending.
    pub fn from_multi_insert(sheet_idx: usize, axis: Axis, mut positions: Vec<u32>) -> Self {
        positions.sort_unstable();
        Self::MultiInsert {
            sheet_idx,
            axis,
            positions,
        }
    }

    #[inline]
    pub fn target_sheet(&self) -> usize {
        match *self {
            Self::AxisShift { sheet_idx, .. }
            | Self::AxisPermute { sheet_idx, .. }
            | Self::MultiInsert { sheet_idx, .. } => sheet_idx,
        }
    }

    #[inline]
    pub fn axis(&self) -> Axis {
        match *self {
            Self::AxisShift { axis, .. }
            | Self::AxisPermute { axis, .. }
            | Self::MultiInsert { axis, .. } => axis,
        }
    }

    #[inline]
    pub fn band(&self) -> Option<(u32, u32)> {
        match *self {
            Self::AxisShift { band, .. } => band,
            Self::AxisPermute { .. } | Self::MultiInsert { .. } => None,
        }
    }

    #[inline]
    pub fn is_noop(&self) -> bool {
        match self {
            Self::AxisShift { n, .. } => *n == 0,
            Self::AxisPermute { from, n, at, .. } => *n == 0 || *from == *at,
            Self::MultiInsert { positions, .. } => positions.is_empty(),
        }
    }

    #[inline]
    pub fn axis_limit(&self) -> u32 {
        axis_limit(self.axis())
    }

    /// Map a single 0-based coordinate along `self.axis()`, returning `None` if
    /// deleted or shifted past the grid limit (`MAX_ROWS` / `MAX_COLS`).
    pub fn map_index(&self, pos: u32) -> Option<u32> {
        let limit = self.axis_limit();
        if pos >= limit {
            return None;
        }
        match self {
            Self::AxisShift { at, n, delete, .. } => {
                if *n == 0 {
                    return Some(pos);
                }
                if *delete {
                    if pos < *at {
                        Some(pos)
                    } else if pos < at.saturating_add(*n) {
                        None
                    } else {
                        Some(pos - *n)
                    }
                } else if pos >= *at {
                    pos.checked_add(*n).filter(|&v| v < limit)
                } else {
                    Some(pos)
                }
            }
            Self::AxisPermute { from, n, at, .. } => {
                if *n == 0 || *from == *at {
                    return Some(pos);
                }
                let mapped = permute_index(pos, *from, *n, *at);
                (mapped < limit).then_some(mapped)
            }
            Self::MultiInsert { positions, .. } => {
                if positions.is_empty() {
                    return Some(pos);
                }
                let delta = positions.partition_point(|&at| at <= pos) as u32;
                pos.checked_add(delta).filter(|&v| v < limit)
            }
        }
    }

    /// Map an inclusive 1D coordinate span `[a, b]` along `self.axis()`.
    ///
    /// - `AxisShift`: shrinks on partial deletion, returns `None` if wholly deleted
    ///   or shifted past the grid limit.
    /// - `AxisPermute`: returns `Some((lo, hi))` iff the image of `[a, b]` remains
    ///   a single contiguous interval (`AxisMove::contiguous_range`).
    /// - `MultiInsert`: maps both endpoints and validates bounds `< limit`.
    pub fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let limit = self.axis_limit();
        let (first, last) = if a <= b { (a, b) } else { (b, a) };
        if last >= limit {
            return None;
        }
        match self {
            Self::AxisShift {
                axis,
                at,
                n,
                delete,
                ..
            } => {
                if *n == 0 {
                    return Some((first, last));
                }
                let sh = Shift {
                    axis: *axis,
                    at: *at,
                    n: *n,
                    delete: *delete,
                    ..Default::default()
                };
                let (lo, hi) = sh.map_range(first, last)?;
                (hi < limit).then_some((lo, hi))
            }
            Self::AxisPermute {
                axis,
                from,
                n,
                at,
                ..
            } => {
                if *n == 0 || *from == *at {
                    return Some((first, last));
                }
                let mv = AxisMove {
                    axis: *axis,
                    from: *from,
                    n: *n,
                    at: *at,
                };
                let (lo, hi) = mv.contiguous_range(first, last)?;
                (hi < limit).then_some((lo, hi))
            }
            Self::MultiInsert { positions, .. } => {
                if positions.is_empty() {
                    return Some((first, last));
                }
                let lo = self.map_index(first)?;
                let hi = self.map_index(last)?;
                (hi < limit).then_some((lo, hi))
            }
        }
    }

    /// Map a 2D cell `(row, col)`, respecting `self.band()`.
    /// Cells outside `band` are returned unchanged.
    pub fn map_cell(&self, row: u32, col: u32) -> Option<(u32, u32)> {
        if row >= crate::sync::MAX_ROWS || col >= crate::sync::MAX_COLS {
            return None;
        }
        if let Some((lo, hi)) = self.band() {
            let cross = match self.axis() {
                Axis::Row => col,
                Axis::Col => row,
            };
            if cross < lo || cross > hi {
                return Some((row, col));
            }
        }
        match self.axis() {
            Axis::Row => self.map_index(row).map(|nr| (nr, col)),
            Axis::Col => self.map_index(col).map(|nc| (row, nc)),
        }
    }

    /// Map a 2D inclusive rectangle `(r1, c1, r2, c2)`, respecting `self.band()`.
    ///
    /// Returns `None` if `r1 > r2 || c1 > c2`, deleted, overflows the grid,
    /// partially crosses a moving band boundary, or is non-contiguously split
    /// by an `AxisPermute`.
    pub fn map_rect(&self, rect: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 || r2 >= crate::sync::MAX_ROWS || c2 >= crate::sync::MAX_COLS {
            return None;
        }
        let (a, b, cross_a, cross_b) = match self.axis() {
            Axis::Row => (r1, r2, c1, c2),
            Axis::Col => (c1, c2, r1, r2),
        };
        if let Some((band_lo, band_hi)) = self.band() {
            if band_hi < cross_a || band_lo > cross_b {
                return Some(rect);
            }
            let (lo, hi) = self.map_range(a, b)?;
            if (lo, hi) != (a, b) && (band_lo > cross_a || band_hi < cross_b) {
                return None;
            }
            return Some(match self.axis() {
                Axis::Row => (lo, c1, hi, c2),
                Axis::Col => (r1, lo, r2, hi),
            });
        }
        let (lo, hi) = self.map_range(a, b)?;
        Some(match self.axis() {
            Axis::Row => (lo, c1, hi, c2),
            Axis::Col => (r1, lo, r2, hi),
        })
    }

    /// Map a whole-axis rectangle while preserving full-axis (`0..=last_valid`) spans
    /// (e.g. `$A:$H` pivot/sparkline sources) and, when `pin_interior_end` is true,
    /// keeping edge-pinned sources (e.g. `$A$2:$H$1048576`) intact for interior inserts.
    pub(crate) fn map_rect_preserving_full_axis(
        &self,
        rect: (u32, u32, u32, u32),
        pin_interior_end: bool,
    ) -> Option<(u32, u32, u32, u32)> {
        if self.band().is_none() {
            let norm = crate::participant::norm_rect(rect);
            let last_valid = self.axis_limit() - 1;
            let (lo, hi) = match self.axis() {
                Axis::Row => (norm.0, norm.2),
                Axis::Col => (norm.1, norm.3),
            };
            if lo == 0 && hi == last_valid {
                return Some(norm);
            }
            let is_non_deleting_insert = matches!(
                self,
                Self::AxisShift { delete: false, band: None, .. } | Self::MultiInsert { .. }
            );
            if pin_interior_end
                && is_non_deleting_insert
                && hi == last_valid
                && self.map_index(lo) == Some(lo)
            {
                return Some(norm);
            }
        }
        self.map_rect(rect)
    }

    /// Convenience predicate for reference tracking: returns `true` iff `rect`
    /// is moved, resized, deleted, or split by this transform.
    #[inline]
    pub fn rect_changes(&self, rect: (u32, u32, u32, u32)) -> bool {
        self.map_rect(rect) != Some(rect)
    }

    /// Conservative O(|formula|) pre-filter: returns `false` ONLY when it is
    /// guaranteed that `self.rewrite_formula(formula, ..)` will return `formula`
    /// verbatim. Preserves large-sheet CoW sharing on untouched pages.
    pub fn formula_may_be_affected(&self, formula: &str) -> bool {
        if self.is_noop() {
            return false;
        }
        let min_at = match self {
            Self::AxisShift { at, .. } => *at,
            Self::AxisPermute { from, at, .. } => (*from).min(*at),
            Self::MultiInsert { positions, .. } => match positions.first() {
                Some(&p) => p,
                None => return false,
            },
        };
        formula_may_be_affected_from(formula, self.axis(), min_at)
    }

    /// Rewrite A1/range/whole-row/whole-col references in `formula` targeting
    /// `target_sheet` from a formula living on `own_sheet`.
    pub fn rewrite_formula(&self, formula: &str, target_sheet: &str, own_sheet: &str) -> String {
        self.rewrite_formula_for_source(formula, target_sheet, own_sheet, false)
    }

    pub fn rewrite_formula_for_source(
        &self, formula: &str, target_sheet: &str, own_sheet: &str, biff8: bool,
    ) -> String {
        if self.is_noop() {
            return formula.to_string();
        }
        match self {
            Self::AxisShift {
                axis,
                at,
                n,
                delete,
                band,
                ..
            } => {
                let (row_filter, col_filter) = match *axis {
                    Axis::Row => (None, *band),
                    Axis::Col => (*band, None),
                };
                let sh = Shift {
                    axis: *axis,
                    at: *at,
                    n: *n,
                    delete: *delete,
                    target_sheet: target_sheet.to_string(),
                    own_sheet: own_sheet.to_string(),
                    translate: None,
                    row_filter,
                    col_filter,
                };
                crate::refs::rewrite_cell_for_source(formula, &sh, biff8)
            }
            Self::AxisPermute {
                axis,
                from,
                n,
                at,
                ..
            } => AxisMove {
                axis: *axis,
                from: *from,
                n: *n,
                at: *at,
            }
            .rewrite(formula, target_sheet, own_sheet),
            Self::MultiInsert {
                axis, positions, ..
            } => {
                let Some(&first) = positions.first() else {
                    return formula.to_string();
                };
                let sh = Shift {
                    axis: *axis,
                    at: first,
                    n: positions.len() as u32,
                    delete: false,
                    target_sheet: target_sheet.to_string(),
                    own_sheet: own_sheet.to_string(),
                    ..Default::default()
                };
                let ms = MappedShift {
                    shift: &sh,
                    insertions: positions,
                };
                crate::refs::rewrite_mapped_cell_for_source(formula, &ms, biff8)
            }
        }
    }

    /// Geometric inverse of this transform when representable as a single
    /// `CoordTransform`.
    ///
    /// - `AxisShift`: flips `delete`.
    /// - `AxisPermute`: swaps `from` and `at`.
    /// - `MultiInsert`: returns `Some` when empty or all positions are identical
    ///   (single contiguous delete), and `None` for non-contiguous multi-insert.
    pub fn inverse(&self) -> Option<Self> {
        match self {
            Self::AxisShift {
                sheet_idx,
                axis,
                at,
                n,
                delete,
                band,
            } => Some(Self::AxisShift {
                sheet_idx: *sheet_idx,
                axis: *axis,
                at: *at,
                n: *n,
                delete: !*delete,
                band: *band,
            }),
            Self::AxisPermute {
                sheet_idx,
                axis,
                from,
                n,
                at,
            } => Some(Self::AxisPermute {
                sheet_idx: *sheet_idx,
                axis: *axis,
                from: *at,
                n: *n,
                at: *from,
            }),
            Self::MultiInsert {
                sheet_idx,
                axis,
                positions,
            } => {
                let Some(&first) = positions.first() else {
                    return Some(self.clone());
                };
                if positions.iter().all(|&p| p == first) {
                    Some(Self::AxisShift {
                        sheet_idx: *sheet_idx,
                        axis: *axis,
                        at: first,
                        n: positions.len() as u32,
                        delete: true,
                        band: None,
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Reconstruct the corresponding `CellShift` for a partial-band `AxisShift`.
    pub fn as_cell_shift(&self) -> Option<CellShift> {
        let Self::AxisShift {
            axis,
            at,
            n,
            delete,
            band: Some((lo, hi)),
            ..
        } = *self
        else {
            return None;
        };
        if n == 0 || lo > hi {
            return None;
        }
        let end = at.checked_add(n - 1)?;
        let (rect, direction) = match axis {
            Axis::Row => ((at, lo, end, hi), crate::cells::Shift::Vertical),
            Axis::Col => ((lo, at, hi, end), crate::cells::Shift::Horizontal),
        };
        Some(CellShift::new(rect, direction, !delete))
    }

    /// Validate whether this transform can safely execute on `wb`.
    pub fn preflight(&self, wb: &Workbook) -> Result<(), CellShiftConflict> {
        CoordParticipant::preflight_all(wb, self)
    }

    /// Build a `Shift` + `&[u32]` pair for `AxisShift` / `MultiInsert` callers
    /// that interface with `refs::rewrite_mapped`.
    fn make_shift(&self, target_sheet: &str, own_sheet: &str) -> (Shift, &[u32]) {
        match self {
            Self::AxisShift {
                axis,
                at,
                n,
                delete,
                band,
                ..
            } => {
                let (row_filter, col_filter) = match *axis {
                    Axis::Row => (None, *band),
                    Axis::Col => (*band, None),
                };
                (
                    Shift {
                        axis: *axis,
                        at: *at,
                        n: *n,
                        delete: *delete,
                        target_sheet: target_sheet.to_string(),
                        own_sheet: own_sheet.to_string(),
                        translate: None,
                        row_filter,
                        col_filter,
                    },
                    &[],
                )
            }
            Self::MultiInsert {
                axis, positions, ..
            } => (
                Shift {
                    axis: *axis,
                    at: positions.first().copied().unwrap_or(0),
                    n: positions.len() as u32,
                    delete: false,
                    target_sheet: target_sheet.to_string(),
                    own_sheet: own_sheet.to_string(),
                    ..Default::default()
                },
                positions.as_slice(),
            ),
            Self::AxisPermute {
                axis,
                from,
                n,
                at,
                ..
            } => {
                let lo = (*from).min(*at);
                let hi = (*from + *n).max(*at + *n);
                (
                    Shift {
                        axis: *axis,
                        at: lo,
                        n: hi - lo,
                        delete: false,
                        target_sheet: target_sheet.to_string(),
                        own_sheet: own_sheet.to_string(),
                        ..Default::default()
                    },
                    &[],
                )
            }
        }
    }

    /// Rewrite all cell formulas on `sheet` referencing `target_sheet`.
    pub(crate) fn rewrite_sheet_cell_formulas(&self, sheet: &mut Sheet, target_sheet: &str) {
        self.rewrite_sheet_cell_formulas_for_source(sheet, target_sheet, false);
    }

    pub(crate) fn rewrite_sheet_cell_formulas_for_source(
        &self,
        sheet: &mut Sheet,
        target_sheet: &str,
        biff8: bool,
    ) {
        if self.is_noop() {
            return;
        }
        let own_name = sheet.name.clone();
        let foreign_sheet =
            (!own_name.eq_ignore_ascii_case(target_sheet)).then_some(target_sheet);
        let changed = match self {
            Self::AxisPermute {
                axis,
                from,
                n,
                at,
                ..
            } => sheet.cells_mut().rewrite_formulas_permute(
                foreign_sheet,
                *axis,
                *from,
                *n,
                *at,
                target_sheet,
                &own_name,
            ),
            Self::AxisShift { .. } | Self::MultiInsert { .. } => {
                let (shift, insertions) = self.make_shift(target_sheet, &own_name);
                let ms = MappedShift {
                    shift: &shift,
                    insertions,
                };
                sheet
                    .cells_mut()
                    .rewrite_formulas_mapped_shift(foreign_sheet, &ms, biff8)
            }
        };
        sheet.edited |= changed;
    }

    fn band_cuts(&self) -> Vec<u32> {
        let Self::AxisShift { at, n, delete, .. } = *self else { return Vec::new() };
        let second = if delete { at.saturating_add(n) } else { self.axis_limit() - n };
        vec![at.min(second), at.max(second)]
    }

    pub(crate) fn preflight_band_rules(&self, sheet: &Sheet) -> Result<(), CellShiftConflict> {
        let Some(band) = self.band() else { return Ok(()) };
        if sheet.cf.blocks.is_empty() && sheet.dv.is_empty() { return Ok(()); }
        crate::band_rules::BandMove {
            axis: self.axis(), band,
            cuts: self.band_cuts(),
            map: &|pos| self.map_index(pos),
            rewrite: &|f| self.rewrite_formula(f, &sheet.name, &sheet.name),
        }.preflight(sheet)
    }
    /// Rewrite CF rules (including `Scale`/`Bar`/`IconSet` CFVO `Formula`
    /// thresholds) and DV formulas on `sheet` referencing `target_sheet`.
    pub(crate) fn rewrite_sheet_cf_dv(&self, sheet: &mut Sheet, target_sheet: &str) {
        if self.is_noop() {
            return;
        }
        let own_name = sheet.name.clone();
        self.rewrite_calculated_columns(sheet, target_sheet, &own_name);
        let on_target = own_name.eq_ignore_ascii_case(target_sheet);
        if on_target
            && let Self::AxisShift { axis, band: Some(band), .. } = *self
        {
            crate::band_rules::BandMove {
                axis,
                band,
                cuts: self.band_cuts(),
                map: &|pos| self.map_index(pos),
                rewrite: &|f| self.rewrite_formula(f, target_sheet, &own_name),
            }
            .apply(sheet);
            return;
        }
        let inverse = on_target.then(|| self.inverse()).flatten();
        let inv_cell = |row: u32, col: u32| -> Option<(u32, u32)> {
            if let Some(inv) = &inverse {
                return inv.map_cell(row, col);
            }
            let target = match self.axis() {
                Axis::Row => row,
                Axis::Col => col,
            };
            let (mut lo, mut hi) = (0u32, target);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let mapped = match self.axis() {
                    Axis::Row => self.map_cell(mid, col).map(|p| p.0),
                    Axis::Col => self.map_cell(row, mid).map(|p| p.1),
                };
                if mapped.is_some_and(|v| v < target) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            match self.axis() {
                Axis::Row => self.map_cell(lo, col).filter(|p| p.0 == row).map(|_| (lo, col)),
                Axis::Col => self.map_cell(row, lo).filter(|p| p.1 == col).map(|_| (row, lo)),
            }
        };
        let post_delta_for = |ranges: &[(u32, u32, u32, u32)]| -> (i64, i64) {
            if !on_target {
                return (0, 0);
            }
            let Some((ar, ac)) = ranges_anchor(ranges) else {
                return (0, 0);
            };
            if inv_cell(ar, ac).is_some() {
                return (0, 0);
            }
            let Some((mr, mc)) = self.map_cell(ar, ac) else {
                return (0, 0);
            };
            (i64::from(ar) - i64::from(mr), i64::from(ac) - i64::from(mc))
        };
        for blk in sheet.cf.blocks.iter_mut() {
            let (pdr, pdc) = post_delta_for(&blk.ranges);
            for rule in blk.rules.iter_mut() {
                if rule.kind.rewrite_formulas(|f| {
                    let mut next = self.rewrite_formula(f, target_sheet, &own_name);
                    if pdr != 0 || pdc != 0 {
                        next = crate::refs::translate_for_target_sheet(
                            &next,
                            pdr,
                            pdc,
                            target_sheet,
                            &own_name,
                        );
                    }
                    next
                }) {
                    sheet.cf_dirty = true;
                }
            }
        }
        for dv in sheet.dv.iter_mut() {
            let (pdr, pdc) = post_delta_for(&dv.ranges);
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            let f1 = if inline_list {
                dv.f1.clone()
            } else {
                let mut next = self.rewrite_formula(&dv.f1, target_sheet, &own_name);
                if pdr != 0 || pdc != 0 {
                    next = crate::refs::translate_for_target_sheet(
                        &next,
                        pdr,
                        pdc,
                        target_sheet,
                        &own_name,
                    );
                }
                next
            };
            let mut f2 = self.rewrite_formula(&dv.f2, target_sheet, &own_name);
            if pdr != 0 || pdc != 0 {
                f2 = crate::refs::translate_for_target_sheet(
                    &f2,
                    pdr,
                    pdc,
                    target_sheet,
                    &own_name,
                );
            }
            if dv.f1 != f1 || dv.f2 != f2 {
                dv.f1 = f1;
                dv.f2 = f2;
                sheet.dv_dirty = true;
            }
        }
    }

    fn rewrite_calculated_columns(&self, sheet: &mut Sheet, target_sheet: &str, own_name: &str) {
        if sheet
            .tables
            .iter()
            .all(|table| table.calculated_columns.is_empty())
        {
            return;
        }
        let inverse = self.inverse();
        for table in &mut sheet.tables {
            let (top, left, _, _) = table.range;
            let first = top + u32::from(table.header_row);
            for (offset, name) in table.columns.iter().enumerate() {
                let Some(formula) = table.calculated_columns.get_mut(name) else {
                    continue;
                };
                let col = left + offset as u32;
                // A calculated column definition is relative to the first data row.
                // Inserting or removing that row also changes its formula origin.
                let mut pre_delta = 0;
                let mut post_delta = 0;
                if own_name.eq_ignore_ascii_case(target_sheet) && self.axis() == Axis::Row {
                    let old_row = |new: u32| -> Option<u32> {
                        if let Some(inv) = &inverse {
                            return inv.map_cell(new, col).map(|p| p.0);
                        }
                        // Disjoint row insertions have a monotonic but partial inverse.
                        let (mut lo, mut hi) = (0, new);
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            if self.map_cell(mid, col).is_some_and(|p| p.0 < new) {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        self.map_cell(lo, col).filter(|p| p.0 == new).map(|_| lo)
                    };
                    if let Some(old_top) = old_row(top) {
                        let old_first = old_top + u32::from(table.header_row);
                        if let Some(prior) = old_row(first) {
                            pre_delta = i64::from(prior) - i64::from(old_first);
                        } else if let Some((mapped, _)) = self.map_cell(old_first, col) {
                            post_delta = i64::from(first) - i64::from(mapped);
                        }
                    }
                }
                let translate = |text: &str, dr: i64| {
                    crate::refs::rewrite(
                        text,
                        &crate::refs::Shift {
                            translate: Some((dr, 0)),
                            own_sheet: own_name.to_owned(),
                            target_sheet: own_name.to_owned(),
                            ..Default::default()
                        },
                    )
                };
                let source = if pre_delta == 0 {
                    std::borrow::Cow::Borrowed(formula.as_str())
                } else {
                    std::borrow::Cow::Owned(translate(formula, pre_delta))
                };
                let mut next = self.rewrite_formula(&source, target_sheet, own_name);
                if post_delta != 0 {
                    next = translate(&next, post_delta);
                }
                if *formula != next {
                    *formula = next;
                    sheet.tables_dirty = true;
                }
            }
        }
    }
    /// Update sparkline data rects across ALL sheets for a partial-band `CellShift`.
    /// Target-sheet sparkline anchors were already moved/dropped by `cells::try_insert`/`delete`;
    /// here we remap every surviving sparkline's `rect` (both target-sheet `source_sheet == None`
    /// and any sheet's explicit `source_sheet` matching `target_sheet` case-insensitively).
    pub(crate) fn remap_band_sparklines(
        &self,
        wb: &mut Workbook,
        sheet_idx: usize,
        target_sheet: &str,
    ) {
        if self.is_noop() {
            return;
        }
        for (si, sheet) in wb.sheets.iter_mut().enumerate() {
            if sheet.sparklines.is_empty() {
                continue;
            }
            for sp in sheet.sparklines.iter_mut() {
                let targets_sheet = (si == sheet_idx && sp.source_sheet.is_none())
                    || sp
                        .source_sheet
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target_sheet));
                if !targets_sheet {
                    continue;
                }
                let norm = crate::participant::norm_rect(sp.rect);
                if let Some(next) = self.map_rect(norm)
                    && next != norm
                {
                    sp.rect = next;
                    sheet.sparklines_dirty = true;
                }
            }
        }
    }

    /// Update sparklines on `sheet` whose explicit `source_sheet` matches `target_sheet`
    /// (case-insensitive). Same-sheet sparklines with `source_sheet == None` are handled
    /// on the target sheet itself so nothing is double-mapped.
    pub(crate) fn remap_sheet_qualified_sparklines(
        &self,
        sheet: &mut Sheet,
        target_sheet: &str,
    ) {
        if self.is_noop() || sheet.sparklines.is_empty() {
            return;
        }
        if matches!(self, Self::AxisShift { delete: true, band: None, .. }) {
            Self::retain_qualified_sources(sheet, target_sheet, |rect| self.map_rect_preserving_full_axis(rect, false));
            return;
        }
        for sp in sheet.sparklines.iter_mut() {
            if !sp.source_sheet.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(target_sheet)) {
                continue;
            }
            let norm = crate::participant::norm_rect(sp.rect);
            match self.map_rect_preserving_full_axis(norm, false) {
                Some(next) if next != norm => {
                    sp.rect = next;
                    sheet.sparklines_dirty = true;
                }
                None if matches!(self, Self::AxisPermute { .. }) => {
                    sp.source_sheet = Some(String::new());
                    sp.rect = (0, 0, 0, 0);
                    sheet.sparklines_dirty = true;
                }
                _ => {}
            }
        }
    }

    /// Whole-axis deletions remove both local and qualified sparklines whose
    /// source no longer exists. Never bind an observer to the next occupant.
    pub(crate) fn retain_qualified_sources(
        sheet: &mut Sheet,
        target: &str,
        map: impl Fn((u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)>,
    ) {
        let mut changed = false;
        sheet.sparklines.retain_mut(|sp| {
            if !sp.source_sheet.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(target)) {
                return true;
            }
            let rect = crate::participant::norm_rect(sp.rect);
            let Some(next) = map(rect) else {
                changed = true;
                return false;
            };
            if next != rect {
                sp.rect = next;
                changed = true;
            }
            true
        });
        sheet.sparklines_dirty |= changed;
    }
    /// Unified workbook-level reference & subsystem dispatcher.
    ///
    /// Invoked after target-sheet cell/layout mutation by ALL four workbook entry
    /// points: `apply_structural_wb`, `move_rows_wb`/`move_cols_wb`,
    /// `CellShift::apply`/`apply_cell_shift_wb`, and `insert_subtotal_rows`.
    pub(crate) fn apply_workbook_references(&self, wb: &mut Workbook) {
        CoordParticipant::apply_all_workbook_refs(wb, self);
        wb.refresh_table_filter_rows(self.target_sheet());
    }

    pub(crate) fn record_pivot_shifts(&self, wb: &mut Workbook, target_name: &str) {
        match self {
            Self::AxisShift {
                axis,
                at,
                n,
                delete,
                band: None,
                ..
            } => {
                wb.pivot_shifts.push((
                    target_name.to_string(),
                    u8::from(*axis == Axis::Col),
                    *at,
                    *n,
                    *delete,
                ));
            }
            Self::MultiInsert {
                axis, positions, ..
            } => {
                let axis_code = u8::from(*axis == Axis::Col);
                wb.pivot_shifts.extend(
                    positions
                        .iter()
                        .rev()
                        .map(|&p| (target_name.to_string(), axis_code, p, 1, false)),
                );
            }
            Self::AxisShift { band: Some(_), .. } | Self::AxisPermute { .. } => {}
        }
    }

    pub(crate) fn remap_pivots(
        &self,
        wb: &mut Workbook,
        sheet_idx: usize,
        target_sid: u64,
        target_name: &str,
    ) {
        let axis = self.axis();
        let is_permute = matches!(self, Self::AxisPermute { .. });

        // A removed report's history is tied to its original coordinates.
        for (p, record) in &mut wb.retired_external_pivots {
            if p.sheet_id == target_sid && (is_permute || self.map_rect(p.rect) != Some(p.rect)) {
                *record = None;
            }
        }
        wb.external_pivots.retain_mut(|p| {
            if p.sheet_id != target_sid { return true }
            if let Some(rect) = self.map_rect(p.rect) {
                p.rect = rect;
                true
            } else {
                wb.pivots_removed_parts.push(p.part.clone());
                false
            }
        });
        wb.pivots.retain_mut(|p| {
            let is_src = p.source_sheet_id == Some(target_sid)
                || p.source_sheet.eq_ignore_ascii_case(target_name);
            let mut changed = false;
            if is_src {
                let old_src = p.spec.source;
                let Some(new_src) = self.map_rect_preserving_full_axis(old_src, true) else {
                    if let Some(part) = p.imported_part.take() {
                        wb.pivots_removed_parts.push(part);
                    }
                    return false;
                };
                if p.spec.source != new_src {
                    p.spec.source = new_src;
                    changed = true;
                }
                let mut col_schema_changed = false;
                if axis == Axis::Col {
                    // Positions of the recorded headers moved with their columns.
                    p.options.source_fields.clear();
                    let remapped = p.remap_source_columns_between(
                        old_src,
                        new_src,
                        &|col| self.map_index(col),
                    );
                    changed |= remapped;
                    let width_changed =
                        new_src.3.saturating_sub(new_src.1) != old_src.3.saturating_sub(old_src.1);
                    let col_layout_changed = width_changed
                        || (old_src.1..=old_src.3).any(|col| match self.map_index(col) {
                            None => true,
                            Some(new_col) => {
                                new_col.saturating_sub(new_src.1) != col.saturating_sub(old_src.1)
                            }
                        });
                    col_schema_changed = col_layout_changed;
                }
                if p.imported_part.is_none() || (is_permute && changed) || col_schema_changed {
                    p.modified = true;
                }
            }
            if p.target_sheet == sheet_idx {
                let Some(new_out) = self.map_rect(p.rect) else {
                    if let Some(part) = p.imported_part.take() {
                        wb.pivots_removed_parts.push(part);
                    }
                    return false;
                };
                let out_changed = p.rect != new_out || p.anchor != (new_out.0, new_out.1);
                p.anchor = (new_out.0, new_out.1);
                p.rect = new_out;
                p.last_meta.anchor = p.anchor;
                p.last_meta.rect = new_out;
                // 同步平移表内交互覆盖层坐标（筛选下拉、折叠按钮与数据条列号），防止行列增删后按钮漂移
                p.last_meta.filter_buttons.retain_mut(|b| match axis {
                    Axis::Row => match self.map_index(b.row) {
                        Some(nr) => { b.row = nr; true }
                        None => false,
                    },
                    Axis::Col => match self.map_index(b.col) {
                        Some(nc) => { b.col = nc; true }
                        None => false,
                    },
                });
                p.last_meta.collapse_buttons.retain_mut(|b| match axis {
                    Axis::Row => match self.map_index(b.row) {
                        Some(nr) => { b.row = nr; true }
                        None => false,
                    },
                    Axis::Col => match self.map_index(b.col) {
                        Some(nc) => { b.col = nc; true }
                        None => false,
                    },
                });
                if axis == Axis::Col {
                    p.last_meta.value_col_stats.retain_mut(|s| match self.map_index(s.col) {
                        Some(nc) => { s.col = nc; true }
                        None => false,
                    });
                }
                if p.imported_part.is_none() || (is_permute && out_changed) {
                    p.modified = true;
                }
            }
            true
        });
    }
}

#[inline]
fn axis_limit(axis: Axis) -> u32 {
    match axis {
        Axis::Row => crate::sync::MAX_ROWS,
        Axis::Col => crate::sync::MAX_COLS,
    }
}

/// Partition an inclusive 1D range `[a, b]` by the breakpoints of permutation
/// `[from, from+n) -> [at, at+n)`, map every affine piece, and coalesce adjacent
/// output intervals. Preserves the EXACT set of cells for multi-range metadata
/// (`protected_ranges`, `cf`, `dv`, `hidden_rows`, `hidden_cols`, `scenario_settings`).
pub(crate) fn permute_axis_range_split(
    a: u32,
    b: u32,
    from: u32,
    n: u32,
    at: u32,
) -> Vec<(u32, u32)> {
    let (lo_in, hi_in) = if a <= b { (a, b) } else { (b, a) };
    if n == 0 || from == at {
        return vec![(lo_in, hi_in)];
    }
    let band_lo = from.min(at);
    let band_hi = from.saturating_add(n).max(at.saturating_add(n));
    if hi_in < band_lo || lo_in >= band_hi {
        return vec![(lo_in, hi_in)];
    }
    if lo_in <= band_lo && hi_in.saturating_add(1) >= band_hi {
        return vec![(lo_in, hi_in)];
    }
    let mut cuts = [band_lo, from, from.saturating_add(n), band_hi];
    cuts.sort_unstable();
    let mut cur = lo_in;
    let mut pieces = Vec::with_capacity(4);
    for cut in cuts {
        if cut > cur && cut <= hi_in {
            let s = permute_index(cur, from, n, at);
            let e = permute_index(cut - 1, from, n, at);
            pieces.push((s.min(e), s.max(e)));
            cur = cut;
        }
    }
    if cur <= hi_in {
        let s = permute_index(cur, from, n, at);
        let e = permute_index(hi_in, from, n, at);
        pieces.push((s.min(e), s.max(e)));
    }
    pieces.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(pieces.len());
    for (s, e) in pieces {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

/// Top-left anchor cell `(row, col)` of the first range in a CF/DV rule list.
#[inline]
pub(crate) fn ranges_anchor(ranges: &[(u32, u32, u32, u32)]) -> Option<(u32, u32)> {
    ranges
        .first()
        .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2)))
}

/// Translate relative references inside every formula-bearing rule of a CF block by `(dr, dc)`.
pub(crate) fn translate_cf_block_rules(
    block: &mut crate::cf::CfBlock,
    dr: i64,
    dc: i64,
    own_name: &str,
) -> bool {
    if dr == 0 && dc == 0 {
        return false;
    }
    let mut changed = false;
    for rule in &mut block.rules {
        changed |= rule
            .kind
            .rewrite_formulas(|f| crate::refs::translate(f, dr, dc, own_name));
    }
    changed
}

/// Translate relative references inside a DV rule's `f1`/`f2` by `(dr, dc)`,
/// skipping inline literal lists (`"A,B"` / `A,B`).
pub(crate) fn translate_dv_formulas(
    dv: &mut crate::dv::DataValidation,
    dr: i64,
    dc: i64,
    own_name: &str,
) -> bool {
    if dr == 0 && dc == 0 {
        return false;
    }
    let inline_list =
        dv.kind == crate::dv::DvKind::List && crate::dv::inline_list_literal(&dv.f1).is_some();
    let f1 = if inline_list || dv.f1.is_empty() {
        dv.f1.clone()
    } else {
        crate::refs::translate(&dv.f1, dr, dc, own_name)
    };
    let f2 = if dv.f2.is_empty() {
        dv.f2.clone()
    } else {
        crate::refs::translate(&dv.f2, dr, dc, own_name)
    };
    if dv.f1 != f1 || dv.f2 != f2 {
        dv.f1 = f1;
        dv.f2 = f2;
        true
    } else {
        false
    }
}

#[inline]
fn is_formula_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80
}

/// Skip non-reference syntactic spans that `refs::rewrite_with` always copies
/// verbatim: string literals (`"..."`), single-quoted qualifiers (`'...'` +
/// optional `!`), balanced bracketed segments (`[...]`), bare sheet qualifiers
/// (`Sheet1!`), and (outside a range RHS) function calls (`sum(`).
#[inline]
fn skip_non_ref_span(b: &[u8], formula: &str, i: usize, saw_colon: bool) -> Option<usize> {
    let ch = b[i];
    if ch == b'"' {
        let mut j = i + 1;
        while j < b.len() {
            if b[j] == b'"' {
                if b.get(j + 1) == Some(&b'"') {
                    j += 2;
                    continue;
                }
                j += 1;
                break;
            }
            j += 1;
        }
        return Some(j);
    }
    if ch == b'\'' {
        let mut j = i + 1;
        while j < b.len() {
            if b[j] == b'\'' {
                if b.get(j + 1) == Some(&b'\'') {
                    j += 2;
                    continue;
                }
                j += 1;
                break;
            }
            j += 1;
        }
        if b.get(j) == Some(&b'!') {
            j += 1;
        }
        return Some(j);
    }
    if ch == b'[' {
        return Some(crate::refs::skip_bracket_group(b, formula, i));
    }
    if (ch.is_ascii_alphabetic() || ch >= 0x80)
        && (i == 0 || (b[i - 1] != b'$' && !is_formula_ident_byte(b[i - 1])))
    {
        let mut j = i + 1;
        while j < b.len() && is_formula_ident_byte(b[j]) {
            j += 1;
        }
        if !saw_colon && matches!(b.get(j), Some(b'!' | b'(')) {
            return Some(j + 1);
        }
    }
    None
}

/// Conservative O(|formula|) pre-filter: returns `false` ONLY when no token
/// along `axis` can possibly be rewritten when coordinates `< min_at` stay fixed.
pub(crate) fn formula_may_be_affected_from(formula: &str, axis: Axis, min_at: u32) -> bool {
    let b = formula.as_bytes();
    match axis {
        Axis::Row => {
            let threshold = min_at as u64 + 1;
            let mut i = 0usize;
            let mut saw_colon = false;
            let mut prev_num: Option<u64> = None;
            while i < b.len() {
                if let Some(next) = skip_non_ref_span(b, formula, i, saw_colon) {
                    saw_colon = false;
                    prev_num = None;
                    i = next;
                    continue;
                }
                let ch = b[i];
                if ch.is_ascii_lowercase() {
                    return true;
                }
                if ch == b':' {
                    saw_colon = true;
                    i += 1;
                    continue;
                }
                if ch.is_ascii_digit() {
                    let start = i;
                    let mut val = 0u64;
                    while i < b.len() && b[i].is_ascii_digit() {
                        val = val.saturating_mul(10).saturating_add((b[i] - b'0') as u64);
                        i += 1;
                    }
                    if i - start > 1 && b[start] == b'0' {
                        return true;
                    }
                    if val >= threshold {
                        return true;
                    }
                    if saw_colon {
                        if prev_num.is_some_and(|p| p > val) {
                            return true;
                        }
                        saw_colon = false;
                    }
                    prev_num = Some(val);
                    continue;
                }
                if !ch.is_ascii_uppercase() && ch != b'$' {
                    saw_colon = false;
                }
                i += 1;
            }
            false
        }
        Axis::Col => {
            let mut i = 0usize;
            let mut saw_colon = false;
            let mut prev_col: Option<u32> = None;
            while i < b.len() {
                if let Some(next) = skip_non_ref_span(b, formula, i, saw_colon) {
                    saw_colon = false;
                    prev_col = None;
                    i = next;
                    continue;
                }
                let ch = b[i];
                if ch.is_ascii_lowercase() {
                    return true;
                }
                if ch == b':' {
                    saw_colon = true;
                    i += 1;
                    continue;
                }
                if ch.is_ascii_digit() {
                    let start = i;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i - start > 1 && b[start] == b'0' {
                        return true;
                    }
                    continue;
                }
                if ch.is_ascii_uppercase() {
                    let start = i;
                    let mut col = 0u32;
                    while i < b.len() && b[i].is_ascii_uppercase() {
                        col = col
                            .saturating_mul(26)
                            .saturating_add((b[i] - b'A') as u32 + 1);
                        i += 1;
                    }
                    let len = i - start;
                    if len <= 3 && col > 0 && col <= 16_384 && b.get(i) != Some(&b'(') {
                        let c0 = col - 1;
                        if c0 >= min_at {
                            return true;
                        }
                        if saw_colon {
                            if prev_col.is_some_and(|p| p > c0) {
                                return true;
                            }
                            saw_colon = false;
                        }
                        prev_col = Some(c0);
                    }
                    continue;
                }
                if ch != b'$' {
                    saw_colon = false;
                }
                i += 1;
            }
            false
        }
    }
}

enum InternalLinkTarget {
    Cell(u32, u32, bool, bool),
    Range(u32, u32, bool, bool, u32, u32, bool, bool),
}

fn parse_internal_link_location<'a>(
    loc: &'a str,
    target_sheet: &str,
    allow_unqualified: bool,
) -> Option<(&'static str, Option<&'a str>, InternalLinkTarget)> {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (hash_prefix, rest) = if let Some(r) = trimmed.strip_prefix('#') {
        ("#", r)
    } else {
        ("", trimmed)
    };
    let (sheet_prefix, range_part) = if let Some((sh, rg)) = rest.rsplit_once('!') {
        let trimmed_sh = sh.trim();
        let unquoted = match trimmed_sh
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            Some(inner) => inner.replace("''", "'"),
            None => trimmed_sh.to_owned(),
        };
        if !unquoted.eq_ignore_ascii_case(target_sheet) {
            return None;
        }
        (Some(sh), rg.trim())
    } else if allow_unqualified {
        (None, rest.trim())
    } else {
        return None;
    };
    let parse_token = |tok: &str| -> Option<(u32, u32, bool, bool)> {
        let mut s = tok.trim();
        let col_abs = s.starts_with('$');
        if col_abs {
            s = &s[1..];
        }
        let col_end = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if !(1..=3).contains(&col_end) {
            return None;
        }
        let col_str = &s[..col_end];
        let mut r_part = &s[col_end..];
        let row_abs = r_part.starts_with('$');
        if row_abs {
            r_part = &r_part[1..];
        }
        if r_part.is_empty() || !r_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (r, c) = crate::sparse::parse_ref(&format!("{col_str}{r_part}"))?;
        Some((r, c, col_abs, row_abs))
    };
    let target = if let Some((a, b)) = range_part.split_once(':') {
        let (r1, c1, ca1, ra1) = parse_token(a)?;
        let (r2, c2, ca2, ra2) = parse_token(b)?;
        InternalLinkTarget::Range(r1, c1, ca1, ra1, r2, c2, ca2, ra2)
    } else {
        let (r, c, col_abs, row_abs) = parse_token(range_part)?;
        InternalLinkTarget::Cell(r, c, col_abs, row_abs)
    };
    Some((hash_prefix, sheet_prefix, target))
}

/// Returns `true` if `loc` is an internal hyperlink location targeting `own_sheet`
/// whose referenced cell or range is shifted, shrunk, deleted, overflowed, or
/// crosses a moving band boundary under `transform`.
pub(crate) fn internal_link_location_affected(
    loc: &str,
    own_sheet: &str,
    transform: &CoordTransform,
) -> bool {
    internal_link_location_affected_for_target(loc, own_sheet, true, transform)
}

/// Returns `true` if `loc` is an internal hyperlink location targeting `target_sheet`
/// (matching unqualified refs only when `allow_unqualified` is `true`) whose referenced
/// cell or range is shifted, shrunk, deleted, overflowed, or crosses a band boundary.
pub(crate) fn internal_link_location_affected_for_target(
    loc: &str,
    target_sheet: &str,
    allow_unqualified: bool,
    transform: &CoordTransform,
) -> bool {
    if transform.is_noop() {
        return false;
    }
    let Some((_, _, target)) = parse_internal_link_location(loc, target_sheet, allow_unqualified)
    else {
        return false;
    };
    match target {
        InternalLinkTarget::Cell(r, c, _, _) => transform.map_cell(r, c) != Some((r, c)),
        InternalLinkTarget::Range(r1, c1, _, _, r2, c2, _, _) => {
            let rect = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
            transform.map_rect(rect) != Some(rect)
        }
    }
}

/// Rewrite an internal hyperlink `location` targeting `own_sheet` (such as
/// `Sheet1!B5`, `#Sheet1!$A$1:$C$3`, or unqualified `B5`) under `transform`.
pub(crate) fn rewrite_internal_link_location(
    loc: &str,
    own_sheet: &str,
    transform: &CoordTransform,
) -> Option<String> {
    rewrite_internal_link_location_for_target(loc, own_sheet, true, transform)
}

/// Rewrite an internal hyperlink `location` targeting `target_sheet` under `transform`.
/// When `allow_unqualified` is `false` (cross-sheet hyperlinks), only sheet-qualified
/// locations (`Target!A1`, `'Target'!$A$1:$B$2`, `#Target!A1`) are matched.
pub(crate) fn rewrite_internal_link_location_for_target(
    loc: &str,
    target_sheet: &str,
    allow_unqualified: bool,
    transform: &CoordTransform,
) -> Option<String> {
    if transform.is_noop() {
        return None;
    }
    let (hash_prefix, sheet_prefix, target) =
        parse_internal_link_location(loc, target_sheet, allow_unqualified)?;
    let fmt_token = |r: u32, c: u32, col_abs: bool, row_abs: bool| -> String {
        let mut out = String::new();
        if col_abs {
            out.push('$');
        }
        out.push_str(&crate::model::col_label(c));
        if row_abs {
            out.push('$');
        }
        out.push_str(&(r + 1).to_string());
        out
    };
    let mapped = match target {
        InternalLinkTarget::Range(r1, c1, ca1, ra1, r2, c2, ca2, ra2) => {
            let (nr1, nc1, nr2, nc2) =
                transform.map_rect((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))?;
            format!(
                "{}:{}",
                fmt_token(nr1, nc1, ca1, ra1),
                fmt_token(nr2, nc2, ca2, ra2)
            )
        }
        InternalLinkTarget::Cell(r, c, col_abs, row_abs) => {
            let (nr, nc) = transform.map_cell(r, c)?;
            fmt_token(nr, nc, col_abs, row_abs)
        }
    };
    Some(match sheet_prefix {
        Some(sh) => format!("{hash_prefix}{sh}!{mapped}"),
        None => format!("{hash_prefix}{mapped}"),
    })
}

/// Rewrite all internal hyperlink `location` strings on `sheet` in place (same-sheet).
pub(crate) fn rewrite_target_hyperlink_locations(sheet: &mut Sheet, transform: &CoordTransform) {
    let own_name = sheet.name.clone();
    rewrite_hyperlink_locations_for_target(sheet, &own_name, true, transform);
}

/// Rewrite all cross-sheet internal hyperlink `location` strings on a non-target `sheet`
/// that point into `target_sheet`.
pub(crate) fn rewrite_foreign_hyperlink_locations(
    sheet: &mut Sheet,
    target_sheet: &str,
    transform: &CoordTransform,
) {
    rewrite_hyperlink_locations_for_target(sheet, target_sheet, false, transform);
}

fn rewrite_hyperlink_locations_for_target(
    sheet: &mut Sheet,
    target_sheet: &str,
    allow_unqualified: bool,
    transform: &CoordTransform,
) {
    if sheet.hyperlinks.is_empty() || transform.is_noop() {
        return;
    }
    let updates: Vec<((u32, u32), String)> = sheet
        .hyperlinks
        .iter()
        .filter_map(|(&pos, link)| {
            if link.external || !link.target.is_empty() || link.location.is_empty() {
                return None;
            }
            let next = rewrite_internal_link_location_for_target(
                &link.location,
                target_sheet,
                allow_unqualified,
                transform,
            )?;
            (next != link.location).then_some((pos, next))
        })
        .collect();
    if !updates.is_empty() {
        for (pos, next) in updates {
            if let Some(link) = sheet.hyperlinks.get_mut(&pos) {
                link.location = next;
            }
        }
        sheet.hyperlinks_dirty = true;
    }
}

#[cfg(test)]
mod prefilter_tests {
    use super::*;

    #[test]
    fn formula_may_be_affected_from_ignores_strings_and_qualifiers_with_zero_false_negatives() {
        // Must skip string literals, bare & quoted sheet qualifiers, brackets, and function names
        assert!(!formula_may_be_affected_from("=IF(A1=\"yes\",B1,\"no 999\")", Axis::Row, 5));
        assert!(!formula_may_be_affected_from("=IF(A1=\"yes\",B1,\"no Z99\")", Axis::Col, 2));
        assert!(!formula_may_be_affected_from("=SUM(Sheet1!A1:A10)", Axis::Row, 20));
        assert!(!formula_may_be_affected_from("=SUM(Sheet1!A1:B10)", Axis::Col, 2));
        assert!(!formula_may_be_affected_from("=SUM('Sheet 99'!A1:B10)", Axis::Row, 20));
        assert!(!formula_may_be_affected_from("=SUM('Sheet 99'!A1:B10)", Axis::Col, 2));
        assert!(!formula_may_be_affected_from("=SUM('O''Brien 50'!A1:B2)", Axis::Row, 10));
        assert!(!formula_may_be_affected_from("=sum(A1:B5)", Axis::Row, 10));
        assert!(!formula_may_be_affected_from("=sum(A1:B5)", Axis::Col, 2));
        assert!(!formula_may_be_affected_from("=IF(A1=\"a\"\"b\",'My Sheet'!B2,[1]Sheet1!A3)", Axis::Row, 10));
        assert!(!formula_may_be_affected_from("=SUM(销售表!A1:B5)", Axis::Row, 10));
        assert!(!formula_may_be_affected_from("=SUM(A:B)+Sheet1!A1", Axis::Row, 10));
        assert!(!formula_may_be_affected_from("=SUM(1:2)+Sheet1!A1", Axis::Col, 2));

        // Must return true on lowercase cell refs, leading zeros, reversed ranges, coords >= min_at,
        // and range-RHS tokens followed by `!` (`A1:B10!C1`, etc., which `parse_ref` parses as ranges).
        assert!(formula_may_be_affected_from("=sum(a5)", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=sum(a5)", Axis::Col, 50));
        assert!(formula_may_be_affected_from("=SUM(Sheet1!a1:a5)", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=SUM('Sheet 1'!A001:A5)", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=SUM(A10:A5)", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=SUM(B1:A5)", Axis::Col, 50));
        assert!(formula_may_be_affected_from("=SUM(Sheet1!A1:A10)", Axis::Row, 5));
        assert!(formula_may_be_affected_from("=SUM(Sheet1!A1:C10)", Axis::Col, 2));
        assert!(formula_may_be_affected_from("=$a1!B1", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=A1:B10!C1", Axis::Row, 5));
        assert!(formula_may_be_affected_from("=A1:D1!A1", Axis::Col, 2));
        assert!(formula_may_be_affected_from("=A1:b2!C1", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=A5:B2!C1", Axis::Row, 100));
        assert!(formula_may_be_affected_from("=A1:B002!C1", Axis::Row, 100));

        // Differential zero-false-negative check across all axes, ops, and BIFF8
        let corpus = [
            "=SUM(A1:B5)",
            "=IF(A1=\"yes\",B2,\"A99\")",
            "=SUM(Sheet1!A1:B10)",
            "=SUM('Sheet 99'!A1:B10)",
            "=SUM('O''Brien'!$A$1:$B$5)",
            "=sum(a1:b5)",
            "=sum(A1:B5)",
            "=A001+B2",
            "=SUM(A5:A1)",
            "=SUM(B1:A5)",
            "=SUM(1:5)",
            "=SUM(5:1)",
            "=SUM(A:B)",
            "=SUM(B:A)",
            "=SUM(A1:A65536)",
            "=SUM(A1:A1048576)",
            "=SUM(Sheet1!A1:C10)",
            "=IF(A1=\"hello\",Sheet1!A12,B1)",
            "=SUM(Sheet1:Sheet3!A1:A10)",
            "=[1]Sheet1!A100+A1",
            "=Table1[ColA]+A1",
            "=SUM(销售表!A1:B2)",
            "=$a1+B2",
            "=A1:B10!C1",
            "=A1:D1!A1",
            "=A1:b2!C1",
            "=A5:B2!C1",
            "=A1:B002!C1",
            "=SUM(A:B)+Sheet1!A1",
            "=SUM(1:2)+Sheet1!A1",
        ];
        for axis in [Axis::Row, Axis::Col] {
            for delete in [false, true] {
                for min_at in [0u32, 1, 2, 5, 10, 20] {
                    for biff8 in [false, true] {
                        let sh = Shift {
                            axis,
                            at: min_at,
                            n: 3,
                            delete,
                            target_sheet: "Sheet1".into(),
                            own_sheet: "Sheet1".into(),
                            ..Default::default()
                        };
                        let ms = MappedShift { shift: &sh, insertions: &[] };
                        for &f in &corpus {
                            if !formula_may_be_affected_from(f, axis, min_at) {
                                let rewritten =
                                    crate::refs::rewrite_mapped_cell_for_source(f, &ms, biff8);
                                assert_eq!(
                                    rewritten, f,
                                    "FALSE NEGATIVE in prefilter: f={f} axis={axis:?} delete={delete} min_at={min_at} biff8={biff8}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn pivot_c4_col_insert_delete_inside_imported_source_rebuilds_cache_and_prunes_slicer() {
        use crate::model::{Cell, Sheet, Value, Workbook};
        use crate::pivot::{Agg, GroupBy};
        use crate::pivot_engine::{PivotSlicerSpec, PivotTableModel, next_pivot_id};
        use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
        use crate::structural::{Structural, apply_structural_wb};

        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("c4_initial.xlsx");
        let path2 = dir.path().join("c4_deleted.xlsx");
        let path3 = dir.path().join("c4_inserted.xlsx");

        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Data".into();
            for (c, h) in ["Region", "Category", "Sales", "Notes"].iter().enumerate() {
                sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            }
            let rows = [
                ("East", "Food", 100.0, "ok"),
                ("West", "Tech", 200.0, "ok"),
                ("East", "Tech", 150.0, "ok"),
            ];
            for (idx, (reg, cat, sales, note)) in rows.iter().enumerate() {
                let r = (idx + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text((*reg).into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text((*cat).into()), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(*sales), formula: None });
                sh.set(r, 3, Cell { value: Value::Text((*note).into()), formula: None });
            }
        }
        wb.sheets.push(Sheet::new("Report"));
        let mut model = PivotTableModel::new(
            "PivotC4".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 1, // Category (will be deleted!)
            title: "Category".into(),
            native_name: "Slicer_Cat".into(),
            cache_name: "Slicer_Cat_Cache".into(),
            ..Default::default()
        });
        model.ensure_ext_synced();
        model.modified = true;
        wb.pivots.push(model);

        crate::xlsx::save(&path1, &wb).unwrap();
        let mut loaded = crate::xlsx::load(&path1).unwrap();
        assert_eq!(loaded.pivots.len(), 1);
        assert!(loaded.pivots[0].imported_part.is_some());
        assert!(!loaded.pivots[0].modified);

        // 1) Delete column 1 (Category) inside source A1:D4 -> A1:C4
        apply_structural_wb(&mut loaded, 0, &Structural::DeleteCols { at: 1, n: 1 });
        assert!(loaded.pivots[0].modified, "deleting a column inside source must mark imported pivot modified");
        assert_eq!(loaded.pivots[0].spec.source, (0, 0, 3, 2));
        assert!(loaded.pivots[0].options.slicers.is_empty(), "slicer on deleted column must be dropped");

        crate::xlsx::save(&path2, &loaded).unwrap();
        {
            let cache_def = String::from_utf8(
                crate::xlsx::read_part(&path2, "xl/pivotCache/pivotCacheDefinition1.xml").unwrap(),
            )
            .unwrap();
            assert!(cache_def.contains(r#"ref="A1:C4""#), "cache source ref must match 3 cols: {cache_def}");
            assert!(cache_def.contains(r#"<cacheFields count="3">"#), "cacheFields must be rebuilt to 3: {cache_def}");
            let records = String::from_utf8(
                crate::xlsx::read_part(&path2, "xl/pivotCache/pivotCacheRecords1.xml").unwrap(),
            )
            .unwrap();
            let rdoc = roxmltree::Document::parse(&records).unwrap();
            for rec in rdoc.descendants().filter(|n| n.has_tag_name("r")) {
                assert_eq!(rec.children().filter(|c| c.is_element()).count(), 3, "every record must have 3 fields: {records}");
            }
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path2).unwrap()).unwrap();
            let has_slicer_cache = (0..zip.len())
                .filter_map(|i| zip.by_index(i).ok().and_then(|f| f.name().ok().map(|n| n.into_owned())))
                .any(|name| name.starts_with("xl/slicerCaches/"));
            assert!(!has_slicer_cache, "stale slicerCache for deleted column must be pruned");
        }

        // 2) Reload 3-col file and insert column at index 1 (inside A1:C4 -> A1:D4)
        let mut loaded2 = crate::xlsx::load(&path2).unwrap();
        assert!(!loaded2.pivots[0].modified);
        apply_structural_wb(&mut loaded2, 0, &Structural::InsertCols { at: 1, n: 1 });
        assert!(loaded2.pivots[0].modified, "inserting a column inside source must mark imported pivot modified");
        assert_eq!(loaded2.pivots[0].spec.source, (0, 0, 3, 3));
        crate::xlsx::save(&path3, &loaded2).unwrap();
        {
            let cache_def = String::from_utf8(
                crate::xlsx::read_part(&path3, "xl/pivotCache/pivotCacheDefinition1.xml").unwrap(),
            )
            .unwrap();
            assert!(cache_def.contains(r#"ref="A1:D4""#), "{cache_def}");
            assert!(cache_def.contains(r#"<cacheFields count="4">"#), "{cache_def}");
        }

        // 3) Pure uniform column insert BEFORE source (A1:D4 -> B1:E4) does NOT change field layout
        let mut loaded3 = crate::xlsx::load(&path3).unwrap();
        assert!(!loaded3.pivots[0].modified);
        apply_structural_wb(&mut loaded3, 0, &Structural::InsertCols { at: 0, n: 1 });
        assert_eq!(loaded3.pivots[0].spec.source, (0, 1, 3, 4));
        assert!(!loaded3.pivots[0].modified, "uniform column shift before source should not force rebuild");
    }
}
