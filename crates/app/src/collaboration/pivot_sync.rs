//! Full multi-peer, offline (`room_lost`), and legacy-host pivot table sync.
//!
//! All pivot mutations (create on existing or new sheet, layout/filter/slicer/style
//! updates, manual & auto refresh, drill-down, filter pages, list formulas, move,
//! clear, delete, undo/redo) funnel through [`SheetApp::broadcast_pivot_sync`] so:
//! - Legacy hosts accept rendered cell changes. Reconnecting with incompatible
//!   sheet indices preserves the guest copy before installing any host snapshot.
//! - Connected `pivot_sync` peers converge on full pivot models, `pivots_removed_parts`,
//!   `pivot_calc_fields`, rendered cells/styles/widths/merges, linked charts, and
//!   newly inserted or removed worksheets.
//! - Offline `room_lost` guest edits queue into `rejoin_pivot_outbox`, force a clean
//!   full snapshot on reconnect, and replay sequentially in causal order.

use crate::*;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Tells a guest that the room refused its pivot edit, which the following resync undoes.
fn pivot_refused_notice(doc_uid: u64, reason: &str) -> NoticeBanner {
    NoticeBanner {
        level: NoticeLevel::Warn,
        title: "透视表改动未生效".into(),
        detail: format!("主持人没有接受这次改动：{reason}。透视表会恢复为房间里的内容，如仍需要请重新操作。"),
        actions: Vec::new(),
        tag: Some("collab_pivot_refused"),
        target_doc_uid: Some(doc_uid),
    }
}

/// Tells the author that the other members do not get this pivot edit.
fn pivot_not_shared_notice(doc_uid: u64, reason: &str) -> NoticeBanner {
    NoticeBanner {
        level: NoticeLevel::Warn,
        title: "透视表改动没有同步给其他成员".into(),
        detail: format!("{reason}。"),
        actions: Vec::new(),
        tag: Some("collab_pivot_not_shared"),
        target_doc_uid: Some(doc_uid),
    }
}

/// Tells the host that applying an already-committed remote pivot patch failed unexpectedly.
fn pivot_apply_failed_notice(doc_uid: u64, reason: &str) -> NoticeBanner {
    NoticeBanner {
        level: NoticeLevel::Error,
        title: "远端透视表同步应用失败".into(),
        detail: format!("主持人应用已提交的透视表同步失败（{reason}），建议另存备份并重新共享会话以避免数据不一致。"),
        actions: Vec::new(),
        tag: Some("collab_pivot_apply_failed"),
        target_doc_uid: Some(doc_uid),
    }
}

impl SheetApp {
    pub(crate) fn room_drops_moved_rules(&self) -> bool {
        crate::collab_session::drops_moved_rules(self.net.as_ref(), self.doc.collab.room_lost)
    }

    /// Whoever saves the room also saves the rules that moved with a report.
    fn mark_moved_rules_synced(&mut self, patch: &sheetcore::pivot_sync::PivotSyncPatch) {
        for rules in patch.moved_rules() {
            let Some(sh) = self.wb.sheets.get(rules.sheet) else { continue };
            let key = (self.doc_uid, sh.identity);
            let collab = &mut self.doc.collab;
            if rules.formats.is_some() {
                collab.synced_cf.insert(key, sh.cf.clone());
            }
            if rules.validations.is_some() {
                collab.synced_validations.insert(key, sh.dv.clone());
            }
            if !rules.columns.is_empty() {
                collab
                    .synced_tables
                    .insert(key, (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()));
            }
        }
    }

    /// A legacy host cannot remap its sheet indices when an offline guest inserted
    /// a sheet ahead of an existing ledger. Keep the entire offline copy intact.
    pub(crate) fn offline_pivot_requires_sheet_sync(&self) -> bool {
        self.doc.collab.rejoin_pivot_outbox.iter().any(|entry| {
            entry.doc_uid == self.doc_uid && (
                entry.patch.inserted_sheets.iter().any(|s| s.index < entry.base_sheet_names.len())
                || entry.patch.removed_sheets.iter().any(|&i| i.saturating_add(1) < entry.base_sheet_names.len())
            )
        })
    }

    /// Returns `true` when the active document has queued offline pivot edits awaiting replay.
    pub(crate) fn has_doc_rejoin_pivot_outbox(&self) -> bool {
        let uid = self.doc_uid;
        self.doc.collab.rejoin_pivot_outbox.iter().any(|e| e.doc_uid == uid)
    }

    /// Whether the room already has every layout edit of the sheet. Take this before a pivot
    /// edit changes column widths: afterwards its own change looks like an unsynced one.
    pub(crate) fn sheet_layout_is_shared(&self, si: usize) -> bool {
        self.wb
            .sheets
            .get(si)
            .is_some_and(|sh| !sh.layout_dirty || self.sheet_layout_is_synced(sh))
    }

    /// [`crate::collab_session::mark_sent_pivot_widths`] for an edit with a single target sheet.
    pub(crate) fn mark_sent_pivot_widths(&mut self, layout_was_shared: bool) {
        crate::collab_session::mark_sent_pivot_widths(
            self.doc_uid,
            &self.wb,
            &mut self.doc.collab,
            |_| layout_was_shared,
        );
    }

    /// Capture current workbook sheet names before a pivot mutation (or reconstruct
    /// pre-mutation sheet names from a `PivotSyncPatch` and post-mutation `wb`).
    pub(crate) fn pre_pivot_sheet_names(
        wb_after: &Workbook,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
        removed_sheet_names: &[(usize, String)],
    ) -> Vec<String> {
        let mut names: Vec<String> = wb_after.sheets.iter().map(|s| s.name.clone()).collect();
        // Undo insertions in reverse index order.
        for ins in patch.inserted_sheets.iter().rev() {
            if ins.index < names.len() {
                names.remove(ins.index);
            }
        }
        // Re-insert removed sheets in ascending index order.
        let mut rem: Vec<(usize, String)> = removed_sheet_names.to_vec();
        rem.sort_by_key(|(i, _)| *i);
        for (idx, name) in rem {
            let pos = idx.min(names.len());
            names.insert(pos, name);
        }
        names
    }

    /// Remap local collaboration sheet-indexed state (`peer`, `locks`, `my_lock`,
    /// `requested_lock`, `remote`, `outbox`, and active `editor.edit_sheet`/`editing`)
    /// to match `removed_sheets` (applied descending) and `inserted_sheets` (applied ascending).
    pub(crate) fn remap_local_collab_sheets(
        &mut self,
        removed_sheets: &[usize],
        inserted_sheets: &[usize],
    ) {
        self.remap_local_collab_sheets_with_names(removed_sheets, inserted_sheets, None);
    }

    pub(crate) fn remap_local_collab_sheets_with_names(
        &mut self,
        removed_sheets: &[usize],
        inserted_sheets: &[usize],
        pre_sheets: Option<&[String]>,
    ) {
        if removed_sheets.is_empty() && inserted_sheets.is_empty() {
            return;
        }
        // Remap or cancel active in-cell edit when sheets shift or the edited sheet is removed.
        if self.is_on_edit_origin_doc()
            && (self.editing.is_some()
                || self.doc.collab.pending_edit.is_some()
                || self.editor.edit_sheet.is_some())
        {
            let mut edit_sheet_opt = self.editor.edit_sheet;
            let mut edit_removed = false;
            if let Some(mut es) = edit_sheet_opt {
                for &idx in removed_sheets.iter().rev() {
                    if es == idx {
                        edit_removed = true;
                        break;
                    } else if es > idx {
                        es -= 1;
                    }
                }
                if !edit_removed {
                    for &idx in inserted_sheets {
                        if es >= idx {
                            es += 1;
                        }
                    }
                    edit_sheet_opt = Some(es);
                } else {
                    edit_sheet_opt = None;
                }
            }
            if edit_removed {
                self.editing = None;
                self.doc.collab.pending_edit = None;
                self.editor.edit_doc_uid = None;
                self.editor.edit_sel = None;
                self.editor.edit_sheet = None;
            } else if let Some(new_es) = edit_sheet_opt
                && self.editor.edit_sheet.is_some()
            {
                self.editor.edit_sheet = Some(new_es);
            }
        }
        for &idx in removed_sheets.iter().rev() {
            if let Some(peer) = self.doc.collab.peer.as_mut() {
                peer.remove_sheets(idx, 1);
            }
            self.doc.collab.locks.shift_sheets_delete(idx, 1);
            if let Some((sh, r, c)) = self.doc.collab.my_lock {
                self.doc.collab.my_lock = if sh == idx {
                    None
                } else if sh > idx {
                    Some((sh - 1, r, c))
                } else {
                    Some((sh, r, c))
                };
            }
            if let Some((sh, r, c)) = self.doc.collab.requested_lock {
                self.doc.collab.requested_lock = if sh == idx {
                    None
                } else if sh > idx {
                    Some((sh - 1, r, c))
                } else {
                    Some((sh, r, c))
                };
            }
            let clamp_max = self.wb.sheets.len().saturating_sub(1);
            for entry in self.doc.collab.remote.values_mut() {
                if entry.0 > idx {
                    entry.0 -= 1;
                } else if entry.0 == idx {
                    entry.0 = idx.min(clamp_max);
                }
            }
        }
        for &idx in inserted_sheets {
            if let Some(peer) = self.doc.collab.peer.as_mut() {
                peer.insert_sheets(idx, 1);
            }
            self.doc.collab.locks.shift_sheets_insert(idx, 1);
            if let Some((sh, r, c)) = self.doc.collab.my_lock {
                if sh >= idx {
                    self.doc.collab.my_lock = Some((sh + 1, r, c));
                }
            }
            if let Some((sh, r, c)) = self.doc.collab.requested_lock {
                if sh >= idx {
                    self.doc.collab.requested_lock = Some((sh + 1, r, c));
                }
            }
            for entry in self.doc.collab.remote.values_mut() {
                if entry.0 >= idx {
                    entry.0 += 1;
                }
            }
        }
        // Remap any queued chunks still waiting in `CollabOutbox` (matching `SheetTab` handling)
        // so subsequent frame drains never overwrite newly inserted pivot sheets or stale indices.
        if !self.doc.collab.outbox.is_empty()
            && let Some(net) = &self.net
        {
            let pre: Vec<String> = if let Some(names) = pre_sheets {
                names.to_vec()
            } else {
                let mut names: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                for &idx in inserted_sheets.iter().rev() {
                    if idx < names.len() {
                        names.remove(idx);
                    }
                }
                for &idx in removed_sheets {
                    let pos = idx.min(names.len());
                    names.insert(pos, String::new());
                }
                names
            };
            let mut ops = Vec::with_capacity(removed_sheets.len() + inserted_sheets.len());
            for &idx in removed_sheets.iter().rev() {
                ops.push(sheetcore::tx::SheetTabOp::Delete {
                    index: idx,
                    name: pre.get(idx).cloned().unwrap_or_default(),
                });
            }
            for &idx in inserted_sheets {
                let name = self
                    .wb
                    .sheets
                    .get(idx)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                ops.push(sheetcore::tx::SheetTabOp::Insert {
                    index: idx,
                    sheet: Box::new(sheetcore::tx::PortableNewSheet::blank(name)),
                });
            }
            let after_sheets: Vec<String> =
                self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let synthetic = sheetcore::tx::SheetTabPatch {
                base_sheets: pre.clone(),
                after_sheets,
                ops,
            };
            self.doc.collab.outbox.remap_sheet_tab(
                self.doc_uid,
                &net.outbox_session_id(),
                &pre,
                &synthetic,
                true,
            );
        }
    }

