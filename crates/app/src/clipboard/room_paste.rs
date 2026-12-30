use super::*;
use eframe::egui;
use sheetcore::{
    Workbook, cell_shift_patch::ConditionalPastePatch, sync::CellShiftPhase, tx::RoomTxPatch,
};
use std::sync::Arc;

/// Automatic retries of an edit that lost a race against another member's edit.
const MAX_RACE_RETRIES: u8 = 5;

#[derive(Debug)]
enum State {
    Waiting,
    Submitted,
    Conflict(String),
}
struct PasteBindings {
    tabs: Vec<(usize, u64)>,
    paths: Vec<(usize, std::path::PathBuf)>,
}

pub(crate) struct QueuedPaste {
    id: u64,
    phase: CellShiftPhase,
    doc: u64,
    clipboard_generation: u64,
    preserve_clipboard: bool,
    trimmed_cells: Option<usize>,
    bindings: Option<Box<PasteBindings>>,
    patch: Arc<RoomTxPatch>,
    coord: crate::cell_shift::OutboxCoord,
    state: State,
    race_retries: u8,
    badge: Option<LastPasteState>,
    pub(crate) local_image_redo: Option<u64>,
    local_step: Option<LocalStep>,
    ai_undo: Option<(usize, u64)>,
    /// The AI was already told this edit could not be confirmed: never resubmit it later.
    abandoned: bool,
}

/// A step of the local history that the room is asked to replay.
struct LocalStep {
    entry: u64,
    redo: bool,
    status: String,
}

impl QueuedPaste {
    pub(crate) fn stages_source(&self, index: usize) -> bool {
        matches!(&*self.patch, RoomTxPatch::ConditionalPaste(p) if p.changes_source(index))
    }
}

#[cfg(test)]
impl QueuedPaste {
    pub(crate) fn test_state(&self) -> String {
        format!("{:?} {:?}", self.state, self.coord)
    }
}

impl SheetApp {
    pub(crate) fn tab_has_queued_edits(&self, idx: usize) -> bool {
        match &self.workspace.tabs[idx] {
            crate::TabSlot::Active => !self.doc.collab.shift_intro.conditional_queue.is_empty(),
            crate::TabSlot::Parked(doc) => !doc.state.collab.shift_intro.conditional_queue.is_empty(),
        }
    }
    pub(crate) fn reset_room_tracking(&mut self) {
        let mut queue = std::mem::take(&mut self.doc.collab.shift_intro.conditional_queue);
        queue.retain(|q| !q.abandoned);
        for q in &mut queue {
            q.state =
                State::Conflict("协作会话已切换，此笔编辑仍保留在原协作会话的坐标与内容上".into());
        }
        crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
        self.doc.collab.shift_intro = Default::default();
        self.doc.collab.shift_intro.conditional_queue = queue;
        self.doc.collab.guest_rejoin = None;
    }
    pub(crate) fn room_paste_original(&self, carry: bool) -> Option<Workbook> {
        (carry && (self.net.is_some() || self.doc.collab.room_lost)).then(|| self.wb.clone())
    }

    /// Restore the authoritative document before submitting the complete in-memory edit.
    /// No history, broadcast or autosave runs until the host accepts the transaction.
    pub(crate) fn submit_room_paste(
        &mut self,
        original: Workbook,
        cut: bool,
        rich_edit: bool,
    ) -> bool {
        self.submit_room_paste_with_badge(original, cut, rich_edit, None)
    }

    pub(crate) fn submit_room_paste_with_badge(
        &mut self,
        original: Workbook,
        cut: bool,
        rich_edit: bool,
        badge: Option<LastPasteState>,
    ) -> bool {
        self.submit_room_paste_to_cells(original, cut, rich_edit, badge, [])
    }

    pub(super) fn submit_room_paste_to_cells(
        &mut self,
        original: Workbook,
        cut: bool,
        rich_edit: bool,
        badge: Option<LastPasteState>,
        cut_targets: impl IntoIterator<Item = (u32, u32)>,
    ) -> bool {
        let draft = std::mem::replace(&mut self.wb, original);
        self.submit_room_paste_draft_to_cells(draft, cut, rich_edit, badge, cut_targets, &[])
    }

