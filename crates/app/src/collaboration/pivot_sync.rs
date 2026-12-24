//! Full multi-peer, offline (`room_lost`), and legacy-host pivot table sync.
//!
//! All pivot mutations (create on existing or new sheet, layout/filter/slicer/style
//! updates, manual & auto refresh, drill-down, filter pages, list formulas, move,
//! clear, delete, undo/redo) funnel through [`SheetApp::broadcast_pivot_sync`] so:
//! - Local, solo auto-host, multi-user host, multi-user guest, offline (`room_lost`),
//!   and legacy (`!pivot_sync`) modes have ZERO collaboration restrictions.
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
        detail: format!("{reason}。这次改动只保留在你这里，其他成员看到的仍是原来的透视表。"),
        actions: Vec::new(),
        tag: Some("collab_pivot_not_shared"),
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
    /// `requested_lock`, `remote`) to match `removed_sheets` (applied descending)
    /// and `inserted_sheets` (applied ascending).
    pub(crate) fn remap_local_collab_sheets(
        &mut self,
        removed_sheets: &[usize],
        inserted_sheets: &[usize],
    ) {
        if removed_sheets.is_empty() && inserted_sheets.is_empty() {
            return;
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

    /// Synchronize host shadow cell/style maps after applying an oversize `recompute_targets` patch.
    fn sync_host_recomputed_pivot_cells(
        &mut self,
        site: u32,
        touched_cells: &[(usize, u32, u32)],
    ) {
        let Some(net) = &self.net else { return };
        if !net.hosting {
            return;
        }
        let mut ops = Vec::with_capacity(touched_cells.len());
        let mut styles = Vec::with_capacity(touched_cells.len());
        for &(si, r, c) in touched_cells {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let cell = sh.authored_input(r, c).map(|c| c.into_owned()).unwrap_or_default();
            let op = if let Some(peer) = self.doc.collab.peer.as_mut() {
                peer.local_set(si, r, c, &cell)
            } else {
                sheetcore::sync::Op {
                    site,
                    sheet: si,
                    row: r,
                    col: c,
                    ts: 1,
                    value: sheetcore::sync::ValueWire::from(&cell.value),
                    formula: cell.formula.map(Arc::from),
                }
            };
            ops.push(op);
            let sid = sh.style_of(r, c);
            let st = (sid != 0).then(|| self.wb.styles.get(sid).clone());
            styles.push((si, r, c, st));
        }
        // Never capture `CellShiftOverlay` synchronously on UI thread (avoids ZIP/Base64 stall);
        // `sync_host_pivot_recompute_cells` bumps `overlay_rev` and invalidates the overlay cache.
        net.sync_host_pivot_recompute_cells(ops, styles, None);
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
                let rev = self.wb.sheets[si].cell_revision();
                p.last_source_rev = rev;
                self.pivot_ui.last_auto_check_rev.insert(p.id, rev);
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
        if !self.should_queue_rejoin_outbox() {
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
        let mut rescued = false;
        let coord = self.current_outbox_coord();
        for p in pending {
            self.doc.collab.rejoin_pivot_outbox.push(cell_shift::RejoinPivotEntry {
                doc_uid: self.doc_uid,
                coord: coord.clone(),
                base_sheet_names: p.base_sheet_names,
                after_sheet_names: p.after_sheet_names,
                patch: p.patch,
            });
            rescued = true;
        }
        for q in queued {
            self.doc.collab.rejoin_pivot_outbox.push(q);
            rescued = true;
        }
        if rescued {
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
    pub(crate) fn broadcast_pivot_sync(
        &mut self,
        mut patch: sheetcore::pivot_sync::PivotSyncPatch,
        base_sheet_names: Vec<String>,
        was_shared_only: bool,
    ) {
        if self.net.is_none() && !self.doc.collab.room_lost {
            return;
        }
        // Stamp causal base digest from our last-known synced/sent pivot chain head so
        // callers that mutate `wb.pivots` in-place before `recompute_pivot_by_id` still
        // chain cleanly while real concurrent conflicts across peers are caught by CAS.
        if let Some(prev_digest) = self.doc.collab.shift_intro.last_known_pivots_digest {
            patch.base_pivots_digest = Some(prev_digest);
        }
        let post_digest = sheetcore::pivot_sync::pivots_digest(&self.wb);
        self.doc.collab.shift_intro.last_known_pivots_digest = Some(post_digest);
        let after_sheet_names: Vec<String> =
            self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let inserted_indices: Vec<usize> = patch.inserted_sheets.iter().map(|s| s.index).collect();
        let removed_indices = patch.removed_sheets.clone();

        // 1. Host (solo auto-host OR multi-user host).
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            if patch.changes_sheets() {
                self.remap_local_collab_sheets(&removed_indices, &inserted_indices);
            }
            let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
            let site = self.net.as_ref().map(|n| n.site).unwrap_or(1);
            let changes_sheets = patch.changes_sheets();
            let has_recompute = !patch.recompute_targets.is_empty();
            let patch_arc = Arc::new(patch);
            let res = self
                .net
                .as_ref()
                .unwrap()
                .commit_host_pivot_sync(id, patch_arc.clone(), None);
            match res {
                Ok((first_ts, seq)) => {
                    self.stamp_pivot_sync_peer_ops(site, first_ts, &patch_arc);
                    if was_shared_only {
                        self.mark_moved_rules_synced(&patch_arc);
                    }
                    if has_recompute {
                        let mut touched = Vec::new();
                        for t in &patch_arc.recompute_targets {
                            if let Some(old_rect) = t.old_rect {
                                for r in old_rect.0..=old_rect.2 {
                                    for c in old_rect.1..=old_rect.3 {
                                        touched.push((t.old_sheet, r, c));
                                    }
                                }
                            }
                            if let Some(pid) = t.pivot_id
                                && let Some(p) = self.wb.pivots.iter().find(|p| p.id == pid)
                            {
                                for r in p.rect.0..=p.rect.2 {
                                    for c in p.rect.1..=p.rect.3 {
                                        touched.push((p.target_sheet, r, c));
                                    }
                                }
                            }
                        }
                        if !touched.is_empty() {
                            touched.sort_unstable();
                            touched.dedup();
                            self.sync_host_recomputed_pivot_cells(site, &touched);
                        }
                    }
                    if changes_sheets {
                        self.doc.collab.shift_intro.applied_seq = self.doc.collab.shift_intro.applied_seq.max(seq);
                        if let Some(net) = &self.net {
                            net.set_shift_seq(seq);
                        }
                    }
                    self.doc.collab.shift_intro.synced_pivots_digest = Some(post_digest);
                    self.clear_notice_tag("collab_pivot_not_shared");
                }
                Err(reason) => {
                    self.set_notice(pivot_not_shared_notice(self.doc_uid, &reason));
                }
            }
            return;
        }

        if patch.wire_valid() {
            self.clear_notice_tag("collab_pivot_not_shared");
        } else {
            self.set_notice(pivot_not_shared_notice(self.doc_uid, "透视表的名称或选项超出协作可传输的范围"));
        }

        // 2. Disconnected / `room_lost` guest.
        let is_live = self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost);
        if !is_live {
            if patch.changes_sheets() {
                self.remap_local_collab_sheets(&removed_indices, &inserted_indices);
            }
            self.doc.collab.shift_intro.synced_pivots_digest = None;
            self.enqueue_rejoin_pivot_patch(
                base_sheet_names,
                after_sheet_names,
                Arc::new(patch),
            );
            return;
        }

        // 3. Connected `pivot_sync` guest.
        if self
            .net
            .as_ref()
            .is_some_and(crate::net::Net::supports_pivot_sync)
        {
            if patch.changes_sheets() {
                self.remap_local_collab_sheets(&removed_indices, &inserted_indices);
            }
            let id = self.doc.collab.shift_intro.alloc_pivot_sync_id();
            let patch_arc = Arc::new(patch);
            self.doc.collab.shift_intro.synced_pivots_digest = None;
            let send_res = self
                .net
                .as_ref()
                .unwrap()
                .request_pivot_sync(id, patch_arc.clone());
            match send_res {
                Ok(()) => {
                    self.doc.collab.shift_intro
                        .pending_pivot_sync
                        .push_back(cell_shift::PendingPivotSync {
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
                Err(_) => {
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
            self.remap_local_collab_sheets(&removed_indices, &inserted_indices);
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

    /// Host-side validation of an incoming guest `PivotSyncRequest` (`NetEvent::CheckPivotSync`).
    pub(crate) fn validate_pivot_sync_request(
        &self,
        site: u32,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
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

        if !patch.moved_rules_match(&self.wb) {
            return Err("条件格式、数据验证或计算列已由其他成员更新，已自动同步最新状态".into());
        }
        if !patch.moved_rules_allowed(&self.wb) {
            return Err("目标工作表已开启保护，规则只能跟随透视表移动".into());
        }

        // Check sheet protection (`ProtOp::PivotTables`) and local edit leases in pre-change
        // host sheet coordinates (mapping every post-change index back via `map_post_sheet_to_pre`).
        let mut touched_existing_sheets = std::collections::BTreeSet::new();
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
        let now_ms = self.lock_now();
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
        for old in &self.wb.pivots {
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

        if is_guest {
            let front_matches = self
                .doc.collab.shift_intro
                .pending_pivot_sync
                .front()
                .is_some_and(|f| is_local_guest_author && f.id == id);
            if front_matches {
                let pending = self.doc.collab.shift_intro.pending_pivot_sync.pop_front().unwrap();
                if pending.already_local {
                    if *pending.patch == *patch {
                        // Optimistic local state matches host commit bit-for-bit: stamp peer ops & ack only.
                        let pre_clock = self.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
                        let old_seq = self.doc.collab.shift_intro.applied_seq;
                        self.stamp_pivot_sync_peer_ops(site, first_ts, &patch);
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
        let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
        let apply_res = match patch.apply_to_workbook(&mut self.wb) {
            Ok(res) => res,
            Err(reason) => {
                eprintln!("[pivot_sync] apply_to_workbook failed: {reason}");
                if is_guest {
                    crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
                    self.resync_room_cell_shift();
                }
                return;
            }
        };

        self.discard_superseded_pivot_refreshes();
        if apply_res.sheets_changed {
            self.remap_local_collab_sheets(&apply_res.removed_sheets, &apply_res.inserted_sheets);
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

        // If host applied an oversize `recompute_targets` guest commit, mirror recomputed cells into host shadow state.
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            if !patch.recompute_targets.is_empty() && !apply_res.touched_cells.is_empty() {
                self.sync_host_recomputed_pivot_cells(site, &apply_res.touched_cells);
            } else if let Some(net) = &self.net {
                net.sync_host_pivot_recompute_cells(Vec::new(), Vec::new(), None);
            }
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
        self.finish_post_mutation_effects(&recalc_scope, invalidate_deps, true, true, None);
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
        if matched_local {
            // The resync below replaces the status line at once.
            self.set_notice(pivot_refused_notice(self.doc_uid, &reason));
        }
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
        if net.hosting || !net.is_live() || self.doc.collab.room_lost {
            return;
        }
        let Some(entry) = self.doc.collab.shift_intro.replay_pivot_queue.pop_front() else {
            return;
        };
        let cur_sheets: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        if entry.base_sheet_names != cur_sheets {
            self.doc.collab.shift_intro.replay_pivot_queue.clear();
            self.status = "断线期间工作表列表已变化，部分离线透视表改动已跳过".into();
            return;
        }
        if !net.supports_pivot_sync() {
            // Legacy host after reconnect: apply locally and degrade gracefully for same-sheet cells.
            if entry.patch.apply_to_workbook(&mut self.wb).is_ok() {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                if !entry.patch.changes_sheets() {
                    let keys: Vec<(usize, u32, u32)> = entry
                        .patch
                        .cells
                        .iter()
                        .map(|c| (c.sheet, c.row, c.col))
                        .collect();
                    if !keys.is_empty() {
                        self.broadcast_cells(&keys);
                        self.broadcast_cell_styles(&keys);
                    }
                }
            }
            self.pump_next_replay_pivot();
            return;
        }
        if entry.patch.needs_moved_rules_gen13() && !net.supports_paste_arrays_links() {
            self.doc.collab.shift_intro.replay_pivot_queue.clear();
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
        if self
            .net
            .as_ref()
            .unwrap()
            .request_pivot_sync(id, patch.clone())
            .is_ok()
        {
            self.doc.collab.shift_intro
                .pending_pivot_sync
                .push_back(cell_shift::PendingPivotSync {
                    id,
                    already_local: false,
                    base_sheet_names: entry.base_sheet_names,
                    after_sheet_names: entry.after_sheet_names,
                    patch,
                });
        } else {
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