    /// Stamp `self.peer` with the deterministic cell ops from a committed `PivotSyncPatch`.
    fn stamp_pivot_sync_peer_ops(
        &mut self,
        site: u32,
        first_ts: u64,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) {
        let ops = net::pivot_sync_ops(site, first_ts, patch);
        if ops.is_empty() {
            return;
        }
        let last_ts = first_ts.saturating_add(ops.len() as u64 - 1);
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            for op in ops {
                peer.apply(op);
            }
            peer.clock = peer.clock.max(last_ts);
        }
        let is_local_author = self.net.as_ref().is_some_and(|n| n.site == site);
        if is_local_author {
            self.doc.collab.shift_intro
                .committed_shift_ts_ranges
                .push((first_ts, last_ts));
        }
    }

    /// Collect all touched coordinates across `patch.recompute_targets` using sparse existing
    /// keys in `peer.cells` (overlay + baseline) and `self.wb` (cells + styles), merged with
    /// any `extra` coordinates from `apply_to_workbook`. Avoids blind cartesian loops over
    /// huge empty rects while guaranteeing Host and all Guests converge on the exact touched set.
    fn collect_recompute_touched_cells(
        &self,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
        extra: &[(usize, u32, u32)],
    ) -> Vec<(usize, u32, u32)> {
        let mut touched: Vec<(usize, u32, u32)> = extra.to_vec();
        let peer_ref = self.doc.collab.peer.as_ref();
        let mut collect_rect = |sheet: usize, rect: (u32, u32, u32, u32)| {
            let (r1, c1, r2, c2) = rect;
            if r1 > r2 || c1 > c2 {
                return;
            }
            if let Some(peer) = peer_ref {
                for &(si, r, c) in peer.cells.keys() {
                    if si == sheet && r >= r1 && r <= r2 && c >= c1 && c <= c2 {
                        touched.push((si, r, c));
                    }
                }
                if let Some(base) = peer.cells.baseline() {
                    base.for_each_cell_in_rect(sheet, rect, |r, c, _| {
                        touched.push((sheet, r, c));
                    });
                    base.for_each_style_in_rect(sheet, rect, |r, c, _| {
                        touched.push((sheet, r, c));
                    });
                }
            }
            if let Some(sh) = self.wb.sheets.get(sheet) {
                for (k, _) in sh.iter_rect_views(rect) {
                    touched.push((sheet, k.row, k.col));
                }
                for (k, _) in sh.styles.iter_rect(rect) {
                    touched.push((sheet, k.row, k.col));
                }
            }
        };
        for t in &patch.recompute_targets {
            if let Some(old_rect) = t.old_rect {
                collect_rect(t.old_sheet, old_rect);
            }
            if let Some(pid) = t.pivot_id
                && let Some(p) = self.wb.pivots.iter().find(|p| p.id == pid)
            {
                collect_rect(p.target_sheet, p.rect);
            }
        }
        touched.sort_unstable();
        touched.dedup();
        touched
    }

    /// Deterministically stamp EVERY touched cell of an oversize `recompute_targets` commit
    /// with the exact same `(site, recompute_ts)` on BOTH Host and all live Guests, advancing
    /// `peer.clock` identically to `recompute_ts` (never advancing Host's clock by +50,000+!).
    fn stamp_pivot_recompute_peer_ops(
        &mut self,
        site: u32,
        first_ts: u64,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
        touched_cells: &[(usize, u32, u32)],
    ) -> Vec<sheetcore::sync::Op> {
        let Some(recompute_ts) = crate::net::Net::pivot_recompute_ts(first_ts, patch) else {
            return Vec::new();
        };
        let mut ops = Vec::with_capacity(touched_cells.len());
        for &(si, r, c) in touched_cells {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let cell = sh
                .authored_input(r, c)
                .map(|c| c.into_owned())
                .unwrap_or_default();
            ops.push(sheetcore::sync::Op {
                site,
                sheet: si,
                row: r,
                col: c,
                ts: recompute_ts,
                value: sheetcore::sync::ValueWire::from(&cell.value),
                formula: cell.formula.map(Arc::from),
            });
        }
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            for op in &ops {
                peer.apply(op.clone());
            }
            peer.clock = peer.clock.max(recompute_ts);
        }
        let is_local_author = self.net.as_ref().is_some_and(|n| n.site == site);
        if is_local_author {
            self.doc
                .collab
                .shift_intro
                .committed_shift_ts_ranges
                .push((recompute_ts, recompute_ts));
        }
        ops
    }

    /// Synchronize host shadow cell/style maps after applying an oversize `recompute_targets`
    /// patch, reusing the exact deterministic `stamped_ops` (identical `(site, recompute_ts)`
    /// as Host & Guest `peer` clocks).
    fn sync_host_recomputed_pivot_cells(
        &mut self,
        seq: u64,
        touched_cells: &[(usize, u32, u32)],
        stamped_ops: Vec<sheetcore::sync::Op>,
    ) {
        let Some(net) = &self.net else { return };
        if !net.hosting {
            return;
        }
        let mut styles = Vec::with_capacity(touched_cells.len());
        for &(si, r, c) in touched_cells {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let sid = sh.style_of(r, c);
            let st = (sid != 0).then(|| self.wb.styles.get(sid).clone());
            styles.push((si, r, c, st));
        }
        // Never capture `CellShiftOverlay` synchronously on UI thread (avoids ZIP/Base64 stall);
        // `sync_host_pivot_recompute_cells` bumps `overlay_rev` and invalidates the overlay cache.
        net.sync_host_pivot_recompute_cells(seq, stamped_ops, styles, None);
    }

    /// Run one local undo/redo step through the unified `structural_ops::apply_undo` host
    /// while temporarily detaching live collaboration handles so protocol-level rollback of
    /// a rejected host pivot commit never recurses into `broadcast_pivot_sync` or flushes
    /// unrelated outbox traffic.
    fn run_local_undo_rollback(&mut self, redo: bool) -> bool {
        let saved_net = self.net.take();
        let saved_room_lost = self.doc.collab.room_lost;
        let saved_in_snapshot = self.doc.collab.in_snapshot;
        let saved_editing = self.editing.take();
        let saved_outbox = std::mem::take(&mut self.doc.collab.outbox);
        self.doc.collab.room_lost = false;
        self.doc.collab.in_snapshot = false;
        let applied = crate::structural_ops::apply_undo(self, redo);
        self.doc.collab.outbox = saved_outbox;
        self.doc.collab.in_snapshot = saved_in_snapshot;
        self.doc.collab.room_lost = saved_room_lost;
        self.net = saved_net;
        if let Some(edit) = saved_editing
            && self.editor.edit_sheet.is_none_or(|si| si < self.wb.sheets.len())
        {
            self.editing = Some(edit);
        }
        applied
    }

    /// Roll back a host-originated local pivot mutation whose `commit_host_pivot_sync` failed
    /// (e.g. unpolled remote commit linearization conflict, Gen 12 `moved_rules` upgrade gate,
    /// legacy peer gate, lock conflict, or invalid/oversize payload), preventing Host `self.wb`
    /// from diverging from `CellShiftHost` and connected guests.
    fn rollback_failed_host_pivot_sync(
        &mut self,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
        original_base_digest: Option<[u8; 32]>,
        prev_digest: Option<[u8; 32]>,
        unrecorded: Option<Box<sheetcore::undo::PivotUndoEdit>>,
    ) {
        let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
        // An edit without an undo step must not be confused with the user's own last step.
        let recorded = unrecorded.is_none();
        let mut rolled_back_via_undo = false;
        if let Some(edit) = unrecorded {
            self.wb.revert_pivot_edit(*edit);
            rolled_back_via_undo = true;
        }

        let edit_matches_patch = |wb: &Workbook,
                                  label: &str,
                                  edit: &sheetcore::undo::PivotUndoEdit,
                                  was_forward: bool|
         -> bool {
            let sheet_counts_ok = if was_forward {
                patch.removed_sheets.is_empty()
                    && edit.inserted_sheets.len() == patch.inserted_sheets.len()
            } else {
                patch.inserted_sheets.is_empty()
                    && edit.inserted_sheets.len() == patch.removed_sheets.len()
            };
            if !sheet_counts_ok {
                return false;
            }
            let mut expected = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                label,
                edit,
                wb,
                was_forward,
            );
            if expected.label != patch.label {
                return false;
            }
            if original_base_digest.is_some()
                && expected.base_pivots_digest != original_base_digest
            {
                return false;
            }
            expected.base_pivots_digest = patch.base_pivots_digest;
            expected == *patch
        };

        let cur_top_undo = self.undo.top_undo_id();
        let cur_top_redo = self.undo.top_redo_id();
        let (prev_top_undo, prev_top_redo) = self
            .net
            .as_ref()
            .map_or((None, None), crate::net::Net::host_pivot_undo_boundary);
        let undo_matches = recorded && self
            .undo
            .peek_pivot_undo(false)
            .is_some_and(|(label, edit)| edit_matches_patch(&self.wb, label, edit, true));
        let redo_matches = recorded && self
            .undo
            .peek_pivot_undo(true)
            .is_some_and(|(label, edit)| edit_matches_patch(&self.wb, label, edit, false));

        // Disambiguate failed Undo vs failed Redo vs fresh forward `commit_pivot_tx`:
        // - If only `redo_matches` -> failed Undo (redo it back onto `done`).
        // - If only `undo_matches` -> failed Forward/Redo (undo it; discard from redo ONLY if fresh push).
        // - If both match (e.g. exact-inverse same-label toggle) -> break tie via recorded
        //   `(prev_top_undo, prev_top_redo)` boundary (`cur_top_redo == prev_top_undo` => Undo).
        let rollback_was_undo = match (undo_matches, redo_matches) {
            (false, true) => Some(true),
            (true, false) => Some(false),
            (true, true) => Some(
                prev_top_undo.is_some() && cur_top_redo == prev_top_undo,
            ),
            (false, false) => None,
        };

        match rollback_was_undo {
            Some(true) => {
                // Failed Undo of a pivot step: redo top redo entry back to pre-Undo state
                // via the unified transaction host (`structural_ops::apply_undo`).
                if self.run_local_undo_rollback(true) {
                    rolled_back_via_undo = true;
                }
            }
            Some(false) => {
                // Failed Forward (`commit_pivot_tx`) or failed Redo: undo top undo entry.
                // Discard the reverted entry from redo ONLY when it was a brand-new forward push
                // (never when rolling back a failed Redo, which must remain on the redo stack).
                let was_redo =
                    cur_top_redo.is_some() || (prev_top_redo.is_some() && cur_top_undo == prev_top_redo);
                if self.run_local_undo_rollback(false) {
                    if !was_redo
                        && let Some(eid) = cur_top_undo
                    {
                        self.undo.discard_redo_entries_by_ids(&[eid]);
                    }
                    rolled_back_via_undo = true;
                }
            }
            None => {}
        }

        // 3. Fallback for non-undo callers (e.g. `record_undo == false` or direct test calls):
        // remove any newly inserted sheets and restore touched existing cells from `peer.cells`
        // through `apply_remote_tx_payload` (no undo push, no outbound broadcast).
        if !rolled_back_via_undo {
            for ins in patch.inserted_sheets.iter().rev() {
                if ins.index < self.wb.sheets.len()
                    && self.wb.sheets[ins.index].name == ins.name
                    && self.wb.sheets.len() > 1
                {
                    self.wb.sheets.remove(ins.index);
                }
            }
            let restore_cells: Vec<(usize, u32, u32, sheetcore::Cell)> =
                if let Some(peer) = self.doc.collab.peer.as_ref() {
                    let mut restore_keys: Vec<(usize, u32, u32)> = patch
                        .cells
                        .iter()
                        .filter_map(|c| {
                            patch
                                .map_post_sheet_to_pre(c.sheet)
                                .map(|pre_sh| (pre_sh, c.row, c.col))
                        })
                        .collect();
                    restore_keys.sort_unstable();
                    restore_keys.dedup();
                    restore_keys
                        .into_iter()
                        .filter(|&(si, _, _)| si < self.wb.sheets.len())
                        .map(|(si, r, c)| {
                            let cell = peer
                                .cells
                                .get(&(si, r, c))
                                .map(|op| sheetcore::Cell {
                                    value: sheetcore::Value::from(&op.value),
                                    formula: op.formula.clone(),
                                })
                                .unwrap_or_default();
                            (si, r, c, cell)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            if !restore_cells.is_empty() {
                let payload = sheetcore::tx::TxCollabPayload {
                    cells: restore_cells,
                    ..Default::default()
                };
                let _ = self.apply_remote_tx_payload(&payload);
            }
        }

        if let Some(prev_id) = prev_sheet_id
            && let Some(new_idx) = self.wb.sheets.iter().position(|s| s.identity == prev_id)
        {
            self.sheet_idx = new_idx;
        } else {
            let target = self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
            self.drop_merge_confirmation();
            self.load_sheet_view(target);
        }

        let restored_digest = prev_digest.unwrap_or_else(|| sheetcore::pivot_sync::pivots_digest(&self.wb));
        self.doc.collab.shift_intro.last_known_pivots_digest = Some(restored_digest);
        self.sync_pivot_auto_refresh_markers();
        self.finish_post_mutation_effects(
            &sheetcore::tx::RecalcScope::Full,
            true,
            true,
            true,
            None,
        );
        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.clear_distinct_items_cache();
        self.clear_transient_pivot_popups();
    }

    /// Sync `last_source_rev` & `pivot_ui.last_auto_check_rev` for every pivot in `self.wb`
    /// so freshly synced/received pivots never trigger redundant auto-refresh ping-pong.
    pub(crate) fn sync_pivot_auto_refresh_markers(&mut self) {
        for p in &mut self.wb.pivots {
            if let Some(si) = self
                .wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&p.source_sheet))
            {
                // A patch carries the entire pivot catalog, including reports
                // whose cells still show results from an earlier source.
                if p.last_meta.stale_grid {
                    self.pivot_ui.last_auto_check_rev.remove(&p.id);
                    continue;
                }
                let rev = self.wb.sheets[si].cell_revision();
                p.last_source_rev = rev;
                let formats = sheetcore::pivot_source::SourceFormats::capture(
                    &self.wb.sheets[si], &self.wb.styles, self.wb.date_system,
                );
                p.last_meta.source_formats = Some(formats);
                let stamp = crate::pivot_ui::AutoRefreshStamp::capture(
                    rev, formats, self.wb.sheets.get(p.target_sheet),
                );
                self.pivot_ui.last_auto_check_rev.insert(p.id, stamp);
            }
        }
    }

    /// Queue a `PivotSyncPatch` into the per-document offline rejoin outbox and ensure
    /// reconnect requests a full snapshot so sheet-changing edits replay cleanly.
    fn enqueue_rejoin_pivot_patch(
        &mut self,
        base_sheet_names: Vec<String>,
        after_sheet_names: Vec<String>,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) {
        if !self.should_queue_rejoin_outbox()
            || !patch.wire_valid()
            || !crate::net::Net::pivot_sync_patch_fits_wire_limit(&patch)
        {
            return;
        }
        let coord = self.current_outbox_coord();
        self.doc.collab.rejoin_pivot_outbox.push(cell_shift::RejoinPivotEntry {
            doc_uid: self.doc_uid,
            coord,
            base_sheet_names,
            after_sheet_names,
            patch,
        });
        if let Some(net) = &self.net {
            net.force_full_snapshot_on_reconnect();
        }
    }

    /// Move any in-flight `pending_pivot_sync` entries (both optimistic local edits
    /// and in-flight offline outbox replays) back into `rejoin_pivot_outbox` in causal
    /// order ahead of remaining `replay_pivot_queue` entries on `NetEvent::Disconnected`.
    pub(crate) fn rescue_pending_pivot_sync_on_disconnect(&mut self) {
        let pending = self.doc.collab.shift_intro.pending_pivot_sync.clone();
        let queued = std::mem::take(&mut self.doc.collab.shift_intro.replay_pivot_queue);
        crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
        let coord = self.current_outbox_coord();
        let mut rescued: Vec<_> = pending
            .into_iter()
            .filter(|p| p.patch.external.is_none())
            .map(|p| cell_shift::RejoinPivotEntry {
                doc_uid: self.doc_uid,
                coord: coord.clone(),
                base_sheet_names: p.base_sheet_names,
                after_sheet_names: p.after_sheet_names,
                patch: p.patch,
            })
            .chain(queued)
            .collect();
        if self.doc.collab.shift_intro.held_replay.is_some() && self.doc.collab.room_lost {
            // The snapshot removed the new sheets. Restore them in order before the held edits.
            self.doc.collab.shift_intro.replay_pivot_queue.extend(rescued.drain(..));
            while self.net.as_ref().is_some_and(|n| !n.hosting)
                && self.doc.collab.shift_intro.held_replay.is_some()
                && !self.doc.collab.shift_intro.replay_pivot_queue.is_empty()
            {
                self.pump_next_replay_pivot();
            }
            self.release_held_replay();
        }
        self.doc.collab.rejoin_pivot_outbox.append(&mut rescued);
        if !self.doc.collab.rejoin_pivot_outbox.is_empty() {
            if let Some(net) = &self.net {
                net.force_full_snapshot_on_reconnect();
            }
        }
    }

    /// Broadcast a completed local pivot table mutation across ALL collaboration modes:
    /// 1. Pure local (`net.is_none() && !room_lost`): no-op.
    /// 2. Host (`net.hosting`): synchronous commit to `CellShiftHost` + broadcast to peers.
    /// 3. Disconnected (`room_lost || !net.is_live()`): queue into `rejoin_pivot_outbox`.
    /// 4. Connected `pivot_sync` guest: optimistic local apply already done -> send `PivotSyncRequest`.
    /// 5. Connected legacy `!pivot_sync` host: zero blocking, degrade to same-sheet cells/styles/widths.
    ///
    /// Afterwards [`Self::pivot_edit_refused`] tells whether the room refused a host edit, which
    /// has then been taken back. An edit without an undo step is handed over in
    /// `shift_intro.unrecorded_pivot` first, so that it can be taken back as well.
    pub(crate) fn broadcast_pivot_sync(
        &mut self,
        mut patch: sheetcore::pivot_sync::PivotSyncPatch,
        base_sheet_names: Vec<String>,
        was_shared_only: bool,
    ) {
        let unrecorded = self.doc.collab.shift_intro.unrecorded_pivot.take();
        self.doc.collab.shift_intro.pivot_refused = false;
        if self.net.is_none() && !self.doc.collab.room_lost {
            return;
        }
        // Stamp causal base digest from our last-known synced/sent pivot chain head so
        // callers that mutate `wb.pivots` in-place before `recompute_pivot_by_id` still
        // chain cleanly while real concurrent conflicts across peers are caught by CAS.
        let original_base_digest = patch.base_pivots_digest;
        let prev_digest = self.doc.collab.shift_intro.last_known_pivots_digest;
        if let Some(prev) = prev_digest {
            patch.base_pivots_digest = Some(prev);
        }
        let post_digest = sheetcore::pivot_sync::pivots_digest(&self.wb);
        let after_sheet_names: Vec<String> =
            self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let inserted_indices: Vec<usize> = patch.inserted_sheets.iter().map(|s| s.index).collect();
        let removed_indices = patch.removed_sheets.clone();

        // 1. Host (solo auto-host OR multi-user host).
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
            let site = self.net.as_ref().map(|n| n.site).unwrap_or(1);
            let changes_sheets = patch.changes_sheets();
            let has_recompute = !patch.recompute_targets.is_empty();
            let expected_applied_seq = self.doc.collab.shift_intro.applied_seq;
            let patch_arc = Arc::new(patch);
            let res = self.net.as_ref().unwrap().commit_host_pivot_sync_checked(
                id,
                expected_applied_seq,
                patch_arc.clone(),
                None,
                self.doc.collab.peer.as_ref(),
            );
            match res {
                Ok((first_ts, seq)) => {
                    self.doc.collab.shift_intro.last_known_pivots_digest = Some(post_digest);
                    if changes_sheets {
                        self.remap_local_collab_sheets_with_names(
                            &removed_indices,
                            &inserted_indices,
                            Some(&base_sheet_names),
                        );
                    }
                    self.stamp_pivot_sync_peer_ops(site, first_ts, &patch_arc);
                    if was_shared_only {
                        self.mark_moved_rules_synced(&patch_arc);
                    }
                    if has_recompute {
                        let touched = self.collect_recompute_touched_cells(&patch_arc, &[]);
                        let stamped_ops = self.stamp_pivot_recompute_peer_ops(
                            site,
                            first_ts,
                            &patch_arc,
                            &touched,
                        );
                        self.sync_host_recomputed_pivot_cells(seq, &touched, stamped_ops);
                    }
                    if changes_sheets {
                        self.doc.collab.shift_intro.applied_seq =
                            self.doc.collab.shift_intro.applied_seq.max(seq);
                        if let Some(net) = &self.net {
                            net.set_shift_seq(seq);
                        }
                    }
                    self.doc.collab.shift_intro.synced_pivots_digest = Some(post_digest);
                    if let Some(net) = &self.net {
                        net.record_host_pivot_undo_boundary(
                            self.undo.top_undo_id(),
                            self.undo.top_redo_id(),
                        );
                    }
                    self.clear_notice_tag("collab_pivot_not_shared");
                }
                Err(reason) => {
                    // Never leave Host `self.wb`, sheet indices, or `last_known_pivots_digest`
                    // diverged from `CellShiftHost` and connected guests!
                    self.rollback_failed_host_pivot_sync(
                        &patch_arc,
                        original_base_digest,
                        prev_digest,
                        unrecorded,
                    );
                    self.status = reason.clone();
                    self.set_notice(pivot_not_shared_notice(self.doc_uid, &reason));
                    self.doc.collab.shift_intro.pivot_refused = true;
                }
            }
            return;
        }

        self.doc.collab.shift_intro.last_known_pivots_digest = Some(post_digest);
        let wire_ok =
            patch.wire_valid() && crate::net::Net::pivot_sync_patch_fits_wire_limit(&patch);
        if wire_ok {
            self.clear_notice_tag("collab_pivot_not_shared");
        } else {
            self.set_notice(pivot_not_shared_notice(
                self.doc_uid,
                "透视表的名称或选项超出协作可传输的范围，本次改动仅保留在本地",
            ));
        }

        // 2. Disconnected / `room_lost` guest.
        let is_live = self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost);
        if !is_live {
            if patch.changes_sheets() {
                self.remap_local_collab_sheets_with_names(
                    &removed_indices,
                    &inserted_indices,
                    Some(&base_sheet_names),
                );
                self.renumber_queued_edits(&base_sheet_names, &after_sheet_names, &[], false);
            }
            self.doc.collab.shift_intro.synced_pivots_digest = None;
            if wire_ok {
                self.enqueue_rejoin_pivot_patch(
                    base_sheet_names,
                    after_sheet_names,
                    Arc::new(patch),
                );
            }
            return;
        }

        // 3. Connected `pivot_sync` guest.
        if self
            .net
            .as_ref()
            .is_some_and(crate::net::Net::supports_pivot_sync)
        {
            if patch.changes_sheets() {
                self.remap_local_collab_sheets_with_names(
                    &removed_indices,
                    &inserted_indices,
                    Some(&base_sheet_names),
                );
            }
            self.doc.collab.shift_intro.synced_pivots_digest = None;
            if !wire_ok {
                return;
            }
            let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
            let patch_arc = Arc::new(patch);
            let send_res = self
                .net
                .as_ref()
                .unwrap()
                .request_pivot_sync_checked(id, patch_arc.clone());
            match send_res {
                Ok(()) => {
                    self.doc.collab.shift_intro
                        .pending_pivot_sync
                        .push_back(cell_shift::PendingPivotSync {
                            external_history: None,
                            id,
                            already_local: true,
                            base_sheet_names,
                            after_sheet_names,
                            patch: patch_arc.clone(),
                        });
                    // Later edits build on this one, so they must not see it as unshared. Until
                    // the host confirms, the pending entry keeps the workbook unsaved.
                    if was_shared_only {
                        self.mark_moved_rules_synced(&patch_arc);
                        self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                    }
                }
                Err((true, reason)) => {
                    // Permanent invalid/oversize payload: do NOT enqueue into rejoin outbox.
                    self.set_notice(pivot_not_shared_notice(self.doc_uid, &reason));
                }
                Err((false, _)) => {
                    // Connection dropped mid-flight: preserve offline edit cleanly without blocking UI.
                    self.enqueue_rejoin_pivot_patch(
                        base_sheet_names,
                        after_sheet_names,
                        patch_arc,
                    );
                }
            }
            return;
        }

        // 4. Connected legacy `!pivot_sync` host: ZERO blocking; gracefully broadcast same-sheet rendered output.
        self.doc.collab.shift_intro.synced_pivots_digest = None;
        if patch.changes_sheets() {
            self.remap_local_collab_sheets_with_names(
                &removed_indices,
                &inserted_indices,
                Some(&base_sheet_names),
            );
            return;
        }
        let keys: Vec<(usize, u32, u32)> = patch
            .cells
            .iter()
            .map(|c| (c.sheet, c.row, c.col))
            .collect();
        if !keys.is_empty() {
            self.broadcast_cells(&keys);
            self.broadcast_cell_styles(&keys);
        }
        if !patch.col_widths.is_empty() {
            let mut widths_by_sheet: BTreeMap<usize, Vec<(u32, f32)>> = BTreeMap::new();
            for &(sh, col, w) in &patch.col_widths {
                let width = w.unwrap_or(sheetcore::layout::DEFAULT_COL_W);
                widths_by_sheet.entry(sh).or_default().push((col, width));
            }
            if self.net.is_some() {
                for (sh, items) in widths_by_sheet {
                    self.send_ordered_sheet_meta(
                        sh,
                        sheetcore::sync::SheetMetaKind::ColWidths(items),
                    );
                }
            }
        }
    }

    /// Whether the room refused the pivot edit that was just made, so that it was taken back.
    pub(crate) fn pivot_edit_refused(&self) -> bool {
        self.doc.collab.shift_intro.pivot_refused
    }

    /// The author checked the target against its own copy, which may not have shown the latest
    /// input yet. Everything a report newly takes up has to be free in the room's workbook as well.
    fn check_pivot_targets(&self, patch: &sheetcore::pivot_sync::PivotSyncPatch) -> Result<(), String> {
        let mut reports: Vec<_> =
            self.wb.pivots.iter().map(|p| (p.target_sheet, p.rect)).collect();
        if let Some(e) = &patch.external {
            reports.push((e.sheet, e.rect));
        }
        for p in &patch.pivots {
            let Some(si) = patch.map_post_sheet_to_pre(p.target_sheet).filter(|&si| si < self.wb.sheets.len())
            else {
                continue;
            };
            reports.push((si, p.rect));
            let old = self.wb.pivots.iter().find(|old| old.id == p.id && old.target_sheet == si);
            let source = p
                .source_sheet
                .eq_ignore_ascii_case(&self.wb.sheets[si].name)
                .then_some(p.spec.source);
            let added = old.map_or_else(|| vec![p.rect], |old| sheetcore::cf::subtract_rect(&[p.rect], old.rect));
            for area in added {
                crate::pivot_ui::validate_output(&self.wb, si, area, source, old)
                    .map_err(|reason| format!("{reason}，请改选空白区域"))?;
            }
        }
        // Beside the reports a patch only updates formulas that refer to a moved one.
        for c in patch.cells.iter().filter(|c| c.value.formula.is_some()) {
            let Some(si) = patch.map_post_sheet_to_pre(c.sheet) else { continue };
            let beside = !reports.iter().any(|&(s, r)| {
                s == si && (r.0..=r.2).contains(&c.row) && (r.1..=r.3).contains(&c.col)
            });
            if beside && self.wb.sheets.get(si).is_some_and(|sh| sh.formula_of(c.row, c.col).is_none()) {
                return Err(format!("{} 原来引用透视表的公式已被改写", sheetcore::model::cell_name(c.row, c.col)));
            }
        }
        Ok(())
    }

    /// Host-side validation of an incoming guest `PivotSyncRequest` (`NetEvent::CheckPivotSync`).
    pub(crate) fn validate_pivot_sync_request(
        &self,
        site: u32,
        mut patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) -> Result<Arc<sheetcore::pivot_sync::PivotSyncPatch>, String> {
        if self.doc.calc.deps_pending {
            return Err("大型工作簿正在后台构建依赖图，请稍候再操作".into());
        }
        if !patch.wire_valid() {
            return Err("无效的透视表同步操作".into());
        }
        if let Some(expected_digest) = patch.base_pivots_digest {
            let actual = sheetcore::pivot_sync::pivots_digest(&self.wb);
            if !self.doc.collab.shift_intro.accepts_pivot_base(&expected_digest, &actual) {
                return Err("透视表已由其他成员更新，已自动同步最新状态".into());
            }
            // A prior host save can drain unrelated OOXML removals. Rebase
            // only a recognized save predecessor, then validate the full edit.
            if expected_digest != actual && let Some(e) = &patch.external {
                let mut removed = self.wb.pivots_removed_parts.clone();
                if e.restore {
                    removed.retain(|p| *p != e.part);
                } else {
                    removed.push(e.part.clone());
                }
                let canonical = Arc::make_mut(&mut patch);
                canonical.base_pivots_digest = Some(actual);
                canonical.pivots_removed_parts = removed;
            }
        }
        patch.check_external_report(&self.wb)?;
        if let Some(e) = &patch.external {
            if self.tasks.saving.is_some() {
                return Err("正在保存工作簿，请保存完成后再操作外部透视表".into());
            }
            if e.restore && !self.wb.retired_external_pivots.iter()
                .any(|(p,record)| p.part == e.part && record.is_some())
            {
                return Err("无法核对原外部透视表，请从原文件恢复".into());
            }
            let sh = &self.wb.sheets[e.sheet];
            if sh.protection.as_ref().is_some_and(|p| p.sheet)
                && crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, sh, e.rect, |pr| {
                    self.range_edit_allowed_for_site(site, sh.identity, pr)
                })
            {
                return Err("工作表保护禁止修改外部透视表区域".into());
            }
        }
        if patch.changes_sheets()
            && self.wb.protection.as_ref().is_some_and(|p| p.lock_structure)
        {
            return Err("工作簿结构已受保护，无法增删工作表".into());
        }

        // A peer may have edited the new sheet while its creator was offline, or
        // after the creator checked undo locally. Compare against the host before commit.
        if patch.removed_sheets.len() != patch.removed_sheet_digests.len() {
            return Err("无法核对待撤销工作表的原始内容，请升级客户端后重试".into());
        }
        for (&index, expected) in patch.removed_sheets.iter().zip(&patch.removed_sheet_digests) {
            let actual = self.wb.sheets.get(index).and_then(|sh| {
                sheetcore::pivot_sync::pivot_sheet_removal_digest(&self.wb, index, sh)
            });
            if actual.as_ref() != Some(expected) {
                return Err("透视表工作表已被修改，已保留工作表及其中的数据".into());
            }
        }
        if !patch.removed_sheets.is_empty()
            && patch.moved_rules_match(&self.wb)
            && sheetcore::sheet_ops::leaves_outside_consumers(
                &self.wb,
                &patch.removed_sheets,
                |after| patch.apply_to_workbook(after).is_ok(),
            )
        {
            return Err("其他工作表已引用该透视表工作表，已保留工作表及其中的数据".into());
        }

        // Pre-validate sheet removals & insertions on simulated sheet names.
        for &idx in &patch.removed_sheets {
            if idx >= self.wb.sheets.len() {
                return Err("透视表引用的工作表已变更，已自动同步最新状态".into());
            }
        }
        let remaining_after_remove = self
            .wb
            .sheets
            .len()
            .saturating_sub(patch.removed_sheets.len());
        if remaining_after_remove + patch.inserted_sheets.len() == 0 {
            return Err("工作簿至少需要保留一张工作表".into());
        }
        let mut simulated: Vec<String> = self
            .wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(i, _)| !patch.removed_sheets.contains(i))
            .map(|(_, s)| s.name.to_ascii_lowercase())
            .collect();
        for ins in &patch.inserted_sheets {
            if ins.index > simulated.len() {
                return Err("透视表新工作表位置已变更，已自动同步最新状态".into());
            }
            let lower = ins.name.to_ascii_lowercase();
            if simulated.contains(&lower) {
                return Err("工作表名称已被其他成员占用，已自动同步最新状态".into());
            }
            simulated.insert(ins.index, lower);
        }
        let final_sheets = simulated.len();
        if patch.cells.iter().any(|c| c.sheet >= final_sheets)
            || patch.col_widths.iter().any(|&(s, _, _)| s >= final_sheets)
            || patch.linked_charts.iter().any(|c| c.sheet >= final_sheets)
            || patch.pivots.iter().any(|p| p.target_sheet >= final_sheets)
            || patch
                .recompute_targets
                .iter()
                .any(|t| t.old_sheet >= final_sheets)
        {
            return Err("透视表工作表索引超出范围，已自动同步最新状态".into());
        }

        if !patch.previous_formulas_match(&self.wb) {
            return Err("引用透视表的公式已被其他成员修改，请刷新后重试".into());
        }
        self.check_pivot_targets(&patch)?;
        if !patch.declarations_match(&self.wb) {
            return Err(
                "动态数组公式已更改或成员版本过旧，已保留当前内容。请更新并同步后重试".into(),
            );
        }
        if !patch.moved_rules_match(&self.wb) {
            return Err("条件格式、数据验证或计算列已由其他成员更新，已自动同步最新状态".into());
        }
        if !patch.moved_rules_allowed(&self.wb) {
            return Err("目标工作表已开启保护，规则只能跟随透视表移动".into());
        }

        // Check sheet protection (`ProtOp::PivotTables`) and local edit leases in pre-change
        // host sheet coordinates (mapping every post-change index back via `map_post_sheet_to_pre`).
        let now_ms = self.lock_now();
        for &pre_sh in &patch.removed_sheets {
            if let Some(((r, c), holder)) =
                self.doc.collab.locks.conflicts_sheet(pre_sh, site, now_ms)
            {
                return Err(format!(
                    "{} 正在编辑待移除工作表的 {}，请等其结束编辑后再操作透视表",
                    holder.name,
                    sheetcore::model::cell_name(r, c)
                ));
            }
        }
        let mut touched_existing_sheets = std::collections::BTreeSet::new();
        if let Some(e) = &patch.external {
            touched_existing_sheets.insert(e.sheet);
            let (a,b,c,d) = e.rect;
            if self.doc.collab.locks.conflicts_rect(e.sheet, a,b,c,d,site,now_ms).is_some() {
                return Err("外部透视表区域正由其他成员编辑，请稍后重试".into());
            }
        }
        for c in &patch.cells {
            let Some(pre_sh) = patch.map_post_sheet_to_pre(c.sheet) else {
                continue;
            };
            if self.doc.collab.locks.is_locked_by_other(pre_sh, c.row, c.col, site) {
                return Err(format!(
                    "目标单元格 {} 正由其他成员编辑，请稍后重试",
                    sheetcore::model::cell_name(c.row, c.col)
                ));
            }
            touched_existing_sheets.insert(pre_sh);
        }
        for t in &patch.recompute_targets {
            if let Some(old_rect) = t.old_rect
                && let Some(pre_sh) = patch.map_post_sheet_to_pre(t.old_sheet)
            {
                if let Some(((r, c), _)) = self.doc.collab.locks.conflicts_rect(
                    pre_sh,
                    old_rect.0,
                    old_rect.1,
                    old_rect.2,
                    old_rect.3,
                    site,
                    now_ms,
                ) {
                    return Err(format!(
                        "目标单元格 {} 正由其他成员编辑，请稍后重试",
                        sheetcore::model::cell_name(r, c)
                    ));
                }
                touched_existing_sheets.insert(pre_sh);
            }
            if let Some(pid) = t.pivot_id
                && let Some(p) = patch.pivots.iter().find(|p| p.id == pid)
                && let Some(pre_sh) = patch.map_post_sheet_to_pre(p.target_sheet)
            {
                if let Some(((r, c), _)) = self.doc.collab.locks.conflicts_rect(
                    pre_sh,
                    p.rect.0,
                    p.rect.1,
                    p.rect.2,
                    p.rect.3,
                    site,
                    now_ms,
                ) {
                    return Err(format!(
                        "目标单元格 {} 正由其他成员编辑，请稍后重试",
                        sheetcore::model::cell_name(r, c)
                    ));
                }
                touched_existing_sheets.insert(pre_sh);
            }
        }
        for &(post_sh, _, _) in &patch.col_widths {
            if let Some(pre_sh) = patch.map_post_sheet_to_pre(post_sh) {
                touched_existing_sheets.insert(pre_sh);
            }
        }
        // Catch metadata-only pivot edits, moves, and deletions on protected existing sheets
        // even when `patch.cells` is empty or `patch.changes_sheets()` is true.
        for p in &patch.pivots {
            let Some(pre_sh) = patch.map_post_sheet_to_pre(p.target_sheet) else {
                continue;
            };
            let unchanged = self.wb.pivots.iter().find(|old| old.id == p.id).is_some_and(|old| {
                let mut cur = sheetcore::pivot_sync::PortablePivotModel::from_model(old, &self.wb);
                patch.map_pre_sheet_to_post(cur.target_sheet).is_some_and(|mapped| {
                    cur.target_sheet = mapped;
                    cur == *p
                })
            });
            if !unchanged {
                touched_existing_sheets.insert(pre_sh);
            }
        }
        // An external report change never replaces native pivot models. An
        // empty model list in that case is not a deletion on every other sheet.
        for old in self.wb.pivots.iter().filter(|_| patch.external.is_none()) {
            if patch.removed_sheets.contains(&old.target_sheet) {
                continue;
            }
            let still_same = patch.pivots.iter().find(|p| p.id == old.id).is_some_and(|p| {
                let mut cur = sheetcore::pivot_sync::PortablePivotModel::from_model(old, &self.wb);
                patch.map_pre_sheet_to_post(cur.target_sheet).is_some_and(|mapped| {
                    cur.target_sheet = mapped;
                    cur == *p
                })
            });
            if !still_same {
                touched_existing_sheets.insert(old.target_sheet);
            }
        }
        for si in touched_existing_sheets {
            if let Some(sh) = self.wb.sheets.get(si)
                && sh
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::PivotTables))
            {
                return Err("目标工作表已开启保护，禁止修改数据透视表".into());
            }
        }

        // Canonicalize any duplicate pivot names within `patch.pivots` (defensive hygiene).
        let mut seen_names = std::collections::HashSet::new();
        let has_dup_name = patch
            .pivots
            .iter()
            .any(|p| !seen_names.insert(p.name.to_ascii_lowercase()));
        if has_dup_name {
            let mut canonical = (*patch).clone();
            let mut used = std::collections::HashSet::new();
            for p in &mut canonical.pivots {
                let mut cand = p.name.clone();
                if !used.insert(cand.to_ascii_lowercase()) {
                    let base = cand.clone();
                    let mut n = 2u32;
                    loop {
                        let next = format!("{base}_{n}");
                        if used.insert(next.to_ascii_lowercase()) {
                            cand = next;
                            break;
                        }
                        n = n.saturating_add(1);
                    }
                    p.name = cand;
                }
            }
            return Ok(Arc::new(canonical));
        }

        Ok(patch)
    }

    pub(crate) fn dispatch_external_pivot(
        &mut self,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        history: Option<(u64, bool)>,
    ) -> Result<(), String> {
        if self.doc.collab.room_lost || self.net.as_ref().is_some_and(|n| !n.is_live()) {
            return Err("协作连接中断，请重新同步后再操作外部透视表".into());
        }
        if !self.doc.collab.shift_intro.pending_pivot_sync.is_empty()
            || !self.doc.collab.shift_intro.replay_pivot_queue.is_empty()
            || self.has_doc_rejoin_pivot_outbox()
        {
            return Err("正在等待透视表同步，请稍后重试".into());
        }
        let site = self.net.as_ref().map_or(0, |n| n.site);
        let patch = self.validate_pivot_sync_request(site, patch)?;
        let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
        let confirmation = if let Some(n) = &self.net {
            if !n.hosting {
                n.request_pivot_sync_checked(id, patch.clone()).map_err(|(_, reason)| reason)?;
                None
            } else {
                Some(n.commit_host_pivot_sync_checked(
                    id, self.doc.collab.shift_intro.applied_seq, patch.clone(), None, self.doc.collab.peer.as_ref(),
                )?)
            }
        } else {
            Some((0, 0))
        };
        // Record the same author intent for both roles. The room writer
        // already has its confirmation and consumes the entry synchronously.
        let names: Vec<_> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        self.doc.collab.shift_intro.pending_pivot_sync.push_back(cell_shift::PendingPivotSync {
            id, patch: patch.clone(), already_local: false, external_history: history,
            base_sheet_names: names.clone(), after_sheet_names: names,
        });
        if let Some((first_ts, seq)) = confirmation {
            self.apply_committed_pivot_sync(site, id, first_ts, seq, patch);
        } else {
            self.status = "正在同步外部透视表操作".into();
        }
        Ok(())
    }

    /// Apply a host-committed `PivotSyncPatch` on either the host (when a guest's request
    /// committed) or any guest (both the author receiving confirmation and remote peers).
    pub(crate) fn apply_committed_pivot_sync(
        &mut self,
        site: u32,
        id: u64,
        first_ts: u64,
        seq: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) {
        let mut authored_external = None;
        let is_guest = self.net.as_ref().is_some_and(|n| !n.hosting);
        let is_local_guest_author = self
            .net
            .as_ref()
            .is_some_and(|n| !n.hosting && n.site == site);

        let mark_patch_sheets_synced = |app: &mut SheetApp, p: &sheetcore::pivot_sync::PivotSyncPatch| {
            for ins in &p.inserted_sheets {
                app.mark_sheet_layout_synced(ins.index, true);
                if let Some(sh) = app.wb.sheets.get(ins.index) {
                    if sh.filter_dirty || sh.tables_dirty {
                        app.doc.collab.synced_tables.insert(
                            (app.doc_uid, sh.identity),
                            (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()),
                        );
                    }
                }
            }
        };

        if is_guest || patch.external.is_some() {
            let front_matches = self
                .doc.collab.shift_intro
                .pending_pivot_sync
                .front()
                .is_some_and(|f| self.net.as_ref().map_or(0, |n| n.site) == site && f.id == id);
            if front_matches {
                let pending = self.doc.collab.shift_intro.pending_pivot_sync.pop_front().unwrap();
                // The host may have rebased its package bookkeeping after save.
                // The report identity, range, cell digest and direction must match.
                if patch.external.is_some() && pending.patch.external == patch.external {
                    authored_external = Some(pending.external_history);
                }
                if pending.already_local {
                    if *pending.patch == *patch {
                        // Optimistic local state matches host commit bit-for-bit: stamp peer ops & ack only.
                        let pre_clock = self.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
                        let old_seq = self.doc.collab.shift_intro.applied_seq;
                        self.stamp_pivot_sync_peer_ops(site, first_ts, &patch);
                        if !patch.recompute_targets.is_empty() {
                            let touched = self.collect_recompute_touched_cells(&patch, &[]);
                            let _ = self.stamp_pivot_recompute_peer_ops(
                                site,
                                first_ts,
                                &patch,
                                &touched,
                            );
                        }
                        if patch.changes_sheets() {
                            self.doc.collab.shift_intro.record_live_shift(
                                true,
                                first_ts,
                                patch.cell_op_count(),
                                seq,
                                old_seq,
                                pre_clock,
                            );
                            if let Some(net) = &self.net {
                                net.set_shift_seq(seq);
                                net.ack_pivot_sync(seq);
                            }
                        }
                        mark_patch_sheets_synced(self, &patch);
                        if self.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                            && self.doc.collab.shift_intro.replay_pivot_queue.is_empty()
                        {
                            self.doc.collab.shift_intro.synced_pivots_digest =
                                Some(sheetcore::pivot_sync::pivots_digest(&self.wb));
                        }
                        self.pump_next_replay_pivot();
                        return;
                    }
                    // Host canonicalized differently from our optimistic local state: resync cleanly.
                    crate::collab_session::drop_pending_pivots(&mut self.doc.collab, true);
                    self.resync_room_cell_shift();
                    return;
                }
                // `already_local == false` (replayed from offline outbox after full snapshot):
                // fall through to apply `patch` onto `self.wb` cleanly!
            } else if self
                .doc.collab.shift_intro
                .pending_pivot_sync
                .iter()
                .any(|p| p.already_local)
            {
                // A remote peer's pivot commit arrived while we had optimistic unconfirmed local pivot edits:
                // force an authoritative full snapshot so we converge cleanly without clobbering.
                crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
                self.set_notice(pivot_refused_notice(self.doc_uid, "透视表已由其他成员更新"));
                self.resync_room_cell_shift();
                return;
            }
        }

        // Apply `patch` to `self.wb` (remote peer, host applying guest commit, or guest applying outbox replay).
        let shared_cells_only = self.only_shared_cell_edits();
        let unshared_layouts: Vec<u64> = (0..self.wb.sheets.len())
            .filter(|&si| !self.sheet_layout_is_shared(si))
            .map(|si| self.wb.sheets[si].identity)
            .collect();
        let pre_sheets: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
        let external_delete = patch.external.as_ref().and_then(|e| {
            (authored_external == Some(None) && !e.restore).then(|| {
                sheetcore::pivot_sync::PivotSyncPatch::external_delete_edit(&self.wb, e.sheet, &e.part)
                    .map(|edit| (edit, (e.rect.0, e.rect.1))).ok()
            }).flatten()
        });
        let apply_res = match patch.apply_to_workbook(&mut self.wb) {
            Ok(res) => res,
            Err(reason) => {
                eprintln!("[pivot_sync] apply_to_workbook failed: {reason}");
                if is_guest {
                    crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
                    self.resync_room_cell_shift();
                } else {
                    self.doc.collab.shift_intro.synced_pivots_digest = None;
                    self.doc.collab.shift_intro.last_known_pivots_digest =
                        Some(sheetcore::pivot_sync::pivots_digest(&self.wb));
                    if !patch.changes_sheets()
                        && let Some(net) = &self.net
                    {
                        net.note_host_pivot_sync_applied(seq);
                    }
                    self.pivot_ui.profiles_cache = None;
                    self.pivot_ui.clear_distinct_items_cache();
                    self.clear_transient_pivot_popups();
                    self.status = format!("应用远端透视表同步失败：{reason}");
                    self.set_notice(pivot_apply_failed_notice(self.doc_uid, &reason));
                }
                return;
            }
        };

        self.discard_superseded_pivot_refreshes();
        if apply_res.sheets_changed {
            self.remap_local_collab_sheets_with_names(
                &apply_res.removed_sheets,
                &apply_res.inserted_sheets,
                Some(&pre_sheets),
            );
            if is_local_guest_author
                && let Some(held) = &mut self.doc.collab.shift_intro.held_replay
            {
                held.missing.retain(|name| patch.inserted_sheets.iter().all(|s| s.name != *name));
            }
            if let Some(prev_id) = prev_sheet_id
                && let Some(new_idx) = self.wb.sheets.iter().position(|s| s.identity == prev_id)
            {
                self.sheet_idx = new_idx;
            } else {
                let target = self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
                self.drop_merge_confirmation();
                self.load_sheet_view(target);
            }
        }

        let pre_clock = self.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
        let old_seq = self.doc.collab.shift_intro.applied_seq;
        self.stamp_pivot_sync_peer_ops(site, first_ts, &patch);

        // Deterministically stamp oversize `recompute_targets` on BOTH Host and all live Guests
        // using the exact same `(site, recompute_ts)`, then mirror to host shadow state if hosting.
        if !patch.recompute_targets.is_empty() {
            let touched =
                self.collect_recompute_touched_cells(&patch, &apply_res.touched_cells);
            let stamped_ops =
                self.stamp_pivot_recompute_peer_ops(site, first_ts, &patch, &touched);
            if self.net.as_ref().is_some_and(|n| n.hosting) {
                self.sync_host_recomputed_pivot_cells(seq, &touched, stamped_ops);
            }
        } else if self.net.as_ref().is_some_and(|n| n.hosting)
            && let Some(net) = &self.net
        {
            net.sync_host_pivot_recompute_cells(seq, Vec::new(), Vec::new(), None);
        }

        // Prevent auto-refresh ping-pong across peers!
        self.sync_pivot_auto_refresh_markers();
        if patch.refresh_after_replay && !is_guest {
            // Offline output may predate host edits to source cells. Defer one refresh
            // to the host's normal tick (after the entire replay chain and recalc).
            for p in &mut self.wb.pivots {
                if p.options.auto_refresh {
                    p.last_source_rev = p.last_source_rev.wrapping_sub(1);
                    self.pivot_ui.last_auto_check_rev.remove(&p.id);
                }
            }
        }

        // `applied_seq` names the coordinates of queued and offline edits. A commit that moves no
        // cells must not change it, or those edits would be cancelled as outdated.
        if apply_res.sheets_changed {
            self.doc.collab.shift_intro.record_live_shift(
                is_local_guest_author,
                first_ts,
                patch.cell_op_count(),
                seq,
                old_seq,
                pre_clock,
            );
            if let Some(net) = &self.net {
                net.set_shift_seq(seq);
                net.ack_pivot_sync(seq);
            }
        }
        if self.net.as_ref().is_some_and(|n| n.hosting)
            && let Some(net) = &self.net
        {
            net.note_host_pivot_sync_applied(seq);
        }

        if self.doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && self.doc.collab.shift_intro.replay_pivot_queue.is_empty()
        {
            let d = sheetcore::pivot_sync::pivots_digest(&self.wb);
            self.doc.collab.shift_intro.synced_pivots_digest = Some(d);
            self.doc.collab.shift_intro.last_known_pivots_digest = Some(d);
        } else {
            self.doc.collab.shift_intro.last_known_pivots_digest =
                Some(sheetcore::pivot_sync::pivots_digest(&self.wb));
        }

        // Recalc, invalidate render caches & transient pivot UI caches.
        let (recalc_scope, invalidate_deps) = if apply_res.sheets_changed
            || patch.external.is_some()
            || apply_res.names_changed
            || apply_res.touched_cells.len() > 2_000
        {
            (sheetcore::tx::RecalcScope::Full, true)
        } else if !apply_res.touched_cells.is_empty() {
            let mut keys = apply_res.touched_cells;
            keys.sort_unstable();
            keys.dedup();
            (sheetcore::tx::RecalcScope::Cells(keys), false)
        } else {
            (sheetcore::tx::RecalcScope::None, false)
        };
        if let Some((edit, anchor)) = external_delete {
            let id = self.commit_confirmed_external_pivot(edit, anchor);
            self.undo.record_external_step(patch.external.as_ref().unwrap(), Some(id));
        } else {
            if let Some(e) = &patch.external && authored_external.is_none() {
                self.undo.record_external_step(e, None);
            }
            self.finish_post_mutation_effects(&recalc_scope, invalidate_deps, true, true, None);
        }
        if let Some(e) = &patch.external && let Some(step) = authored_external {
            if !e.restore { self.finish_external_pivot_delete(); }
            self.status = if let Some((id,redo)) = step && !self.undo.confirm_external_pivot(id,redo) {
                "外部透视表已同步，期间产生新编辑，未移动其他撤销记录".into()
            } else if e.restore {
                "已恢复外部数据透视表".into()
            } else {
                "已删除外部数据透视表".into()
            };
        }
        let resized: std::collections::BTreeSet<usize> =
            patch.col_widths.iter().map(|&(si, _, _)| si).collect();
        for si in resized {
            let id = self.wb.sheets.get(si).map(|sh| sh.identity);
            self.mark_sheet_layout_synced(si, id.is_some_and(|id| !unshared_layouts.contains(&id)));
        }
        mark_patch_sheets_synced(self, &patch);
        if shared_cells_only {
            self.mark_moved_rules_synced(&patch);
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.clear_distinct_items_cache();
        self.clear_transient_pivot_popups();

        if is_guest {
            self.pump_next_replay_pivot();
        }
    }

    /// Handle host rejection of a guest `PivotSyncRequest` (`NetEvent::PivotSyncRejected`).
    pub(crate) fn handle_pivot_sync_rejected(&mut self, id: u64, reason: String) {
        let mut matched_local = false;
        if let Some(pos) = self
            .doc.collab.shift_intro
            .pending_pivot_sync
            .iter()
            .position(|p| p.id == id)
        {
            if let Some(removed) = self.doc.collab.shift_intro.pending_pivot_sync.remove(pos) {
                matched_local = removed.already_local;
            }
        }
        crate::collab_session::drop_pending_pivots(&mut self.doc.collab, matched_local);
        self.release_held_replay();
        // Shown for replayed offline edits as well, and the resync below replaces the status line.
        self.set_notice(pivot_refused_notice(self.doc_uid, &reason));
        self.status = reason;
        if self.net.as_ref().is_some_and(|n| !n.hosting) && matched_local {
            // Guest mutated optimistically locally; resync to authoritative host state cleanly.
            self.resync_room_cell_shift();
        }
    }

    /// Send the next queued offline pivot edit (one at a time, in causal order) after reconnect.
    pub(crate) fn pump_next_replay_pivot(&mut self) {
        if !self.doc.collab.shift_intro.pending_pivot_sync.is_empty() {
            return;
        }
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let restoring = self.doc.collab.room_lost && self.doc.collab.shift_intro.held_replay.is_some();
        if net.hosting || (!restoring && (!net.is_live() || self.doc.collab.room_lost)) {
            return;
        }
        let Some(entry) = self.doc.collab.shift_intro.replay_pivot_queue.pop_front() else {
            self.release_held_replay();
            return;
        };
        let cur_sheets: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        if entry.base_sheet_names != cur_sheets {
            self.doc.collab.shift_intro.replay_pivot_queue.clear();
            self.release_held_replay();
            self.status = "断线期间工作表列表已变化，部分离线透视表改动已跳过".into();
            return;
        }
        if !restoring && entry.patch.needs_pivot_dynamic() && !net.supports_pivot_dynamic() {
            self.doc.collab.shift_intro.replay_pivot_queue.clear();
            self.release_held_replay();
            let reason = net::PIVOT_DYNAMIC_NEEDS_UPGRADE;
            self.set_notice(pivot_refused_notice(self.doc_uid, reason));
            self.status = reason.into();
            return;
        }
        if restoring || !net.supports_pivot_sync() {
            // Restore locally after a second disconnect. On a legacy host only send same-sheet cells.
            let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
            if entry.patch.apply_to_workbook(&mut self.wb).is_ok() {
                self.discard_superseded_pivot_refreshes();
                let sheets_changed = entry.patch.changes_sheets();
                if sheets_changed {
                    let inserted_sheets: Vec<usize> =
                        entry.patch.inserted_sheets.iter().map(|s| s.index).collect();
                    self.remap_local_collab_sheets_with_names(
                        &entry.patch.removed_sheets,
                        &inserted_sheets,
                        Some(&cur_sheets),
                    );
                    if let Some(prev_id) = prev_sheet_id
                        && let Some(new_idx) =
                            self.wb.sheets.iter().position(|s| s.identity == prev_id)
                    {
                        self.sheet_idx = new_idx;
                    } else {
                        let target = self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
                        self.drop_merge_confirmation();
                        self.load_sheet_view(target);
                    }
                }
                self.sync_pivot_auto_refresh_markers();
                self.doc.collab.shift_intro.synced_pivots_digest = None;
                self.doc.collab.shift_intro.last_known_pivots_digest =
                    Some(sheetcore::pivot_sync::pivots_digest(&self.wb));
                let names_changed = sheets_changed
                    || entry
                        .patch
                        .relocation
                        .as_ref()
                        .is_some_and(|r| !r.names.is_empty());
                let has_recompute = !entry.patch.recompute_targets.is_empty();
                let (recalc_scope, invalidate_deps) = if sheets_changed
                    || names_changed
                    || has_recompute
                    || entry.patch.cells.len() > 2_000
                {
                    (sheetcore::tx::RecalcScope::Full, true)
                } else if !entry.patch.cells.is_empty() {
                    let mut keys: Vec<(usize, u32, u32)> = entry
                        .patch
                        .cells
                        .iter()
                        .map(|c| (c.sheet, c.row, c.col))
                        .collect();
                    keys.sort_unstable();
                    keys.dedup();
                    (sheetcore::tx::RecalcScope::Cells(keys), false)
                } else {
                    (sheetcore::tx::RecalcScope::None, false)
                };
                self.finish_post_mutation_effects(
                    &recalc_scope,
                    invalidate_deps,
                    true,
                    true,
                    None,
                );
                self.pivot_ui.profiles_cache = None;
                self.pivot_ui.clear_distinct_items_cache();
                self.clear_transient_pivot_popups();
                if restoring {
                    if let Some(held) = &mut self.doc.collab.shift_intro.held_replay {
                        held.missing.retain(|name| entry.patch.inserted_sheets.iter().all(|s| s.name != *name));
                    }
                    self.doc.collab.rejoin_pivot_outbox.push(entry);
                    return;
                }
                if !entry.patch.changes_sheets() {
                    let mut keys: Vec<(usize, u32, u32)> = entry
                        .patch
                        .cells
                        .iter()
                        .map(|c| (c.sheet, c.row, c.col))
                        .collect();
                    if keys.is_empty() && has_recompute {
                        keys = self.collect_recompute_touched_cells(&entry.patch, &[]);
                        keys.sort_unstable();
                        keys.dedup();
                    }
                    if !keys.is_empty() {
                        self.broadcast_cells(&keys);
                        self.broadcast_cell_styles(&keys);
                    }
                    if !entry.patch.col_widths.is_empty() {
                        let mut widths_by_sheet: BTreeMap<usize, Vec<(u32, f32)>> =
                            BTreeMap::new();
                        for &(sh, col, w) in &entry.patch.col_widths {
                            let width = w.unwrap_or(sheetcore::layout::DEFAULT_COL_W);
                            widths_by_sheet.entry(sh).or_default().push((col, width));
                        }
                        for (sh, items) in widths_by_sheet {
                            self.send_ordered_sheet_meta(
                                sh,
                                sheetcore::sync::SheetMetaKind::ColWidths(items),
                            );
                        }
                    }
                }
            }
            if restoring {
                self.doc.collab.shift_intro.replay_pivot_queue.clear();
                return;
            }
            self.pump_next_replay_pivot();
            return;
        }
        if !entry.patch.wire_valid()
            || !crate::net::Net::pivot_sync_patch_fits_wire_limit(&entry.patch)
        {
            let reason = "离线透视表改动超出协作可传输的范围，已跳过";
            self.set_notice(pivot_not_shared_notice(self.doc_uid, reason));
            self.status = reason.into();
            self.pump_next_replay_pivot();
            return;
        }
        if entry.patch.needs_moved_rules_gen13() && !net.supports_paste_arrays_links() {
            self.doc.collab.shift_intro.replay_pivot_queue.clear();
            self.release_held_replay();
            let reason = net::MOVED_RULES_NEED_UPGRADE;
            self.set_notice(pivot_refused_notice(self.doc_uid, reason));
            self.status = reason.into();
            return;
        }
        let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
        let mut patch = entry.patch;
        if self.doc.collab.shift_intro.replay_pivot_queue.is_empty()
            && patch.pivots.iter().any(|p| p.options.auto_refresh)
        {
            Arc::make_mut(&mut patch).refresh_after_replay = true;
        }
        match self
            .net
            .as_ref()
            .unwrap()
            .request_pivot_sync_checked(id, patch.clone())
        {
            Ok(()) => {
                self.doc.collab.shift_intro
                    .pending_pivot_sync
                    .push_back(cell_shift::PendingPivotSync {
                        external_history: None,
                        id,
                        already_local: false,
                        base_sheet_names: entry.base_sheet_names,
                        after_sheet_names: entry.after_sheet_names,
                        patch,
                    });
            }
            Err((true, reason)) => {
                // Permanent invalid/oversize patch: drop this entry and continue pumping queue.
                self.set_notice(pivot_not_shared_notice(self.doc_uid, &reason));
                self.status = reason;
                self.pump_next_replay_pivot();
            }
            Err((false, _)) => {
                // Transient disconnect: keep entry at front for the next reconnect.
                self.doc.collab.shift_intro.replay_pivot_queue.push_front(
                    cell_shift::RejoinPivotEntry {
                        doc_uid: entry.doc_uid,
                        coord: entry.coord,
                        base_sheet_names: entry.base_sheet_names,
                        after_sheet_names: entry.after_sheet_names,
                        patch,
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod ocr_pivot_sync_regression_tests {
    use super::*;
    use sheetcore::model::{Cell, Value};
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_multi::{AxisField, ValueField};
    use sheetcore::pivot_sync::{
        PivotRecomputeTarget, PivotSyncPatch, PortableNewSheet, pivots_digest,
    };
    use sheetcore::sync::ValueWire;
    use std::time::{Duration, Instant};

    fn make_sales_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.name = "Data".into();
        sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("North".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("South".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(250.0), formula: None });
        wb.dirty = false;
        wb
    }

    fn make_app(wb: Workbook) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = wb;
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app
    }

    impl SheetApp {
        fn start_test_host(&mut self) {
            self.app.my_name = "Host".into();
            self.doc.collab.room_password = "pw".into();
            let mut peer = Peer::new(1);
            peer.seed_workbook(&self.wb);
            let net = net::host_auto_initialized(
                1,
                "Host".into(),
                self.wb.title(),
                "pw".into(),
                crate::session_lock::new_session_id(),
                crate::session_lock::now_ms(),
                |n| {
                    n.seed_snapshot(
                        &peer,
                        &self.wb,
                        sheetcore::sync::Cursor {
                            sheet: 0,
                            site: 1,
                            name: "Host".into(),
                            color: 1,
                            row: 0,
                            col: 0,
                            end_row: Some(0),
                            end_col: Some(0),
                        },
                    );
                },
            )
            .expect("start host");
            self.doc.collab.peer = Some(peer);
            self.doc.collab.peers_list = vec![(1, "Host".into(), 1)];
            let d = pivots_digest(&self.wb);
            self.doc.collab.shift_intro.synced_pivots_digest = Some(d);
            self.doc.collab.shift_intro.last_known_pivots_digest = Some(d);
            self.undo.set_site(1);
            self.net = Some(net);
            self.poll_net();
        }
    }

    fn start_host_and_guest() -> (Box<SheetApp>, Box<SheetApp>) {
        let mut host = make_app(make_sales_wb());
        host.app.my_name = "Host".into();
        host.doc.collab.room_password = "pw".into();
        let mut peer = Peer::new(1);
        peer.seed_workbook(&host.wb);
        let session_id = crate::session_lock::new_session_id();
        let started_ms = crate::session_lock::now_ms();
        let net = net::host_auto_initialized(
            1,
            "Host".into(),
            host.wb.title(),
            "pw".into(),
            session_id,
            started_ms,
            |n| {
                n.seed_snapshot(
                    &peer,
                    &host.wb,
                    sheetcore::sync::Cursor {
                        sheet: 0,
                        site: 1,
                        name: "Host".into(),
                        color: 1,
                        row: 0,
                        col: 0,
                        end_row: Some(0),
                        end_col: Some(0),
                    },
                );
            },
        )
        .expect("start host");
        let addr = format!("127.0.0.1:{}", net.port);
        host.doc.collab.peer = Some(peer);
        host.doc.collab.peers_list = vec![(1, "Host".into(), 1)];
        let d = pivots_digest(&host.wb);
        host.doc.collab.shift_intro.synced_pivots_digest = Some(d);
        host.doc.collab.shift_intro.last_known_pivots_digest = Some(d);
        host.undo.set_site(1);
        host.net = Some(net);
        host.poll_net();

        let mut guest = make_app(Workbook::new_blank());
        guest.app.my_name = "Guest".into();
        guest.doc.collab.room_password = "pw".into();
        guest.doc.collab.peer = Some(Peer::new(2));
        guest.undo.set_site(2);
        guest.net = Some(
            net::join(2, "Guest".into(), "Data".into(), &addr, "pw".into()).expect("join guest"),
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            host.poll_net();
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && !guest.doc.collab.in_snapshot
                && host.doc.collab.peers_list.len() == 2
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for guest join");
            std::thread::sleep(Duration::from_millis(10));
        }
        (host, guest)
    }

    #[test]
    fn a_refused_pivot_edit_leaves_the_workbook_and_the_view_as_they_were() {
        let _env = crate::test_env::TestEnv::new("refused-pivot-edit");
        let mut app = make_app(Workbook::new_blank());
        app.seed_pivot_demo_workbook();
        app.start_test_host();
        let state = |app: &SheetApp| {
            let names: Vec<_> = app.wb.sheets.iter().map(|s| s.name.clone()).collect();
            (names, app.wb.pivots.len(), app.undo.depth(), app.sheet_idx, pivots_digest(&app.wb))
        };
        let before = state(&app);
        app.net.as_ref().unwrap().refuse_host_pivots_for_test(true);

        // A new sheet that the room refused must not be opened afterwards.
        let p = &app.wb.pivots[0];
        let total = (p.rect.2, p.rect.3);
        assert!(app.try_drill_down_pivot_at(total.0, total.1));
        assert_eq!(state(&app), before);
        assert!(app.status.contains("已回滚"), "{}", app.status);

        app.sheet_idx = 0;
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = true;
        app.create_pivot_from_wizard(wiz);
        let mut on_source = before.clone();
        on_source.3 = 0;
        assert_eq!(state(&app), on_source);
        assert!(app.status.contains("已回滚"), "{}", app.status);

        // An automatic refresh has no undo step. Its report goes back as well, and the user's own
        // last step stays.
        let (id, target, rect) = {
            let p = &app.wb.pivots[0];
            (p.id, p.target_sheet, p.rect)
        };
        let cells = |app: &SheetApp| -> Vec<String> {
            (rect.0..=rect.2)
                .flat_map(|r| (rect.1..=rect.3).map(move |c| (r, c)))
                .map(|(r, c)| app.wb.display_cell(target, r, c))
                .collect()
        };
        let shown = cells(&app);
        app.wb.sheets[0].set(1, 5, Cell { value: Value::Number(9_999_999.0), formula: None });
        app.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
        assert!(app.status.contains("已回滚"), "{}", app.status);
        assert_eq!(cells(&app), shown);
        assert_eq!(app.undo.depth(), before.2);

        app.net.as_ref().unwrap().refuse_host_pivots_for_test(false);
        app.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
        assert_ne!(cells(&app), shown);
        app.leave_session();
    }

    #[test]
    fn external_report_checks_only_the_requesting_members_grant() {
        use sheetcore::protection::{ProtectedRange, SheetProtection};
        let _env = crate::test_env::TestEnv::new("external-pivot-site-grants");
        let mut host = make_app(Workbook::new_blank());
        host.seed_pivot_demo_workbook();
        let native = host.wb.pivots[0].target_sheet;
        host.wb.sheets[native].protection = Some(SheetProtection::default());
        let sheet = host.wb.sheets.len();
        let rect = (0, 0, 2, 1);
        let part = "xl/pivotTables/pivotTable20.xml";
        let mut sh = sheetcore::Sheet::new("External");
        let mut protection = SheetProtection::default();
        protection.perms.pivot_tables = true;
        sh.protection = Some(protection);
        let grant = ProtectedRange::new("Report", vec![rect], "pw");
        sh.protected_ranges.push(grant.clone());
        let id = sh.identity;
        host.wb.sheets.push(sh);
        host.wb.external_pivots.push(sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            id, "Olap".into(), part.into(), rect,
        ));
        let edit = PivotSyncPatch::external_delete_edit(&host.wb, sheet, part).unwrap();
        let patch = Arc::new(PivotSyncPatch::external_patch(&host.wb, &edit, false).unwrap());
        host.doc.collab.peer_range_grants.insert((2, id), vec![grant.clone()]);
        assert!(host.validate_pivot_sync_request(2, patch.clone()).is_ok());
        assert!(host.validate_pivot_sync_request(0, patch.clone()).is_err());
        let uid = host.doc_uid;
        host.doc.analysis.range_grants.push((uid, id, grant));
        assert!(host.validate_pivot_sync_request(0, patch.clone()).is_ok());
        assert!(host.validate_pivot_sync_request(3, patch.clone()).is_err());
        host.wb.sheets[sheet].protection.as_mut().unwrap().perms.pivot_tables = false;
        assert!(host.validate_pivot_sync_request(2, patch).is_err());
    }

    #[test]
    fn external_report_delete_rebases_only_a_known_host_save() {
        let _env = crate::test_env::TestEnv::new("external-pivot-saved-base");
        let mut host = make_app(make_sales_wb());
        let part = "xl/pivotTables/pivotTable2.xml";
        let id = host.wb.sheets[0].identity();
        host.wb.external_pivots.push(sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            id, "Olap".into(), part.into(), (0, 0, 2, 1),
        ));
        let mut guest = host.wb.clone();
        guest.pivots_removed_parts.push("xl/pivotTables/pivotTable1.xml".into());
        let edit = PivotSyncPatch::external_delete_edit(&guest, 0, part).unwrap();
        let request = Arc::new(PivotSyncPatch::external_patch(&guest, &edit, false).unwrap());
        assert!(host.validate_pivot_sync_request(2, request.clone()).is_err());
        let saved_digest = pivots_digest(&host.wb);
        host.doc.collab.shift_intro.rebase_pivots_after_save(pivots_digest(&guest), saved_digest);
        let canonical = host.validate_pivot_sync_request(2, request).unwrap();
        assert_eq!(canonical.pivots_removed_parts, vec![part.to_owned()]);
        for wb in [&mut host.wb, &mut guest] {
            canonical.apply_to_workbook(wb).unwrap();
            assert!(wb.external_pivots.is_empty());
            assert_eq!(wb.pivots_removed_parts, vec![part.to_owned()]);
        }
        let restore = Arc::new(PivotSyncPatch::external_patch(&guest, &edit, true).unwrap());
        let canonical = host.validate_pivot_sync_request(2, restore).unwrap();
        for wb in [&mut host.wb, &mut guest] {
            canonical.apply_to_workbook(wb).unwrap();
            assert_eq!(wb.external_pivots.len(), 1);
            assert!(wb.pivots_removed_parts.is_empty());
        }
    }

    #[test]
    fn a_refused_delete_of_an_external_pivot_restores_its_cells_merges_and_record() {
        let _env = crate::test_env::TestEnv::new("refused-external-pivot-delete");
        let mut app = make_app(make_sales_wb());
        app.wb.sheets[0].merge_ranges([(4, 0, 4, 1)]);
        let id = app.wb.sheets[0].identity();
        app.wb.external_pivots.push(sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            id,
            "Olap".into(),
            "xl/pivotTables/pivotTable9.xml".into(),
            (0, 0, 4, 1),
        ));
        app.start_test_host();
        app.net.as_ref().unwrap().refuse_host_pivots_for_test(true);
        let before = app.undo.depth();
        assert!(app.external_pivot_command("PivotDelete"));
        assert!(app.status.contains("已保留原表"), "{}", app.status);
        assert_eq!(app.undo.depth(), before);
        assert_eq!(app.wb.sheets[0].value(2, 1), Value::Number(250.0));
        assert_eq!(app.wb.sheets[0].merges.iter().count(), 1);
        assert_eq!(app.wb.external_pivots.len(), 1);
        assert!(app.wb.pivots_removed_parts.is_empty());

        app.net.as_ref().unwrap().refuse_host_pivots_for_test(false);
        assert!(app.external_pivot_command("PivotDelete"));
        assert_eq!(app.wb.sheets[0].value(2, 1), Value::Empty);
        assert!(app.wb.external_pivots.is_empty());
        let step = app.undo.top_undo_id().unwrap();
        app.net.as_ref().unwrap().refuse_host_pivots_for_test(true);
        assert!(!app.apply_undo_single(false));
        assert_eq!(app.undo.top_undo_id(), Some(step));
        assert!(app.wb.external_pivots.is_empty());
        app.net.as_ref().unwrap().refuse_host_pivots_for_test(false);
        assert!(app.apply_undo_single(false), "{}", app.status);
        assert_eq!(app.undo.top_redo_id(), Some(step));
        assert_eq!(app.wb.sheets[0].value(2, 1), Value::Number(250.0));
        assert_eq!(app.wb.sheets[0].merges.iter().count(), 1);
        assert_eq!(app.wb.external_pivots.len(), 1);
        app.leave_session();
    }

    #[test]
    fn a_host_without_guests_keeps_a_report_too_large_for_one_message() {
        let _env = crate::test_env::TestEnv::new("solo-host-large-pivot");
        let mut app = make_app(make_sales_wb());
        app.start_test_host();
        let patch = PivotSyncPatch {
            label: "删除超大透视表".into(),
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some((10, 0, 300_009, 9)),
            }],
            ..Default::default()
        };
        assert!(!patch.wire_valid());
        app.wb.sheets[0].remove(1, 1);
        app.broadcast_pivot_sync(patch, vec!["Data".into()], true);
        assert!(!app.pivot_edit_refused());
        assert_eq!(app.wb.sheets[0].value(1, 1), Value::Empty);
        assert!(app.doc.load.notice.is_none());
        app.leave_session();
    }

    #[test]
    fn c3_host_local_pivot_sync_linearizes_against_unpolled_remote_commit_and_rolls_back() {
        let _env = crate::test_env::TestEnv::new("c3-host-pivot-linearize-rollback");
        let (mut host, mut guest) = start_host_and_guest();

        // Guest sends a PivotSyncRequest inserting a new sheet "GuestPivot".
        let guest_patch = Arc::new(PivotSyncPatch {
            label: "新建透视表".into(),
            base_pivots_digest: Some(pivots_digest(&host.wb)),
            inserted_sheets: vec![PortableNewSheet::capture(
                1,
                &sheetcore::Sheet::new("GuestPivot"),
                |id| id,
            )],
            ..Default::default()
        });
        guest
            .net
            .as_ref()
            .unwrap()
            .request_pivot_sync(101, guest_patch.clone())
            .expect("guest sends PivotSyncRequest");

        // Let Host UI answer `CheckPivotSync` WITHOUT consuming the subsequent `PivotSyncCommitted`!
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut committed_event: Option<net::NetEvent> = None;
        loop {
            while let Ok(evt) = host.net.as_ref().unwrap().events.try_recv() {
                match evt {
                    net::NetEvent::CheckPivotSync { site, patch, reply } => {
                        let _ = reply.send(host.validate_pivot_sync_request(site, patch));
                    }
                    e @ net::NetEvent::PivotSyncCommitted { .. } => {
                        committed_event = Some(e);
                        break;
                    }
                    _ => {}
                }
            }
            if committed_event.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for guest PivotSyncCommitted");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Before Host UI processes Guest's `PivotSyncCommitted`, Host locally inserts a sheet
        // and calls `commit_pivot_tx` -> `broadcast_pivot_sync`.
        let pre_sheets: Vec<String> = host.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let pre_digest = host.doc.collab.shift_intro.last_known_pivots_digest;
        let host_sheet = sheetcore::Sheet::new("HostPivot");
        host.wb.sheets.insert(1, host_sheet.clone());
        host.commit_pivot_tx(
            "宿主新建透视表",
            (0, 0, 0),
            sheetcore::undo::PivotUndoEdit {
                relocation: None,
                target_sheet: 1,
                inserted_sheets: vec![(1, host_sheet)],
                linked_charts: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                pivots_before: Vec::new(),
                pivots_after: Vec::new(),
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            },
        );

        // C3 assertion 1: Host's racing local edit MUST have been rejected & rolled back!
        assert_eq!(
            host.wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            pre_sheets,
            "Host local pivot edit racing unpolled remote commit must roll back Host wb"
        );
        assert_eq!(host.doc.collab.shift_intro.last_known_pivots_digest, pre_digest);
        assert!(
            host.doc
                .load
                .notice
                .as_ref()
                .is_some_and(|n| n.tag == Some("collab_pivot_not_shared"))
        );

        // C3 assertion 2: Now deliver the held `PivotSyncCommitted` to Host -> converges cleanly!
        let net::NetEvent::PivotSyncCommitted {
            site,
            id,
            first_ts,
            seq,
            patch,
        } = committed_event.unwrap()
        else {
            unreachable!()
        };
        host.apply_committed_pivot_sync(site, id, first_ts, seq, patch);
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && guest.wb.sheets.len() != 2 {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            host.wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Data", "GuestPivot"]
        );
        assert_eq!(
            guest.wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Data", "GuestPivot"]
        );

        // C3 assertion 3: Host `apply_committed_pivot_sync` must surface `apply_to_workbook` errors.
        let impossible = Arc::new(PivotSyncPatch {
            label: "无效补丁".into(),
            removed_sheets: vec![99],
            removed_sheet_digests: vec![[0u8; 32]],
            ..Default::default()
        });
        host.apply_committed_pivot_sync(2, 999, 1, 999, impossible);
        assert!(
            host.doc
                .load
                .notice
                .as_ref()
                .is_some_and(|n| n.tag == Some("collab_pivot_apply_failed")),
            "Host must never silently swallow apply_to_workbook errors"
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn c4_oversize_recompute_targets_uses_deterministic_single_ts_and_accepts_subsequent_guest_edits()
    {
        let _env = crate::test_env::TestEnv::new("c4-oversize-recompute-ts");
        let (mut host, mut guest) = start_host_and_guest();

        // Populate a 20x5 region on sheet 0 representing an existing pivot's old output rect,
        // synced across Host and Guest.
        let mut keys = Vec::new();
        for r in 0..20u32 {
            for c in 4..9u32 {
                host.wb.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: Value::Number((r * 10 + c) as f64),
                        formula: None,
                    },
                );
                keys.push((0usize, r, c));
            }
        }
        host.broadcast_cells(&keys);
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && guest.wb.sheets[0].value(19, 8) != Value::Number(198.0) {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(guest.wb.sheets[0].value(19, 8), Value::Number(198.0));

        let host_clock_before = host.doc.collab.peer.as_ref().unwrap().clock;
        // Host clears the 100-cell old_rect using a `recompute_targets` patch (empty `patch.cells`),
        // simulating an oversize >50,000-cell pivot deletion/shrink.
        for r in 0..20u32 {
            for c in 4..9u32 {
                host.wb.sheets[0].remove(r, c);
            }
        }
        let patch = PivotSyncPatch {
            label: "删除超大透视表".into(),
            recompute_targets: vec![PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some((0, 4, 19, 8)),
            }],
            ..Default::default()
        };
        host.broadcast_pivot_sync(patch, vec!["Data".into()], true);

        // Wait for Guest to apply the recompute_targets commit.
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && guest.wb.sheets[0].value(19, 8) != Value::Empty {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(guest.wb.sheets[0].value(19, 8), Value::Empty);

        // C4 assertion 1: Neither Host nor Guest jumped their clock by +100; BOTH match exactly!
        let host_clock_after = host.doc.collab.peer.as_ref().unwrap().clock;
        let guest_clock_after = guest.doc.collab.peer.as_ref().unwrap().clock;
        assert_eq!(
            host_clock_after,
            host_clock_before + 1,
            "Host clock must advance by +1 (single deterministic recompute_ts), not +100"
        );
        assert_eq!(
            guest_clock_after, host_clock_after,
            "Guest and Host must agree on exact recompute_ts clock"
        );
        assert_eq!(
            host.doc.collab.peer.as_ref().unwrap().cells.get(&(0, 10, 6)).map(|o| (o.site, o.ts)),
            guest.doc.collab.peer.as_ref().unwrap().cells.get(&(0, 10, 6)).map(|o| (o.site, o.ts)),
            "Host and Guest must stamp identical (site, ts) on cleared old_rect cell"
        );

        // C4 assertion 2: Guest immediately edits cell (10, 6) inside the cleared old_rect!
        // Before C4 fix, Host silently dropped this op because host clock was +100 ahead!
        guest.wb.sheets[0].set(
            10,
            6,
            Cell {
                value: Value::Text("AfterOversizePivot".into()),
                formula: None,
            },
        );
        guest.broadcast_cells(&[(0, 10, 6)]);

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline
            && host.wb.sheets[0].value(10, 6) != Value::Text("AfterOversizePivot".into())
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            host.wb.sheets[0].value(10, 6),
            Value::Text("AfterOversizePivot".into()),
            "Host must accept Guest's immediate edit in cleared old_rect without Lamport split-brain"
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn h9_sheet_changing_pivot_sync_remaps_outbox_and_active_edit_and_validates_removed_locks() {
        let _env = crate::test_env::TestEnv::new("h9-pivot-remap-outbox-edit");
        let (mut host, mut guest) = start_host_and_guest();

        // Add a second sheet to both workbooks so index 1 exists.
        host.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        guest.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        let session = guest.net.as_ref().unwrap().outbox_session_id();
        let coord = guest.current_outbox_coord();

        // Enqueue an unsubmitted batch on sheet 1 into guest's `CollabOutbox`, AND start active editing on sheet 1.
        let op = Arc::new(sheetcore::sync::Op {
            site: 2,
            sheet: 1,
            row: 3,
            col: 2,
            ts: 50,
            value: sheetcore::sync::ValueWire::Text("Queued".into()),
            formula: None,
        });
        let _ = coord;
        guest
            .doc
            .collab
            .outbox
            .enqueue_cells(guest.doc_uid, &session, vec![op]);
        guest.editing = Some(EditState::new("Draft".into()));
        guest.editor.edit_doc_uid = Some(guest.doc_uid);
        guest.editor.edit_sheet = Some(1);
        guest.editor.edit_sel = Some((3, 2));

        // 1. Remote PivotSyncCommitted inserts a new sheet at index 1 -> sheet 1 shifts to index 2!
        let ins_patch = Arc::new(PivotSyncPatch {
            label: "插表透视表".into(),
            inserted_sheets: vec![PortableNewSheet::capture(
                1,
                &sheetcore::Sheet::new("PivotNew"),
                |id| id,
            )],
            ..Default::default()
        });
        guest.apply_committed_pivot_sync(1, 201, 10, 1, ins_patch);

        assert_eq!(
            guest.editor.edit_sheet,
            Some(2),
            "active editor.edit_sheet must shift 1 -> 2 when pivot inserts sheet at index 1"
        );
        assert!(guest.editing.is_some());
        let mut peeked_sheet = None;
        guest
            .doc
            .collab
            .outbox
            .drain_matching(guest.doc_uid, &session, Some(1), |payload| {
                if let crate::collab_outbox::OutboxPayload::Cells(ref ops) = payload {
                    peeked_sheet = Some(ops[0].sheet);
                }
                Err(payload) // put back at front so part 2 tests removal!
            });
        assert_eq!(
            peeked_sheet,
            Some(2),
            "queued CollabOutbox cell op must shift 1 -> 2 when pivot inserts sheet at index 1"
        );

        // 2. Remote PivotSyncCommitted removes sheet 2 (currently being edited!) -> cancels edit & drops outbox chunk!
        let rem_patch = Arc::new(PivotSyncPatch {
            label: "移除被编辑工作表".into(),
            removed_sheets: vec![2],
            removed_sheet_digests: vec![[7u8; 32]],
            ..Default::default()
        });
        guest.apply_committed_pivot_sync(1, 202, 11, 2, rem_patch);
        assert!(
            guest.editing.is_none() && guest.editor.edit_sheet.is_none(),
            "active edit on removed sheet must be cancelled"
        );
        assert!(
            guest.doc.collab.outbox.is_empty(),
            "outbox chunk targeting removed sheet must be dropped"
        );

        // 3. `validate_pivot_sync_request` on Host rejects removing a sheet locked by another site!
        let now_ms = host.lock_now();
        host.doc
            .collab
            .locks
            .request(1, 0, 0, 3, "GuestC", now_ms);
        let d1 = sheetcore::pivot_sync::pivot_sheet_removal_digest(&host.wb, 1, &host.wb.sheets[1])
            .expect("removal digest");
        let bad_rem = Arc::new(PivotSyncPatch {
            label: "撤销透视表".into(),
            removed_sheets: vec![1],
            removed_sheet_digests: vec![d1],
            ..Default::default()
        });
        let err = host
            .validate_pivot_sync_request(2, bad_rem)
            .expect_err("Host validate_pivot_sync_request must reject lock on removed sheet");
        assert!(err.contains("GuestC"), "unexpected error: {err}");

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn m15_invalid_pivot_patch_skipped_without_deadlock_and_legacy_replay_remaps_sheets() {
        let _env = crate::test_env::TestEnv::new("m15-invalid-pivot-and-legacy-replay");
        let (mut host, mut guest) = start_host_and_guest();

        // 1. Offline guest must NEVER enqueue `!wire_valid()` patch into `rejoin_pivot_outbox`.
        guest.doc.collab.room_lost = true;
        let bad_patch = PivotSyncPatch {
            label: "x".repeat(sheetcore::sync::MAX_SHORT_TEXT + 5),
            ..Default::default()
        };
        assert!(!bad_patch.wire_valid());
        guest.broadcast_pivot_sync(bad_patch.clone(), vec!["Data".into()], true);
        assert!(
            guest.doc.collab.rejoin_pivot_outbox.is_empty(),
            "M15: !wire_valid() pivot patch must never be enqueued into rejoin_pivot_outbox"
        );

        // 2. If an invalid entry sits at the front of `replay_pivot_queue` ahead of a valid entry,
        //    `pump_next_replay_pivot` must pop & skip the invalid entry and dispatch the valid one!
        guest.doc.collab.room_lost = false;
        let coord = guest.current_outbox_coord();
        let valid_patch = Arc::new(PivotSyncPatch {
            label: "合法透视表刷新".into(),
            base_pivots_digest: Some(pivots_digest(&host.wb)),
            cells: vec![sheetcore::pivot_sync::PivotCellPatch {
                sheet: 0,
                row: 5,
                col: 5,
                value: sheetcore::cell_shift_patch::ShiftValue {
                    value: ValueWire::Number(77.0),
                    formula: None,
                },
                style_idx: None,
            }],
            ..Default::default()
        });
        guest
            .doc
            .collab
            .shift_intro
            .replay_pivot_queue
            .push_back(cell_shift::RejoinPivotEntry {
                doc_uid: guest.doc_uid,
                coord: coord.clone(),
                base_sheet_names: vec!["Data".into()],
                after_sheet_names: vec!["Data".into()],
                patch: Arc::new(bad_patch),
            });
        guest
            .doc
            .collab
            .shift_intro
            .replay_pivot_queue
            .push_back(cell_shift::RejoinPivotEntry {
                doc_uid: guest.doc_uid,
                coord,
                base_sheet_names: vec!["Data".into()],
                after_sheet_names: vec!["Data".into()],
                patch: valid_patch,
            });
        guest.pump_next_replay_pivot();
        assert!(
            guest.doc.collab.shift_intro.replay_pivot_queue.is_empty(),
            "M15: invalid entry must be popped instead of deadlocking replay_pivot_queue"
        );
        assert_eq!(
            guest.doc.collab.shift_intro.pending_pivot_sync.len(),
            1,
            "M15: valid entry behind invalid entry must be dispatched cleanly"
        );
        assert_eq!(
            guest.doc.collab.shift_intro.pending_pivot_sync[0].patch.label,
            "合法透视表刷新"
        );

        // Let the valid entry settle cleanly on Host & Guest.
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline
            && !guest.doc.collab.shift_intro.pending_pivot_sync.is_empty()
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(host.wb.sheets[0].value(5, 5), Value::Number(77.0));
        assert_eq!(guest.wb.sheets[0].value(5, 5), Value::Number(77.0));

        // 3. Legacy `!pivot_sync` host replay in `pump_next_replay_pivot`:
        //    must remap `sheet_idx`, `outbox`, `peer`, update digest, and invalidate caches!
        guest.net.as_ref().unwrap().set_pivot_sync_cap_for_test(false);
        let data_id = guest.wb.sheets[0].identity;
        guest.sheet_idx = 0;
        let session = guest.net.as_ref().unwrap().outbox_session_id();
        let legacy_coord = guest.current_outbox_coord();
        guest.doc.collab.outbox.enqueue_cells(
            guest.doc_uid,
            &session,
            vec![Arc::new(sheetcore::sync::Op {
                site: 2,
                sheet: 0,
                row: 1,
                col: 1,
                ts: 99,
                value: ValueWire::Number(123.0),
                formula: None,
            })],
        );
        let legacy_sheet_patch = Arc::new(PivotSyncPatch {
            label: "旧宿主离线新建透视表".into(),
            inserted_sheets: vec![PortableNewSheet::capture(
                0,
                &sheetcore::Sheet::new("LegacyPivot"),
                |id| id,
            )],
            ..Default::default()
        });
        guest
            .doc
            .collab
            .shift_intro
            .replay_pivot_queue
            .push_back(cell_shift::RejoinPivotEntry {
                doc_uid: guest.doc_uid,
                coord: legacy_coord,
                base_sheet_names: vec!["Data".into()],
                after_sheet_names: vec!["LegacyPivot".into(), "Data".into()],
                patch: legacy_sheet_patch,
            });
        guest.pump_next_replay_pivot();
        assert_eq!(guest.wb.sheets.len(), 2);
        assert_eq!(guest.wb.sheets[0].name, "LegacyPivot");
        assert_eq!(guest.wb.sheets[1].identity, data_id);
        assert_eq!(
            guest.sheet_idx, 1,
            "M15: legacy replay must track active sheet identity across inserted sheet"
        );
        assert_eq!(
            guest.doc.collab.shift_intro.last_known_pivots_digest,
            Some(pivots_digest(&guest.wb))
        );
        assert!(guest.pivot_ui.profiles_cache.is_none());
        let mut legacy_remapped_sheet = None;
        guest.doc.collab.outbox.drain_matching(
            guest.doc_uid,
            &session,
            Some(1),
            |payload| {
                if let crate::collab_outbox::OutboxPayload::Cells(ref ops) = payload {
                    legacy_remapped_sheet = Some(ops[0].sheet);
                }
                Ok(())
            },
        );
        assert_eq!(
            legacy_remapped_sheet,
            Some(1),
            "M15: legacy replay must remap CollabOutbox sheet indices"
        );
        let _ = (
            Agg::Sum,
            AxisField::plain(0),
            ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: sheetcore::pivot_multi::ShowAs::Normal,
                base: None,
            },
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn c3_host_failed_undo_after_two_same_label_same_sheet_pivot_edits_redoes_op2() {
        let _env = crate::test_env::TestEnv::new("c3-host-failed-undo-same-label");
        let (mut host, mut guest) = start_host_and_guest();

        let src_sheet_id = host.wb.sheets[0].identity;
        let make_pivot_model = |alt: &str| {
            let mut m = sheetcore::pivot_engine::PivotTableModel::new(
                "Pivot1".into(),
                "Data".into(),
                Some(src_sheet_id),
                0,
                (0, 4),
                sheetcore::pivot_multi::PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows: vec![AxisField::plain(0)],
                    cols: Vec::new(),
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: sheetcore::pivot_multi::ShowAs::Normal,
                        base: None,
                    }],
                    filters: Vec::new(),
                    layout: sheetcore::pivot_multi::PivotLayout::default(),
                },
            );
            m.id = 1;
            m.rect = (0, 4, 2, 5);
            m.options.alt_title = alt.into();
            m
        };

        let m0 = make_pivot_model("v0");
        host.wb.pivots = vec![m0.clone()];
        let d0 = pivots_digest(&host.wb);
        host.doc.collab.shift_intro.synced_pivots_digest = Some(d0);
        host.doc.collab.shift_intro.last_known_pivots_digest = Some(d0);

        // Op #1: same-sheet pivot edit with label "刷新数据透视表" (v0 -> v1, cell (5,5): Empty -> 100).
        let m1 = make_pivot_model("v1");
        host.wb.pivots = vec![m1.clone()];
        host.wb.sheets[0].set(5, 5, Cell { value: Value::Number(100.0), formula: None });
        let edit1 = sheetcore::undo::PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas: vec![sheetcore::undo::CellDelta {
                sheet: 0,
                row: 5,
                col: 5,
                before: Cell::default(),
                after: Cell { value: Value::Number(100.0), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            col_widths: Vec::new(),
            pivots_before: vec![m0.clone()],
            pivots_after: vec![m1.clone()],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        host.commit_pivot_tx("刷新数据透视表", (0, 5, 5), edit1);
        assert_eq!(host.undo.depth(), (1, 0));

        // Op #2: consecutive same-sheet pivot edit with the EXACT SAME label "刷新数据透视表"
        // (v1 -> v2, cell (5,5): 100 -> 200).
        let m2 = make_pivot_model("v2");
        host.wb.pivots = vec![m2.clone()];
        host.wb.sheets[0].set(5, 5, Cell { value: Value::Number(200.0), formula: None });
        let edit2 = sheetcore::undo::PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            linked_charts: Vec::new(),
            deltas: vec![sheetcore::undo::CellDelta {
                sheet: 0,
                row: 5,
                col: 5,
                before: Cell { value: Value::Number(100.0), formula: None },
                after: Cell { value: Value::Number(200.0), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            col_widths: Vec::new(),
            pivots_before: vec![m1.clone()],
            pivots_after: vec![m2.clone()],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        host.commit_pivot_tx("刷新数据透视表", (0, 5, 5), edit2.clone());
        assert_eq!(host.undo.depth(), (2, 0));
        assert_eq!(host.wb.sheets[0].value(5, 5), Value::Number(200.0));
        assert_eq!(host.wb.pivots[0].options.alt_title, "v2");

        // Guest actively edits and locks (0, 5, 5) so Host's Undo of Op #2 fails `commit_host_pivot_sync_checked`.
        guest.editing = Some(crate::EditState::default());
        guest.editor.edit_sheet = Some(0);
        guest.editor.edit_sel = Some((5, 5));
        guest.net.as_ref().unwrap().request_lock(0, 5, 5, "Guest");
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline
            && (!host.doc.collab.locks.is_locked_by_other(0, 5, 5, 1)
                || guest.doc.collab.my_lock != Some((0, 5, 5)))
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(host.doc.collab.locks.is_locked_by_other(0, 5, 5, 1));
        assert_eq!(guest.doc.collab.my_lock, Some((0, 5, 5)));

        // Simulate Host pressing Undo on Op #2: moves Op #2 to redo stack while Op #1 stays on undo stack.
        let _ = host
            .undo
            .undo_workbook_with_access(&mut host.wb, |_, _| true, |_, _, _, _| true)
            .expect("local undo of op #2");
        assert_eq!(host.undo.depth(), (1, 1));
        assert_eq!(host.wb.sheets[0].value(5, 5), Value::Number(100.0));
        let undo_patch = PivotSyncPatch::from_undo_edit("刷新数据透视表", &edit2, &host.wb, false);
        host.broadcast_pivot_sync(undo_patch, vec!["Data".into()], true);

        // MUST redo Op #2 back to v2 / 200 (NEVER undo Op #1 back to v0 / Empty!).
        assert_eq!(
            host.wb.sheets[0].value(5, 5),
            Value::Number(200.0),
            "failed Undo after two same-label edits must redo Op #2, not undo Op #1 (status={}, depth={:?}, alt={})",
            host.status,
            host.undo.depth(),
            host.wb.pivots[0].options.alt_title,
        );
        assert_eq!(host.wb.pivots[0].options.alt_title, "v2");
        assert_eq!(
            host.undo.depth(),
            (2, 0),
            "both Op #1 and Op #2 must remain intact on the undo stack after failed Undo rollback"
        );

        // Also test failed Redo preserving the redo stack: first release lock, undo Op #2 cleanly,
        // re-lock (0, 5, 5), then attempt Redo of Op #2 -> must roll back to v1 / 100 AND keep depth (1, 1)!
        guest.editing = None;
        guest.editor.edit_sheet = None;
        guest.editor.edit_sel = None;
        guest.doc.collab.my_lock = None;
        guest.net.as_ref().unwrap().release_lock(0, 5, 5);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline
            && host.doc.collab.locks.is_locked_by_other(0, 5, 5, 1)
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = host
            .undo
            .undo_workbook_with_access(&mut host.wb, |_, _| true, |_, _, _, _| true)
            .expect("clean undo of op #2");
        let undo_patch2 = PivotSyncPatch::from_undo_edit("刷新数据透视表", &edit2, &host.wb, false);
        host.broadcast_pivot_sync(undo_patch2, vec!["Data".into()], true);
        assert_eq!(host.undo.depth(), (1, 1));
        assert_eq!(host.wb.sheets[0].value(5, 5), Value::Number(100.0));

        guest.editing = Some(crate::EditState::default());
        guest.editor.edit_sheet = Some(0);
        guest.editor.edit_sel = Some((5, 5));
        guest.net.as_ref().unwrap().request_lock(0, 5, 5, "Guest");
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline
            && (!host.doc.collab.locks.is_locked_by_other(0, 5, 5, 1)
                || guest.doc.collab.my_lock != Some((0, 5, 5)))
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(guest.doc.collab.my_lock, Some((0, 5, 5)));
        let _ = host
            .undo
            .redo_workbook_with_access(&mut host.wb, |_, _| true, |_, _, _, _| true)
            .expect("local redo of op #2");
        assert_eq!(host.undo.depth(), (2, 0));
        let redo_patch = PivotSyncPatch::from_undo_edit("刷新数据透视表", &edit2, &host.wb, true);
        host.broadcast_pivot_sync(redo_patch, vec!["Data".into()], true);
        assert_eq!(
            host.wb.sheets[0].value(5, 5),
            Value::Number(100.0),
            "failed Redo of Op #2 must revert back to v1 / 100"
        );
        assert_eq!(host.wb.pivots[0].options.alt_title, "v1");
        assert_eq!(
            host.undo.depth(),
            (1, 1),
            "failed Redo rollback must preserve Op #2 on the redo stack instead of discarding it"
        );

        guest.leave_session();
        host.leave_session();
    }
}