    pub(crate) fn submit_room_paste_draft(
        &mut self,
        draft: Workbook,
        cut: bool,
        rich_edit: bool,
    ) -> bool {
        self.submit_room_paste_draft_to_cells(draft, cut, rich_edit, None, [], &[])
    }

    /// Submit an edit on the active sheet together with the height of `rows`, so a refusal
    /// or an undo covers both.
    pub(crate) fn submit_room_draft_with_row_heights(&mut self, draft: Workbook, rows: &[u32]) -> bool {
        self.submit_room_paste_draft_to_cells(draft, false, false, None, [], rows)
    }

    pub(crate) fn submit_room_paste_with_sources(
        &mut self, original: Workbook, cut: bool, badge: Option<LastPasteState>,
        cut_targets: impl IntoIterator<Item = (u32,u32)>,
        sources: Option<super::cross_book::CrossBookPasteSession>,
    ) -> bool {
        self.clipboard.paste_sources = sources;
        self.submit_room_paste_to_cells(original, cut, false, badge, cut_targets)
    }

    pub(crate) fn submit_linked_room_draft(
        &mut self, draft: Workbook, source: super::cross_book::CrossBookPasteSession,
    ) -> bool {
        self.clipboard.paste_sources = Some(source);
        self.submit_room_paste_draft(draft, false, false)
    }

    fn submit_room_paste_draft_to_cells(
        &mut self,
        mut draft: Workbook,
        cut: bool,
        rich_edit: bool,
        badge: Option<LastPasteState>,
        cut_targets: impl IntoIterator<Item = (u32, u32)>,
        height_rows: &[u32],
    ) -> bool {
        let sources = self.clipboard.paste_sources.take();
        let move_range = self.doc.collab.shift_intro.pending_room_move_range.take();
        let Some(net) = &self.net else {
            self.status = "协作会话已关闭，已保留输入".into();
            return false;
        };
        if !net.supports_conditional_paste() {
            self.status = "协作主持人版本较旧，请升级后再执行此编辑".into();
            return false;
        }
        let bindings = sources.and_then(|session| session.into_commit()).map(|commit| {
            draft.links = commit.links;
            // Index the final consumer cells/rules, not the empty destination.
            // No I/O and no publication of live bindings while the request can still fail.
            if !commit.new_tab_uids.is_empty() {
                let filters = sheetcore::xlinks::build_book_filters(&draft);
                for &(index, uid) in &commit.new_tab_uids {
                    let Some(source) = self.workspace.tabs.iter().find_map(|tab| match tab {
                        crate::TabSlot::Parked(doc) if doc.core.doc_uid == uid => Some(&doc.core.wb),
                        _ => None,
                    }) else { continue };
                    let Some(pos) = index.checked_sub(1) else { continue };
                    let Some(book) = draft.links.get_mut(pos).filter(|l| l.index == index) else { continue };
                    if let Some(filter) = filters.get(pos) {
                        sheetcore::xlinks::sync_link_from_workbook_filtered(book, source, Some(filter));
                    }
                }
            }
            Box::new(PasteBindings { tabs: commit.new_tab_uids, paths: commit.new_resolved })
        });
        let Some(p) = ConditionalPastePatch::between_with_cut_targets(
            &self.wb, &draft, self.sheet_idx, cut, rich_edit, cut_targets,
        )
        .and_then(|patch| patch.with_move_range(move_range))
        .and_then(|patch| patch.with_row_heights(&self.wb, &draft, height_rows)) else {
            self.status = "编辑超出协作事务范围，未写入".into();
            return false;
        };
        if p.is_empty() {
            if !rich_edit {
                self.install_last_paste(badge);
            }
            return true;
        }
        let Ok(id) = getrandom::u64() else {
            self.status = "无法创建协作事务，请重试".into();
            return false;
        };
        if !self.queue_room_paste(
            id,
            CellShiftPhase::Forward,
            Arc::new(RoomTxPatch::ConditionalPaste(p)),
            badge,
        ) {
            return false;
        }
        if let Some(q) = self.doc.collab.shift_intro.conditional_queue.back_mut()
            && q.id == id && q.phase == CellShiftPhase::Forward
        {
            q.bindings = bindings;
        }
        true
    }

