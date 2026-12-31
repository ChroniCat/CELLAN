//! Sheet identity changes must keep formula qualifiers and sheet-indexed
//! metadata in step. Callers invalidate their dependency graph and indexed undo
//! history after a successful operation, then recalculate the workbook.

use crate::{model::{Sheet, Workbook}, refs::rewrite_sheet};

fn valid_sheet_label(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 31
        && !name.chars().any(|c| c.is_control() || "[]:*?/\\".contains(c))
        && !name.starts_with('\'') && !name.ends_with('\'')
}

pub(crate) fn valid_name(wb: &Workbook, except: Option<usize>, name: &str) -> bool {
    valid_sheet_label(name)
        && !wb.sheets.iter().enumerate().any(|(i, s)| Some(i) != except && s.name.eq_ignore_ascii_case(name))
}

impl Workbook {
    /// Append only at the destination approved by a compound edit. Its caller
    /// records the new tab and report together in a single transaction.
    pub fn append_blank_report_sheet(&mut self, index: usize, name: &str) -> bool {
        index == self.sheets.len() && insert_sheet(self, index, Sheet::new_blank(name))
    }
}

/// Insert a new sheet while keeping existing local names and pending pivot
/// attachments associated with their original sheets.
pub fn insert_sheet(wb: &mut Workbook, idx: usize, mut sheet: Sheet) -> bool {
    if idx > wb.sheets.len() || !valid_name(wb, None, &sheet.name) { return false; }
    if wb.sheets.iter().any(|existing| existing.identity == sheet.identity) {
        sheet.renew_identity();
    }
    shift_inserted_sheet_indices(wb, idx, 1);
    wb.sheets.insert(idx, sheet);
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// Insert a contiguous set of prepared worksheets or leave the workbook untouched.
pub fn insert_sheets(wb: &mut Workbook, idx: usize, sheets: Vec<Sheet>) -> bool {
    if idx > wb.sheets.len() || sheets.is_empty() || !can_append_sheets(wb, &sheets) { return false; }
    shift_inserted_sheet_indices(wb, idx, sheets.len());
    wb.sheets.splice(idx..idx, sheets);
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// Every prepared sheet has a legal name and identity that collides with neither the workbook
/// nor another prepared sheet.
pub(crate) fn can_append_sheets(wb: &Workbook, sheets: &[Sheet]) -> bool {
    let mut names: std::collections::HashSet<_> = wb.sheets.iter().map(|s| s.name.to_ascii_lowercase()).collect();
    let mut identities: std::collections::HashSet<_> = wb.sheets.iter().map(|s| s.identity).collect();
    sheets.iter().all(|sh| valid_sheet_label(&sh.name)
        && names.insert(sh.name.to_ascii_lowercase()) && identities.insert(sh.identity))
}

fn shift_inserted_sheet_indices(wb: &mut Workbook, idx: usize, count: usize) {
    for op in &mut wb.biff8_row_ops {
        let i = op.sheet_index_mut();
        if *i >= idx { *i = i.saturating_add(count); }
    }
    for (_, local, _) in &mut wb.names {
        if let Some(i) = local.as_mut() && *i >= idx {
            *i += count;
            wb.names_dirty = true;
        }
    }
    if !wb.hidden_names.is_empty() {
        wb.hidden_names = std::mem::take(&mut wb.hidden_names)
            .into_iter()
            .map(|(n, local)| (n, local.map(|i| if i >= idx { i + count } else { i })))
            .collect();
    }
    for (i, ..) in &mut wb.pivot_calc_fields {
        if *i >= idx { *i += count; }
    }
    for p in &mut wb.pivots {
        if p.target_sheet >= idx { p.target_sheet += count; }
    }
    if !wb.calc_pending_sheets.is_empty() {
        let old_pending = std::mem::take(&mut wb.calc_pending_sheets);
        for s in old_pending {
            wb.calc_pending_sheets
                .insert(if s >= idx { s.saturating_add(count) } else { s });
        }
    }
}

/// Remove/decrement workbook-level sheet-indexed metadata after removing a sheet
/// at `removed_idx` (exact inverse of [`shift_inserted_sheet_indices`] for
/// pivot-sheet removal paths where `wb.pivots` is reinstalled separately).
/// Returns `true` if any sheet-scoped defined name in `wb.names` was removed or shifted.
pub(crate) fn shift_removed_sheet_indices(wb: &mut Workbook, removed_idx: usize) -> bool {
    wb.biff8_row_ops.retain_mut(|op| {
        let i = op.sheet_index_mut();
        if *i == removed_idx {
            false
        } else {
            if *i > removed_idx {
                *i -= 1;
            }
            true
        }
    });
    let mut names_changed = false;
    wb.names.retain_mut(|(_, local, _)| {
        if let Some(i) = local.as_mut() {
            if *i == removed_idx {
                names_changed = true;
                return false;
            }
            if *i > removed_idx {
                *i -= 1;
                names_changed = true;
            }
        }
        true
    });
    if names_changed {
        wb.names_dirty = true;
    }
    if !wb.hidden_names.is_empty() {
        wb.hidden_names = std::mem::take(&mut wb.hidden_names)
            .into_iter()
            .filter_map(|(n, local)| match local {
                Some(i) if i == removed_idx => None,
                Some(i) if i > removed_idx => Some((n, Some(i - 1))),
                other => Some((n, other)),
            })
            .collect();
    }
    wb.pivot_calc_fields.retain_mut(|entry| {
        if entry.0 == removed_idx {
            false
        } else {
            if entry.0 > removed_idx {
                entry.0 -= 1;
            }
            true
        }
    });
    if !wb.calc_pending_sheets.is_empty() {
        let old_pending = std::mem::take(&mut wb.calc_pending_sheets);
        for s in old_pending {
            if s < removed_idx {
                wb.calc_pending_sheets.insert(s);
            } else if s > removed_idx {
                wb.calc_pending_sheets.insert(s - 1);
            }
        }
    }
    names_changed
}

/// Rename an existing sheet. Invalid/duplicate names and unchanged names return
/// false without modifying the workbook.
pub fn rename_sheet(wb: &mut Workbook, idx: usize, name: &str) -> bool {
    rename_impl(wb, idx, name, None)
}

pub(crate) fn rename_with_history(wb: &mut Workbook, idx: usize, name: &str) -> Option<RenameReferences> {
    let mut changes = RenameReferences::default();
    rename_impl(wb, idx, name, Some(&mut changes)).then_some(changes)
}

fn rename_impl(wb: &mut Workbook, idx: usize, name: &str, journal: Option<&mut RenameReferences>) -> bool {
    let name = name.trim();
    if idx >= wb.sheets.len() || !valid_name(wb, Some(idx), name)
        || wb.sheets[idx].name == name
    {
        return false;
    }
    let old = wb.sheets[idx].name.clone();
    let sid = wb.sheets[idx].identity;
    wb.sheets[idx].name = name.to_owned();
    for p in &mut wb.pivots {
        if p.source_sheet_id == Some(sid) || p.source_sheet.eq_ignore_ascii_case(&old) {
            p.source_sheet = name.to_owned();
            p.source_sheet_id = Some(sid);
            if p.imported_part.is_none() {
                p.modified = true;
            }
        }
    }
    rewrite_qualifiers(wb, &old, Some(name), None, &[], journal);
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// Delete a sheet, preserving at least one sheet. Deleted-sheet references
/// become explicit errors, so later reuse of its name cannot retarget them.
/// Something outside the sheets in `removed` reads one of them: a formula, a name, a rule, a
/// chart, a link, a report built on its cells, or a slicer shown on it.
pub fn has_outside_consumers(wb: &Workbook, removed: &[usize]) -> bool {
    let is_removed = |i: usize| removed.contains(&i);
    let names: Vec<&str> =
        removed.iter().filter_map(|&i| wb.sheets.get(i)).map(|s| s.name.as_str()).collect();
    if wb.pivots.iter().any(|p| {
        !is_removed(p.target_sheet) && names.iter().any(|n| p.source_sheet.eq_ignore_ascii_case(n))
    }) {
        return true;
    }
    let mut draft = wb.clone();
    draft.names.retain(|(_, scope, _)| scope.is_none_or(|i| !is_removed(i)));
    // The removed sheets may read each other.
    for &i in removed {
        let Some(sheet) = draft.sheets.get_mut(i) else { return false };
        let (name, identity) = (std::mem::take(&mut sheet.name), sheet.identity);
        *sheet = Sheet::new(name);
        sheet.identity = identity;
    }
    let mut order = removed.to_vec();
    order.sort_unstable_by(|a, b| b.cmp(a));
    order.into_iter().any(|i| {
        delete_with_history(&mut draft, i)
            .is_none_or(|r| !r.references.0.is_empty() || !r.pivots.detached_slicers.is_empty())
    })
}

/// [`has_outside_consumers`] for an edit that removes sheets and also puts back what read them,
/// such as undoing the move of a report to a new sheet. `edit` runs on a copy.
pub fn leaves_outside_consumers(
    wb: &Workbook,
    removed: &[usize],
    edit: impl FnOnce(&mut Workbook) -> bool,
) -> bool {
    let mut after = wb.clone();
    if !edit(&mut after) {
        return true;
    }
    let mut gone = Vec::with_capacity(removed.len());
    for sheet in removed.iter().filter_map(|&i| wb.sheets.get(i)) {
        let mut blank = Sheet::new(sheet.name.clone());
        blank.identity = sheet.identity;
        gone.push(after.sheets.len());
        if !insert_sheet(&mut after, gone[gone.len() - 1], blank) {
            return true;
        }
    }
    has_outside_consumers(&after, &gone)
}

pub fn delete_sheet(wb: &mut Workbook, idx: usize) -> bool {
    delete_with_history(wb, idx).is_some()
}

#[derive(Clone, Default)]
pub struct DeletedSheetPivots {
    pub(crate) row_ops: Vec<(usize, crate::model::BiffRowOp)>,
    // Only an insertion stores its removed definitions here. Deletion has
    // a separate journal with the same positions and hidden attributes.
    pub(crate) insertion_definitions: Vec<(String,Option<usize>,String)>,
    pub(crate) local_name_positions: Vec<usize>,
    pub(crate) local_hidden_names: Vec<String>,
    pub(crate) pivots: Vec<(usize, crate::pivot_engine::PivotTableModel)>,
    pub(crate) external_pivots: Vec<(usize, crate::pivot_parse::external::ExternalPivot)>,
    pub(crate) pivot_shifts: Vec<(usize, (String, u8, u32, u32, bool))>,
    pub(crate) pivot_calc_fields: Vec<(usize, (usize, String, String))>,
    // Surviving reports which fell back to their own tab when this tab was
    // removed. (report target sheet identity, pivot id, slicer id), sorted.
    pub(crate) detached_slicers: Vec<(u64, u64, u64)>,
}

impl std::fmt::Debug for DeletedSheetPivots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeletedSheetPivots")
            .field("pivots", &self.pivots.len())
            .field("external_pivots", &self.external_pivots.len())
            .field("pivot_shifts", &self.pivot_shifts.len())
            .field("pivot_calc_fields", &self.pivot_calc_fields.len())
            .finish()
    }
}

pub(crate) struct DeletedSheetRecord {
    pub sheet: Sheet,
    pub local_names: Vec<(String, Option<usize>, String)>,
    pub references: RenameReferences,
    pub pivots: DeletedSheetPivots,
}

pub(crate) fn delete_with_history(wb: &mut Workbook, idx: usize) -> Option<DeletedSheetRecord> {
    if wb.sheets.len() <= 1 || idx >= wb.sheets.len() { return None; }
    // 删除前保留完整标签顺序：三维区间的邻居必须按原区间求，
    // 不能用全局 prev/next（反向区间/唯一成员会取错）。
    let order: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let mut removed_sheet = wb.sheets.remove(idx);
    let removed_sid = removed_sheet.identity;
    // H-16: hydrate disk-backed lazy pictures before moving `removed_sheet` into undo history
    // so `delete_sheet -> slim & save -> undo -> save` never loses pictures.
    if removed_sheet
        .pictures
        .iter()
        .any(|p| p.data.is_none() && !p.part.is_empty())
    {
        let mut zip_src = wb.open_media_zip_source();
        const HYDRATE_CAP: usize = crate::sync::MAX_MEDIA_ASSET_BYTES as usize;
        for pic in &mut removed_sheet.pictures {
            if pic.data.is_none() && !pic.part.is_empty() {
                if let Some(data) = wb
                    .sheets
                    .iter()
                    .flat_map(|s| s.pictures.iter())
                    .find(|other| other.part == pic.part && other.data.is_some())
                    .and_then(|other| other.data.clone())
                {
                    pic.data = Some(data);
                } else if let Some(src) = zip_src.as_mut()
                    && let Some(bytes) = src.read_part(&pic.part, HYDRATE_CAP)
                {
                    pic.data = Some(std::sync::Arc::new(bytes));
                }
            }
        }
    }
    if !removed_sheet.pictures.is_empty() && removed_sheet.source_part.is_some() {
        crate::xlsx::SheetOrigins::check_hydrated_pictures(wb, &removed_sheet);
    }
    if !wb.calc_pending_sheets.is_empty() {
        let old_pending = std::mem::take(&mut wb.calc_pending_sheets);
        for s in old_pending {
            if s < idx {
                wb.calc_pending_sheets.insert(s);
            } else if s > idx {
                wb.calc_pending_sheets.insert(s - 1);
            }
        }
    }
    let mut row_ops = Vec::new();
    for (pos,mut op) in std::mem::take(&mut wb.biff8_row_ops).into_iter().enumerate() {
        let i = op.sheet_index_mut();
        if *i == idx {
            row_ops.push((pos,op));
        } else {
            if *i > idx { *i -= 1; }
            wb.biff8_row_ops.push(op);
        }
    }
    let old = removed_sheet.name.clone();
    let mut local_names = Vec::new();
    let mut local_name_positions = Vec::new();
    let mut kept_names = Vec::with_capacity(wb.names.len());
    for (orig_pos, entry) in std::mem::take(&mut wb.names).into_iter().enumerate() {
        if entry.1 == Some(idx) {
            local_names.push(entry);
            local_name_positions.push(orig_pos);
            wb.names_dirty = true;
        } else {
            kept_names.push(entry);
        }
    }
    wb.names = kept_names;
    for (_, local, _) in &mut wb.names {
        if let Some(i) = local.as_mut() {
            if *i > idx { *i -= 1; wb.names_dirty = true; }
        }
    }
    let mut local_hidden_names = Vec::new();
    if !wb.hidden_names.is_empty() {
        wb.hidden_names = std::mem::take(&mut wb.hidden_names)
            .into_iter()
            .filter_map(|(n, local)| match local {
                Some(i) if i == idx => {
                    local_hidden_names.push(n);
                    None
                }
                Some(i) if i > idx => Some((n, Some(i - 1))),
                other => Some((n, other)),
            })
            .collect();
    }
    let surviving_pivot_names: std::collections::HashSet<String> = wb
        .pivots
        .iter()
        .filter(|p| p.target_sheet != idx)
        .map(|p| p.name.to_ascii_lowercase())
        .chain(
            wb.external_pivots
                .iter()
                .filter(|p| p.sheet_id != removed_sid)
                .map(|p| p.name.to_ascii_lowercase()),
        )
        .collect();
    let deleted_pivot_names: Vec<String> = wb
        .pivots
        .iter()
        .filter(|p| p.target_sheet == idx)
        .map(|p| p.name.clone())
        .chain(
            wb.external_pivots
                .iter()
                .filter(|p| p.sheet_id == removed_sid)
                .map(|p| p.name.clone()),
        )
        .filter(|name| !surviving_pivot_names.contains(&name.to_ascii_lowercase()))
        .collect();
    let mut references = RenameReferences::default();
    rewrite_qualifiers(
        wb,
        &old,
        None,
        Some(&order),
        &deleted_pivot_names,
        Some(&mut references),
    );

    let mut deleted_shifts = Vec::new();
    let mut kept_shifts = Vec::with_capacity(wb.pivot_shifts.len());
    for (orig_pos, entry) in std::mem::take(&mut wb.pivot_shifts).into_iter().enumerate() {
        if entry.0.eq_ignore_ascii_case(&old) {
            deleted_shifts.push((orig_pos, entry));
        } else {
            kept_shifts.push(entry);
        }
    }
    wb.pivot_shifts = kept_shifts;

    let mut deleted_calc_fields = Vec::new();
    let mut kept_calc_fields = Vec::with_capacity(wb.pivot_calc_fields.len());
    for (orig_pos, mut entry) in std::mem::take(&mut wb.pivot_calc_fields).into_iter().enumerate() {
        if entry.0 == idx {
            deleted_calc_fields.push((orig_pos, entry));
        } else {
            if entry.0 > idx { entry.0 -= 1; }
            kept_calc_fields.push(entry);
        }
    }
    wb.pivot_calc_fields = kept_calc_fields;

    let mut deleted_pivots = Vec::new();
    let mut removed_parts = Vec::new();
    let mut kept_pivots = Vec::with_capacity(wb.pivots.len());
    for (orig_pos, mut p) in std::mem::take(&mut wb.pivots).into_iter().enumerate() {
        if p.target_sheet == idx {
            if let Some(part) = &p.imported_part {
                removed_parts.push(part.clone());
            }
            deleted_pivots.push((orig_pos, p));
        } else {
            if p.target_sheet > idx {
                p.target_sheet -= 1;
            }
            kept_pivots.push(p);
        }
    }
    wb.pivots = kept_pivots;
    let mut detached_slicers = Vec::new();
    for p in &mut wb.pivots {
        for s in &mut p.options.slicers {
            if s.display_sheet == Some(removed_sid) {
                if let Some(host) = wb.sheets.get(p.target_sheet) {
                    detached_slicers.push((host.identity, p.id, s.id));
                }
                s.display_sheet = None;
            }
        }
    }
    detached_slicers.sort_unstable();
    let mut deleted_external_pivots = Vec::new();
    let mut kept_external_pivots = Vec::with_capacity(wb.external_pivots.len());
    for (orig_pos, p) in std::mem::take(&mut wb.external_pivots).into_iter().enumerate() {
        if p.sheet_id == removed_sid {
            if !p.part.is_empty() {
                removed_parts.push(p.part.clone());
            }
            deleted_external_pivots.push((orig_pos, p));
        } else {
            kept_external_pivots.push(p);
        }
    }
    wb.external_pivots = kept_external_pivots;
    wb.pivots_removed_parts.extend(removed_parts.iter().cloned());

    wb.bump_coord_epoch();
    wb.dirty = true;
    Some(DeletedSheetRecord {
        sheet: removed_sheet,
        local_names,
        references,
        pivots: DeletedSheetPivots {
            insertion_definitions: Vec::new(),
            row_ops,
            local_name_positions,
            local_hidden_names,
            pivots: deleted_pivots,
            external_pivots: deleted_external_pivots,
            pivot_shifts: deleted_shifts,
            pivot_calc_fields: deleted_calc_fields,
            detached_slicers,
        },
    })
}

pub(crate) fn restore_insert_metadata(wb: &mut Workbook, idx: usize, deleted: &DeletedSheetPivots) {
    restore_local_names(wb,idx,&deleted.insertion_definitions,deleted);
    restore_sheet_pivots(wb,idx,deleted);
}

fn restore_local_names(
    wb: &mut Workbook, idx: usize, local_names: &[(String,Option<usize>,String)],
    deleted_pivots: &DeletedSheetPivots,
) {
    // Restore original sheet-scoped names at their exact original positions.
    for (k, (n, _, f)) in local_names.iter().enumerate() {
        let item = (n.clone(), Some(idx), f.clone());
        if let Some(&orig_pos) = deleted_pivots.local_name_positions.get(k) {
            let pos = orig_pos.min(wb.names.len());
            wb.names.insert(pos, item);
        } else {
            wb.names.push(item);
        }
        wb.names_dirty = true;
    }
    for hidden_key in &deleted_pivots.local_hidden_names {
        wb.hidden_names.insert((hidden_key.clone(), Some(idx)));
        wb.names_dirty = true;
    }

}

/// Puts the pivot tables of a removed sheet back at their original positions.
pub(crate) fn restore_sheet_pivots(wb: &mut Workbook, idx: usize, deleted: &DeletedSheetPivots) {
    for (orig_pos, p) in &deleted.pivots {
        let mut p = p.clone();
        p.target_sheet = idx;
        if let Some(part) = &p.imported_part {
            if let Some(pos) = wb.pivots_removed_parts.iter().position(|r| r == part) {
                wb.pivots_removed_parts.remove(pos);
            } else {
                // If an intermediate save already stripped the imported part from disk,
                // mark the restored pivot modified so the next save regenerates its XML.
                p.modified = true;
            }
        }
        let pos = (*orig_pos).min(wb.pivots.len());
        wb.pivots.insert(pos, p);
    }
    let restored_sid = wb.sheets.get(idx).map(|s| s.identity);
    if !deleted.detached_slicers.is_empty() && restored_sid.is_some() {
        for p in &mut wb.pivots {
            let Some(host) = wb.sheets.get(p.target_sheet) else { continue };
            for s in &mut p.options.slicers {
                if s.display_sheet.is_none()
                    && deleted.detached_slicers.binary_search(&(host.identity, p.id, s.id)).is_ok()
                {
                    s.display_sheet = restored_sid;
                }
            }
        }
    }
    for (orig_pos, ep) in &deleted.external_pivots {
        let mut ep = ep.clone();
        if let Some(sid) = restored_sid {
            ep.sheet_id = sid;
        }
        if !ep.part.is_empty()
            && let Some(pos) = wb.pivots_removed_parts.iter().position(|r| r == &ep.part)
        {
            wb.pivots_removed_parts.remove(pos);
        }
        let pos = (*orig_pos).min(wb.external_pivots.len());
        wb.external_pivots.insert(pos, ep);
    }
}

pub(crate) fn restore_deleted_sheet(
    wb: &mut Workbook,
    idx: usize,
    mut sheet: Sheet,
    local_names: &[(String, Option<usize>, String)],
    references: &RenameReferences,
    deleted_pivots: &DeletedSheetPivots,
) -> bool {
    if idx > wb.sheets.len() || !valid_name(wb, None, &sheet.name) {
        return false;
    }
    wb.package_revision.sheet_origins.adopt_restored_source(&mut sheet);
    // Hydration for H16 is not an image edit. A sourced worksheet can reuse
    // its verified drawing (including unknown blip extensions). If the part
    // is actually missing, detach_restored_sheet forces full reconstruction.
    if !sheet.pictures.is_empty() && sheet.source_cells.is_none() {
        sheet.pictures_dirty = true;
    }
    // First shift names/pivots back up and re-insert sheet
    if !insert_sheet(wb, idx, sheet) {
        return false;
    }
    // Restore cross-sheet formula qualifiers that were rewritten to #REF!
    // Run BEFORE re-inserting `local_names` so `ReferenceField::Name(i)` matches
    // the exact post-delete `wb.names` indices recorded during `delete_with_history`.
    // Note: field sheet indices in `references` were recorded AFTER removing `idx`,
    // so any sheet index >= idx in `references` now points to `si + 1` in `wb`.
    let shift_field = |f: &ReferenceField| -> ReferenceField {
        match f {
            &ReferenceField::Formula(si, k) => ReferenceField::Formula(if si >= idx { si + 1 } else { si }, k),
            &ReferenceField::Conditional(si, bi, ri, n) => ReferenceField::Conditional(if si >= idx { si + 1 } else { si }, bi, ri, n),
            &ReferenceField::Validation(si, vi, fi) => ReferenceField::Validation(if si >= idx { si + 1 } else { si }, vi, fi),
            ReferenceField::TableCalcCol(si, ti, col) => ReferenceField::TableCalcCol(if *si >= idx { *si + 1 } else { *si }, *ti, col.clone()),
            &ReferenceField::Hyperlink(si, r, c) => ReferenceField::Hyperlink(if si >= idx { si + 1 } else { si }, r, c),
            &ReferenceField::Chart(si, ci, s, fi) => ReferenceField::Chart(if si >= idx { si + 1 } else { si }, ci, s, fi),
            &ReferenceField::ChartFragment(si, ci, series, slot) => ReferenceField::ChartFragment(if si >= idx { si + 1 } else { si }, ci, series, slot),
            &ReferenceField::TextBoxLink(si, ti) => ReferenceField::TextBoxLink(if si >= idx { si + 1 } else { si }, ti),
            &ReferenceField::Name(i) => ReferenceField::Name(i),
            &ReferenceField::SourceInput(i) => ReferenceField::SourceInput(i),
            &ReferenceField::SourceTarget(i) => ReferenceField::SourceTarget(i),
            &ReferenceField::SparkSource(si, i) => ReferenceField::SparkSource(if si >= idx { si + 1 } else { si }, i),
            &ReferenceField::Pivot(i) => ReferenceField::Pivot(i),
        }
    };
    let remapped: std::collections::HashMap<ReferenceField, (String, String)> = references
        .0
        .iter()
        .map(|(k, v)| (shift_field(k), v.clone()))
        .collect();
    for (field, (before, after)) in &remapped {
        if read_reference_field(wb, field) == Some(after.as_str()) {
            write_reference_field(wb, field, before);
        }
    }

    restore_local_names(wb, idx, local_names, deleted_pivots);

    // Restore pivots and pivot metadata that belonged to the deleted sheet at original positions.
    restore_sheet_pivots(wb, idx, deleted_pivots);
    for (orig_pos, entry) in deleted_pivots.pivot_calc_fields.iter() {
        let mut entry = entry.clone();
        entry.0 = idx;
        let pos = (*orig_pos).min(wb.pivot_calc_fields.len());
        wb.pivot_calc_fields.insert(pos, entry);
    }
    for &(pos, mut op) in &deleted_pivots.row_ops {
        *op.sheet_index_mut() = idx;
        wb.biff8_row_ops.insert(pos.min(wb.biff8_row_ops.len()), op);
    }
    for (orig_pos, entry) in deleted_pivots.pivot_shifts.iter() {
        let pos = (*orig_pos).min(wb.pivot_shifts.len());
        wb.pivot_shifts.insert(pos, entry.clone());
    }

    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// Move a sheet from `from` to `to` (arbitrary reorder, shifting sheets in between).
pub fn reorder_sheet(wb: &mut Workbook, from: usize, to: usize) -> bool {
    if from == to || from >= wb.sheets.len() || to >= wb.sheets.len() {
        return false;
    }
    let mut cur = from;
    while cur < to {
        if !move_sheet(wb, cur, cur + 1) {
            return false;
        }
        cur += 1;
    }
    while cur > to {
        if !move_sheet(wb, cur, cur - 1) {
            return false;
        }
        cur -= 1;
    }
    true
}

/// Swap two tab positions, matching the app's move-left/move-right operation.
pub fn move_sheet(wb: &mut Workbook, from: usize, to: usize) -> bool {
    if from == to || from >= wb.sheets.len() || to >= wb.sheets.len() { return false; }
    wb.sheets.swap(from, to);
    let remap = |i: usize| if i == from { to } else if i == to { from } else { i };
    for (_, local, _) in &mut wb.names {
        if let Some(i) = local.as_mut() {
            let mapped = remap(*i);
            wb.names_dirty |= *i != mapped;
            *i = mapped;
        }
    }
    if !wb.hidden_names.is_empty() {
        wb.hidden_names = std::mem::take(&mut wb.hidden_names)
            .into_iter()
            .map(|(n, local)| (n, local.map(remap)))
            .collect();
    }
    for op in &mut wb.biff8_row_ops {
        let i = op.sheet_index_mut();
        *i = remap(*i);
    }
    for p in &mut wb.pivots { p.target_sheet = remap(p.target_sheet); }
    for (si, ..) in &mut wb.pivot_calc_fields { *si = remap(*si); }
    if !wb.calc_pending_sheets.is_empty() {
        wb.calc_pending_sheets = std::mem::take(&mut wb.calc_pending_sheets)
            .into_iter()
            .map(remap)
            .collect();
    }
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// 一个来源对应一组分配结果。分配完成后只扫一次原表达式，目标名不再参与匹配。
#[derive(Default)]
pub(crate) struct TransferBindings {
    sheets: std::collections::HashMap<String, String>,
    changed_sheets: bool,
    tables: std::collections::HashMap<String, String>,
    source_sheet: Option<usize>,
    names: std::collections::HashMap<Option<usize>, std::collections::HashSet<String>>,
}

pub(crate) fn used_table_names(wb: &Workbook) -> std::collections::HashSet<String> {
    wb.sheets.iter().flat_map(|s| &s.tables)
        .flat_map(|t| [&t.name, &t.display])
        .chain(wb.names.iter().map(|(n, _, _)| n))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

impl TransferBindings {
    pub(crate) fn sheet(&self, old: &str) -> Option<&str> {
        self.sheets.get(&old.to_ascii_lowercase()).map(String::as_str)
    }

    fn reserve_names(&mut self, book: &Workbook) {
        if self.changed_tables() {
            for (alias, scope, _) in &book.names {
                let key = alias.to_ascii_lowercase();
                if self.tables.contains_key(&key) {
                    self.names.entry(*scope).or_default().insert(key);
                }
            }
        }
    }

    pub(crate) fn table(&self, old: &str, structured: bool) -> Option<&str> {
        let key = old.to_ascii_lowercase();
        let next = self.tables.get(&key)?;
        if !structured && (crate::looks_like_a1_cell_name(old)
            || [None, self.source_sheet].iter().any(|k| self.names.get(k).is_some_and(|s| s.contains(&key))))
        {
            return None;
        }
        Some(next)
    }

    pub(crate) fn changed_tables(&self) -> bool {
        !self.tables.is_empty()
    }

    pub(crate) fn single_sheet_hint(&self) -> Option<&str> {
        (self.sheets.len() == 1 && self.tables.is_empty())
            .then(|| self.sheets.keys().next().map(String::as_str)).flatten()
    }

    pub(crate) fn add(
        &mut self,
        old: &str,
        sheet: &mut Sheet,
        taken: &mut std::collections::HashSet<String>,
    ) {
        self.changed_sheets |= !sheet.name.eq_ignore_ascii_case(old);
        self.sheets.insert(old.to_ascii_lowercase(), sheet.name.clone());
        for table in &mut sheet.tables {
            let base = if table.name.is_empty() { "Table1" } else { &table.name };
            let mut next = base.to_owned();
            let mut k = 2usize;
            while !taken.insert(next.to_ascii_lowercase()) {
                next = format!("{base}_{k}");
                k += 1;
            }
            for name in [&table.name, &table.display] {
                if !name.is_empty() && !name.eq_ignore_ascii_case(&next) {
                    self.tables.insert(name.to_ascii_lowercase(), next.clone());
                }
            }
            table.name = next.clone();
            table.display = next;
        }
        if !sheet.tables.is_empty() {
            sheet.tables_dirty = true;
            sheet.filter_dirty = true;
        }
    }

    pub(crate) fn rewrite(&self, f: &str) -> String {
        crate::refs::rewrite_placed_references(f, self)
    }

    pub(crate) fn apply(&self, sheet: &mut Sheet) {
        if !self.changed_tables() && !self.changed_sheets {
            return;
        }
        let transform = crate::refs::SheetTransform::Place(self);
        sheet.rewrite_for_placement(transform);
        visit_sheet_metadata_references(std::slice::from_mut(sheet), |field, text| {
            if text.is_empty() {
                return None;
            }
            let next = match field {
                ReferenceField::SparkSource(..) => self.sheet(text)?.to_owned(),
                ReferenceField::Hyperlink(..) => {
                    let (prefix, location) = text.strip_prefix('#').map_or(("", text), |s| ("#", s));
                    format!("{prefix}{}", self.rewrite(location))
                }
                ReferenceField::ChartFragment(_, _, _, slot) => {
                    let mut xml = text.to_owned();
                    let parent = if slot == 0 { "datalabelsRange" } else { "numRef" };
                    crate::charts::rewrite_xml_fragment_formulas(
                        &mut xml, parent, true, |f| self.rewrite(f),
                    );
                    xml
                }
                // Pivot report names belong to a separate workbook index.
                ReferenceField::Chart(_, _, usize::MAX, 1) => return None,
                _ => self.rewrite(text),
            };
            (next != text).then_some(next)
        });
    }
}

/// A worker needs only the names that are occupied, not a clone of the receiver.
pub struct ImportNames {
    sheets: std::collections::HashSet<String>,
    tables: std::collections::HashSet<String>,
}

impl ImportNames {
    pub fn capture(target: &Workbook) -> Self {
        Self {
            sheets: target.sheets.iter().map(|s| s.name.to_ascii_lowercase()).collect(),
            tables: used_table_names(target),
        }
    }

    pub fn bind(mut self, source: &mut Workbook) {
        let mut bindings = TransferBindings::default();
        for sheet in &mut source.sheets {
            let old = sheet.name.clone();
            let mut n = 2usize;
            while !self.sheets.insert(sheet.name.to_ascii_lowercase()) {
                let suffix = format!(" ({n})");
                let prefix: String = old.chars()
                    .take(31usize.saturating_sub(suffix.chars().count())).collect();
                sheet.name = format!("{prefix}{suffix}");
                n += 1;
            }
            bindings.add(&old, sheet, &mut self.tables);
        }
        if bindings.changed_tables() || bindings.changed_sheets {
            bindings.reserve_names(source);
            for (_, owner, formula) in &mut source.names {
                bindings.source_sheet = *owner;
                *formula = bindings.rewrite(formula);
            }
            for (si, sheet) in source.sheets.iter_mut().enumerate() {
                bindings.source_sheet = Some(si);
                bindings.apply(sheet);
            }
        }
    }
}

/// Keep global definitions global except for colliding constants. A literal
/// may be made local without changing its evaluation context. A non-constant
/// or a dependent global needs a full definition graph before it can move.
pub fn prepare_import_definitions(target: &Workbook, source: &mut Workbook) -> Result<(), &'static str> {
    if source.names.is_empty() { return Ok(()); }
    let taken = used_table_names(target);
    let clashes = |n: &str| taken.contains(&n.to_ascii_lowercase());
    let mut localize = false;
    let mut scalar_only = true;
    let mut locals = std::collections::HashSet::new();
    for (n,owner,f) in &source.names {
        if let Some(i) = *owner {
            if i >= source.sheets.len() { return Err("来源名称的工作表无效，未导入"); }
            locals.insert((i,n.to_ascii_lowercase()));
        } else {
            localize |= clashes(n);
            scalar_only &= matches!(crate::formula::parse(f.trim_start_matches('=')),
                Ok(crate::formula::Node::Number(_) | crate::formula::Node::Text(_) |
                   crate::formula::Node::Bool(_)));
        }
    }
    if !localize { return Ok(()); }
    if !scalar_only { return Err("无法无损处理重名的工作簿公式定义，未导入。请先为重名项改名"); }
    let mut projected = source.names.len();
    let names = std::mem::take(&mut source.names);
    for (n,scope,f) in names {
        if scope.is_some() || !clashes(&n) {
            source.names.push((n,scope,f));
            continue;
        }
        projected = projected.saturating_add(source.sheets.len().saturating_sub(1));
        if projected > 65_536 { return Err("导入后的同名定义过多，未导入。请先更名"); }
        let key = n.to_ascii_lowercase();
        let hidden = source.is_name_hidden(&n,None);
        source.hidden_names.remove(&(n.clone(),None));
        source.hidden_names.remove(&(key.clone(),None));
        for i in 0..source.sheets.len() {
            if locals.contains(&(i,key.clone())) { continue; }
            source.names.push((n.clone(),Some(i),f.clone()));
            if hidden { source.mark_name_hidden(&n,Some(i)); }
        }
    }
    Ok(())
}

pub fn append_import_definitions(target: &mut Workbook, source: &mut Workbook, offset: usize) {
    if source.names.is_empty() { return; }
    for (n,scope,f) in std::mem::take(&mut source.names) {
        let dest = scope.map(|i| i + offset);
        if source.is_name_hidden(&n,scope) {
            target.mark_name_hidden(&n,dest);
        }
        target.names.push((n,dest,f));
    }
    target.names_dirty = true;
}

/// 为复制/导入的工作表准备独立部件身份、唯一表名与可落盘的新图表副本。
pub fn prepare_cloned_sheet_objects(wb: &Workbook, sheet: &mut Sheet, orig_name: &str) {
    prepare_single_clone(wb, sheet, orig_name, None);
}

fn prepare_single_clone(wb: &Workbook, sheet: &mut Sheet, orig_name: &str, from: Option<usize>) -> TransferBindings {
    let mut bindings = TransferBindings::default();
    let mut taken = if sheet.tables.is_empty() { Default::default() } else { used_table_names(wb) };
    bindings.add(orig_name, sheet, &mut taken);
    if from.is_some() {
        bindings.reserve_names(wb);
        bindings.source_sheet = from;
    }
    bindings.apply(sheet);
    prepare_bound_sheet_objects(wb, sheet);
    bindings
}

/// 批量导入已预先分配名称和改写引用，此处不得以新名称再次改写。
pub fn prepare_bound_sheet_objects(wb: &Workbook, sheet: &mut Sheet) {
    sheet.renew_identity();
    sheet.edited = true;
    if !sheet.notes.is_empty() {
        sheet.notes_dirty = true;
    }
    if !sheet.threads.is_empty() {
        sheet.threads_dirty = true;
    }
    if sheet.page != crate::page::PageSetup::default() {
        sheet.page_dirty = true;
    }
    if sheet.freeze.is_some() {
        sheet.freeze_dirty = true;
    }
    if sheet.filter.is_some() || !sheet.hidden_rows.is_empty() {
        sheet.filter_dirty = true;
    }
    if !sheet.cols.is_empty()
        || !sheet.rows.is_empty()
        || (sheet.cols.default_size() - crate::layout::DEFAULT_COL_W).abs() > 1e-4
        || (sheet.rows.default_size() - crate::layout::DEFAULT_ROW_H).abs() > 1e-4
        || !sheet.hidden_rows.is_empty()
        || !sheet.hidden_rows_user.is_empty()
        || !sheet.hidden_cols.is_empty()
        || !sheet.auto_row_heights.is_empty()
        || !sheet.row_levels.is_empty()
        || !sheet.col_levels.is_empty()
    {
        sheet.layout_dirty = true;
    }
    sheet.sparklines_dirty |= !sheet.sparklines.is_empty();
    sheet.textboxes_dirty |= !sheet.textboxes.is_empty();
    if !sheet.pictures.is_empty() {
        if sheet
            .pictures
            .iter()
            .any(|p| p.data.is_none() && !p.part.is_empty())
            && let Some(mut zip_src) = wb.open_media_zip_source()
        {
            const HYDRATE_CAP: usize = crate::sync::MAX_MEDIA_ASSET_BYTES as usize;
            for pic in &mut sheet.pictures {
                if pic.data.is_none()
                    && !pic.part.is_empty()
                    && let Some(bytes) = zip_src.read_part(&pic.part, HYDRATE_CAP)
                {
                    pic.data = Some(std::sync::Arc::new(bytes));
                }
            }
        }
        sheet.pictures_dirty = true;
    }
    if sheet.protection.is_some() {
        sheet.protect_dirty = true;
    }
    if !sheet.protected_ranges.is_empty() {
        sheet.protected_ranges_dirty = true;
    }
    if sheet.tab_color.is_some() {
        sheet.tab_color_dirty = true;
    }
    if !sheet.ignored_errors.is_empty() {
        sheet.ignored_errors_dirty = true;
    }
    if sheet.zoom_scale != 100 || !sheet.show_gridlines || !sheet.show_headings {
        sheet.view_dirty = true;
    }
    if !sheet.outline_summary_below || !sheet.outline_summary_right || !sheet.outline_symbols {
        sheet.outline_pr_dirty = true;
    }
    if !sheet.hyperlinks.is_empty() {
        sheet.hyperlinks_dirty = true;
    }
    if !sheet.merges.is_empty() {
        sheet.merges_dirty = true;
    }
    if !sheet.cf.blocks.is_empty() {
        sheet.cf_dirty = true;
    }
    if !sheet.dv.is_empty() {
        sheet.dv_dirty = true;
    }
    if !sheet.styles.is_empty() {
        sheet.styles_dirty = true;
    }
    if !sheet.row_styles.is_empty() {
        sheet.row_styles_dirty = true;
        sheet.styles_dirty = true;
    }
    if !sheet.col_styles.is_empty() {
        sheet.col_styles_dirty = true;
        sheet.styles_dirty = true;
    }
    if !sheet.rich.is_empty() {
        sheet.rich_dirty = true;
    }
    if !sheet.scenarios.is_empty()
        || sheet.scenario_settings != crate::scenarios::ScenarioSettings::default()
        || sheet.scenario_settings.has_source()
    {
        sheet.scenarios_dirty = true;
    }
    if sheet.hidden || sheet.very_hidden {
        sheet.hidden_dirty = true;
    }
    sheet.deleted_charts.clear();
    sheet.overwritten_vm.clear();
    // 图表对象：过滤掉无法重建模型的 Unknown 图表，其余清空源部件路径与 is_chartex，
    // 保存时按新图表写入独立 chartN.xml + drawingN.xml，并改写指向原表的引用
    if !sheet.charts.is_empty() {
        sheet
            .charts
            .retain(|ch| !matches!(ch.kind, crate::charts::ChartKind::Unknown));
    }
    if !sheet.charts.is_empty() {
        for ch in sheet.charts.iter_mut() {
            ch.uid = crate::charts::ChartUid::next();
            ch.part.clear();
            ch.drawing.clear();
            ch.is_chartex = false;
            ch.ref_fixes.clear();
        }
        sheet.charts_dirty = true;
    }
}

/// 确定性克隆同工作簿中的工作表 `from` 并以 `name` 插入到 `to`（单机与协作共用的单一真源）。
pub fn duplicate_sheet_in_workbook(wb: &mut Workbook, from: usize, to: usize, name: &str) -> bool {
    duplicate_sheet_from_view(wb, from, to, name, &[])
}

pub(crate) fn duplicate_sheet_from_view(
    wb: &mut Workbook, from: usize, to: usize, name: &str, sources: &[Sheet],
) -> bool {
    let trimmed = name.trim();
    if from >= wb.sheets.len() || to > wb.sheets.len() || !valid_name(wb, None, trimmed) {
        return false;
    }
    let live = &wb.sheets[from];
    let mut copy = sources.iter().find(|sheet| sheet.identity == live.identity).unwrap_or(live).clone();
    let orig_name = copy.name.clone();
    copy.name = trimmed.to_owned();
    copy.hidden = false;
    copy.very_hidden = false;
    copy.source_part = None;
    let bindings = prepare_single_clone(wb, &mut copy, &orig_name, Some(from));
    // Use the original scope, before insert_sheet shifts the following sheets.
    let definitions = wb.names.iter().filter(|(_,si,_)| *si == Some(from))
        .map(|(n,scope,f)| (n.clone(), bindings.rewrite(f),
            wb.is_name_hidden(n,*scope)))
        .collect::<Vec<_>>();
    let mut reports = cloned_reports(wb, from, &mut copy);
    if !insert_sheet(wb, to, copy) {
        return false;
    }
    for report in &mut reports {
        report.target_sheet = to;
    }
    for (n, f, hidden) in definitions {
        if hidden { wb.mark_name_hidden(&n,Some(to)); }
        wb.names.push((n,Some(to),f));
        wb.names_dirty = true;
    }
    wb.pivots.append(&mut reports);
    true
}

/// The pivot tables of sheet `from` as independent reports for its `copy`. They keep their
/// source and settings. Ids and names only depend on the workbook, so every peer that repeats
/// the operation gets the same reports.
fn cloned_reports(wb: &Workbook, from: usize, copy: &mut Sheet) -> Vec<crate::pivot_engine::PivotTableModel> {
    use std::collections::{HashMap, HashSet};
    let mut names: HashSet<String> = wb.pivots.iter().map(|p| p.name.to_lowercase())
        .chain(wb.external_pivots.iter().map(|p| p.name.to_lowercase()))
        .chain(wb.sheets.iter().map(|s| s.name.to_lowercase()))
        .chain([copy.name.to_lowercase()])
        .collect();
    let mut last_id = wb.pivots.iter()
        .flat_map(|p| p.options.slicers.iter().map(|s| s.id).chain([p.id]))
        .max().unwrap_or(0);
    let mut new_id = || { last_id += 1; last_id };
    let mut number = wb.pivots.len() + 1;
    let mut slicer_caches: HashMap<String, String> = HashMap::new();
    let mut caches: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for original in wb.pivots.iter().filter(|p| p.target_sheet == from) {
        let mut report = original.clone();
        report.id = new_id();
        report.name = loop {
            let name = format!("数据透视表{number}");
            number += 1;
            if names.insert(name.to_lowercase()) {
                break name;
            }
        };
        report.imported_part = None;
        report.modified = true;
        report.preserved_formats_xml = None;
        report.preserved_cf_xml = None;
        report.preserved_chart_formats_xml = None;
        // Reports of this sheet that share a cache or a slicer go on sharing one among the copies.
        report.imported_cache = original.imported_cache.as_ref()
            .filter(|key| wb.pivots.iter().filter(|p| p.target_sheet == from && p.imported_cache.as_ref() == Some(key)).count() > 1)
            .map(|key| caches.entry(key.clone()).or_insert_with(|| format!("cellan:sheet-copy:{}", report.id)).clone());
        for slicer in &mut report.options.slicers {
            slicer.id = new_id();
            slicer.native_name.clear();
            slicer.display_sheet = None;
            if !slicer.cache_name.is_empty() {
                let cache = slicer_caches.entry(slicer.cache_name.clone()).or_insert_with(|| {
                    format!("{}_{}_Cache", if slicer.timeline { "Timeline" } else { "Slicer" }, slicer.id)
                });
                slicer.cache_name = cache.clone();
            }
        }
        let external_names = external_book_names(wb);
        let orig_name = wb.sheets[from].name.as_str();
        for chart in &mut copy.charts {
            let linked = parse_pivot_source(&chart.pivot_source).is_some_and(|parsed| {
                parsed.is_local_book(&external_names)
                    && parsed.pivot_name.eq_ignore_ascii_case(&original.name)
                    && (parsed.sheet.is_empty() || parsed.sheet.eq_ignore_ascii_case(orig_name))
            });
            if linked {
                let sheet_ref = quote_pivot_source_sheet(&copy.name);
                chart.pivot_source = format!("{sheet_ref}!{}", report.name);
            }
        }
        out.push(report);
    }
    crate::pivot_engine::bump_pivot_id_past(last_id);
    out
}

/// 切换工作表可见性，保证工作簿至少保留一张可见工作表；无变化时返回 `false`。
pub fn set_sheet_visibility(
    wb: &mut Workbook,
    idx: usize,
    visibility: crate::model::SheetVisibility,
) -> bool {
    let Some(sheet) = wb.sheets.get(idx) else {
        return false;
    };
    if sheet.visibility() == visibility {
        return false;
    }
    if visibility != crate::model::SheetVisibility::Visible
        && !wb
            .sheets
            .iter()
            .enumerate()
            .any(|(i, s)| i != idx && !s.is_hidden())
    {
        return false;
    }
    wb.sheets[idx].set_visibility(visibility);
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

#[derive(Hash, Eq, PartialEq)]
enum ReferenceField {
    Formula(usize, crate::CellRef),
    Conditional(usize, usize, usize, usize),
    Validation(usize, usize, usize),
    TableCalcCol(usize, usize, String),
    Hyperlink(usize, u32, u32),
    Chart(usize, usize, usize, usize),
    /// Raw XML kept for one series: 0 = extLst with label ranges, n = custom error bar n-1.
    ChartFragment(usize, usize, usize, usize),
    TextBoxLink(usize, usize),
    Name(usize),
    SourceInput(usize),
    SourceTarget(usize),
    SparkSource(usize, usize),
    Pivot(usize),
}

#[derive(Default)]
pub struct RenameReferences(std::collections::HashMap<ReferenceField, (String, String)>);

impl std::fmt::Debug for RenameReferences {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenameReferences")
            .field("entries", &self.0.len())
            .finish()
    }
}

impl RenameReferences {
    pub(crate) fn payload_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(ReferenceField, String, String)>()
            + self
                .0
                .iter()
                .map(|(field, (old, new))| {
                    let key_extra = match field {
                        ReferenceField::TableCalcCol(_, _, col) => col.capacity(),
                        _ => 0,
                    };
                    key_extra + old.capacity() + new.capacity()
                })
                .sum::<usize>()
    }

    pub(crate) fn restore(&self, wb: &mut Workbook, idx: usize, name: &str, redo: bool) -> bool {
        if !valid_name(wb, Some(idx), name) { return false; }
        for (field, (before, after)) in &self.0 {
            let expected = if redo { before } else { after };
            if read_reference_field(wb, field) != Some(expected.as_str()) {
                return false;
            }
        }
        let old = wb.sheets[idx].name.clone();
        let sid = wb.sheets[idx].identity;
        wb.sheets[idx].name = name.to_owned();
        for p in &mut wb.pivots {
            if p.source_sheet_id == Some(sid) || p.source_sheet.eq_ignore_ascii_case(&old) {
                p.source_sheet = name.to_owned();
                p.source_sheet_id = Some(sid);
                if p.imported_part.is_none() {
                    p.modified = true;
                }
            }
        }
        for (field, (before, after)) in &self.0 {
            let next = if redo { after } else { before };
            write_reference_field(wb, field, next);
        }
        wb.bump_coord_epoch();
        wb.dirty = true;
        true
    }
}

fn read_reference_field<'a>(wb: &'a Workbook, field: &ReferenceField) -> Option<&'a str> {
    match field {
        &ReferenceField::Formula(si, key) => wb.sheets.get(si)?.formula_of(key.row, key.col),
        &ReferenceField::Conditional(si, bi, ri, num) => {
            let rule = wb.sheets.get(si)?.cf.blocks.get(bi)?.rules.get(ri)?;
            match &rule.kind {
                crate::cf::CfKind::Expr { formula, .. } if num == 0 => Some(formula.as_str()),
                crate::cf::CfKind::CellIs { a, .. } if num == 0 => Some(a.as_str()),
                crate::cf::CfKind::CellIs { b, .. } if num == 1 => Some(b.as_str()),
                crate::cf::CfKind::Scale { points } => points
                    .get(num)
                    .filter(|(v, _)| v.kind == crate::cf::CfvoKind::Formula)
                    .map(|(v, _)| v.formula.as_str()),
                crate::cf::CfKind::Bar { min, .. }
                    if num == 0 && min.kind == crate::cf::CfvoKind::Formula =>
                {
                    Some(min.formula.as_str())
                }
                crate::cf::CfKind::Bar { max, .. }
                    if num == 1 && max.kind == crate::cf::CfvoKind::Formula =>
                {
                    Some(max.formula.as_str())
                }
                crate::cf::CfKind::IconSet { thresholds, .. } => thresholds
                    .get(num)
                    .filter(|v| v.kind == crate::cf::CfvoKind::Formula)
                    .map(|v| v.formula.as_str()),
                _ => None,
            }
        }
        &ReferenceField::Validation(si, vi, fi) => {
            let dv = wb.sheets.get(si)?.dv.get(vi)?;
            match fi {
                0 => Some(dv.f1.as_str()),
                1 => Some(dv.f2.as_str()),
                _ => None,
            }
        }
        ReferenceField::TableCalcCol(si, ti, col) => wb
            .sheets
            .get(*si)?
            .tables
            .get(*ti)?
            .calculated_columns
            .get(col)
            .map(String::as_str),
        &ReferenceField::Hyperlink(si, r, c) => wb
            .sheets
            .get(si)?
            .hyperlinks
            .get(&(r, c))
            .map(|l| l.location.as_str()),
        &ReferenceField::SparkSource(si, i) => {
            wb.sheets.get(si)?.sparklines.get(i)?.source_sheet.as_deref()
        }
        &ReferenceField::Chart(si, ci, series_idx, fi) => {
            let chart = wb.sheets.get(si)?.charts.get(ci)?;
            if series_idx == usize::MAX {
                return match fi {
                    0 => (!chart.source_range.is_empty()).then_some(chart.source_range.as_str()),
                    1 => Some(chart.pivot_source.as_str()),
                    2 => (!chart.title_ref.is_empty()).then_some(chart.title_ref.as_str()),
                    3 => (!chart.x_axis.title_ref.is_empty()).then_some(chart.x_axis.title_ref.as_str()),
                    4 => (!chart.y_axis.title_ref.is_empty()).then_some(chart.y_axis.title_ref.as_str()),
                    5 => (!chart.y2_axis.title_ref.is_empty()).then_some(chart.y2_axis.title_ref.as_str()),
                    extra => chart
                        .extra_refs
                        .get(extra.saturating_sub(6))
                        .map(String::as_str),
                };
            }
            let series = chart.series.get(series_idx)?;
            match fi {
                0 => Some(series.name_ref.as_str()),
                1 => Some(series.cat_ref.as_str()),
                2 => Some(series.val_ref.as_str()),
                3 => Some(series.size_ref.as_str()),
                _ => None,
            }
        }
        &ReferenceField::ChartFragment(si, ci, series, slot) => {
            let series = wb.sheets.get(si)?.charts.get(ci)?.series.get(series)?;
            match slot {
                0 => Some(series.raw_ser_ext.as_str()),
                n => series.raw_custom_err_bars.get(n - 1).map(String::as_str),
            }
        }
        &ReferenceField::TextBoxLink(si, ti) => wb
            .sheets
            .get(si)?
            .textboxes
            .get(ti)
            .map(|tb| tb.textlink.as_str()),
        &ReferenceField::Name(i) => wb.names.get(i).map(|(_, _, t)| t.as_str()),
        &ReferenceField::SourceInput(i) => match &wb.sources.get(i)?.kind {
            crate::external::Kind::Internal { sheet, .. } => Some(sheet.as_str()),
            _ => None,
        },
        &ReferenceField::SourceTarget(i) => wb.sources.get(i)?.target_sheet.as_deref(),
        &ReferenceField::Pivot(i) => wb.pivot_shifts.get(i).map(|(s, ..)| s.as_str()),
    }
}

