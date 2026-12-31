//! Pending local edits and coordinate reconciliation across disconnects.

use crate::*;

impl SheetApp {
    pub(crate) fn structural_lease_conflict(
        &self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> Option<(String, u32, u32)> {
        if let Some(net) = self.net.as_ref() {
            if let Some((_, holder, r, c)) = net.host_lock_conflict_structural(sheet, op) {
                return Some((holder, r, c));
            }
        }
        let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        use sheetcore::structural::Structural as S;
        for ((sh, r, c), h) in self.doc.collab.locks.iter() {
            if sh != sheet || h.site == my_site {
                continue;
            }
            let hit = match op {
                S::InsertRows { at, .. } | S::DeleteRows { at, .. } => r >= *at,
                S::InsertCols { at, .. } | S::DeleteCols { at, .. } => c >= *at,
            };
            if hit {
                return Some((h.name.clone(), r, c));
            }
        }
        None
    }

    /// Queued offline edits count the report sheets made while disconnected, which the room does
    /// not have before their replay. Gives the sheets they count and where `sheet` is among them.
    fn queued_position(&self, sheet: usize, from_history: bool) -> (Vec<String>, Option<usize>) {
        let current = || self.wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let (room, layout) = if from_history {
            let mut chain =
                self.doc.collab.rejoin_pivot_outbox.iter().filter(|e| e.doc_uid == self.doc_uid);
            let Some(first) = chain.next() else { return (current(), Some(sheet)) };
            (first.base_sheet_names.clone(), chain.last().unwrap_or(first).after_sheet_names.clone())
        } else {
            let Some(held) = &self.doc.collab.shift_intro.held_replay else {
                return (current(), Some(sheet));
            };
            (current(), held.layout.clone())
        };
        let at = room.get(sheet).and_then(|name| layout.iter().position(|n| n == name));
        (layout, at)
    }

    pub(crate) fn shift_rejoin_cell_ops(
        &mut self,
        names: &[String],
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) {
        let uid = self.doc_uid;
        if let Some((owner, ops)) = self.doc.collab.rejoin_outbox.as_mut() {
            if *owner == uid && !ops.is_empty() {
                let shifts = sheetcore::sync::structural_reference_shifts(names, sheet, op);
                let mut shifted = Vec::with_capacity(ops.len());
                for mut item in std::mem::take(ops) {
                    if item.sheet == sheet {
                        let Some((nr, nc)) =
                            sheetcore::sync::shift_structural_coord(item.row, item.col, op)
                        else {
                            continue;
                        };
                        item.row = nr;
                        item.col = nc;
                    }
                    if let Some(new_formula) = item.shifted_formula_for_source(
                        &shifts, self.wb.biff8_source.is_some(),
                    ) {
                        item.formula = Some(std::sync::Arc::from(new_formula));
                    }
                    shifted.push(item);
                }
                *ops = shifted;
                if ops.is_empty() {
                    self.doc.collab.rejoin_outbox = None;
                    self.doc.collab.rejoin_outbox_meta = None;
                }
            }
        }
    }

    pub(crate) fn shift_rejoin_outboxes(
        &mut self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) {
        let uid = self.doc_uid;
        let (names, sheet) = self.queued_position(sheet, false);
        let sheet = sheet.unwrap_or(usize::MAX);
        let cur_room = self.current_outbox_coord().room_id;
        let ops_match = self.doc.collab.rejoin_outbox_meta.as_ref().is_none_or(|meta| {
            meta.doc_uid == uid && meta.coord.matches_room(&cur_room)
        });
        if ops_match {
            self.shift_rejoin_cell_ops(&names, sheet, op);
            if let Some(meta) = self.doc.collab.rejoin_outbox_meta.as_mut() {
                if meta.doc_uid == uid && meta.coord.matches_room(&cur_room) {
                    meta.coord.epoch.struct_rev = meta.coord.epoch.struct_rev.saturating_add(1);
                }
            }
        }
        if !self.doc.collab.rejoin_style_outbox.is_empty() {
            let mut next_styles = Vec::with_capacity(self.doc.collab.rejoin_style_outbox.len());
            for mut entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
                if entry.doc_uid == uid && entry.coord.matches_room(&cur_room) {
                    entry.coord.epoch.struct_rev = entry.coord.epoch.struct_rev.saturating_add(1);
                    if entry.sheet == sheet {
                        entry.items = entry
                            .items
                            .into_iter()
                            .filter_map(|(r, c, before, st)| {
                                sheetcore::sync::shift_structural_coord(r, c, op)
                                    .map(|(nr, nc)| (nr, nc, before, st))
                            })
                            .collect();
                        if !entry.items.is_empty() {
                            next_styles.push(entry);
                        }
                    } else {
                        next_styles.push(entry);
                    }
                } else {
                    next_styles.push(entry);
                }
            }
            self.doc.collab.rejoin_style_outbox = next_styles;
        }
        if !self.doc.collab.rejoin_merge_outbox.is_empty() {
            let mut next_merges = Vec::with_capacity(self.doc.collab.rejoin_merge_outbox.len());
            for mut entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
                if entry.doc_uid == uid && entry.coord.matches_room(&cur_room) {
                    entry.coord.epoch.struct_rev = entry.coord.epoch.struct_rev.saturating_add(1);
                    if entry.sheet == sheet {
                        if let Some(nrect) =
                            sheetcore::sync::shift_structural_merge_rect(entry.rect, op)
                        {
                            entry.rect = nrect;
                            next_merges.push(entry);
                        }
                    } else {
                        next_merges.push(entry);
                    }
                } else {
                    next_merges.push(entry);
                }
            }
            self.doc.collab.rejoin_merge_outbox = next_merges;
        }
        self.advance_deferred_paste_struct_rev(&cur_room, None);
    }

    pub(crate) fn shift_rejoin_outboxes_from_history(
        &mut self,
        items: &[(usize, sheetcore::structural::Structural)],
    ) {
        let uid = self.doc_uid;
        let cur_room = self
            .net
            .as_ref()
            .map(|n| n.connected_room_id())
            .unwrap_or_default();
        if cur_room.is_empty() {
            return;
        }
        let mut names = Vec::new();
        let queued: Vec<_> = items
            .iter()
            .map(|(sheet, op)| {
                let (layout, at) = self.queued_position(*sheet, true);
                names = layout;
                (at.unwrap_or(usize::MAX), op.clone())
            })
            .collect();
        let items = &queued[..];
        if let Some(meta) = self.doc.collab.rejoin_outbox_meta.clone() {
            if meta.doc_uid == uid
                && meta.coord.room_id == cur_room
                && meta.coord.epoch.struct_rev < items.len()
            {
                for (sh, op) in &items[meta.coord.epoch.struct_rev..] {
                    self.shift_rejoin_cell_ops(&names, *sh, op);
                }
                if let Some(meta_mut) = self.doc.collab.rejoin_outbox_meta.as_mut() {
                    meta_mut.coord.epoch.struct_rev = items.len();
                }
            }
        }
        if !self.doc.collab.rejoin_style_outbox.is_empty() {
            let mut next_styles = Vec::with_capacity(self.doc.collab.rejoin_style_outbox.len());
            for mut entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
                if entry.doc_uid == uid
                    && entry.coord.room_id == cur_room
                    && entry.coord.epoch.struct_rev < items.len()
                {
                    let base = entry.coord.epoch.struct_rev;
                    for (sh, op) in &items[base..] {
                        if *sh == entry.sheet {
                            entry.items = entry
                                .items
                                .into_iter()
                                .filter_map(|(r, c, before, st)| {
                                    sheetcore::sync::shift_structural_coord(r, c, op)
                                        .map(|(nr, nc)| (nr, nc, before, st))
                                })
                                .collect();
                        }
                    }
                    entry.coord.epoch.struct_rev = items.len();
                    if !entry.items.is_empty() {
                        next_styles.push(entry);
                    }
                } else {
                    next_styles.push(entry);
                }
            }
            self.doc.collab.rejoin_style_outbox = next_styles;
        }
        if !self.doc.collab.rejoin_merge_outbox.is_empty() {
            let mut next_merges = Vec::with_capacity(self.doc.collab.rejoin_merge_outbox.len());
            for mut entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
                if entry.doc_uid == uid
                    && entry.coord.room_id == cur_room
                    && entry.coord.epoch.struct_rev < items.len()
                {
                    let base = entry.coord.epoch.struct_rev;
                    let mut survived = true;
                    for (sh, op) in &items[base..] {
                        if *sh == entry.sheet {
                            if let Some(nrect) =
                                sheetcore::sync::shift_structural_merge_rect(entry.rect, op)
                            {
                                entry.rect = nrect;
                            } else {
                                survived = false;
                                break;
                            }
                        }
                    }
                    if survived {
                        entry.coord.epoch.struct_rev = items.len();
                        next_merges.push(entry);
                    }
                } else {
                    next_merges.push(entry);
                }
            }
            self.doc.collab.rejoin_merge_outbox = next_merges;
        }
        self.advance_deferred_paste_struct_rev(&cur_room, Some(items.len()));
    }

    pub(crate) fn shift_collab_coordinates(
        &mut self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) {
        self.doc.collab.locks.shift_structural(sheet, op);
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            let names: Vec<_> = self.wb.sheets.iter().map(|sheet| sheet.name.clone()).collect();
            let biff8 = self.wb.biff8_source.is_some();
            peer.shift_structural_for_source(&names, sheet, op, biff8);
            if !self.doc.collab.outbox.is_empty() && let Some(net) = &self.net {
                self.doc.collab.outbox.shift_structural(
                    self.doc_uid, &net.outbox_session_id(), &names, sheet, op, biff8,
                );
            }
        }
        self.shift_rejoin_outboxes(sheet, op);
        if let Some((ls, lr, lc)) = self.doc.collab.my_lock {
            if ls == sheet {
                match sheetcore::sync::shift_structural_coord(lr, lc, op) {
                    Some((nr, nc)) => self.doc.collab.my_lock = Some((ls, nr, nc)),
                    None => {
                        self.doc.collab.my_lock = None;
                        self.doc.collab.pending_edit = None;
                        self.editing = None;
                    }
                }
            }
        }
        if let Some((ls, lr, lc)) = self.doc.collab.requested_lock {
            if ls == sheet {
                self.doc.collab.requested_lock =
                    sheetcore::sync::shift_structural_coord(lr, lc, op).map(|(nr, nc)| (ls, nr, nc));
            }
        }
        if self.editor.edit_sheet == Some(sheet) {
            if let Some((er, ec)) = self.editor.edit_sel {
                self.editor.edit_sel = sheetcore::sync::shift_structural_coord(er, ec, op);
            }
        }
        let old_remote = std::mem::take(&mut self.doc.collab.remote);
        for (site, (rsh, rname, rcol, rr, rc, er, ec)) in old_remote {
            if rsh == sheet {
                if let Some((nr, nc)) = sheetcore::sync::shift_structural_coord(rr, rc, op) {
                    let (ner, nec) = sheetcore::sync::shift_structural_coord(er, ec, op)
                        .unwrap_or((nr, nc));
                    self.doc.collab.remote.insert(site, (rsh, rname, rcol, nr, nc, ner, nec));
                }
            } else {
                self.doc.collab.remote.insert(site, (rsh, rname, rcol, rr, rc, er, ec));
            }
        }
    }

    pub(crate) fn pair_rejoin_style_baselines(
        &self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        before: Vec<Option<sheetcore::style::CellStyle>>,
    ) -> Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)> {
        let mut before_iter = before.into_iter();
        items
            .into_iter()
            .map(|(r, c, after)| {
                let base = before_iter
                    .next()
                    .flatten()
                    .or_else(|| {
                        let wb = self.doc.collab.rejoin_style_baseline.as_ref()?;
                        let sh = wb.sheets.get(sheet)?;
                        Some(wb.styles.get(sh.style_of(r, c)).clone())
                    })
                    .unwrap_or_default();
                (r, c, base, after)
            })
            .collect()
    }

    /// Move the live FIFO tail into the existing room/coordinate-checked
    /// replay path. Offline edits made after the disconnect must still win.
    pub(crate) fn recover_unsent_guest_edits(&mut self, session: &str, coord: &cell_shift::OutboxCoord) {
        use crate::collab_outbox::OutboxPayload;
        let doc_uid = self.doc_uid;
        let unsent = self.doc.collab.outbox.begin_guest_session(doc_uid, session, coord);
        if unsent.is_empty() {
            return;
        }
        let mut styles = Vec::new();
        let mut merges = Vec::new();
        for (payload, before_styles) in unsent {
            match payload {
                OutboxPayload::Styles { sheet, items } => {
                    let paired = self.pair_rejoin_style_baselines(sheet, items, before_styles);
                    styles.push(cell_shift::RejoinStyleEntry {
                        doc_uid, coord: coord.clone(), sheet, items: paired,
                    });
                }
                OutboxPayload::Merge { sheet, rect, on } => merges.push(cell_shift::RejoinMergeEntry {
                    doc_uid, coord: coord.clone(), sheet, rect, before_present: !on, on,
                }),
                _ => unreachable!("cell and metadata replay have separate ownership"),
            }
        }
        styles.append(&mut self.doc.collab.rejoin_style_outbox);
        merges.append(&mut self.doc.collab.rejoin_merge_outbox);
        self.doc.collab.rejoin_style_outbox = styles;
        self.doc.collab.rejoin_merge_outbox = merges;
    }

    /// 重连前暂存本副本里「尚未被宿主确认的」单元格操作（只在客户端侧；宿主侧的权威状态不需要补发）。
    /// 已被宿主提交确认的操作（`ts <= acked_op_ts`）绝不再入队，避免断线期间结构性插删行列后被错位重放。
    pub(crate) fn stash_own_ops_for_rejoin(&mut self) {
        let coord = self.current_outbox_coord();
        self.stash_own_ops_for_rejoin_at(coord);
    }

    /// Cells of this member that the host confirmed neither before `acked` nor in a room change,
    /// whether they are still queued here or already sent. A sort is confirmed on its own.
    pub(crate) fn unconfirmed_own_ops(&self, acked: u64) -> Vec<&std::sync::Arc<sheetcore::sync::Op>> {
        let Some(peer) = self.doc.collab.peer.as_ref() else { return Vec::new() };
        let sorts = normalize_sort_clock_ranges(
            self.net.as_ref().map(|n| n.rejoin_sort_clock_ranges()).unwrap_or_default(),
        );
        peer.cells
            .values()
            .filter(|op| {
                // ts = 1 是宿主播种的磁盘基准格；ts <= acked 已由宿主确认提交，均不属于待补发的断线编辑
                if op.site != peer.site || op.ts <= 1 || op.ts <= acked {
                    return false;
                }
                let i = sorts.partition_point(|(first, _)| *first <= op.ts);
                !(i > 0 && op.ts < sorts[i - 1].1)
                    && !self.doc.collab.shift_intro.is_committed_shift_ts(op.ts)
            })
            .collect()
    }

    /// Cells already sent when another member moved rows, columns or sheets. `acked` is what the
    /// host had confirmed before that change, so it refuses these at their old positions.
    pub(super) fn cells_overtaken_by_move(&self, acked: u64) -> Vec<sheetcore::sync::Op> {
        if self.net.as_ref().is_none_or(|n| n.hosting)
            || self.doc.collab.in_snapshot
            || self.doc.collab.outbox.newest_cell_ts() <= acked
        {
            return Vec::new();
        }
        let queued = self.doc.collab.outbox.queued_guest_timestamps(self.doc_uid);
        self.unconfirmed_own_ops(acked)
            .into_iter()
            .filter(|op| !queued.contains(&op.ts))
            .map(|op| op.as_ref().clone())
            .collect()
    }

    /// Send those cells again from where the move put them. The ones it removed or replaced are
    /// kept as conflict drafts. Call it after the move was acknowledged to the host.
    pub(super) fn resend_overtaken_cells(&mut self, sent: Vec<sheetcore::sync::Op>) {
        if sent.is_empty() {
            return;
        }
        let mut lost: std::collections::HashMap<u64, sheetcore::sync::Op> =
            sent.into_iter().map(|op| (op.ts, op)).collect();
        let Some(peer) = self.doc.collab.peer.as_ref() else { return };
        let keys: Vec<(usize, u32, u32)> = peer
            .cells
            .values()
            .filter(|op| op.site == peer.site && lost.contains_key(&op.ts))
            .map(|op| (op.sheet, op.row, op.col))
            .collect();
        for op in peer.cells.values() {
            if op.site == peer.site {
                lost.remove(&op.ts);
            }
        }
        if !keys.is_empty() {
            self.enqueue_collab_cell_ops(&keys);
            let clock = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
            self.doc.collab.outbox.require_batch_ack(clock);
            // The save asked for before the move would miss these cells.
            if self.doc.collab.delegated_save_pending.is_some_and(|(uid, _)| uid == self.doc_uid) {
                self.drain_collab_outbox_all();
                if let Some(net) = self.net.as_ref() {
                    self.doc.collab.request_host_save(self.doc_uid, net);
                }
            }
        }
        if !lost.is_empty() {
            let coord = self.current_outbox_coord();
            let count = lost.len();
            for op in lost.values() {
                self.archive_cancelled_offline_op(
                    coord.room_id.clone(),
                    coord.epoch,
                    op,
                    "所在位置已被他人改动".into(),
                );
            }
            self.set_status_warn(format!(
                "他人刚改动了工作表的行列或位置，你刚输入的 {count} 处内容没有保留，可在冲突草稿中查看"
            ));
        }
    }

    pub(crate) fn stash_own_ops_for_rejoin_at(&mut self, coord: cell_shift::OutboxCoord) {
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        let uid = self.doc_uid;
        let acked_ts = self.net.as_ref().map(|n| n.acked_op_ts()).unwrap_or(0);
        let cur_net_room = self.net.as_ref().map(|n| n.connected_room_id()).unwrap_or_default();
        if acked_ts > 0 {
            let same_room_meta = self.doc.collab.rejoin_outbox_meta.as_ref().is_none_or(|meta| {
                meta.doc_uid == uid && meta.coord.matches_room(&cur_net_room)
            });
            if same_room_meta {
                if let Some((owner, ops)) = self.doc.collab.rejoin_outbox.as_mut() {
                    if *owner == uid {
                        ops.retain(|o| o.ts > acked_ts);
                        if ops.is_empty() {
                            self.doc.collab.rejoin_outbox = None;
                            self.doc.collab.rejoin_outbox_meta = None;
                        }
                    }
                }
            }
        }
        let pre_shift_stale_ts = self.doc.collab.shift_intro.pre_shift_stale_ts;
        // A live shift has already isolated the conflicting queue entries.
        // The surviving, never-submitted cells are valid in the new epoch.
        let unsent = self.doc.collab.outbox.queued_guest_timestamps(uid);
        let mut stale_pre_shift_ops: Vec<sheetcore::sync::Op> = Vec::new();
        let mut mine: Vec<sheetcore::sync::Op> = Vec::new();
        for op in self.unconfirmed_own_ops(acked_ts) {
            if pre_shift_stale_ts > 0 && op.ts <= pre_shift_stale_ts && !unsent.contains(&op.ts) {
                stale_pre_shift_ops.push(op.as_ref().clone());
                continue;
            }
            mine.push(op.as_ref().clone());
        }
        if !stale_pre_shift_ops.is_empty() {
            let stale_room = if coord.room_id.is_empty() {
                cur_net_room.clone()
            } else {
                coord.room_id.clone()
            };
            let stale_epoch = net::CoordEpoch {
                struct_rev: coord.epoch.struct_rev,
                shift_seq: self.doc.collab.shift_intro.pre_shift_seq,
            };
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc.collab.shift_intro
                .pending_cancelled_edits
                .saturating_add(stale_pre_shift_ops.len());
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
            for op in &stale_pre_shift_ops {
                self.archive_cancelled_offline_op(
                    stale_room.clone(),
                    stale_epoch,
                    op,
                    "工作表坐标已改变".into(),
                );
            }
        }
        if mine.is_empty() {
            return;
        }
        let existing_compatible = self
            .doc.collab.rejoin_outbox_meta
            .as_ref()
            .is_some_and(|meta| meta.doc_uid == uid && meta.coord == coord);
        if !existing_compatible {
            let old_room = self
                .doc.collab.rejoin_outbox_meta
                .as_ref()
                .map(|m| m.coord.room_id.clone())
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| cur_net_room.clone());
            let old_epoch = self
                .doc.collab.rejoin_outbox_meta
                .as_ref()
                .map(|m| m.coord.epoch)
                .unwrap_or_default();
            let old_reason = if !old_room.is_empty()
                && !coord.room_id.is_empty()
                && old_room != coord.room_id
            {
                "协作会话已切换".to_string()
            } else {
                "工作表坐标已改变".to_string()
            };
            if let Some((owner, old_ops)) = self.doc.collab.rejoin_outbox.take() {
                if owner == uid && !old_ops.is_empty() {
                    self.doc.collab.shift_intro.pending_cancelled_edits = self
                        .doc.collab.shift_intro
                        .pending_cancelled_edits
                        .saturating_add(old_ops.len());
                    self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
                    for op in &old_ops {
                        self.archive_cancelled_offline_op(
                            old_room.clone(),
                            old_epoch,
                            op,
                            old_reason.clone(),
                        );
                    }
                }
            }
            self.doc.collab.rejoin_outbox_meta = None;
        }
        match self.doc.collab.rejoin_outbox.as_mut() {
            Some((owner, ops)) if *owner == uid => {
                // O(M log M) BTreeMap 去重合并，消除断线期间数万格编辑触发的 O(M²) 线性查找卡死
                let mut by_key: std::collections::BTreeMap<
                    (usize, u32, u32),
                    sheetcore::sync::Op,
                > = std::mem::take(ops)
                    .into_iter()
                    .map(|o| ((o.sheet, o.row, o.col), o))
                    .collect();
                for op in mine {
                    let key = (op.sheet, op.row, op.col);
                    match by_key.get_mut(&key) {
                        Some(cur) if (cur.ts, cur.site) >= (op.ts, op.site) => {}
                        Some(cur) => *cur = op,
                        None => {
                            by_key.insert(key, op);
                        }
                    }
                }
                *ops = by_key.into_values().collect();
            }
            _ => {
                let mut by_key: std::collections::BTreeMap<
                    (usize, u32, u32),
                    sheetcore::sync::Op,
                > = std::collections::BTreeMap::new();
                for op in mine {
                    let key = (op.sheet, op.row, op.col);
                    match by_key.get_mut(&key) {
                        Some(cur) if (cur.ts, cur.site) >= (op.ts, op.site) => {}
                        Some(cur) => *cur = op,
                        None => {
                            by_key.insert(key, op);
                        }
                    }
                }
                self.doc.collab.rejoin_outbox = Some((uid, by_key.into_values().collect()));
            }
        }
        // Deduplication above orders by address. Restore Lamport order before
        // chunked replay, otherwise the first ACK can cover a not-yet-sent chunk.
        if let Some((_, ops)) = self.doc.collab.rejoin_outbox.as_mut() {
            ops.sort_unstable_by_key(|op| op.ts);
        }
        if self
            .doc.collab.rejoin_outbox_meta
            .as_ref()
            .is_none_or(|meta| meta.doc_uid != uid || meta.coord != coord)
        {
            self.doc.collab.rejoin_outbox_meta = Some(cell_shift::RejoinOutboxMeta {
                doc_uid: uid,
                coord,
            });
        }
    }

    /// 主持人端按工作表保护规则拦截来自远端访客的受限 `SheetMetaOp` 并回滚，返回 `true` 表示已拦截。
    fn reject_protected_remote_sheet_meta(
        &mut self,
        site: u32,
        sheet: usize,
        kind: &sheetcore::sync::SheetMetaKind,
        snapshot: bool,
        hosting: bool,
    ) -> bool {
        use sheetcore::protection::ProtOp;
        use sheetcore::sync::SheetMetaKind;
        let is_remote_guest = hosting
            && !snapshot
            && site != 0
            && self.net.as_ref().is_some_and(|n| site != n.site);
        if !is_remote_guest {
            return false;
        }
        let Some(prot) = self
            .wb
            .sheets
            .get(sheet)
            .and_then(|s| s.protection.as_ref())
            .filter(|p| p.sheet)
            .cloned()
        else {
            return false;
        };
        match kind {
            SheetMetaKind::ColWidths(items) if !prot.can(ProtOp::FormatColumns) => {
                let revert: Vec<(u32, f32)> = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| items.iter().map(|&(c, _)| (c, sh.cols.size(c))).collect())
                    .unwrap_or_default();
                if !revert.is_empty() {
                    self.send_ordered_sheet_meta(sheet, SheetMetaKind::ColWidths(revert));
                }
                self.set_status_warn("已拦截访客对受保护工作表列宽的修改并通知回滚");
                true
            }
            SheetMetaKind::HiddenCols(items) if !prot.can(ProtOp::FormatColumns) => {
                let revert: Vec<(u32, bool)> = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| {
                        items
                            .iter()
                            .map(|&(c, _)| (c, sh.hidden_cols.contains(&c)))
                            .collect()
                    })
                    .unwrap_or_default();
                if !revert.is_empty() {
                    self.send_ordered_sheet_meta(sheet, SheetMetaKind::HiddenCols(revert));
                }
                self.set_status_warn("已拦截访客对受保护工作表隐藏列的修改并通知回滚");
                true
            }
            SheetMetaKind::RowHeights(items) if !prot.can(ProtOp::FormatRows) => {
                let revert: Vec<(u32, f32, bool)> = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| {
                        items
                            .iter()
                            .map(|&(r, _)| (r, sh.rows.size(r), sh.auto_row_heights.contains(&r)))
                            .collect()
                    })
                    .unwrap_or_default();
                if !revert.is_empty() {
                    self.send_ordered_sheet_meta(sheet, SheetMetaKind::RowHeightsAuto(revert));
                }
                self.set_status_warn("已拦截访客对受保护工作表行高的修改并通知回滚");
                true
            }
            SheetMetaKind::RowHeightsAuto(items) if !prot.can(ProtOp::FormatRows) => {
                let revert: Vec<(u32, f32, bool)> = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| {
                        items
                            .iter()
                            .map(|&(r, _, _)| (r, sh.rows.size(r), sh.auto_row_heights.contains(&r)))
                            .collect()
                    })
                    .unwrap_or_default();
                if !revert.is_empty() {
                    self.send_ordered_sheet_meta(sheet, SheetMetaKind::RowHeightsAuto(revert));
                }
                self.set_status_warn("已拦截访客对受保护工作表行高的修改并通知回滚");
                true
            }
            SheetMetaKind::HiddenRows(items) if !prot.can(ProtOp::FormatRows) => {
                let revert: Vec<(u32, bool)> = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| {
                        items
                            .iter()
                            .map(|&(r, _)| (r, sh.hidden_rows_user.contains(&r)))
                            .collect()
                    })
                    .unwrap_or_default();
                if !revert.is_empty() {
                    self.send_ordered_sheet_meta(sheet, SheetMetaKind::HiddenRows(revert));
                }
                self.set_status_warn("已拦截访客对受保护工作表隐藏行的修改并通知回滚");
                true
            }
            SheetMetaKind::Note { row, col, .. }
            | SheetMetaKind::Thread { row, col, .. }
            | SheetMetaKind::ThreadChange { row, col, .. }
            | SheetMetaKind::ThreadReply { row, col, .. }
            | SheetMetaKind::ThreadResolve { row, col, .. }
                if !prot.can(ProtOp::EditObjects) =>
            {
                let (r, c) = (*row, *col);
                let k = sheetcore::CellRef::new(r, c);
                let (cur_thread, cur_note) = self
                    .wb
                    .sheets
                    .get(sheet)
                    .map(|sh| (sh.threads.get(&k).cloned(), sh.notes.get(&k).cloned()))
                    .unwrap_or((None, None));
                if let Some(tc) = cur_thread {
                    self.send_ordered_sheet_meta(
                        sheet,
                        SheetMetaKind::Thread {
                            row: r,
                            col: c,
                            thread: Some(tc),
                        },
                    );
                } else if let Some(note) = cur_note {
                    self.send_ordered_sheet_meta(
                        sheet,
                        SheetMetaKind::Thread {
                            row: r,
                            col: c,
                            thread: None,
                        },
                    );
                    self.send_ordered_sheet_meta(
                        sheet,
                        SheetMetaKind::Note {
                            row: r,
                            col: c,
                            text: Some(note.text),
                            author: note.author,
                        },
                    );
                } else {
                    self.send_ordered_sheet_meta(
                        sheet,
                        SheetMetaKind::Thread {
                            row: r,
                            col: c,
                            thread: None,
                        },
                    );
                    self.send_ordered_sheet_meta(
                        sheet,
                        SheetMetaKind::Note {
                            row: r,
                            col: c,
                            text: None,
                            author: String::new(),
                        },
                    );
                }
                self.set_status_warn("已拦截访客对受保护工作表批注的修改并通知回滚");
                true
            }
            SheetMetaKind::Hyperlink { row, col, target, .. }
                if (target.is_some() && !prot.can(ProtOp::InsertHyperlinks))
                    || self.cell_locked_for_site(site, sheet, *row, *col) =>
            {
                let (r, c) = (*row, *col);
                let (cur_target, cur_tooltip) = self
                    .wb
                    .sheets
                    .get(sheet)
                    .and_then(|sh| sh.hyperlinks.get(&(r, c)))
                    .map(|link| {
                        let t = if !link.location.is_empty() {
                            if link.location.starts_with('#') {
                                link.location.clone()
                            } else {
                                format!("#{}", link.location)
                            }
                        } else {
                            link.target.clone()
                        };
                        (Some(t), link.tooltip.clone())
                    })
                    .unwrap_or((None, String::new()));
                self.send_ordered_sheet_meta(
                    sheet,
                    SheetMetaKind::Hyperlink {
                        row: r,
                        col: c,
                        target: cur_target,
                        tooltip: cur_tooltip,
                    },
                );
                self.set_status_warn("已拦截访客对受保护工作表超链接的修改并通知回滚");
                true
            }
            SheetMetaKind::AutoFilter { .. } if !prot.can(ProtOp::AutoFilter) => {
                let cur_range = self
                    .wb
                    .sheets
                    .get(sheet)
                    .and_then(|sh| sh.filter.as_ref().map(|f| f.range));
                self.send_ordered_sheet_meta(
                    sheet,
                    SheetMetaKind::AutoFilter { range: cur_range },
                );
                self.set_status_warn("已拦截访客对受保护工作表自动筛选的修改并通知回滚");
                true
            }
            _ => false,
        }
    }

    /// 处理收到的远端 `SheetMetaOp`：先执行主持人保护校验，再落库并在当前活动表被隐藏时自动切换至可见表。
    pub(crate) fn handle_remote_sheet_meta(
        &mut self,
        site: u32,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
        snapshot: bool,
        hosting: bool,
        shared_cells_only: bool,
    ) {
        if self.reject_protected_remote_sheet_meta(site, sheet, &kind, snapshot, hosting) {
            return;
        }
        if hosting
            && !snapshot
            && matches!(kind, sheetcore::sync::SheetMetaKind::Freeze(_))
            && self.net.as_ref().is_some_and(|n| site != n.site)
            && self.wb.protection.as_ref().is_some_and(|p| p.lock_windows)
        {
            if let Some(cur) = self.wb.sheets.get(sheet).map(|sh| sh.freeze) {
                self.send_ordered_sheet_meta(sheet, sheetcore::sync::SheetMetaKind::Freeze(cur));
            }
            self.set_status_warn("已拦截访客对受保护工作簿窗口冻结窗格的修改并通知回滚");
            return;
        }
        let is_vis_change = matches!(
            kind,
            sheetcore::sync::SheetMetaKind::SheetTab(sheetcore::sync::SheetTabSync::Visibility { .. })
        );
        self.apply_remote_sheet_meta(sheet, kind, snapshot, hosting, shared_cells_only);
        if is_vis_change {
            let edit_on_hidden = self.editing.is_some()
                && self
                    .wb
                    .sheets
                    .get(self.editor.edit_sheet.unwrap_or(self.sheet_idx))
                    .is_some_and(|s| s.is_hidden());
            if edit_on_hidden {
                self.cancel_edit();
            }
            if self.wb.sheets.get(self.sheet_idx).is_some_and(|s| s.is_hidden()) {
                if let Some(next) = self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .position(|(k, s)| k != self.sheet_idx && !s.is_hidden())
                {
                    self.load_sheet_view(next);
                }
            }
        }
    }

    /// 应用远端同步的工作表高频元数据变更（列宽/行高/隐藏/冻结/批注/超链接/筛选/标签）
    pub(crate) fn apply_remote_sheet_meta(
        &mut self,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
        snapshot: bool,
        hosting: bool,
        shared_cells_only: bool,
    ) {
        use sheetcore::sync::{SheetMetaKind, SheetTabSync};
        let layout_ok_before = self
            .wb
            .sheets
            .get(sheet)
            .is_some_and(|sh| !sh.layout_dirty || self.sheet_layout_is_synced(sh));
        let (notes_ok_before, _, hyperlinks_ok_before) = self
            .wb
            .sheets
            .get(sheet)
            .map(|sh| {
                crate::collab_session::sheet_record_metadata_covered(
                    self.doc_uid,
                    sh,
                    &self.doc.collab,
                )
            })
            .unwrap_or((false, false, false));
        let mut layout_synced = false;
        let mut notes_synced = false;
        let mut hyperlinks_synced = false;
        let mut changed = false;
        let mut remote_filter_anchor = (sheet == self.sheet_idx
            && matches!(
                &kind,
                SheetMetaKind::TableFilter { .. }
                    | SheetMetaKind::SheetFilter { .. }
                    | SheetMetaKind::AutoFilter { .. }
            ))
        .then(|| {
            let range_hint = match &kind {
                SheetMetaKind::TableFilter { range, .. } => Some(*range),
                SheetMetaKind::SheetFilter { before, after, .. } => {
                    after.as_deref().or(before.as_deref()).map(|f| f.range())
                }
                SheetMetaKind::AutoFilter { range } => *range,
                _ => None,
            };
            (
                crate::structural_ops::capture_filter_viewport_anchor(self, range_hint),
                range_hint,
            )
        });
        match kind {
            SheetMetaKind::ColWidths(items) => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    sh.cols.set_many(items);
                    sh.layout_dirty = true;
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::RowHeights(items) => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    for &(r, _) in &items {
                        sh.auto_row_heights.remove(&r);
                    }
                    sh.rows.set_many(items);
                    sh.bump_display_style_revision();
                    sh.layout_dirty = true;
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::RowHeightsAuto(items) => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let heights: Vec<(u32, f32)> = items.iter().map(|&(r, h, _)| (r, h)).collect();
                    sh.rows.set_many(heights);
                    for (r, _, is_auto) in items {
                        if is_auto && sh.rows.custom_size_at(r).is_some() {
                            sh.auto_row_heights.insert(r);
                        } else {
                            sh.auto_row_heights.remove(&r);
                        }
                    }
                    sh.bump_display_style_revision();
                    sh.layout_dirty = true;
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::HiddenRows(items) => {
                let mut vis_changed = false;
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    for (r, hide) in items {
                        if hide {
                            vis_changed |= sh.hidden_rows_user.insert(r);
                        } else {
                            vis_changed |= sh.hidden_rows_user.remove(&r);
                        }
                    }
                    sh.layout_dirty = true;
                    layout_synced = true;
                    changed = true;
                }
                if vis_changed && !snapshot {
                    self.mark_sheet_layout_synced(sheet, layout_ok_before);
                    let scope = self.visibility_scope_for_sheet(sheet);
                    self.finish_post_mutation_effects(&scope, false, true, false, None);
                    if !hosting && shared_cells_only {
                        self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                    }
                    return;
                }
            }
            SheetMetaKind::HiddenCols(items) => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    for (c, hide) in items {
                        if hide {
                            sh.hidden_cols.insert(c);
                        } else {
                            sh.hidden_cols.remove(&c);
                        }
                    }
                    sh.layout_dirty = true;
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::Freeze(f) => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    sh.freeze = f;
                    sh.freeze_dirty = true;
                    changed = true;
                }
                if changed {
                    self.mark_peer_eq_meta_synced(
                        sheet,
                        &SheetMetaKind::Freeze(f),
                        layout_ok_before,
                    );
                }
            }
            SheetMetaKind::Note { row, col, text, author } => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let k = sheetcore::CellRef::new(row, col);
                    if let Some(t) = text {
                        sh.notes.insert(
                            k,
                            sheetcore::notes::Note {
                                r: row,
                                c: col,
                                author,
                                text: t,
                            },
                        );
                    } else {
                        sh.notes.remove(&k);
                        if sh.threads.remove(&k).is_some() {
                            sh.threads_dirty = true;
                        }
                    }
                    sh.notes_dirty = true;
                    changed = true;
                }
                if changed {
                    notes_synced = true;
                }
            }
            SheetMetaKind::Thread { row, col, thread } => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let k = sheetcore::CellRef::new(row, col);
                    match thread {
                        Some(mut tc) => {
                            tc.r = row;
                            tc.c = col;
                            let summary = sheetcore::notes::Note {
                                r: row,
                                c: col,
                                text: tc.summary_text(),
                                author: tc.root_author().to_string(),
                            };
                            sh.threads.insert(k, tc);
                            sh.notes.insert(k, summary);
                            sh.notes_dirty = true;
                        }
                        None => {
                            sh.threads.remove(&k);
                        }
                    }
                    sh.threads_dirty = true;
                    changed = true;
                }
                if changed {
                    notes_synced = true;
                }
            }
            SheetMetaKind::ThreadChange { row, col, after, legacy_note, .. } => {
                // The host emits this form to restore a traditional note or remove a thread
                // atomically. A live thread is broadcast as an authoritative Thread snapshot.
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let key = sheetcore::CellRef::new(row, col);
                    if let Some(tc) = after {
                        sh.notes.insert(key, tc.summary_note());
                        sh.threads.insert(key, *tc);
                    } else {
                        sh.threads.remove(&key);
                        if let Some(note) = legacy_note { sh.notes.insert(key, *note); } else { sh.notes.remove(&key); }
                    }
                    sh.notes_dirty = true;
                    sh.threads_dirty = true;
                    changed = true;
                }
                if changed {
                    notes_synced = true;
                }
            }
            SheetMetaKind::ThreadReply { row, col, seed_root, entry } => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let k = sheetcore::CellRef::new(row, col);
                    let tc = sh.threads.entry(k).or_insert_with(|| {
                        let mut entries = Vec::new();
                        if let Some(root) = seed_root {
                            if root.id != entry.id {
                                entries.push(*root);
                            }
                        }
                        sheetcore::notes::ThreadedComment {
                            r: row,
                            c: col,
                            resolved: false,
                            entries,
                        }
                    });
                    if !tc.entries.iter().any(|e| e.id == entry.id)
                        && tc.entries.len() < sheetcore::sync::MAX_THREAD_ENTRIES
                    {
                        tc.entries.push(*entry);
                    }
                    let summary = sheetcore::notes::Note {
                        r: row,
                        c: col,
                        text: tc.summary_text(),
                        author: tc.root_author().to_string(),
                    };
                    sh.notes.insert(k, summary);
                    sh.notes_dirty = true;
                    sh.threads_dirty = true;
                    changed = true;
                }
                if changed {
                    notes_synced = true;
                }
            }
            SheetMetaKind::ThreadResolve { row, col, seed_root, resolved } => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    let k = sheetcore::CellRef::new(row, col);
                    if let Some(tc) = sh.threads.get_mut(&k) {
                        tc.resolved = resolved;
                    } else if let Some(root) = seed_root {
                        sh.threads.insert(
                            k,
                            sheetcore::notes::ThreadedComment {
                                r: row,
                                c: col,
                                resolved,
                                entries: vec![*root],
                            },
                        );
                    }
                    if let Some(tc) = sh.threads.get(&k) {
                        let summary = sheetcore::notes::Note {
                            r: row,
                            c: col,
                            text: tc.summary_text(),
                            author: tc.root_author().to_string(),
                        };
                        sh.notes.insert(k, summary);
                        sh.notes_dirty = true;
                        sh.threads_dirty = true;
                        changed = true;
                    }
                }
                if changed {
                    notes_synced = true;
                }
            }
            SheetMetaKind::Hyperlink { row, col, target, tooltip } => {
                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                    if let Some(t) = target {
                        let link = sheetcore::hyperlinks::Hyperlink::retarget(
                            sh.hyperlinks.get(&(row, col)), &t, tooltip,
                        );
                        sh.hyperlinks.insert((row, col), link);
                    } else {
                        sh.hyperlinks.remove(&(row, col));
                    }
                    sh.hyperlinks_dirty = true;
                    changed = true;
                }
                if changed {
                    hyperlinks_synced = true;
                }
            }
            SheetMetaKind::TableFilter { name, range, after, visibility, .. } => {
                if let Some(vis_changed) = self.wb.apply_table_filter_with_visibility(
                    sheet, &name, range, after.as_deref(), visibility,
                ) {
                    self.mark_table_filter_synced(sheet, &name, range);
                    if let Some((anchor, range_hint)) = remote_filter_anchor.take() {
                        crate::structural_ops::reanchor_viewport_after_filter_change(
                            self,
                            anchor,
                            range_hint,
                        );
                    }
                    if vis_changed && !snapshot {
                        self.mark_sheet_layout_synced(sheet, layout_ok_before);
                        let scope = self.visibility_scope_for_sheet(sheet);
                        self.finish_post_mutation_effects(&scope, false, true, false, None);
                        if !hosting && shared_cells_only {
                            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                        }
                        return;
                    }
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::SheetFilter { after, after_hidden, after_adv, .. } => {
                if let Some(vis_changed) = self.wb.apply_sheet_filter_wire(
                    sheet,
                    after.as_deref(),
                    after_hidden.as_deref(),
                    after_adv,
                ) {
                    self.mark_sheet_filter_synced(sheet);
                    if let Some((anchor, range_hint)) = remote_filter_anchor.take() {
                        crate::structural_ops::reanchor_viewport_after_filter_change(
                            self,
                            anchor,
                            range_hint,
                        );
                    }
                    if vis_changed && !snapshot {
                        let scope = self.visibility_scope_for_sheet(sheet);
                        self.finish_post_mutation_effects(&scope, false, true, false, None);
                        if !hosting && shared_cells_only {
                            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                        }
                        return;
                    }
                    changed = true;
                }
            }
            SheetMetaKind::AutoFilter { range } => {
                if let Some(vis_changed) = self.wb.apply_legacy_autofilter_wire(sheet, range) {
                    self.mark_sheet_filter_synced(sheet);
                    if let Some((anchor, range_hint)) = remote_filter_anchor.take() {
                        crate::structural_ops::reanchor_viewport_after_filter_change(
                            self,
                            anchor,
                            range_hint,
                        );
                    }
                    if vis_changed && !snapshot {
                        self.mark_sheet_layout_synced(sheet, layout_ok_before);
                        let scope = self.visibility_scope_for_sheet(sheet);
                        self.finish_post_mutation_effects(&scope, false, true, false, None);
                        if !hosting && shared_cells_only {
                            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                        }
                        return;
                    }
                    layout_synced = true;
                    changed = true;
                }
            }
            SheetMetaKind::SheetTab(tab) => match tab {
                SheetTabSync::Add { name } => {
                    let idx = self.wb.sheets.len();
                    changed = sheetcore::sheet_ops::insert_sheet(
                        &mut self.wb,
                        idx,
                        sheetcore::model::Sheet::new_blank(&name),
                    );
                }
                SheetTabSync::Rename { index, name } => {
                    changed = sheetcore::sheet_ops::rename_sheet(&mut self.wb, index, &name);
                }
                SheetTabSync::Delete { index } => {
                    changed = sheetcore::sheet_ops::delete_sheet(&mut self.wb, index);
                    self.sheet_idx = self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
                }
                SheetTabSync::Move { from, to } => {
                    changed = sheetcore::sheet_ops::reorder_sheet(&mut self.wb, from, to);
                }
                SheetTabSync::Visibility { name, hidden, very_hidden } => {
                    let vis_pre = self
                        .wb
                        .sheets
                        .iter()
                        .position(|s| s.name == name)
                        .map(|idx| {
                            (
                                idx,
                                crate::collab_session::sheet_visibility_covered(
                                    self.doc_uid,
                                    &self.wb.sheets[idx],
                                    &self.doc.collab,
                                ),
                            )
                        });
                    if let Some(sh) = self.wb.sheets.iter_mut().find(|s| s.name == name) {
                        let vis = if very_hidden {
                            sheetcore::model::SheetVisibility::VeryHidden
                        } else if hidden {
                            sheetcore::model::SheetVisibility::Hidden
                        } else {
                            sheetcore::model::SheetVisibility::Visible
                        };
                        sh.set_visibility(vis);
                        changed = true;
                    }
                    if changed
                        && let Some((idx, vis_ok_before)) = vis_pre
                        && let Some(sh) = self.wb.sheets.get(idx)
                    {
                        crate::collab_session::mark_sheet_visibility_synced(
                            self.doc_uid,
                            sh,
                            &mut self.doc.collab,
                            vis_ok_before,
                        );
                    }
                }
            },
            kind @ (SheetMetaKind::PageSetup { .. }
            | SheetMetaKind::Outline { .. }
            | SheetMetaKind::Sparklines { .. }
            | SheetMetaKind::TabColor { .. }
            | SheetMetaKind::Scenarios { .. }
            | SheetMetaKind::IgnoredErrors(_)
            | SheetMetaKind::SheetView { .. }
            | SheetMetaKind::SheetProtection { .. }
            | SheetMetaKind::WorkbookProtection { .. }
            | SheetMetaKind::ClearOpenPassword { .. }
            | SheetMetaKind::CalcSettings { .. }
            | SheetMetaKind::ExternalLinks { .. }
            | SheetMetaKind::ExternalSources { .. }
            | SheetMetaKind::LegacyArrays { .. }) => {
                let (meta_changed, needs_recalc) = self.wb.apply_remote_peer_eq_meta(sheet, &kind);
                if matches!(kind, SheetMetaKind::SheetProtection { .. }) {
                    if let Some(identity) = self.wb.sheets.get(sheet).map(|sh| sh.identity) {
                        self.doc
                            .analysis
                            .range_grants
                            .retain(|(doc, sid, _)| (*doc, *sid) != (self.doc_uid, identity));
                        self.doc
                            .collab
                            .peer_range_grants
                            .retain(|&(_, sid), _| sid != identity);
                    }
                }
                if let SheetMetaKind::SheetView {
                    show_gridlines,
                    show_headings,
                } = &kind
                {
                    if sheet == self.sheet_idx {
                        self.doc.view.show_gridlines = *show_gridlines;
                        self.doc.view.show_headings = *show_headings;
                    }
                }
                if let SheetMetaKind::CalcSettings { after, .. } = &kind {
                    self.doc.calc.manual_calc = after.calc_manual;
                }
                if matches!(kind, SheetMetaKind::Outline { .. })
                    && self.wb.sheets.get(sheet).is_some_and(|sh| sh.layout_dirty)
                {
                    layout_synced = true;
                }
                self.mark_peer_eq_meta_synced(sheet, &kind, layout_ok_before);
                if meta_changed {
                    if needs_recalc && !snapshot {
                        if layout_synced {
                            self.mark_sheet_layout_synced(sheet, layout_ok_before);
                        }
                        self.finish_post_mutation_effects(
                            &sheetcore::tx::RecalcScope::Full,
                            true,
                            true,
                            false,
                            None,
                        );
                        if !hosting && shared_cells_only {
                            self.doc.collab.shared_cell_generation =
                                Some((self.doc_uid, self.doc_gen));
                        }
                        return;
                    }
                    changed = true;
                }
            }
        }
        if let Some((anchor, range_hint)) = remote_filter_anchor {
            crate::structural_ops::reanchor_viewport_after_filter_change(
                self,
                anchor,
                range_hint,
            );
        }
        if changed {
            if layout_synced {
                self.mark_sheet_layout_synced(sheet, layout_ok_before);
            }
            if notes_synced
                && let Some(sh) = self.wb.sheets.get(sheet)
            {
                crate::collab_session::mark_sheet_notes_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    notes_ok_before,
                );
            }
            if hyperlinks_synced
                && let Some(sh) = self.wb.sheets.get(sheet)
            {
                crate::collab_session::mark_sheet_hyperlinks_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    hyperlinks_ok_before,
                );
            }
            if !snapshot {
                self.wb.dirty = true;
            }
            self.doc_gen = self.doc_gen.wrapping_add(1);
            if !hosting && shared_cells_only {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
        }
    }

    /// Renumber the queued offline edits from the sheets in `from` to those in `to`. An edit whose
    /// sheet is `missing` or gone never moves to another sheet. With `keep` it becomes a draft.
    /// Returns how many edits lost their sheet.
    pub(crate) fn renumber_queued_edits(
        &mut self,
        from: &[String],
        to: &[String],
        missing: &[String],
        keep: bool,
    ) -> usize {
        let uid = self.doc_uid;
        let map: Vec<Option<usize>> = from
            .iter()
            .map(|name| {
                (!missing.contains(name)).then(|| to.iter().position(|n| n == name)).flatten()
            })
            .collect();
        if map.iter().enumerate().all(|(i, at)| *at == Some(i)) {
            return 0;
        }
        let place = |sheet: usize| map.get(sheet).copied().flatten();
        // Another member may have created an unrelated sheet with exactly the same name.
        // Match formula references, not text literals or external workbook qualifiers.
        let lost_reference = |op: &sheetcore::sync::Op| {
            keep && op.formula.as_deref().is_some_and(|formula| {
                formula.contains('!') && from.iter().zip(&map).any(|(name, at)| {
                    at.is_none() && sheetcore::refs::rewrite_sheet(formula, name, None) != formula
                })
            })
        };
        let name = |sheet: usize| {
            from.get(sheet).cloned().unwrap_or_else(|| format!("Sheet{}", sheet + 1))
        };
        const REASON: &str = "所在工作表没有加入共享工作簿";
        let mut lost = 0;
        let ops_coord =
            self.doc.collab.rejoin_outbox_meta.as_ref().map(|m| m.coord.clone()).unwrap_or_default();
        if let Some((owner, ops)) = self.doc.collab.rejoin_outbox.take() {
            if owner != uid {
                self.doc.collab.rejoin_outbox = Some((owner, ops));
            } else {
                let mut kept = Vec::with_capacity(ops.len());
                for mut op in ops {
                    let lost_source = lost_reference(&op);
                    if let Some(at) = place(op.sheet).filter(|_| !lost_source) {
                        op.sheet = at;
                        kept.push(op);
                    } else if keep {
                        lost += 1;
                        let reason = if lost_source { "公式引用的工作表没有加入共享工作簿" } else { REASON };
                        self.archive_offline_op_on(
                            name(op.sheet), ops_coord.room_id.clone(), ops_coord.epoch, &op, reason.into(),
                        );
                    }
                }
                if kept.is_empty() {
                    self.doc.collab.rejoin_outbox_meta = None;
                } else {
                    self.doc.collab.rejoin_outbox = Some((uid, kept));
                }
            }
        }
        let draft = |coord: &cell_shift::OutboxCoord, sheet: usize, (row, col): (u32, u32)| {
            cell_shift::CancelledOfflineDraft {
                room_id: coord.room_id.clone(),
                coord_epoch: coord.epoch,
                sheet,
                sheet_name: name(sheet),
                row,
                col,
                value: cell_shift::CancelledDraftValue::Unchanged,
                style_changed: false,
                merge_rect: None,
                merge_on: None,
                reason: REASON.into(),
            }
        };
        for mut entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
            if entry.doc_uid == uid {
                let Some(at) = place(entry.sheet) else {
                    for &(r, c, ..) in entry.items.iter().filter(|_| keep) {
                        lost += 1;
                        self.push_cancelled_offline_draft(cell_shift::CancelledOfflineDraft {
                            style_changed: true,
                            ..draft(&entry.coord, entry.sheet, (r, c))
                        });
                    }
                    continue;
                };
                entry.sheet = at;
            }
            self.doc.collab.rejoin_style_outbox.push(entry);
        }
        for mut entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
            if entry.doc_uid == uid {
                let Some(at) = place(entry.sheet) else {
                    if keep {
                        lost += 1;
                        self.push_cancelled_offline_draft(cell_shift::CancelledOfflineDraft {
                            merge_rect: Some(entry.rect),
                            merge_on: Some(entry.on),
                            ..draft(&entry.coord, entry.sheet, (entry.rect.0, entry.rect.1))
                        });
                    }
                    continue;
                };
                entry.sheet = at;
            }
            self.doc.collab.rejoin_merge_outbox.push(entry);
        }
        for (owner, coord, sheet, kind) in self.doc.collab.outbox.take_rejoin_meta() {
            let at = if owner == uid { place(sheet) } else { Some(sheet) };
            match at {
                Some(at) => self.doc.collab.outbox.queue_rejoin_meta(owner, coord, at, kind),
                None => lost += usize::from(keep),
            }
        }
        lost
    }

    /// Re-enter the normal replay only after every earlier report change has a result.
    pub(crate) fn release_held_replay(&mut self) {
        if self.doc.collab.shift_intro.held_replay.is_some() {
            self.replay_rejoin_outbox();
        }
    }

    /// 重连快照落定后补发暂存的操作（单元格 + 样式 + 合并）：
    /// - 单元格按「后写者胜」与宿主快照比较，输掉 LWW 的离线编辑归档到冲突草稿并显式告警；
    /// - 样式与合并按重连前基线做 CAS 校验，若断线期间已被他人改写则跳过并归档，不再盲目覆盖。
    pub(crate) fn replay_rejoin_outbox(&mut self) {
        let uid = self.doc_uid;
        if self.net.as_ref().is_none_or(|n| n.hosting) {
            self.clear_doc_rejoin_outboxes();
            return;
        }
        // Only the first pass starts the report chain. When the last reply arrives, resume the
        // same replay with the original acknowledgement and the final sheet layout.
        let (coord, acked_ts, count, reports, restamp) = if let Some(held) =
            self.doc.collab.shift_intro.held_replay.take()
        {
            let names: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let lost = self.renumber_queued_edits(&held.layout, &names, &held.missing, true);
            self.doc.collab.shift_intro.pending_cancelled_edits += lost;
            (held.coord, held.acked_ts, held.reports, Vec::new(), true)
        } else {
            let coord = self.current_outbox_coord();
            let acked_ts = self.net.as_ref().map(|n| n.acked_op_ts()).unwrap_or(0);
            let reports: Vec<_>;
            (reports, self.doc.collab.rejoin_pivot_outbox) =
                std::mem::take(&mut self.doc.collab.rejoin_pivot_outbox)
                    .into_iter()
                    .partition(|entry| entry.doc_uid == uid);
            let count = reports.len();
            if let Some(last) = reports.last()
                && reports.iter().any(|entry| entry.patch.changes_sheets())
            {
                // The queued edits are numbered by the sheets these reports bring along.
                self.doc.collab.shift_intro.held_replay = Some(cell_shift::HeldReplay {
                    layout: last.after_sheet_names.clone(),
                    missing: reports
                        .iter()
                        .flat_map(|entry| entry.patch.inserted_sheets.iter().map(|s| s.name.clone()))
                        .collect(),
                    coord,
                    acked_ts,
                    reports: count,
                });
                self.set_status_info("已重新连上，正在补发断线期间的透视表");
                self.doc.collab.shift_intro.replay_pivot_queue.extend(reports);
                self.pump_next_replay_pivot();
                return;
            }
            (coord, acked_ts, count, reports, false)
        };
        let live = self.net.as_ref().is_some_and(|n| n.is_live()) && !self.doc.collab.room_lost;
        let saved_meta_coord = self
            .doc
            .collab
            .rejoin_outbox_meta
            .take()
            .filter(|m| m.doc_uid == uid)
            .map(|m| m.coord)
            .unwrap_or_else(|| coord.clone());
        let mut replayed_count = count;
        let mut homeless_ops: Vec<sheetcore::sync::Op> = Vec::new();
        let mut lww_lost_ops: Vec<sheetcore::sync::Op> = Vec::new();
        let mut style_conflict_count = 0usize;
        let mut merge_conflict_count = 0usize;
        if let Some((owner, ops)) = self.doc.collab.rejoin_outbox.take() {
            if owner == uid {
                if let Some(my_site) = self.doc.collab.peer.as_ref().map(|p| p.site) {
                    let mut keys = Vec::new();
                    let mut to_send = Vec::new();
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        for mut op in ops {
                            if op.ts <= acked_ts {
                                continue;
                            }
                            if op.sheet >= self.wb.sheets.len() {
                                homeless_ops.push(op);
                                continue;
                            }
                            op.site = my_site;
                            if peer.apply(op.clone()) {
                                if restamp {
                                    peer.clock = peer.clock.saturating_add(1);
                                    op.ts = peer.clock;
                                    peer.apply(op.clone());
                                }
                                keys.push((op.sheet, op.row, op.col));
                                to_send.push(op);
                            } else {
                                let want_cell = sheetcore::model::Cell {
                                    value: sheetcore::model::Value::from(&op.value),
                                    formula: op.formula.clone(),
                                };
                                let already_matches = self.wb.sheets[op.sheet]
                                    .authored_input(op.row, op.col)
                                    .map(|cur| cur.same_input(&want_cell))
                                    .unwrap_or_else(|| want_cell.is_blank());
                                if !already_matches {
                                    lww_lost_ops.push(op);
                                }
                            }
                        }
                    }
                    if !keys.is_empty() {
                        if let Some((_, required)) = &mut self.doc.collab.shift_intro.rejoin_save_clock {
                            *required = (*required).max(to_send.iter().map(|op| op.ts).max().unwrap_or(0));
                        }
                        if let Some(peer) = self.doc.collab.peer.as_ref() {
                            peer.apply_list_to_workbook(&mut self.wb, &keys);
                        }
                        if let Some(net) = self.net.as_ref().filter(|_| live) {
                            for chunk in to_send.chunks(sheetcore::sync::LIVE_OP_BATCH) {
                                self.doc.collab.outbox.note_cells_sent(chunk.last().map_or(0, |op| op.ts));
                                net.broadcast_ops(chunk.to_vec());
                            }
                        }
                        self.fast_recalc_cells(&keys);
                        replayed_count += keys.len();
                    }
                }
            }
        }
        for op in &homeless_ops {
            self.archive_cancelled_offline_op(
                saved_meta_coord.room_id.clone(),
                saved_meta_coord.epoch,
                op,
                "所在工作表已不存在".into(),
            );
        }
        self.doc.collab.shift_intro.pending_cancelled_edits += homeless_ops.len();
        let lww_lost_count = lww_lost_ops.len();
        for op in &lww_lost_ops {
            self.archive_cancelled_offline_op(
                saved_meta_coord.room_id.clone(),
                saved_meta_coord.epoch,
                op,
                "断线期间已被他人更新".into(),
            );
        }
        let style_entries: Vec<_> = {
            let mut keep = Vec::new();
            let mut take = Vec::new();
            for entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
                if entry.doc_uid == uid {
                    take.push(entry);
                } else {
                    keep.push(entry);
                }
            }
            self.doc.collab.rejoin_style_outbox = keep;
            take
        };
        // 按 (sheet, row, col) 合并同一单元格多次离线样式编辑：保留最早改前基线与最终目标样式。
        let mut coalesced_styles: std::collections::BTreeMap<
            (usize, u32, u32),
            (
                cell_shift::OutboxCoord,
                sheetcore::style::CellStyle,
                sheetcore::style::CellStyle,
            ),
        > = std::collections::BTreeMap::new();
        for entry in style_entries {
            if entry.sheet >= self.wb.sheets.len() {
                continue;
            }
            for (r, c, before_st, after_st) in entry.items {
                coalesced_styles
                    .entry((entry.sheet, r, c))
                    .and_modify(|(_, _, last_after)| *last_after = after_st.clone())
                    .or_insert_with(|| (entry.coord.clone(), before_st, after_st));
            }
        }
        let mut style_broadcast_by_sheet: std::collections::BTreeMap<
            usize,
            Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
        > = std::collections::BTreeMap::new();
        let mut style_conflicts_to_archive: Vec<(
            String,
            net::CoordEpoch,
            usize,
            u32,
            u32,
        )> = Vec::new();
        for ((sh, r, c), (entry_coord, before_st, after_st)) in coalesced_styles {
            if sh >= self.wb.sheets.len() || before_st == after_st {
                continue;
            }
            let cur_sid = self.wb.sheets[sh].style_of(r, c);
            let cur_st = self.wb.styles.get(cur_sid);
            if *cur_st == after_st {
                continue;
            }
            if *cur_st == before_st {
                style_broadcast_by_sheet
                    .entry(sh)
                    .or_default()
                    .push((r, c, before_st, after_st));
            } else {
                style_conflict_count += 1;
                let room = if entry_coord.room_id.is_empty() {
                    coord.room_id.clone()
                } else {
                    entry_coord.room_id
                };
                style_conflicts_to_archive.push((room, entry_coord.epoch, sh, r, c));
            }
        }
        let style_items: Vec<_> = style_broadcast_by_sheet.into_iter().collect();
        for (sh, items) in style_items {
            if sh < self.wb.sheets.len() && !items.is_empty() {
                for (r, c, _, st) in &items {
                    let sid = self.wb.styles.intern(st.clone());
                    self.wb.sheet_mut(sh).set_style(*r, *c, sid);
                }
                replayed_count += items.len();
                self.sync_style_edits_with_before(sh, items);
            }
        }
        for (room, epoch, sh, row, col) in style_conflicts_to_archive {
            let sheet_name = self.draft_sheet_name(sh);
            self.push_cancelled_offline_draft(cell_shift::CancelledOfflineDraft {
                room_id: room,
                coord_epoch: epoch,
                sheet: sh,
                sheet_name,
                row,
                col,
                value: cell_shift::CancelledDraftValue::Unchanged,
                style_changed: true,
                merge_rect: None,
                merge_on: None,
                reason: "断线期间已被他人修改样式".into(),
            });
        }
        let merge_entries: Vec<_> = {
            let mut keep = Vec::new();
            let mut take = Vec::new();
            for entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
                if entry.doc_uid == uid {
                    take.push(entry);
                } else {
                    keep.push(entry);
                }
            }
            self.doc.collab.rejoin_merge_outbox = keep;
            take
        };
        // 按 (sheet, rect) 合并同一区域多次离线合并切换：保留最早改前态与最终目标态，跳过净无操作。
        let mut coalesced_merges: std::collections::BTreeMap<
            (usize, (u32, u32, u32, u32)),
            (cell_shift::OutboxCoord, bool, bool),
        > = std::collections::BTreeMap::new();
        for entry in merge_entries {
            if entry.sheet >= self.wb.sheets.len() {
                continue;
            }
            coalesced_merges
                .entry((entry.sheet, entry.rect))
                .and_modify(|(_, _, last_on)| *last_on = entry.on)
                .or_insert_with(|| (entry.coord.clone(), entry.before_present, entry.on));
        }
        let mut simulated_merges: std::collections::HashMap<usize, Vec<(u32, u32, u32, u32)>> =
            std::collections::HashMap::new();
        let mut merge_items: Vec<(usize, (u32, u32, u32, u32), bool)> = Vec::new();
        let mut merge_conflicts_to_archive: Vec<(
            String,
            net::CoordEpoch,
            usize,
            (u32, u32, u32, u32),
            bool,
        )> = Vec::new();
        // 先执行取消合并（on == false），再执行新建合并（on == true），
        // 避免「取消大合并 + 新建子合并」按字典序误判为重叠冲突。
        let mut ordered_merges: Vec<_> = coalesced_merges
            .into_iter()
            .filter(|(_, (_, before_present, on))| before_present != on)
            .collect();
        ordered_merges.sort_by_key(|((sh, rect), (_, _, on))| (*on, *sh, *rect));
        for ((sh, rect), (entry_coord, before_present, on)) in ordered_merges {
            if sh >= self.wb.sheets.len() {
                continue;
            }
            let merges = simulated_merges
                .entry(sh)
                .or_insert_with(|| self.wb.sheets[sh].merges.to_vec());
            let cur_present = merges.contains(&rect);
            if cur_present == on {
                continue;
            }
            let overlaps_other = on
                && merges.iter().any(|&m| {
                    m != rect
                        && m.0 <= rect.2
                        && m.2 >= rect.0
                        && m.1 <= rect.3
                        && m.3 >= rect.1
                });
            if cur_present == before_present && !overlaps_other {
                if on {
                    merges.push(rect);
                } else {
                    merges.retain(|m| *m != rect);
                }
                merge_items.push((sh, rect, on));
            } else {
                merge_conflict_count += 1;
                let room = if entry_coord.room_id.is_empty() {
                    coord.room_id.clone()
                } else {
                    entry_coord.room_id
                };
                merge_conflicts_to_archive.push((room, entry_coord.epoch, sh, rect, on));
            }
        }
        for (sh, rect, on) in merge_items {
            if sh < self.wb.sheets.len() {
                let s = self.wb.sheet_mut(sh);
                if on {
                    if !s.merges.contains(&rect) {
                        s.merges.push(rect);
                    }
                } else {
                    s.merges.retain(|m| *m != rect);
                }
                s.merges_dirty = true;
                self.sync_merge_edit(sh, rect, on);
                replayed_count += 1;
            }
        }
        for (room, epoch, sh, rect, on) in merge_conflicts_to_archive {
            let sheet_name = self.draft_sheet_name(sh);
            self.push_cancelled_offline_draft(cell_shift::CancelledOfflineDraft {
                room_id: room,
                coord_epoch: epoch,
                sheet: sh,
                sheet_name,
                row: rect.0,
                col: rect.1,
                value: cell_shift::CancelledDraftValue::Unchanged,
                style_changed: false,
                merge_rect: Some(rect),
                merge_on: Some(on),
                reason: "断线期间合并区域已被他人修改".into(),
            });
        }
        self.doc.collab.rejoin_style_baseline = None;
        for (owner, before, sheet, kind) in self.doc.collab.outbox.take_rejoin_meta() {
            // Metadata has no general coordinate transform. Never apply it to
            // a different room or across an intervening insert/delete/shift.
            if owner != uid || before != coord || sheet >= self.wb.sheets.len() {
                self.doc.collab.shift_intro.pending_cancelled_edits += 1;
                continue;
            }
            if !live {
                self.apply_remote_sheet_meta(sheet, kind.clone(), false, false, self.only_shared_cell_edits());
                let coord = self.current_outbox_coord();
                self.doc.collab.outbox.queue_rejoin_meta(uid, coord, sheet, kind);
                continue;
            }
            if self.send_ordered_sheet_meta(sheet, kind.clone()) {
                self.apply_remote_sheet_meta(sheet, kind, false, false, self.only_shared_cell_edits());
                replayed_count += 1;
            } else {
                self.doc.collab.shift_intro.pending_cancelled_edits += 1;
            }
        }
        if !reports.is_empty() {
            self.doc.collab.shift_intro.replay_pivot_queue.extend(reports);
            self.pump_next_replay_pivot();
        }
        let conflict_count = lww_lost_count + style_conflict_count + merge_conflict_count;
        if replayed_count > 0 {
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
        }
        if !live {
            return;
        }
        if restamp && self.doc.collab.shift_intro.pending_cancelled_edits > 0 {
            let count = std::mem::take(&mut self.doc.collab.shift_intro.pending_cancelled_edits);
            self.set_status_warn(self.format_cancelled_edits_status(count));
        } else if conflict_count > 0 {
            let msg = if replayed_count > 0 {
                format!(
                    "已重新连上：补发了 {replayed_count} 处断线修改，另有 {conflict_count} 处因他人更新而跳过（已存入本地冲突草稿）"
                )
            } else {
                format!(
                    "已重新连上：断线期间的 {conflict_count} 处修改因他人更新而跳过（已存入本地冲突草稿）"
                )
            };
            self.set_status_warn(msg);
        } else if replayed_count > 0 {
            self.set_status_info(format!("已重新连上，补发了断线期间的 {} 处修改", replayed_count));
        }
    }
}