    /// A drag is the same guarded source/target move as a cut, without clipboard ownership.
    pub(crate) fn submit_room_drag(&mut self, original: Workbook, keys: Vec<(u32,u32)>) -> bool {
        let draft = std::mem::replace(&mut self.wb, original);
        let move_range = self.doc.collab.shift_intro.pending_room_move_range.take();
        if self.net.is_none() {
            self.status = "协作会话已关闭，源与目标已保留".into();
            return false;
        }
        let Some(patch) = ConditionalPastePatch::between_with_cut_targets(
            &self.wb, &draft, self.sheet_idx, true, false, keys,
        )
        .and_then(|patch| patch.with_move_range(move_range)) else {
            self.status = "协作会话无法完整提交本次移动，源与目标已保留".into();
            return false;
        };
        if patch.is_empty() { return true; }
        let Ok(id) = getrandom::u64() else {
            self.status = "无法创建移动事务，请重试".into();
            return false;
        };
        if !self.queue_room_paste(id, CellShiftPhase::Forward, Arc::new(RoomTxPatch::ConditionalPaste(patch)), None) {
            return false;
        }
        self.mark_last_queued_paste_preserve_clipboard();
        true
    }

    pub(crate) fn mark_last_queued_trim(&mut self, count: usize) {
        if let Some(q) = self.doc.collab.shift_intro.conditional_queue.back_mut()
            && q.doc == self.doc_uid && q.phase == CellShiftPhase::Forward
            && matches!(&*q.patch, RoomTxPatch::ConditionalPaste(p) if p.rich_edit)
        {
            q.trimmed_cells = Some(count);
        }
    }

    pub(crate) fn queued_trim_count(&self, id: u64, phase: CellShiftPhase) -> Option<usize> {
        self.doc.collab.shift_intro.conditional_queue.front()
            .filter(|q| q.id == id && q.doc == self.doc_uid && q.phase == phase)
            .and_then(|q| q.trimmed_cells)
    }

    pub(crate) fn mark_last_queued_paste_preserve_clipboard(&mut self) {
        if let Some(job) = self.doc.collab.shift_intro.conditional_queue.back_mut() {
            job.preserve_clipboard = true;
        }
    }

    pub(crate) fn queue_room_paste(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
        badge: Option<LastPasteState>,
    ) -> bool {
        self.queue_room_paste_inner(id, phase, patch, badge, None)
    }