fn write_reference_field(wb: &mut Workbook, field: &ReferenceField, next: &str) {
    match field {
        &ReferenceField::Formula(si, key) => {
            if let Some(sheet) = wb.sheets.get_mut(si) {
                sheet.set_formula_in_place(key.row, key.col, next.into());
            }
        }
        &ReferenceField::Conditional(si, bi, ri, num) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(block) = sheet.cf.blocks.get_mut(bi)
                && let Some(rule) = block.rules.get_mut(ri)
            {
                let slot = match &mut rule.kind {
                    crate::cf::CfKind::Expr { formula, .. } if num == 0 => Some(formula),
                    crate::cf::CfKind::CellIs { a, .. } if num == 0 => Some(a),
                    crate::cf::CfKind::CellIs { b, .. } if num == 1 => Some(b),
                    crate::cf::CfKind::Scale { points } => points
                        .get_mut(num)
                        .filter(|(v, _)| v.kind == crate::cf::CfvoKind::Formula)
                        .map(|(v, _)| &mut v.formula),
                    crate::cf::CfKind::Bar { min, .. }
                        if num == 0 && min.kind == crate::cf::CfvoKind::Formula =>
                    {
                        Some(&mut min.formula)
                    }
                    crate::cf::CfKind::Bar { max, .. }
                        if num == 1 && max.kind == crate::cf::CfvoKind::Formula =>
                    {
                        Some(&mut max.formula)
                    }
                    crate::cf::CfKind::IconSet { thresholds, .. } => thresholds
                        .get_mut(num)
                        .filter(|v| v.kind == crate::cf::CfvoKind::Formula)
                        .map(|v| &mut v.formula),
                    _ => None,
                };
                if let Some(s) = slot {
                    *s = next.to_owned();
                    sheet.cf_dirty = true;
                }
            }
        }
        &ReferenceField::Validation(si, vi, fi) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(dv) = sheet.dv.get_mut(vi)
            {
                match fi {
                    0 => {
                        dv.f1 = next.to_owned();
                        sheet.dv_dirty = true;
                    }
                    1 => {
                        dv.f2 = next.to_owned();
                        sheet.dv_dirty = true;
                    }
                    _ => {}
                }
            }
        }
        ReferenceField::TableCalcCol(si, ti, col) => {
            if let Some(sheet) = wb.sheets.get_mut(*si)
                && let Some(table) = sheet.tables.get_mut(*ti)
                && let Some(slot) = table.calculated_columns.get_mut(col)
            {
                *slot = next.to_owned();
                sheet.tables_dirty = true;
            }
        }
        &ReferenceField::Hyperlink(si, r, c) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(link) = sheet.hyperlinks.get_mut(&(r, c))
            {
                link.location = next.to_owned();
                sheet.hyperlinks_dirty = true;
            }
        }
        &ReferenceField::SparkSource(si, i) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(spark) = sheet.sparklines.get_mut(i)
                && let Some(source) = spark.source_sheet.as_mut()
            {
                *source = next.to_owned();
                sheet.sparklines_dirty = true;
            }
        }
        &ReferenceField::Chart(si, ci, series_idx, fi) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(chart) = sheet.charts.get_mut(ci)
            {
                if series_idx == usize::MAX {
                    match fi {
                        0 => {
                            chart.source_range = next.to_owned();
                            sheet.charts_dirty = true;
                        }
                        1 => {
                            chart.pivot_source = next.to_owned();
                            sheet.charts_dirty = true;
                        }
                        2 => {
                            let old = std::mem::replace(&mut chart.title_ref, next.to_owned());
                            chart.ref_fixes.push((old, next.to_owned()));
                            sheet.charts_dirty = true;
                        }
                        3 => {
                            let old = std::mem::replace(&mut chart.x_axis.title_ref, next.to_owned());
                            chart.ref_fixes.push((old, next.to_owned()));
                            sheet.charts_dirty = true;
                        }
                        4 => {
                            let old = std::mem::replace(&mut chart.y_axis.title_ref, next.to_owned());
                            chart.ref_fixes.push((old, next.to_owned()));
                            sheet.charts_dirty = true;
                        }
                        5 => {
                            let old = std::mem::replace(&mut chart.y2_axis.title_ref, next.to_owned());
                            chart.ref_fixes.push((old, next.to_owned()));
                            sheet.charts_dirty = true;
                        }
                        extra => {
                            if let Some(slot) = chart.extra_refs.get_mut(extra.saturating_sub(6)) {
                                let old = std::mem::replace(slot, next.to_owned());
                                chart.ref_fixes.push((old, next.to_owned()));
                                sheet.charts_dirty = true;
                            }
                        }
                    }
                } else if let Some(series) = chart.series.get_mut(series_idx) {
                    let slot = match fi {
                        0 => Some(&mut series.name_ref),
                        1 => Some(&mut series.cat_ref),
                        2 => Some(&mut series.val_ref),
                        3 => Some(&mut series.size_ref),
                        _ => None,
                    };
                    if let Some(text) = slot {
                        let old = std::mem::replace(text, next.to_owned());
                        chart.ref_fixes.push((old, next.to_owned()));
                        sheet.charts_dirty = true;
                    }
                }
            }
        }
        &ReferenceField::ChartFragment(si, ci, series, slot) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(series) =
                    sheet.charts.get_mut(ci).and_then(|ch| ch.series.get_mut(series))
                && let Some(raw) = match slot {
                    0 => Some(&mut series.raw_ser_ext),
                    n => series.raw_custom_err_bars.get_mut(n - 1),
                }
            {
                *raw = next.to_owned();
                sheet.charts_dirty = true;
            }
        }
        &ReferenceField::TextBoxLink(si, ti) => {
            if let Some(sheet) = wb.sheets.get_mut(si)
                && let Some(tb) = sheet.textboxes.get_mut(ti)
            {
                tb.textlink = next.to_owned();
                sheet.textboxes_dirty = true;
            }
        }
        &ReferenceField::Name(i) => {
            if let Some((_, _, text)) = wb.names.get_mut(i) {
                *text = next.to_owned();
                wb.names_dirty = true;
            }
        }
        &ReferenceField::SourceInput(i) => {
            if let Some(src) = wb.sources.get_mut(i)
                && let crate::external::Kind::Internal { sheet, .. } = &mut src.kind
            {
                *sheet = next.to_owned();
            }
        }
        &ReferenceField::SourceTarget(i) => {
            if let Some(src) = wb.sources.get_mut(i)
                && let Some(target) = src.target_sheet.as_mut()
            {
                *target = next.to_owned();
            }
        }
        &ReferenceField::Pivot(i) => {
            if let Some((sheet, ..)) = wb.pivot_shifts.get_mut(i) {
                *sheet = next.to_owned();
            }
        }
    }
}

