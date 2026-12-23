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
    rewrite_qualifiers(wb, &old, Some(name), None, journal);
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// Delete a sheet, preserving at least one sheet. Deleted-sheet references
/// become explicit errors, so later reuse of its name cannot retarget them.
pub fn delete_sheet(wb: &mut Workbook, idx: usize) -> bool {
    delete_with_history(wb, idx).is_some()
}

#[derive(Clone, Default)]
pub struct DeletedSheetPivots {
    pub(crate) row_ops: Vec<(usize, crate::model::BiffRowOp)>,
    pub(crate) local_name_positions: Vec<usize>,
    pub(crate) local_hidden_names: Vec<String>,
    pub(crate) pivots: Vec<(usize, crate::pivot_engine::PivotTableModel)>,
    pub(crate) pivot_shifts: Vec<(usize, (String, u8, u32, u32, bool))>,
    pub(crate) pivot_calc_fields: Vec<(usize, (usize, String, String))>,
}

impl std::fmt::Debug for DeletedSheetPivots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeletedSheetPivots")
            .field("pivots", &self.pivots.len())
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
    let removed_sheet = wb.sheets.remove(idx);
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
    let mut references = RenameReferences::default();
    rewrite_qualifiers(wb, &old, None, Some(&order), Some(&mut references));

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
    let removed_sid = removed_sheet.identity;
    for p in &mut wb.pivots {
        for s in &mut p.options.slicers {
            if s.display_sheet == Some(removed_sid) {
                s.display_sheet = None;
            }
        }
    }
    wb.external_pivots.retain(|p| p.sheet_id != removed_sid);
    wb.pivots_removed_parts.extend(removed_parts.iter().cloned());

    wb.bump_coord_epoch();
    wb.dirty = true;
    Some(DeletedSheetRecord {
        sheet: removed_sheet,
        local_names,
        references,
        pivots: DeletedSheetPivots {
            row_ops,
            local_name_positions,
            local_hidden_names,
            pivots: deleted_pivots,
            pivot_shifts: deleted_shifts,
            pivot_calc_fields: deleted_calc_fields,
        },
    })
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
}