    fn queue_room_paste_inner(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
        badge: Option<LastPasteState>,
        local_step: Option<LocalStep>,
    ) -> bool {
        let Some(net) = self.net.as_ref() else {
            return false;
        };
        if !net.supports_conditional_paste() {
            self.status = "协作主持人版本较旧，请升级后重试".into();
            return false;
        }
        if patch.needs_conditional_axis_styles() && !net.supports_conditional_axis_styles() {
            self.status = "协作成员版本较旧，无法同时清除行列默认格式，已取消整笔编辑".into();
            return false;
        }
        if patch.needs_dynamic_array_sync() && !net.supports_dynamic_array_tx() {
            self.status = "协作成员版本较旧，无法同步动态数组声明。请所有成员升级后重试".into();
            return false;
        }
        if patch.needs_atomic_xlinks() && !net.supports_atomic_xlinks() {
            self.status = crate::net::ATOMIC_XLINKS_NEEDS_UPGRADE.into();
            return false;
        }
        if patch.needs_arrays_links_gen13() && !net.supports_paste_arrays_links() {
            self.status = crate::net::PASTE_ARRAYS_LINKS_NEEDS_UPGRADE.into();
            return false;
        }
        if self
            .doc.collab.shift_intro
            .conditional_queue
            .iter()
            .any(|q| q.id == id && q.phase == phase)
        {
            self.status = "此笔协作编辑已排队，等待主持人确认".into();
            return true;
        }
        if let Err(reason) = self.check_room_tx(net.site, phase, &patch) {
            self.status = reason;
            return false;
        }
        let coord = self.current_outbox_coord();
        let offline = self.doc.collab.room_lost || !net.is_live();
        let mut receipt = None;
        let state = if offline || !self.doc.collab.shift_intro.conditional_queue.is_empty() {
            self.status = "编辑已排队，连接恢复后将由主持人核对并提交".into();
            State::Waiting
        } else {
            if self.flush_before_ordered_change().is_err() {
                return false;
            }
            let Some(net) = &self.net else { return false; };
            // A local history step normally takes effect before the command returns. For
            // small edits the host can validate its own workbook without a trip through
            // the UI event queue. Never overtake another write or wait for a remote peer.
            if local_step.is_some() && net.hosting && !self.doc.collab.in_snapshot
                && matches!(&*patch, RoomTxPatch::ConditionalPaste(p)
                    if p.cells.len() <= crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET
                        && p.image_assets().next().is_none())
                && let Some(cursor) = net.current_watermark_cursor()
            {
                let site = net.site;
                let checked = match self.validate_room_tx_request(site, phase, patch.clone()) {
                    Ok(checked) => checked,
                    Err(reason) => { self.status = reason; return false; }
                };
                let Some(net) = &self.net else { return false; };
                match net.commit_host_rich_replay(id, checked.clone(), cursor) {
                    Ok(Some((seq, first_ts))) => receipt = Some((site, checked, seq, first_ts)),
                    Ok(None) => {}
                    Err(reason) => { self.status = reason; return false; }
                }
            }
            if receipt.is_none() {
                let Some(net) = &self.net else { return false; };
                if let Err(reason) = net.request_room_tx(id, phase, patch.clone()) {
                    self.status = reason;
                    return false;
                }
                self.status = "正在等待主持人确认编辑".into();
            }
            State::Submitted
        };
        self.doc.collab.shift_intro.conditional_queue.push_back(QueuedPaste {
            id,
            phase,
            doc: self.doc_uid,
            clipboard_generation: self.clipboard.clip_generation,
            preserve_clipboard: false,
            trimmed_cells: None,
            bindings: None,
            patch,
            coord,
            state,
            race_retries: 0,
            badge,
            local_image_redo: None,
            local_step,
            ai_undo: None,
            abandoned: false,
        });
        if let Some((site, checked, seq, first_ts)) = receipt {
            let pre_clock = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
            let old_seq = self.doc.collab.shift_intro.applied_seq;
            let mut seen_gen = self.doc_gen;
            if !self.commit_room_tx(site, id, phase, checked, seq, old_seq, pre_clock, first_ts) {
                return false;
            }
            self.keep_queued_coverage(&mut seen_gen);
        }
        true
    }
    /// Identify the synchronous submission made by a single UI operation.
    pub(crate) fn last_forward_paste_tx(&self) -> Option<u64> {
        self.doc.collab.shift_intro.conditional_queue.back()
            .filter(|item| item.doc == self.doc_uid && item.phase == CellShiftPhase::Forward)
            .map(|item| item.id)
    }

    /// Tool results must refer to an accepted room transaction, never the latest
    /// unrelated local edit. A rejected AI request is retired before the tool can retry.
    pub(crate) fn poll_sandbox_image_receipt(&mut self, id: u64) -> Option<Result<u64, String>> {
        self.poll_conditional_paste_receipt(id, "图片")
    }