/// File names of linked workbooks, as a pivot chart would spell them.
fn external_book_names(wb: &Workbook) -> Vec<String> {
    wb.links.iter().map(|link| link.file_name()).collect()
}

struct ParsedPivotSource<'a> {
    book: String,
    sheet: String,
    pivot_name: &'a str,
    quoted: bool,
}

impl ParsedPivotSource<'_> {
    /// Excel writes the file's own name (`[Book1.xlsx]`), which goes stale when the file is
    /// renamed. Only an index, a path or a registered link names another workbook.
    fn is_local_book(&self, external_names: &[String]) -> bool {
        let Some(name) = self.book.strip_prefix('[').and_then(|b| b.strip_suffix(']')) else {
            return self.book.is_empty();
        };
        matches!(name, "" | "0")
            || !(name.parse::<usize>().is_ok()
                || name.contains(['/', '\\', ':'])
                || external_names.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }
}

fn parse_pivot_source(text: &str) -> Option<ParsedPivotSource<'_>> {
    if text.is_empty() {
        return None;
    }
    let Some((prefix, pivot_name)) = text.rsplit_once('!') else {
        return Some(ParsedPivotSource {
            book: String::new(),
            sheet: String::new(),
            pivot_name: text,
            quoted: false,
        });
    };
    let (book, sheet, quoted) = if let Some(inner) =
        prefix.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
    {
        let unesc = inner.replace("''", "'");
        match unesc.strip_prefix('[').and_then(|s| s.split_once(']')) {
            Some((b, sh)) => (format!("[{b}]"), sh.to_owned(), true),
            None => (String::new(), unesc, true),
        }
    } else {
        match prefix.strip_prefix('[').and_then(|s| s.split_once(']')) {
            Some((b, sh)) => (format!("[{b}]"), sh.to_owned(), false),
            None => (String::new(), prefix.to_owned(), false),
        }
    };
    Some(ParsedPivotSource {
        book,
        sheet,
        pivot_name,
        quoted,
    })
}