/// Normalize half-open `[first, end)` sort timestamp intervals into sorted, merged,
/// non-overlapping ranges so `partition_point` lookup is always exact even after
/// out-of-order or overlapping range insertions.
fn normalize_sort_clock_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|&(first, end)| first < end);
    if ranges.len() <= 1 {
        return ranges;
    }
    if !ranges.windows(2).all(|w| w[0].0 <= w[1].0) {
        ranges.sort_unstable_by_key(|&(first, _)| first);
    }
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (first, end) in ranges {
        if let Some(last) = merged.last_mut()
            && first <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((first, end));
        }
    }
    merged
}

#[cfg(test)]
mod m17_sort_range_tests {
    use super::normalize_sort_clock_ranges;

    fn contains_ts(ranges: &[(u64, u64)], ts: u64) -> bool {
        let i = ranges.partition_point(|(first, _)| *first <= ts);
        i > 0 && ts < ranges[i - 1].1
    }

    #[test]
    fn m17_normalize_sort_clock_ranges_handles_unsorted_overlapping_and_inverted_intervals() {
        let raw = vec![
            (500, 510),
            (100, 120),
            (115, 130),
            (130, 140),
            (50, 50),  // empty
            (80, 70),  // inverted
            (505, 508), // nested inside [500, 510)
        ];
        let norm = normalize_sort_clock_ranges(raw);
        assert_eq!(norm, vec![(100, 140), (500, 510)]);
        assert!(!contains_ts(&norm, 99));
        assert!(contains_ts(&norm, 100));
        assert!(contains_ts(&norm, 125));
        assert!(contains_ts(&norm, 139));
        assert!(!contains_ts(&norm, 140));
        assert!(!contains_ts(&norm, 499));
        assert!(contains_ts(&norm, 500));
        assert!(contains_ts(&norm, 509));
        assert!(!contains_ts(&norm, 510));
    }
}