    pub(crate) fn poll_conditional_paste_receipt(&mut self, id: u64, label: &str) -> Option<Result<u64, String>> {
        if let Some(undo_id) = self.undo.room_tx_undo_id(id) {
            return Some(Ok(undo_id));
        }
        if self.doc.collab.room_lost
            || self.doc.collab.in_snapshot
            || !self.net.as_ref().is_some_and(|n| n.is_live())
        {
            self.abandon_queued_paste(id);
            return Some(Err(format!(
                "协作会话已断开或正在同步，无法核实{label}，请先核对工作簿再重试"
            )));
        }
        let queue = &mut self.doc.collab.shift_intro.conditional_queue;
        let Some(index) = queue.iter().position(|item| {
            item.id == id && item.phase == CellShiftPhase::Forward && item.doc == self.doc_uid
        }) else {
            return Some(Err(format!("未获得本次协作{label}的确认，请先核对工作簿再重试")));
        };
        if let State::Conflict(reason) = &queue[index].state {
            let reason = reason.clone();
            queue.remove(index);
            return Some(Err(reason));
        }
        None
    }

    /// Withdraws an AI edit whose receipt was lost. The AI may retry it, so resubmitting the
    /// original after reconnecting would apply the same change twice.
    fn abandon_queued_paste(&mut self, id: u64) {
        let doc = self.doc_uid;
        self.doc.collab.shift_intro.conditional_queue.retain_mut(|q| {
            if q.id != id || q.doc != doc || q.phase != CellShiftPhase::Forward {
                return true;
            }
            q.abandoned = true;
            // Already sent: keep it until the host's answer or the reconnect settles it.
            matches!(q.state, State::Submitted)
        });
    }

    /// Cell messages carry no character formats, so a local step that gives them back to cells
    /// goes to the room as one edit. Only the host's acceptance moves it to the other stack.
    pub(crate) fn replay_runs_in_room(&mut self, redo: bool) -> bool {
        let Some(net) = self.net.as_ref() else {
            self.status = "协作连接中断，请重连后再恢复分段格式".into();
            return false;
        };
        let Some(entry) = (if redo { self.undo.top_redo_id() } else { self.undo.top_undo_id() }) else {
            return false;
        };
        if self.doc.collab.shift_intro.conditional_queue.iter()
            .any(|q| q.local_step.as_ref().is_some_and(|step| step.entry == entry))
        {
            self.status = "此笔协作编辑已排队，等待主持人确认".into();
            return true;
        }
        let site = net.site;
        let peer = self.doc.collab.peer.as_ref();
        let style_only = self.undo.next_style_only_cells(redo);
        let Some((patch, skipped)) = self.undo.next_step_for_room(
            &self.wb,
            redo,
            |sheet, range| self.range_edit_allowed(sheet, range),
            |sheet, row, col, _| {
                peer.is_some_and(|p| {
                    style_only.contains(&(sheet, row, col))
                        || p.cells.get(&(sheet, row, col)).is_none_or(|op| op.site == site)
                })
            },
        ) else {
            self.status = "无法在共享工作簿中同步恢复这一步的分段格式，请先核对单元格，历史记录已保留".into();
            return false;
        };
        let patch = Arc::new(RoomTxPatch::ConditionalPaste(patch));
        let Ok(id) = getrandom::u64() else {
            self.status = "无法创建协作编辑，请重试".into();
            return false;
        };
        let label = if redo { self.undo.redo_label() } else { self.undo.undo_label() }.unwrap_or_default();
        let mut status = format!("{}：{label}", if redo { "重做" } else { "撤销" });
        if skipped > 0 {
            status.push_str(&format!("（{skipped} 格已被其他用户修改，已跳过）"));
        }
        self.queue_room_paste_inner(
            id, CellShiftPhase::Forward, patch, None, Some(LocalStep { entry, redo, status }),
        )
    }

    fn queued_step(&self, id: u64) -> Option<&LocalStep> {
        self.doc.collab.shift_intro.conditional_queue.iter().find(|q| q.id == id)?.local_step.as_ref()
    }

    pub(crate) fn queued_local_step(&self, id: u64) -> Option<(u64, bool)> {
        self.queued_step(id).map(|step| (step.entry, step.redo))
    }