fn quote_pivot_source_sheet(name: &str) -> String {
    if crate::refs::is_unquoted_local_sheet(name) {
        name.to_owned()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

fn rewrite_qualifiers(
    wb: &mut Workbook,
    old: &str,
    new: Option<&str>,
    three_d_order: Option<&[String]>,
    deleted_pivot_names: &[String],
    mut journal: Option<&mut RenameReferences>,
) {
    // Route cell-formula rewrites through template-level parallel sheet rewrite so sheets/pages
    // without qualified (`!`) formulas skip in O(1), `SharedFormulaSlab`s rewrite once per unique
    // template without materializing per-cell `Arc<str>`, and qualified pages run in parallel.
    let collect_journal = journal.is_some();
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
        let changes =
            sheet.rewrite_sheet_name_in_formulas(old, new, three_d_order, collect_journal);
        if let Some(j) = journal.as_deref_mut() {
            for (key, before, after) in changes {
                j.0.insert(
                    ReferenceField::Formula(si, key),
                    (before.to_string(), after.to_string()),
                );
            }
        }
    }
    let external_names = external_book_names(wb);
    let rewrite_ref = |text: &str| match three_d_order {
        Some(order) => rewrite_sheet(&crate::refs::retarget_3d_endpoint(text, old, order), old, new),
        None => rewrite_sheet(text, old, new),
    };
    visit_metadata_references(wb, |field, text| {
        let rewritten = match field {
            ReferenceField::ChartFragment(_, _, _, slot) => {
                let parent = if slot == 0 { "datalabelsRange" } else { "numRef" };
                if !text.contains(parent) || !text.contains('!') {
                    return None;
                }
                let mut next = text.to_owned();
                crate::charts::rewrite_xml_fragment_formulas(&mut next, parent, true, rewrite_ref);
                next
            }
            ReferenceField::Pivot(_) if new.is_none() => return None, // delete_sheet removes these
            ReferenceField::SparkSource(..) if text.eq_ignore_ascii_case(old) => new.unwrap_or_default().to_owned(),
            ReferenceField::SourceInput(_) | ReferenceField::SourceTarget(_) | ReferenceField::Pivot(_) if text.eq_ignore_ascii_case(old) =>
                new.unwrap_or("#REF!").to_owned(),
            ReferenceField::SourceInput(_) | ReferenceField::SourceTarget(_) | ReferenceField::SparkSource(..) | ReferenceField::Pivot(_) => return None,
            ReferenceField::Chart(_, _, usize::MAX, 1) => {
                let parsed = parse_pivot_source(text)?;
                if !parsed.is_local_book(&external_names) {
                    return None;
                }
                match new {
                    None => {
                        let matches_sheet = !parsed.sheet.is_empty()
                            && parsed.sheet.eq_ignore_ascii_case(old);
                        let matches_sheetless = parsed.sheet.is_empty()
                            && deleted_pivot_names
                                .iter()
                                .any(|n| n.eq_ignore_ascii_case(parsed.pivot_name));
                        if !matches_sheet && !matches_sheetless {
                            return None;
                        }
                        String::new()
                    }
                    Some(new_name) => {
                        if parsed.sheet.is_empty() || !parsed.sheet.eq_ignore_ascii_case(old) {
                            return None;
                        }
                        let needs_quote = parsed.quoted
                            || !crate::refs::is_unquoted_local_sheet(new_name)
                            || parsed.book.contains([' ', '\'']);
                        if needs_quote {
                            let body = format!("{}{new_name}", parsed.book).replace('\'', "''");
                            format!("'{body}'!{}", parsed.pivot_name)
                        } else {
                            format!("{}{new_name}!{}", parsed.book, parsed.pivot_name)
                        }
                    }
                }
            }
            ReferenceField::Hyperlink(..) => {
                if !text.contains('!') {
                    return None;
                }
                let (hash_prefix, rest) = match text.strip_prefix('#') {
                    Some(r) => ("#", r),
                    None => ("", text),
                };
                let next = rewrite_sheet(rest, old, new);
                if next == rest {
                    return None;
                }
                if next.starts_with('#') {
                    next
                } else {
                    format!("{hash_prefix}{next}")
                }
            }
            _ => {
                if !text.contains('!') {
                    return None;
                }
                rewrite_ref(text)
            }
        };
        if text == rewritten { return None; }
        if let Some(journal) = journal.as_mut() {
            journal.0.insert(field, (text.to_owned(), rewritten.clone()));
        }
        Some(rewritten)
    });
}

fn visit_sheet_metadata_references(
    sheets: &mut [Sheet],
    mut update: impl FnMut(ReferenceField, &str) -> Option<String>,
) {
    for (si, sheet) in sheets.iter_mut().enumerate() {
        for (bi, block) in sheet.cf.blocks.iter_mut().enumerate() {
            for (ri, rule) in block.rules.iter_mut().enumerate() {
                let mut apply = |number, text: &mut String| {
                    if let Some(new) = update(ReferenceField::Conditional(si, bi, ri, number), text) {
                        *text = new;
                        sheet.cf_dirty = true;
                    }
                };
                match &mut rule.kind {
                    crate::cf::CfKind::Expr { formula, .. } => apply(0, formula),
                    crate::cf::CfKind::CellIs { a, b, .. } => { apply(0, a); apply(1, b); }
                    crate::cf::CfKind::Scale { points } => {
                        for (k, (v, _)) in points.iter_mut().enumerate() {
                            if v.kind == crate::cf::CfvoKind::Formula {
                                apply(k, &mut v.formula);
                            }
                        }
                    }
                    crate::cf::CfKind::Bar { min, max, .. } => {
                        if min.kind == crate::cf::CfvoKind::Formula {
                            apply(0, &mut min.formula);
                        }
                        if max.kind == crate::cf::CfvoKind::Formula {
                            apply(1, &mut max.formula);
                        }
                    }
                    crate::cf::CfKind::IconSet { thresholds, .. } => {
                        for (k, v) in thresholds.iter_mut().enumerate() {
                            if v.kind == crate::cf::CfvoKind::Formula {
                                apply(k, &mut v.formula);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for (vi, dv) in sheet.dv.iter_mut().enumerate() {
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            for (fi, text) in [&mut dv.f1, &mut dv.f2].into_iter().enumerate() {
                if fi == 0 && inline_list {
                    continue;
                }
                if let Some(new) = update(ReferenceField::Validation(si, vi, fi), text) {
                    *text = new;
                    sheet.dv_dirty = true;
                }
            }
        }
        for (ti, table) in sheet.tables.iter_mut().enumerate() {
            for (col, formula) in table.calculated_columns.iter_mut() {
                if let Some(new) = update(ReferenceField::TableCalcCol(si, ti, col.clone()), formula)
                {
                    *formula = new;
                    sheet.tables_dirty = true;
                }
            }
        }
        if !sheet.hyperlinks.is_empty() {
            let mut updates: Vec<((u32, u32), String)> = Vec::new();
            for (&(r, c), link) in sheet.hyperlinks.iter() {
                if link.external || !link.target.is_empty() || link.location.is_empty() {
                    continue;
                }
                if let Some(new) = update(ReferenceField::Hyperlink(si, r, c), &link.location) {
                    updates.push(((r, c), new));
                }
            }
            for (pos, new) in updates {
                if let Some(link) = sheet.hyperlinks.get_mut(&pos) {
                    link.location = new;
                    sheet.hyperlinks_dirty = true;
                }
            }
        }
        for (i, spark) in sheet.sparklines.iter_mut().enumerate() {
            if let Some(source) = spark.source_sheet.as_mut()
                && let Some(new) = update(ReferenceField::SparkSource(si, i), source)
            {
                *source = new;
                sheet.sparklines_dirty = true;
            }
        }
        for (ci, chart) in sheet.charts.iter_mut().enumerate() {
            for (series_idx, series) in chart.series.iter_mut().enumerate() {
                for (fi, text) in [
                    &mut series.name_ref,
                    &mut series.cat_ref,
                    &mut series.val_ref,
                    &mut series.size_ref,
                ]
                .into_iter()
                .enumerate()
                {
                    if let Some(new) = update(ReferenceField::Chart(si, ci, series_idx, fi), text) {
                        chart.ref_fixes.push((std::mem::replace(text, new.clone()), new));
                        sheet.charts_dirty = true;
                    }
                }
                // `extra_refs` below records the fixes; the raw XML itself must follow as well.
                for (slot, raw) in std::iter::once(&mut series.raw_ser_ext)
                    .chain(series.raw_custom_err_bars.iter_mut())
                    .enumerate()
                {
                    if !raw.is_empty()
                        && let Some(new) =
                            update(ReferenceField::ChartFragment(si, ci, series_idx, slot), raw)
                    {
                        *raw = new;
                        sheet.charts_dirty = true;
                    }
                }
            }
            if !chart.source_range.is_empty()
                && let Some(new) =
                    update(ReferenceField::Chart(si, ci, usize::MAX, 0), &chart.source_range)
            {
                chart.source_range = new;
                sheet.charts_dirty = true;
            }
            if !chart.pivot_source.is_empty()
                && let Some(new) =
                    update(ReferenceField::Chart(si, ci, usize::MAX, 1), &chart.pivot_source)
            {
                chart.pivot_source = new;
                sheet.charts_dirty = true;
            }
            for (fi, slot) in [
                (2usize, &mut chart.title_ref),
                (3, &mut chart.x_axis.title_ref),
                (4, &mut chart.y_axis.title_ref),
                (5, &mut chart.y2_axis.title_ref),
            ] {
                if !slot.is_empty()
                    && let Some(new) = update(ReferenceField::Chart(si, ci, usize::MAX, fi), slot)
                {
                    chart.ref_fixes.push((std::mem::replace(slot, new.clone()), new));
                    sheet.charts_dirty = true;
                }
            }
            for (ei, slot) in chart.extra_refs.iter_mut().enumerate() {
                if !slot.is_empty()
                    && let Some(new) =
                        update(ReferenceField::Chart(si, ci, usize::MAX, 6 + ei), slot)
                {
                    chart.ref_fixes.push((std::mem::replace(slot, new.clone()), new));
                    sheet.charts_dirty = true;
                }
            }
        }
        for (ti, tb) in sheet.textboxes.iter_mut().enumerate() {
            if !tb.textlink.is_empty()
                && let Some(new) = update(ReferenceField::TextBoxLink(si, ti), &tb.textlink)
            {
                tb.textlink = new;
                sheet.textboxes_dirty = true;
            }
        }
    }
}

// Visit non-cell reference-bearing metadata fields for ordinary sheet operations and their undo journals.
// An inverse rename must leave pre-existing unresolved references to the new name alone.
fn visit_metadata_references(wb: &mut Workbook, mut update: impl FnMut(ReferenceField, &str) -> Option<String>) {
    visit_sheet_metadata_references(&mut wb.sheets, &mut update);
    for (i, (_, _, text)) in wb.names.iter_mut().enumerate() {
        if let Some(new) = update(ReferenceField::Name(i), text) {
            *text = new;
            wb.names_dirty = true;
        }
    }
    for (i, source) in wb.sources.iter_mut().enumerate() {
        if let crate::external::Kind::Internal { sheet, .. } = &mut source.kind {
            if let Some(new) = update(ReferenceField::SourceInput(i), sheet) { *sheet = new; }
        }
        if let Some(target) = source.target_sheet.as_mut() {
            if let Some(new) = update(ReferenceField::SourceTarget(i), target) { *target = new; }
        }
    }
    for (i, (sheet, ..)) in wb.pivot_shifts.iter_mut().enumerate() {
        if let Some(new) = update(ReferenceField::Pivot(i), sheet) { *sheet = new; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_sheet_rebinds_bare_and_structured_table_references_only_in_the_copy() {
        use crate::{formula::recalc_all_force, table::Table, xlsx};
        let number = |n| Cell { value: Value::Number(n), formula: None };
        let mut w = Workbook::new_blank();
        let sh = &mut w.sheets[0];
        sh.name = "Data".into();
        for (c, label) in [(0, "Item"), (1, "Amount")] {
            sh.set(0, c, Cell { value: Value::text(label), formula: None });
        }
        for r in 1..=3 {
            sh.set(r, 0, number(r as f64));
            sh.set(r, 1, number(100. * r as f64));
        }
        sh.tables.push(Table {
            name: "Table1".into(), display: "Table1".into(), range: (0,0,3,1),
            columns: vec!["Item".into(), "Amount".into()], column_ids: vec![1,2],
            header_row: true, ..Default::default()
        });
        sh.tables_dirty = true;
        for (col, f) in [(3, "=SUM(Table1)"), (4, "=SUM(Table1[Amount])"),
                         (5, "=\"Table1[Amount]\""), (6, "=SUM(OtherTable[Amount])")] {
            sh.set(0,col,formula_cell(f));
        }
        let mut other = Sheet::new("Outside");
        other.set(0,0,Cell { value: Value::text("Amount"), formula: None });
        other.set(1,0,number(71.));
        other.set(0,3,formula_cell("=SUM(Table1[Amount])"));
        other.tables.push(Table {
            name:"OtherTable".into(), display:"OtherTable".into(), range:(0,0,1,0),
            columns:vec!["Amount".into()], column_ids:vec![1], header_row:true,
            ..Default::default()
        });
        other.tables_dirty = true;
        w.sheets.push(other);
        recalc_all_force(&mut w);
        assert!(duplicate_sheet_in_workbook(&mut w, 0, 2, "Copy"));
        assert_ne!(w.sheet(0).tables[0].name, w.sheet(2).tables[0].name);
        w.sheet_mut(2).set(1,1,number(900.));
        recalc_all_force(&mut w);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("cloned.xlsx");
        xlsx::save_atomic(&out,&w).unwrap();
        let mut disk = xlsx::load(&out).unwrap();
        let check = |book: &Workbook| {
            for (i, amount) in [(0,600.),(2,1400.)] {
                let s = book.sheet(i);
                for col in [3,4] {
                    assert!(s.formula_of(0,col).is_some(), "static result at {i}, {col}");
                }
                assert_eq!(s.value(0,3), Value::Number(amount + 6.));
                assert_eq!(s.value(0,4), Value::Number(amount));
                assert_eq!(s.value(0,5), Value::text("Table1[Amount]"));
                assert_eq!(s.value(0,6), Value::Number(71.));
            }
            assert_eq!(book.sheet(1).value(0,3), Value::Number(600.));
        };
        check(&w);
        check(&disk);
        recalc_all_force(&mut disk);
        check(&disk);
    }

    use crate::model::{Cell, Value};

    fn formula_cell(f: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(f.into()),
        }
    }

    #[test]
    fn parallel_sheet_rename_and_delete_preserve_quoted_escaped_3d_and_skip_unqualified_sheets() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Ledger".into();
        wb.sheets.push(Sheet::new("O'Brien"));
        wb.sheets.push(Sheet::new("Q 1"));
        wb.sheets.push(Sheet::new("Summary"));
        wb.sheets.push(Sheet::new("Temp"));

        // Populate 16 pages (4,096 rows) of pure local formulas on `Ledger` (no `!`).
        for r in 0..4_096u32 {
            wb.sheets[0].set(r, 0, formula_cell(&format!("=B{}+C{}", r + 1, r + 1)));
        }
        let ledger_before = wb.sheets[0].cells().clone();
        let ledger_frev_before = wb.sheets[0].formula_revision();

        // Populate 16 pages (4,096 rows) of cross-sheet formulas on `Summary` so parallel workers engage.
        for r in 0..4_096u32 {
            let row1 = r + 1;
            wb.sheets[3].set(r, 0, formula_cell(&format!("='O''Brien'!A{row1}+'Q 1'!B{row1}")));
            wb.sheets[3].set(r, 1, formula_cell(&format!("=Ledger!A{row1}+[1]Ledger!A{row1}")));
            wb.sheets[3].set(r, 2, formula_cell(&format!("=SUM('O''Brien:Q 1'!A{row1})")));
            wb.sheets[3].set(r, 3, formula_cell(&format!("=IF(A{row1}>0,\"Ledger!A1\",A{row1})")));
            wb.sheets[3].set(r, 4, formula_cell(&format!("=SUM(Ledger:'Q 1'!B{row1})")));
        }

        // 1) Rename "O'Brien" -> "O'Connor 2026" (escaped apostrophes + spaces + 3D endpoint)
        let hist_ob = rename_with_history(&mut wb, 1, "O'Connor 2026").expect("rename O'Brien");
        // Untouched unqualified sheet `Ledger` kept exact Arc<Page>s and formula_revision!
        assert_eq!(wb.sheets[0].formula_revision(), ledger_frev_before);
        for p in 0..16u32 {
            assert!(wb.sheets[0].cells().same_page(&ledger_before, p));
        }
        assert_eq!(
            wb.sheets[3].formula_of(0, 0),
            Some("='O''Connor 2026'!A1+'Q 1'!B1")
        );
        assert_eq!(
            wb.sheets[3].formula_of(4_095, 0),
            Some("='O''Connor 2026'!A4096+'Q 1'!B4096")
        );
        assert_eq!(
            wb.sheets[3].formula_of(0, 2),
            Some("=SUM('O''Connor 2026:Q 1'!A1)")
        );
        assert_eq!(
            wb.sheets[3].formula_of(4_095, 2),
            Some("=SUM('O''Connor 2026:Q 1'!A4096)")
        );
        // Undo & redo via RenameReferences::restore
        assert!(hist_ob.restore(&mut wb, 1, "O'Brien", false));
        assert_eq!(wb.sheets[3].formula_of(0, 0), Some("='O''Brien'!A1+'Q 1'!B1"));
        assert_eq!(wb.sheets[3].formula_of(0, 2), Some("=SUM('O''Brien:Q 1'!A1)"));
        assert!(hist_ob.restore(&mut wb, 1, "O'Connor 2026", true));
        assert_eq!(wb.sheets[3].formula_of(0, 0), Some("='O''Connor 2026'!A1+'Q 1'!B1"));

        // 2) Rename "Ledger" -> "Ledger2026": external `[1]Ledger!A1` & string `"Ledger!A1"` stay untouched
        let hist_led = rename_with_history(&mut wb, 0, "Ledger2026").expect("rename Ledger");
        assert_eq!(wb.sheets[0].formula_revision(), ledger_frev_before);
        assert_eq!(
            wb.sheets[3].formula_of(0, 1),
            Some("='Ledger2026'!A1+[1]Ledger!A1")
        );
        assert_eq!(
            wb.sheets[3].formula_of(4_095, 1),
            Some("='Ledger2026'!A4096+[1]Ledger!A4096")
        );
        assert_eq!(
            wb.sheets[3].formula_of(0, 3),
            Some("=IF(A1>0,\"Ledger!A1\",A1)")
        );
        assert_eq!(
            wb.sheets[3].formula_of(0, 4),
            Some("=SUM(Ledger2026:'Q 1'!B1)")
        );
        assert!(hist_led.restore(&mut wb, 0, "Ledger", false));
        assert_eq!(wb.sheets[3].formula_of(0, 1), Some("=Ledger!A1+[1]Ledger!A1"));
        assert_eq!(wb.sheets[3].formula_of(0, 4), Some("=SUM(Ledger:'Q 1'!B1)"));

        // 3) Delete "O'Connor 2026" -> single-sheet refs become `#REF!`, 3D shrinks to `'Q 1:Q 1'!`,
        //    unqualified `Ledger` stays completely untouched, and `restore_deleted_sheet` restores all!
        let rec = delete_with_history(&mut wb, 1).expect("delete O'Connor 2026");
        assert_eq!(wb.sheets[0].formula_revision(), ledger_frev_before);
        for p in 0..16u32 {
            assert!(wb.sheets[0].cells().same_page(&ledger_before, p));
        }
        // Summary is now at index 2
        assert_eq!(wb.sheets[2].formula_of(0, 0), Some("=#REF!+'Q 1'!B1"));
        assert_eq!(wb.sheets[2].formula_of(4_095, 0), Some("=#REF!+'Q 1'!B4096"));
        assert_eq!(wb.sheets[2].formula_of(0, 2), Some("=SUM('Q 1:Q 1'!A1)"));
        assert_eq!(wb.sheets[2].formula_of(4_095, 2), Some("=SUM('Q 1:Q 1'!A4096)"));

        assert!(restore_deleted_sheet(
            &mut wb,
            1,
            rec.sheet,
            &rec.local_names,
            &rec.references,
            &rec.pivots,
        ));
        assert_eq!(wb.sheets[3].formula_of(0, 0), Some("='O''Connor 2026'!A1+'Q 1'!B1"));
        assert_eq!(wb.sheets[3].formula_of(4_095, 0), Some("='O''Connor 2026'!A4096+'Q 1'!B4096"));
        assert_eq!(wb.sheets[3].formula_of(0, 2), Some("=SUM('O''Connor 2026:Q 1'!A1)"));
        assert_eq!(wb.sheets[3].formula_of(4_095, 2), Some("=SUM('O''Connor 2026:Q 1'!A4096)"));
    }

    #[test]
    fn duplicated_shared_reference_keeps_its_offsets_and_sibling_data() {
        use crate::{formula::recalc_all_force, refs::SharedFormulaTemplate, store::CellView};
        use std::sync::Arc;
        let mut w = Workbook::new_blank();
        let template = Arc::new(SharedFormulaTemplate::compile_normalized("=Ledger!A1+Other!$A$1"));
        let number = |n| Cell { value: Value::Number(n), formula: None };
        w.sheets[0].name = "Ledger".into();
        let mut sibling = Sheet::new("Other");
        sibling.set(0, 0, number(17.));
        w.sheets.push(sibling);
        for r in 0..513 {
            w.sheets[0].set(r, 0, number(r as f64));
            w.sheets[0].set_loaded_shared_formula(
                r, 1, Value::Number(r as f64 + 17.), template.clone(), r as i32, 0,
            );
        }
        assert!(duplicate_sheet_in_workbook(&mut w, 0, 2, "Ledger (2)"));
        for r in [0, 255, 256, 512] {
            assert!(matches!(w.sheet(2).get_view(r, 1), Some(CellView::Shared { .. })));
            w.sheets[2].set(r, 0, number(3000. + r as f64));
        }
        recalc_all_force(&mut w);
        for r in [0, 255, 256, 512] {
            assert_eq!(w.sheet(0).value(r, 1), Value::Number(17. + r as f64));
            assert_eq!(w.sheet(2).value(r, 1), Value::Number(3017. + r as f64));
            let expected = format!("='Ledger (2)'!A{}+Other!$A$1", r + 1);
            assert_eq!(w.sheet(2).formula_of(r, 1), Some(expected.as_str()));
        }
    }

    #[test]
    fn batch_placement_does_not_replace_its_own_output_or_name_lookalikes() {
        use crate::table::Table;
        let mut receiver = Workbook::new_blank();
        receiver.sheets[0].name = "Sales".into();
        let mut incoming = Workbook::new_blank();
        incoming.sheets[0].name = "Sales".into();
        incoming.sheets.push(Sheet::new("Sales (2)"));
        let add_table = |sh: &mut Sheet, name: &str| {
            sh.tables.push(Table {
                name: name.into(), display: name.into(), range: (0,0,1,0),
                columns: vec!["Amount".into()], column_ids: vec![1], header_row: true,
                ..Default::default()
            });
            sh.tables_dirty = true;
        };
        add_table(&mut receiver.sheets[0], "TAmount");
        add_table(&mut incoming.sheets[0], "TAmount");
        add_table(&mut incoming.sheets[1], "TAmount_2");
        let mut check = Sheet::new("Check");
        let same = [
            "=\"Sales!A2\"",
            "=\"TAmount[Amount]\"",
            "='[1]Sales'!A2",
            "=SUM(Outside[TAmount])",
            "=[1]Sales!TAmount",
            "=SUM(TAmountPlus)",
            "=LET(TAmount,9,TAmount+1)",
            "=LAMBDA(TAmount,TAmount*2)(5)",
            "=SUM(External!TAmount)",
        ];
        for (r, f) in same.iter().enumerate() {
            check.set(r as u32,0,formula_cell(f));
        }
        check.set(0,1,formula_cell("=Sales!A2+'Sales (2)'!A2"));
        check.set(1,1,formula_cell("=SUM(TAmount[Amount])+SUM(TAmount_2)"));
        check.set(2,1,formula_cell("=LET(TAmount,SUM(TAmount),TAmount+SUM(TAmount[Amount]))"));
        incoming.sheets.push(check);
        ImportNames::capture(&receiver).bind(&mut incoming);
        let a = incoming.sheet(0);
        let b = incoming.sheet(1);
        let c = incoming.sheet(2);
        assert_ne!(a.name,b.name);
        assert_ne!(a.tables[0].name,b.tables[0].name);
        for (r, f) in same.iter().enumerate() {
            assert_eq!(c.formula_of(r as u32,0),Some(*f));
        }
        let both = format!("='{}'!A2+'{}'!A2", a.name,b.name);
        let sums = format!("=SUM({}[Amount])+SUM({})", a.tables[0].name,b.tables[0].name);
        assert_eq!(c.formula_of(0,1),Some(both.as_str()));
        assert_eq!(c.formula_of(1,1),Some(sums.as_str()));
        let bound = format!("=LET(TAmount,SUM({0}),TAmount+SUM({0}[Amount]))", a.tables[0].name);
        assert_eq!(c.formula_of(2,1), Some(bound.as_str()));
    }

    #[test]
    fn duplicate_sheet_rewrites_bubble_chart_size_ref_and_source_range() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sales Data".into();
        wb.sheets.push(Sheet::new("Other"));

        let mut bubble = crate::charts::Chart {
            kind: crate::charts::ChartKind::Bubble,
            title: "Bubble Margins".into(),
            source_range: "'Sales Data'!$A$1:$D$5".into(),
            part: "xl/charts/chart1.xml".into(),
            drawing: "xl/drawings/drawing1.xml".into(),
            ref_fixes: vec![("old".into(), "new".into())],
            series: vec![
                crate::charts::Series {
                    name: "Region A".into(),
                    name_ref: "'Sales Data'!$B$1".into(),
                    cat_ref: "'Sales Data'!$A$2:$A$5".into(),
                    val_ref: "'Sales Data'!$B$2:$B$5".into(),
                    size_ref: "'Sales Data'!$C$2:$C$5".into(),
                    ..Default::default()
                },
                crate::charts::Series {
                    name: "Cross".into(),
                    name_ref: "Other!$B$1".into(),
                    cat_ref: "'Sales Data'!$A$2:$A$5".into(),
                    val_ref: "Other!$B$2:$B$5".into(),
                    size_ref: "'Sales Data'!$D$2:$D$5".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let orig_uid = bubble.uid;
        wb.sheets[0].charts.push(bubble.clone());

        assert!(
            duplicate_sheet_in_workbook(&mut wb, 0, 1, "Sales Data (2)"),
            "duplicate_sheet_in_workbook must succeed"
        );
        let dup = &wb.sheets[1];
        assert!(dup.charts_dirty, "duplicated sheet with charts must be marked charts_dirty");
        assert_eq!(dup.charts.len(), 1);
        let dup_ch = &dup.charts[0];
        assert_ne!(dup_ch.uid.raw(), orig_uid.raw(), "duplicated chart must receive a fresh uid");
        assert!(dup_ch.part.is_empty(), "duplicated chart must clear source part path");
        assert!(dup_ch.drawing.is_empty(), "duplicated chart must clear source drawing path");
        assert!(
            dup_ch.ref_fixes.is_empty(),
            "duplicated chart must keep ref_fixes empty because it writes a fresh chart part"
        );
        assert_eq!(dup_ch.source_range, "'Sales Data (2)'!$A$1:$D$5");
        assert_eq!(dup_ch.series[0].name_ref, "'Sales Data (2)'!$B$1");
        assert_eq!(dup_ch.series[0].cat_ref, "'Sales Data (2)'!$A$2:$A$5");
        assert_eq!(dup_ch.series[0].val_ref, "'Sales Data (2)'!$B$2:$B$5");
        assert_eq!(dup_ch.series[0].size_ref, "'Sales Data (2)'!$C$2:$C$5");
        assert_eq!(dup_ch.series[1].name_ref, "Other!$B$1");
        assert_eq!(dup_ch.series[1].cat_ref, "'Sales Data (2)'!$A$2:$A$5");
        assert_eq!(dup_ch.series[1].val_ref, "Other!$B$2:$B$5");
        assert_eq!(dup_ch.series[1].size_ref, "'Sales Data (2)'!$D$2:$D$5");

        // Original sheet's chart must remain completely untouched.
        assert_eq!(wb.sheets[0].charts[0], bubble);

        // Bare original sheet name duplicated to a name containing an apostrophe must quote cleanly.
        let mut bare = Sheet::new("Sheet1");
        bubble.uid = crate::charts::ChartUid::next();
        bubble.source_range = "Sheet1!$A$1:$C$5".into();
        bubble.series.truncate(1);
        bubble.series[0].name_ref = "Sheet1!$B$1".into();
        bubble.series[0].cat_ref = "Sheet1!$A$2:$A$5".into();
        bubble.series[0].val_ref = "Sheet1!$B$2:$B$5".into();
        bubble.series[0].size_ref = "Sheet1!$C$2:$C$5".into();
        bare.charts.push(bubble);
        let bare_idx = wb.sheets.len();
        wb.sheets.push(bare);
        assert!(duplicate_sheet_in_workbook(&mut wb, bare_idx, bare_idx + 1, "Q1'26 Copy"));
        let quoted_ch = &wb.sheets[bare_idx + 1].charts[0];
        assert_eq!(quoted_ch.source_range, "'Q1''26 Copy'!$A$1:$C$5");
        assert_eq!(quoted_ch.series[0].size_ref, "'Q1''26 Copy'!$C$2:$C$5");
        assert_eq!(quoted_ch.series[0].val_ref, "'Q1''26 Copy'!$B$2:$B$5");
    }

    #[test]
    fn ocr_h11_sheet_rename_and_delete_update_table_calc_cols_and_internal_hyperlinks() {
        use crate::hyperlinks::Hyperlink;
        use crate::table::Table;

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        let mut s2 = Sheet::new("Report");
        let mut calc = std::collections::BTreeMap::new();
        calc.insert("Ref".into(), "Data!A1*2".into());
        s2.tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 2, 0),
            columns: vec!["Ref".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: calc,
            ..Default::default()
        });
        s2.hyperlinks.insert(
            (5, 0),
            Hyperlink {
                target: String::new(),
                location: "#Data!B2:C3".into(),
                tooltip: String::new(),
                external: false,
                span: (0, 0),
                ..Default::default()
            },
        );
        s2.hyperlinks.insert(
            (6, 0),
            Hyperlink {
                target: "https://example.com/Data!B2".into(),
                location: String::new(),
                tooltip: String::new(),
                external: true,
                span: (0, 0),
                ..Default::default()
            },
        );
        wb.sheets.push(s2);

        let refs = rename_with_history(&mut wb, 0, "Raw Data").unwrap();
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Ref"], "'Raw Data'!A1*2");
        assert_eq!(wb.sheets[1].hyperlinks[&(5, 0)].location, "#'Raw Data'!B2:C3");
        assert_eq!(wb.sheets[1].hyperlinks[&(6, 0)].target, "https://example.com/Data!B2");

        // Undo & redo sheet rename restore both calculated_columns and internal hyperlink.
        assert!(refs.restore(&mut wb, 0, "Data", false));
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Ref"], "Data!A1*2");
        assert_eq!(wb.sheets[1].hyperlinks[&(5, 0)].location, "#Data!B2:C3");
        assert!(refs.restore(&mut wb, 0, "Raw Data", true));
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Ref"], "'Raw Data'!A1*2");
        assert_eq!(wb.sheets[1].hyperlinks[&(5, 0)].location, "#'Raw Data'!B2:C3");

        // Delete sheet rewrites both to #REF! and restore_deleted_sheet brings both back.
        let rec = delete_with_history(&mut wb, 0).unwrap();
        assert_eq!(wb.sheets[0].tables[0].calculated_columns["Ref"], "#REF!*2");
        assert_eq!(wb.sheets[0].hyperlinks[&(5, 0)].location, "#REF!");
        assert!(restore_deleted_sheet(
            &mut wb,
            0,
            rec.sheet,
            &rec.local_names,
            &rec.references,
            &rec.pivots,
        ));
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Ref"], "'Raw Data'!A1*2");
        assert_eq!(wb.sheets[1].hyperlinks[&(5, 0)].location, "#'Raw Data'!B2:C3");
    }

    #[test]
    fn shift_removed_sheet_indices_is_exact_inverse_of_insert_for_all_sheet_indexed_metadata() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Tail"));
        wb.biff8_row_ops.push(crate::model::BiffRowOp::InsertRows { sheet_idx: 0, at: 1, count: 2 });
        wb.biff8_row_ops.push(crate::model::BiffRowOp::DeleteRows { sheet_idx: 1, at: 3, count: 1 });
        wb.names.push(("Global".into(), None, "=1".into()));
        wb.names.push(("TailLocal".into(), Some(1), "=2".into()));
        wb.hidden_names.insert(("TailHidden".into(), Some(1)));
        wb.hidden_names.insert(("GlobalHidden".into(), None));
        wb.pivot_calc_fields.push((1, "Margin".into(), "=A-B".into()));
        wb.calc_pending_sheets.insert(0);
        wb.calc_pending_sheets.insert(1);

        assert!(insert_sheet(&mut wb, 1, Sheet::new("PivotSheet")));
        assert_eq!(wb.biff8_row_ops[1].span().0, 2);
        assert_eq!(wb.names[1].1, Some(2));
        assert!(wb.hidden_names.contains(&("TailHidden".into(), Some(2))));
        assert_eq!(wb.pivot_calc_fields[0].0, 2);
        assert!(wb.calc_pending_sheets.contains(&0));
        assert!(wb.calc_pending_sheets.contains(&2));
        assert!(!wb.calc_pending_sheets.contains(&1));

        // Add metadata owned by the inserted sheet 1 itself; removal must drop it cleanly.
        wb.biff8_row_ops.push(crate::model::BiffRowOp::InsertRows { sheet_idx: 1, at: 0, count: 1 });
        wb.names.push(("PivotLocal".into(), Some(1), "=3".into()));
        wb.hidden_names.insert(("PivotHidden".into(), Some(1)));
        wb.pivot_calc_fields.push((1, "Temp".into(), "=1".into()));
        wb.calc_pending_sheets.insert(1);
        wb.names_dirty = false;

        wb.sheets.remove(1);
        assert!(shift_removed_sheet_indices(&mut wb, 1));
        assert!(wb.names_dirty);
        assert_eq!(wb.biff8_row_ops.len(), 2);
        assert_eq!(wb.biff8_row_ops[0].span().0, 0);
        assert_eq!(wb.biff8_row_ops[1].span().0, 1);
        assert_eq!(wb.names.len(), 2);
        assert_eq!(wb.names[1], ("TailLocal".into(), Some(1), "=2".into()));
        assert!(wb.hidden_names.contains(&("TailHidden".into(), Some(1))));
        assert!(wb.hidden_names.contains(&("GlobalHidden".into(), None)));
        assert!(!wb.hidden_names.iter().any(|(n, _)| n == "PivotHidden"));
        assert_eq!(wb.pivot_calc_fields, vec![(1, "Margin".into(), "=A-B".into())]);
        assert!(wb.calc_pending_sheets.contains(&0));
        assert!(wb.calc_pending_sheets.contains(&1));
        assert_eq!(wb.calc_pending_sheets.len(), 2);
    }

    #[test]
    fn h2_delete_sheet_tracks_external_pivots_removed_parts_and_undo_restores() {
        let mut wb = Workbook::new_blank();
        let pivot_sheet = Sheet::new("ExtPivotSheet");
        let pivot_sid = pivot_sheet.identity;
        wb.sheets.push(pivot_sheet);
        wb.external_pivots
            .push(crate::pivot_parse::external::ExternalPivot::stub_for_test(
                pivot_sid,
                "ExtPivot1".into(),
                "xl/pivotTables/pivotTable9.xml".into(),
                (1, 1, 6, 4),
            ));

        let rec = delete_with_history(&mut wb, 1).expect("delete sheet with external pivot");
        assert!(wb.external_pivots.is_empty());
        assert!(
            wb.pivots_removed_parts
                .iter()
                .any(|p| p == "xl/pivotTables/pivotTable9.xml"),
            "removed external pivot part must be registered in pivots_removed_parts"
        );
        assert_eq!(rec.pivots.external_pivots.len(), 1);

        assert!(restore_deleted_sheet(
            &mut wb,
            1,
            rec.sheet,
            &rec.local_names,
            &rec.references,
            &rec.pivots,
        ));
        assert_eq!(wb.external_pivots.len(), 1);
        assert_eq!(wb.external_pivots[0].part, "xl/pivotTables/pivotTable9.xml");
        assert_eq!(wb.external_pivots[0].sheet_id, wb.sheets[1].identity);
        assert!(
            !wb.pivots_removed_parts
                .iter()
                .any(|p| p == "xl/pivotTables/pivotTable9.xml"),
            "undo must remove restored external pivot part from pivots_removed_parts"
        );
    }

    #[test]
    fn h5_duplicate_sheet_incremental_save_persists_all_cloned_metadata() {
        // Minimal valid 1x1 PNG bytes for disk-backed picture roundtrip.
        const PNG_1X1: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A',
            b'T', 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N',
            b'D', 0xAE, 0x42, 0x60, 0x82,
        ];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h5_clone_meta.xlsx");
        let mut wb = Workbook::new_blank();
        let bold_sid = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let fill_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some([220, 235, 250]),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Orig".into();
            sh.set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("RichAB".into()), formula: None });
            sh.styles.insert(crate::model::CellRef { row: 0, col: 0 }, bold_sid);
            sh.styles_dirty = true;
            sh.row_styles.insert(2, fill_sid);
            sh.row_styles_dirty = true;
            sh.col_styles.insert(3, bold_sid);
            sh.col_styles_dirty = true;
            sh.rich.insert(
                (0, 1),
                vec![
                    crate::richtext::RichRun {
                        text: "Rich".into(),
                        bold: true,
                        italic: false,
                        underline: false,
                        strikethrough: false,
                        vert_align: 0,
                        color: None,
                        size: None,
                        font: None,
                    },
                    crate::richtext::RichRun {
                        text: "AB".into(),
                        bold: false,
                        italic: true,
                        underline: false,
                        strikethrough: false,
                        vert_align: 0,
                        color: None,
                        size: None,
                        font: None,
                    },
                ],
            );
            sh.rich_dirty = true;
            sh.page.landscape = true;
            sh.page.print_area = Some((0, 0, 5, 3));
            sh.page.title_rows = Some((0, 0));
            sh.page.title_cols = Some((0, 0));
            sh.page_dirty = true;
            sh.freeze = Some((1, 1));
            sh.freeze_dirty = true;
            sh.filter = Some(crate::sort_filter::Filter {
                range: (0, 0, 2, 1),
                ..Default::default()
            });
            sh.filter_dirty = true;
            sh.cols.set(0, 140.0);
            sh.rows.set(1, 36.0);
            sh.hidden_cols.insert(5);
            sh.hidden_rows_user.insert(7);
            sh.row_levels.insert(2, 1);
            sh.layout_dirty = true;
            sh.sparklines.push(crate::sparkline::Sparkline {
                r: 1,
                c: 2,
                source_sheet: Some("Orig".into()),
                rect: (1, 0, 2, 0),
                ..Default::default()
            });
            sh.sparklines_dirty = true;
            sh.textboxes.push(crate::textbox::TextBox {
                from: (4, 0, 0, 0),
                to: (6, 0, 2, 0),
                text: "ClonedNote".into(),
                ..Default::default()
            });
            sh.textboxes_dirty = true;
            sh.pictures.push(crate::pic::Picture {
                rect: (3, 4, 6, 6),
                off: [0; 4],
                part: String::new(),
                ext: "png".into(),
                name: "Logo".into(),
                data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
                crop: [0.0; 4],
                rot_deg: 0.0,
                ..Default::default()
            });
            sh.pictures_dirty = true;
            sh.protection = Some(crate::protection::SheetProtection::default());
            sh.protect_dirty = true;
            sh.protected_ranges.push(crate::protection::ProtectedRange {
                title: "Editable".into(),
                security_descriptor: String::new(),
                sqref: vec![(1, 0, 2, 1)],
                algorithm: String::new(),
                hash: String::new(),
                salt: String::new(),
                spin: 0,
                legacy: None,
            });
            sh.protected_ranges_dirty = true;
            sh.tab_color = Some([0x12, 0x34, 0x56]);
            sh.tab_color_dirty = true;
            sh.ignored_errors.insert((1, 0));
            sh.ignored_errors_dirty = true;
            sh.zoom_scale = 125;
            sh.show_gridlines = false;
            sh.show_headings = false;
            sh.view_dirty = true;
            sh.outline_summary_below = false;
            sh.outline_summary_right = false;
            sh.outline_pr_dirty = true;
            sh.hyperlinks.insert(
                (0, 2),
                crate::hyperlinks::Hyperlink {
                    target: "https://example.com".into(),
                    external: true,
                    ..Default::default()
                },
            );
            sh.hyperlinks_dirty = true;
            sh.merges.push((4, 0, 4, 2));
            sh.merges_dirty = true;
            sh.cf.dxfs.push(crate::cf::Dxf { fill: Some([255, 200, 200]), ..Default::default() });
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(1, 0, 2, 0)],
                rules: vec![crate::cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: crate::cf::CfKind::CellIs {
                        op: crate::cf::CfOp::Greater,
                        a: "5".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
            sh.cf_dirty = true;
            sh.dv.push(crate::dv::DataValidation {
                ranges: vec![(1, 1, 2, 1)],
                kind: crate::dv::DvKind::List,
                f1: "A,B".into(),
                ..Default::default()
            });
            sh.dv_dirty = true;
            let mut sc = crate::scenarios::Scenario::new("BaseCase");
            sc.comment = "Initial".into();
            sc.cells = vec![((1, 0), "15".into())];
            sh.scenarios.push(sc);
            sh.scenarios_dirty = true;
        }

        crate::xlsx::save(&path, &wb).unwrap();
        let mut reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].pictures.len(), 1);
        assert!(
            reopened.sheets[0].pictures[0].data.is_none(),
            "loaded picture should be disk-backed so clone hydration is exercised"
        );
        assert!(reopened.sheets[0].source_part.is_some());

        assert!(duplicate_sheet_in_workbook(&mut reopened, 0, 1, "Cloned"));
        // Incremental save back into the existing `.xlsx` (fresh_base == false).
        crate::xlsx::save(&path, &reopened).unwrap();

        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheets.len(), 2);
        let cl = &reloaded.sheets[1];
        assert_eq!(cl.name, "Cloned");
        assert!(cl.page.landscape);
        assert_eq!(cl.page.print_area, Some((0, 0, 5, 3)));
        assert_eq!(cl.page.title_rows, Some((0, 0)));
        assert_eq!(cl.page.title_cols, Some((0, 0)));
        assert_eq!(cl.freeze, Some((1, 1)));
        assert_eq!(cl.filter.as_ref().map(|f| f.range), Some((0, 0, 2, 1)));
        assert!((cl.cols.size(0) - 140.0).abs() < 2.0);
        assert!((cl.rows.size(1) - 36.0).abs() < 2.0);
        assert!(cl.hidden_cols.contains(&5));
        assert!(cl.hidden_rows_user.contains(&7));
        assert_eq!(cl.row_levels.get(&2), Some(&1));
        assert_eq!(cl.sparklines.len(), 1);
        assert_eq!(cl.sparklines[0].source_sheet.as_deref(), Some("Cloned"));
        assert_eq!(cl.textboxes.len(), 1);
        assert_eq!(cl.textboxes[0].text, "ClonedNote");
        assert_eq!(cl.pictures.len(), 1);
        assert!(cl.protection.is_some());
        assert_eq!(cl.protected_ranges.len(), 1);
        assert_eq!(cl.tab_color, Some([0x12, 0x34, 0x56]));
        assert!(cl.ignored_errors.contains(&(1, 0)));
        assert_eq!(cl.zoom_scale, 125);
        assert!(!cl.show_gridlines);
        assert!(!cl.show_headings);
        assert!(!cl.outline_summary_below);
        assert!(!cl.outline_summary_right);
        assert_eq!(
            cl.hyperlinks.get(&(0, 2)).map(|h| h.target.as_str()),
            Some("https://example.com")
        );
        assert!(cl.merges.iter().any(|&m| m == (4, 0, 4, 2)));
        assert_eq!(cl.cf.blocks.len(), 1);
        assert_eq!(cl.dv.len(), 1);
        assert!(reloaded.styles.get(cl.style_of(0, 0)).bold);
        assert!(cl.row_styles.contains_key(&2));
        assert!(cl.col_styles.contains_key(&3));
        assert!(cl.rich.contains_key(&(0, 1)));
        assert_eq!(cl.scenarios.len(), 1);
        assert_eq!(cl.scenarios[0].name, "BaseCase");
    }

    #[test]
    fn h26_and_h21_cloned_reports_quotes_special_sheet_name_and_clears_preserved_xml() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Orig".into();
        let mut model = crate::pivot_engine::PivotTableModel::new(
            "PivotTable1".into(),
            "Orig".into(),
            Some(wb.sheets[0].identity),
            0,
            (0, 0),
            crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 5, 2),
                rows: vec![crate::pivot_multi::AxisField::plain(0)],
                cols: Vec::new(),
                values: vec![crate::pivot_multi::ValueField {
                    col: 1,
                    agg: crate::pivot::Agg::Sum,
                    label: None,
                    show_as: crate::pivot_multi::ShowAs::Normal,
                    base: None,
                }],
                filters: Vec::new(),
                layout: crate::pivot_multi::PivotLayout::default(),
            },
        );
        model.preserved_formats_xml = Some("<formats count=\"1\"/>".into());
        model.preserved_cf_xml = Some("<conditionalFormats count=\"1\"/>".into());
        model.preserved_chart_formats_xml = Some("<chartFormats count=\"1\"/>".into());
        wb.pivots.push(model);
        wb.sheets[0].charts.push(crate::charts::Chart {
            pivot_source: "[0]Orig!PivotTable1".into(),
            ..Default::default()
        });

        let mut copy = wb.sheets[0].clone();
        copy.name = "Q1's [Sales]!".into();
        let cloned = cloned_reports(&wb, 0, &mut copy);
        assert_eq!(cloned.len(), 1);
        assert!(cloned[0].preserved_formats_xml.is_none());
        assert!(cloned[0].preserved_cf_xml.is_none());
        assert!(cloned[0].preserved_chart_formats_xml.is_none());
        assert_eq!(
            copy.charts[0].pivot_source,
            format!("'Q1''s [Sales]!'!{}", cloned[0].name)
        );
    }

    #[test]
    fn h26_pivot_chart_sheet_rename_and_delete_incremental_save_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h26_pivot_chart.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Pivot Sheet".into();
        wb.sheets.push(Sheet::new("Dashboard"));
        wb.sheets[1].charts.push(crate::charts::Chart {
            kind: crate::charts::ChartKind::Column,
            title: "Sales".into(),
            pivot_source: "'[0]Pivot Sheet'!PivotTable1".into(),
            anchor: (1, 1, 10, 6),
            series: vec![crate::charts::Series {
                name: "S1".into(),
                vals: vec![10.0, 20.0],
                cats: vec!["A".into(), "B".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        wb.sheets[1].charts_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        // Inject a custom native PivotChart extension marker into chart1.xml to prove in-place
        // patching preserves native XML instead of rebuilding when content_dirty == false.
        let loaded = crate::xlsx::load(&path).unwrap();
        let chart_part = loaded.sheets[1].charts[0].part.clone();
        assert!(!chart_part.is_empty());
        let orig_chart_xml =
            String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        let marker = r#"<c:extLst><c:ext uri="{H26-NATIVE-KEEP}"/></c:extLst>"#;
        let patched_xml = orig_chart_xml.replace("</c:chartSpace>", &format!("{marker}</c:chartSpace>"));
        crate::patch::append_entry(&path, &chart_part, patched_xml.as_bytes()).unwrap();

        // 1) Rename sheet with content_dirty == false -> in-place <c:pivotSource><c:name> update!
        let mut wb2 = crate::xlsx::load(&path).unwrap();
        assert!(!wb2.sheets[1].charts[0].content_dirty);
        let _rn = rename_with_history(&mut wb2, 0, "Q2 Pivot").unwrap();
        assert_eq!(wb2.sheets[1].charts[0].pivot_source, "'[0]Q2 Pivot'!PivotTable1");
        assert!(!wb2.sheets[1].charts[0].content_dirty);
        crate::xlsx::save(&path, &wb2).unwrap();

        let after_rename_xml =
            String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        assert!(
            after_rename_xml.contains("<c:name>'[0]Q2 Pivot'!PivotTable1</c:name>"),
            "rename must patch <c:pivotSource><c:name> in place: {after_rename_xml}"
        );
        assert!(
            after_rename_xml.contains(marker),
            "in-place pivotSource patch must preserve native PivotChart XML: {after_rename_xml}"
        );

        // 2) Delete pivot sheet -> unlink pivot_source & strip <c:pivotSource>; undo restores it!
        let mut wb3 = crate::xlsx::load(&path).unwrap();
        let del = delete_with_history(&mut wb3, 0).unwrap();
        assert!(
            wb3.sheets[0].charts[0].pivot_source.is_empty(),
            "deleting pivot sheet must unlink chart.pivot_source"
        );
        crate::xlsx::save(&path, &wb3).unwrap();
        let after_del_xml =
            String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        assert!(
            !after_del_xml.contains("<c:pivotSource"),
            "deleted pivot sheet must strip <c:pivotSource>: {after_del_xml}"
        );
        assert!(after_del_xml.contains(marker));

        assert!(restore_deleted_sheet(
            &mut wb3,
            0,
            del.sheet,
            &del.local_names,
            &del.references,
            &del.pivots,
        ));
        assert_eq!(wb3.sheets[1].charts[0].pivot_source, "'[0]Q2 Pivot'!PivotTable1");
        crate::xlsx::save(&path, &wb3).unwrap();
        let after_undo_xml =
            String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        assert!(
            after_undo_xml.contains("<c:name>'[0]Q2 Pivot'!PivotTable1</c:name>"),
            "undoing sheet delete must restore <c:pivotSource>: {after_undo_xml}"
        );
    }
}