pub(crate) fn restore_deleted_sheet(
    wb: &mut Workbook,
    idx: usize,
    sheet: Sheet,
    local_names: &[(String, Option<usize>, String)],
    references: &RenameReferences,
    deleted_pivots: &DeletedSheetPivots,
) -> bool {
    if idx > wb.sheets.len() || !valid_name(wb, None, &sheet.name) {
        return false;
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
    wb.bump_coord_epoch();
    wb.dirty = true;
    true
}

/// 为复制/导入的工作表准备独立部件身份、唯一表名与可落盘的新图表副本。
pub fn prepare_cloned_sheet_objects(wb: &Workbook, sheet: &mut Sheet, orig_name: &str) {
    sheet.renew_identity();
    sheet.edited = true;
    if !sheet.notes.is_empty() {
        sheet.notes_dirty = true;
    }
    if !sheet.threads.is_empty() {
        sheet.threads_dirty = true;
    }
    // 表格对象：保留并保证表名在目标工作簿内全局唯一
    if !sheet.tables.is_empty() {
        let mut taken: std::collections::HashSet<String> = wb
            .sheets
            .iter()
            .flat_map(|s| s.tables.iter().map(|t| t.name.to_ascii_lowercase()))
            .collect();
        for t in &mut sheet.tables {
            let mut cand = t.name.clone();
            if cand.is_empty() {
                cand = "Table1".into();
            }
            let base = cand.clone();
            let mut k = 2usize;
            while taken.contains(&cand.to_ascii_lowercase()) {
                cand = format!("{base}_{k}");
                k += 1;
            }
            taken.insert(cand.to_ascii_lowercase());
            t.name = cand.clone();
            t.display = cand;
        }
        sheet.tables_dirty = true;
        // A cloned table with no filter was explicitly closed in its source.
        sheet.filter_dirty = true;
    }
    // 图表对象：清空源部件路径，保存时按新图表写入独立 chartN.xml + drawingN.xml，并改写指向原表的引用
    if !sheet.charts.is_empty() {
        let new_name = sheet.name.clone();
        for ch in sheet.charts.iter_mut() {
            ch.uid = crate::charts::ChartUid::next();
            ch.part.clear();
            ch.drawing.clear();
            if !orig_name.eq_ignore_ascii_case(&new_name) {
                ch.rewrite_refs_with(|r| {
                    crate::refs::rewrite_sheet(r, orig_name, Some(&new_name))
                });
            }
            ch.ref_fixes.clear();
        }
        sheet.charts_dirty = true;
    }
}

/// 确定性克隆同工作簿中的工作表 `from` 并以 `name` 插入到 `to`（单机与协作共用的单一真源）。
pub fn duplicate_sheet_in_workbook(wb: &mut Workbook, from: usize, to: usize, name: &str) -> bool {
    let trimmed = name.trim();
    if from >= wb.sheets.len() || to > wb.sheets.len() || !valid_name(wb, None, trimmed) {
        return false;
    }
    let mut copy = wb.sheets[from].clone();
    let orig_name = copy.name.clone();
    copy.name = trimmed.to_owned();
    copy.hidden = false;
    copy.very_hidden = false;
    copy.source_part = None;
    prepare_cloned_sheet_objects(wb, &mut copy, &orig_name);
    let mut reports = cloned_reports(wb, from, &mut copy);
    if !insert_sheet(wb, to, copy) {
        return false;
    }
    for report in &mut reports {
        report.target_sheet = to;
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
        for chart in &mut copy.charts {
            let linked = match chart.pivot_source.rsplit_once('!') {
                Some((_, name)) => name.eq_ignore_ascii_case(&original.name),
                None => !chart.pivot_source.is_empty() && chart.pivot_source.eq_ignore_ascii_case(&original.name),
            };
            if linked {
                chart.pivot_source = format!("{}!{}", copy.name, report.name);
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
            if series_idx == usize::MAX && fi == 0 {
                return (!chart.source_range.is_empty()).then_some(chart.source_range.as_str());
            }
            if series_idx == usize::MAX && fi == 1 {
                return (!chart.pivot_source.is_empty()).then_some(chart.pivot_source.as_str());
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
                if series_idx == usize::MAX && fi == 0 {
                    chart.source_range = next.to_owned();
                    sheet.charts_dirty = true;
                } else if series_idx == usize::MAX && fi == 1 {
                    chart.pivot_source = next.to_owned();
                    sheet.charts_dirty = true;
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

fn rewrite_qualifiers(
    wb: &mut Workbook,
    old: &str,
    new: Option<&str>,
    three_d_order: Option<&[String]>,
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
    visit_metadata_references(wb, |field, text| {
        let rewritten = match field {
            ReferenceField::Pivot(_) if new.is_none() => return None, // delete_sheet removes these
            ReferenceField::SparkSource(..) if text.eq_ignore_ascii_case(old) => new.unwrap_or_default().to_owned(),
            ReferenceField::SourceInput(_) | ReferenceField::SourceTarget(_) | ReferenceField::Pivot(_) if text.eq_ignore_ascii_case(old) =>
                new.unwrap_or("#REF!").to_owned(),
            ReferenceField::SourceInput(_) | ReferenceField::SourceTarget(_) | ReferenceField::SparkSource(..) | ReferenceField::Pivot(_) => return None,
            ReferenceField::Chart(_, _, usize::MAX, 1) => {
                let (prefix, pivot_name) = text.rsplit_once('!')?;
                let (book, raw_sheet, quoted) = if let Some(inner) =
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
                if !raw_sheet.eq_ignore_ascii_case(old) {
                    return None;
                }
                let new_name = new?;
                let needs_quote = quoted
                    || new_name.contains([' ', '\'', '!', '[', ']'])
                    || book.contains([' ', '\'']);
                if needs_quote {
                    let body = format!("{book}{new_name}").replace('\'', "''");
                    format!("'{body}'!{pivot_name}")
                } else {
                    format!("{book}{new_name}!{pivot_name}")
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
                match three_d_order {
                    Some(order) => rewrite_sheet(&crate::refs::retarget_3d_endpoint(text, old, order), old, new),
                    None => rewrite_sheet(text, old, new),
                }
            }
        };
        if text == rewritten { return None; }
        if let Some(journal) = journal.as_mut() {
            journal.0.insert(field, (text.to_owned(), rewritten.clone()));
        }
        Some(rewritten)
    });
}

// Visit non-cell reference-bearing metadata fields for ordinary sheet operations and their undo journals.
// An inverse rename must leave pre-existing unresolved references to the new name alone.
fn visit_metadata_references(wb: &mut Workbook, mut update: impl FnMut(ReferenceField, &str) -> Option<String>) {
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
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
        }
    }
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
}