    pub(crate) fn queued_step_status(&self, id: u64) -> Option<String> {
        self.queued_step(id).map(|step| step.status.clone())
    }

    /// Mark only the explicitly requested AI undo. Ordinary Ctrl+Z must never
    /// start a chain of additional undo requests when its acknowledgement arrives.
    pub(crate) fn bind_queued_ai_undo(&mut self, message: usize, entry: u64) {
        let Some((tx, patch)) = self.undo.next_room_tx_patch(false) else {
            if let Some(q) = self.doc.collab.shift_intro.conditional_queue.iter_mut()
                .find(|q| q.local_step.as_ref().is_some_and(|step| step.entry == entry && !step.redo))
            {
                q.ai_undo = Some((message, entry));
            }
            return;
        };
        if matches!(
            &*patch,
            sheetcore::tx::TxPatch::SheetTab(_)
                | sheetcore::tx::TxPatch::CanvasObjects(_)
                | sheetcore::tx::TxPatch::AxisStructural(_)
        ) {
            self.doc.collab.shift_intro.sheet_ai_undo = Some((tx, message, entry));
            return;
        }
        if let Some(q) = self.doc.collab.shift_intro.conditional_queue.iter_mut()
            .find(|q| q.id == tx && q.phase == CellShiftPhase::Undo)
        {
            q.ai_undo = Some((message, entry));
        }
    }

    pub(crate) fn queued_ai_undo(&self, id: u64, phase: CellShiftPhase) -> Option<(usize, u64)> {
        self.doc.collab.shift_intro.conditional_queue.front()
            .filter(|q| q.id == id && q.phase == phase && q.doc == self.doc_uid)
            .and_then(|q| q.ai_undo)
    }

    pub(crate) fn queued_local_image_redo(&self, id: u64) -> Option<u64> {
        self.doc.collab.shift_intro.conditional_queue.iter().find(|q|q.id==id).and_then(|q|q.local_image_redo)
    }

    pub(crate) fn finish_queued_paste(&mut self, id: u64, phase: CellShiftPhase) {
        if self
            .doc.collab.shift_intro
            .conditional_queue
            .front()
            .is_some_and(|q| q.id == id && q.phase == phase)
        {
            let pending = self.doc.collab.shift_intro.conditional_queue.pop_front().unwrap();
            if let Some(bindings) = pending.bindings
                && pending.doc == self.doc_uid && phase == CellShiftPhase::Forward
                && let RoomTxPatch::ConditionalPaste(p) = &*pending.patch
                && p.source_state_installed(&self.wb)
            {
                for (idx, uid) in bindings.tabs {
                    self.app.xlink_tab_gens.remove(&(pending.doc, idx));
                    self.app.xlink_tab_uids.insert((pending.doc, idx), uid);
                }
                for (idx, path) in bindings.paths {
                    self.app.xlink_resolved.insert((pending.doc, idx), Some(path));
                }
            }
            if let RoomTxPatch::ConditionalPaste(p) = &*pending.patch
                && !pending.preserve_clipboard && !p.rich_edit && p.reorder_rect().is_none()
                && phase == CellShiftPhase::Forward
            {
                if p.cut
                    && pending.doc == self.doc_uid
                    && pending.clipboard_generation == self.clipboard.clip_generation
                {
                    self.clear_internal_clip();
                }
                self.install_queued_last_paste(pending.badge);
            }
        }
    }
    pub(crate) fn reject_queued_paste(&mut self, reason: &str) {
        if let Some(q) = self.doc.collab.shift_intro.conditional_queue.front_mut()
            && matches!(q.state, State::Submitted)
        {
            if q.abandoned {
                self.doc.collab.shift_intro.conditional_queue.pop_front();
                return;
            }
            // The retry checks the whole patch again, so an edit to the same cells still stops it.
            let raced = reason == crate::net::ROOM_EDIT_RACED && q.race_retries < MAX_RACE_RETRIES;
            q.race_retries += u8::from(raced);
            if raced
                || reason.contains("重连后宿主未确认")
                || reason.contains("重连后主持人未确认")
            {
                q.state = State::Waiting;
            } else if q.local_step.is_some() {
                // The step is still in the history and can be undone again from there.
                self.doc.collab.shift_intro.conditional_queue.pop_front();
            } else {
                q.state = State::Conflict(reason.into());
            }
        }
    }
    pub(crate) fn poll_queued_paste(&mut self) {
        // Continue only after the preceding receipt handler has returned. Never
        // finish a new user draft or reorder unrelated history on its behalf.
        if let Some((message, next)) = self.doc.collab.shift_intro.resume_ai_undo.take() {
            if self.ai.bound_doc_uid == Some(self.doc_uid) && !self.ai.busy
                && self.editing.is_none() && self.editor.dv_alert.is_none()
                && self.doc.collab.shift_intro.conditional_queue.is_empty()
                && self.undo.next_undo_id() == Some(next)
                && self.ai.messages.get(message).and_then(|m| m.undo_ids.last()) == Some(&next)
            {
                self.undo_ai_message(message);
            } else if self.ai.bound_doc_uid == Some(self.doc_uid) {
                self.ai.status_hint = "已撤销已确认的协作编辑，当前编辑或历史有变化，请核对剩余操作".into();
            }
            return;
        }
        let Some(q) = self.doc.collab.shift_intro.conditional_queue.front() else {
            return;
        };
        let Some(net) = &self.net else {
            if matches!(q.state, State::Submitted) {
                self.reject_queued_paste("已失去原协作会话，核对主持人状态后可以重试或放弃此笔编辑");
            }
            return;
        };
        if !matches!(q.state, State::Waiting)
            || !net.is_live()
            || self.doc.collab.room_lost
            || self.doc.collab.in_snapshot
            || net.pending_structure()
            || self.doc.calc.deps_pending
            || (!net.hosting && !self.doc.collab.joined_doc)
        {
            return;
        }
        if self.flush_before_ordered_change().is_err() {
            return;
        }
        let Some(net) = &self.net else { return; };
        let Some(q) = self.doc.collab.shift_intro.conditional_queue.front() else { return; };
        let current = self.current_outbox_coord();
        let history_ok = q.phase == CellShiftPhase::Forward
            || self
                .undo
                .next_room_tx_patch(q.phase == CellShiftPhase::Redo)
                .is_some_and(|(id, _)| id == q.id);
        let result = if !history_ok {
            Err("撤销或重做的历史已变更，请核对原编辑".into())
        } else if q.doc != self.doc_uid || q.coord != current {
            Err("协作会话或工作表坐标已变更，请核对排队的编辑".into())
        } else {
            self.check_room_tx(net.site, q.phase, &q.patch)
                .and_then(|()| net.request_room_tx(q.id, q.phase, q.patch.clone()))
        };
        let q = self.doc.collab.shift_intro.conditional_queue.front_mut().unwrap();
        match result {
            Ok(()) => q.state = State::Submitted,
            Err(reason) => {
                self.status = reason.clone();
                q.state = State::Conflict(reason);
                if q.local_step.is_some() {
                    self.doc.collab.shift_intro.conditional_queue.pop_front();
                }
            }
        }
    }
    pub(crate) fn show_queued_paste(&mut self, ui: &mut egui::Ui) {
        let Some(q) = self.doc.collab.shift_intro.conditional_queue.front_mut() else {
            return;
        };
        if matches!(q.state, State::Waiting) && crate::ui_kit::small_action(ui, "取消排队编辑").clicked() {
            self.doc.collab.shift_intro.conditional_queue.pop_front();
            return;
        }
        if let State::Conflict(reason) = &q.state {
            if crate::ui_kit::small_action(ui, "重试协作编辑")
                .on_hover_text(reason)
                .clicked()
            {
                q.race_retries = 0;
                q.state = State::Waiting;
            }
            if crate::ui_kit::small_action(ui, "放弃此笔编辑").clicked() {
                self.doc.collab.shift_intro.conditional_queue.pop_front();
            }
        }
    }
}
