//! Local and host-confirmed partial cell insertion and deletion.

use super::SheetApp;
use crate::net::CoordEpoch;
use sheetcore::{
    band_delete::BandRowIntervals,
    band_delete_sync::{DeleteBandRowsPatch, MAX_DELETE_BANDS},
    cell_shift_patch::CellShiftPatch,
    refs::Axis,
    sync::CellShiftPhase,
    tx::{
        AxisPermutePatch, DefinedNameIntent, DefinedNamesPatch, RecalcScope, RoomTxPatch,
        TxEffects, TxError, TxIntent, TxPatch, WorkbookTx,
    },
};
use std::sync::Arc;

/// 逐格记录撤销的单次位移最多波及的单元格数。
const MAX_SPARSE_SHIFT_CELLS: u64 = 200_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OutboxCoord {
    pub(super) room_id: String,
    pub(super) epoch: CoordEpoch,
}

impl OutboxCoord {
    pub(super) fn matches_room(&self, cur_room: &str) -> bool {
        self.room_id.is_empty() || cur_room.is_empty() || self.room_id == cur_room
    }

    pub(super) fn is_stale(&self, cur_room: &str, cur_epoch: CoordEpoch) -> bool {
        let room_changed = !self.room_id.is_empty() && self.room_id != cur_room;
        room_changed
            || self.epoch.shift_seq != cur_epoch.shift_seq
            || self.epoch.struct_rev != cur_epoch.struct_rev
    }
}

#[derive(Clone, Debug)]
pub(super) struct RejoinOutboxMeta {
    pub(super) doc_uid: u64,
    pub(super) coord: OutboxCoord,
}

#[derive(Clone, Debug)]
pub(super) struct RejoinStyleEntry {
    pub(super) doc_uid: u64,
    pub(super) coord: OutboxCoord,
    pub(super) sheet: usize,
    /// `(row, col, before_style, after_style)`
    pub(super) items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
}

#[derive(Clone, Debug)]
pub(super) struct RejoinMergeEntry {
    pub(super) doc_uid: u64,
    pub(super) coord: OutboxCoord,
    pub(super) sheet: usize,
    pub(super) rect: (u32, u32, u32, u32),
    pub(super) before_present: bool,
    pub(super) on: bool,
}

#[derive(Clone, Debug)]
pub(super) struct PendingPivotSync {
    pub(super) external_history: Option<(u64, bool)>,
    pub(super) id: u64,
    pub(super) already_local: bool,
    pub(super) base_sheet_names: Vec<String>,
    pub(super) after_sheet_names: Vec<String>,
    pub(super) patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
}

#[derive(Clone, Debug)]
pub(super) struct RejoinPivotEntry {
    pub(super) doc_uid: u64,
    pub(super) coord: OutboxCoord,
    pub(super) base_sheet_names: Vec<String>,
    pub(super) after_sheet_names: Vec<String>,
    pub(super) patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
}

/// Offline cell edits that wait until the report sheets created before them are in the room.
pub(super) struct HeldReplay {
    /// The sheets that their indexes refer to.
    pub(super) layout: Vec<String>,
    /// New sheets among those that the room has not taken in.
    pub(super) missing: Vec<String>,
    pub(super) coord: OutboxCoord,
    pub(super) acked_ts: u64,
    pub(super) reports: usize,
}

pub(crate) const MAX_CANCELLED_OFFLINE_DRAFTS: usize = 10_000;

/// Value-level intent recorded in a cancelled offline edit draft.
/// Distinguishes explicit cell clearing from style/merge-only edits.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[serde(tag = "edit")]
pub(crate) enum CancelledDraftValue {
    /// Style-only or merge-only edit; did not modify cell value or formula.
    Unchanged,
    /// Explicit cell clear (empty value and no formula).
    Cleared,
    /// Explicit value and/or formula write.
    Value {
        raw: sheetcore::sync::ValueWire,
        formula: Option<String>,
    },
}

/// A successful copy covers only the drafts that were actually offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DraftReceipt {
    Uncopied,
    Copied,
    CopyFailed,
    ConfirmClear,
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_NEXT_DRAFT_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Outcome of archiving one cancelled offline edit into `SheetApp::cancelled_offline_drafts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DraftArchiveOutcome {
    Stored,
    Updated,
    Truncated,
}

pub(crate) type CancelledDraftKey = (String, CoordEpoch, usize, u32, u32);

/// Local recovery record for unacknowledged offline edits that were safely
/// cancelled (rather than mis-replayed to shifted coordinates or a different room).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CancelledOfflineDraft {
    pub room_id: String,
    pub coord_epoch: CoordEpoch,
    pub sheet: usize,
    pub sheet_name: String,
    pub row: u32,
    pub col: u32,
    pub value: CancelledDraftValue,
    pub style_changed: bool,
    pub merge_rect: Option<(u32, u32, u32, u32)>,
    pub merge_on: Option<bool>,
    pub reason: String,
}

fn sanitize_tsv_field(s: &str) -> String {
    let line: String = s.chars()
        .map(|ch| match ch {
            '\t' | '\r' | '\n' | '\0' => ' ',
            other => other,
        })
        .collect();
    if !line.contains('"') {
        return line;
    }
    let mut bytes = Vec::with_capacity(line.len() + 2);
    sheetcore::csv::write_csv_escaped_bytes(&mut bytes, &line, '\t');
    String::from_utf8(bytes).expect("escaping UTF-8 changes only quotes")
}

/// A completed save rewrites which package parts the host's pivots live in, so the host's
/// `pivots_digest` moves although nobody edited a pivot. Guests are not told and keep sending
/// the digest from before the save as the causal base of their next pivot operation.
#[derive(Default)]
struct PivotSaveBases {
    current: [u8; 32],
    earlier: std::collections::VecDeque<[u8; 32]>,
}

impl PivotSaveBases {
    /// Saves a guest may lag behind without any pivot edit in between.
    const MAX_EARLIER: usize = 16;

    fn record_save(&mut self, before: [u8; 32], after: [u8; 32]) {
        if before == after {
            return;
        }
        if self.current != before {
            self.earlier.clear();
        }
        self.earlier.push_back(before);
        if self.earlier.len() > Self::MAX_EARLIER {
            self.earlier.pop_front();
        }
        self.current = after;
    }

    fn accepts(&self, base: &[u8; 32], live: &[u8; 32]) -> bool {
        base == live || (self.current == *live && self.earlier.contains(base))
    }
}

#[derive(Default)]
pub(super) struct ShiftIntro {
    /// The host checks a copy on the UI thread. Until its ordered commit reaches us the
    /// source can already contain newer edits queued behind the structure acknowledgement.
    pub(crate) checked_copies: Vec<(std::sync::Weak<RoomTxPatch>, Vec<sheetcore::Sheet>, u64)>,
    /// Previous winners of provisional edits. New cells do not need another copy.
    pub(crate) before_local_cells: std::collections::BTreeMap<u64, Arc<sheetcore::sync::Op>>,
    /// The server echoes a merge to its author. A copy arriving before that echo reads
    /// the shape of the source before the author's optimistic changes.
    pub(crate) unconfirmed_merges: Vec<(u64, (u32, u32, u32, u32), bool)>,
    pub(super) overlay: Option<(u64, Arc<sheetcore::cell_shift_patch::CellShiftOverlay>)>,
    pub(super) receipt: Option<(u64, CellShiftPhase, Arc<CellShiftPatch>)>,
    pub(super) room_tx_receipt: Option<(u64, CellShiftPhase, Arc<RoomTxPatch>)>,
    pub(super) applied_seq: u64,
    pub(super) last_struct_rev: usize,
    /// Number of room structural ops already applied to `self.wb` before a full rejoin
    /// into the same room (used only by the legacy non-full-overlay path).
    pub(super) baseline_struct_rev: usize,
    pub(super) room_id: String,
    /// Local ops in `peer.cells` with `ts <= pre_shift_stale_ts` were created before
    /// a live `CellShiftCommitted` advanced `applied_seq`, so if still unacked they
    /// belong to a stale coordinate epoch and must not be replayed post-shift.
    pub(super) pre_shift_stale_ts: u64,
    /// Shift sequence active before `pre_shift_stale_ts` became stale.
    pub(super) pre_shift_seq: u64,
    /// Inclusive `(first, last)` logical timestamp ranges of live `CellShiftCommitted`
    /// ops authored by this site so they are never misclassified as unacked local edits.
    pub(super) committed_shift_ts_ranges: Vec<(u64, u64)>,
    /// Count of stale unconfirmed edits discarded across a delta->full resync cycle.
    pub(super) pending_cancelled_edits: usize,
    /// A full introduction can retire a local logical timestamp without
    /// submitting it. Keep the original clock for ordering subsequent edits.
    pub(super) rejoin_save_clock: Option<(u64, u64)>,
    /// True when stale optimistic local writes were discarded before a delta snapshot
    /// settled, so `SnapshotDone` must trigger a full authoritative resync.
    pub(super) needs_delta_resync_for_stale: bool,
    deferred_pastes: Vec<DeferredPasteWrites>,
    pub(super) conditional_queue: std::collections::VecDeque<crate::clipboard::QueuedPaste>,
    /// Message index and exact next history entry after an acknowledged AI undo.
    pub(super) resume_ai_undo: Option<(usize, u64)>,
    /// Explicit AI undo of a sheet transaction (transaction, message, history entry).
    pub(super) sheet_ai_undo: Option<(u64, usize, u64)>,
    /// Deterministic `pivots_digest(&self.wb)` last confirmed in sync with host.
    pub(super) synced_pivots_digest: Option<[u8; 32]>,
    /// Causal chain head of `pivots_digest(&self.wb)` across confirmed & in-flight pivot ops.
    pub(super) last_known_pivots_digest: Option<[u8; 32]>,
    /// The edit that the next pivot broadcast shares, if it has no undo step to take it back with.
    pub(super) unrecorded_pivot: Option<Box<sheetcore::undo::PivotUndoEdit>>,
    /// Whether the room refused the last pivot broadcast, so that the edit was taken back.
    pub(super) pivot_refused: bool,
    /// Host only: digests which differ from the current one by save bookkeeping alone.
    pivot_save_bases: PivotSaveBases,
    /// In-flight guest `PivotSyncRequest`s awaiting `PivotSyncCommitted` / `PivotSyncRejected`.
    pub(super) pending_pivot_sync: std::collections::VecDeque<PendingPivotSync>,
    /// `(doc_uid, doc_gen)` when a pivot edit was lost and nothing else was missing from the room.
    /// The next full snapshot replaces that edit. If nothing changed until then, everything the
    /// workbook shows is shared again.
    pub(super) lost_pivot_generation: Option<(u64, u64)>,
    /// Monotonic client-local ID generator for `PivotSyncRequest` messages.
    pub(super) next_pivot_sync_id: u64,
    /// Sequential replay queue populated from `rejoin_pivot_outbox` after `SnapshotDone`.
    pub(super) replay_pivot_queue: std::collections::VecDeque<RejoinPivotEntry>,
    pub(super) held_replay: Option<HeldReplay>,
    /// True only while applying a host-confirmed `RoomTxPatch::SheetTab` through `execute_local_tx`.
    pub(crate) applying_room_sheet_tab: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::CanvasObjects` through `execute_local_tx`.
    pub(crate) applying_room_canvas_objects: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::Table` through `execute_local_tx`.
    pub(crate) applying_room_table: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::DeleteRowIntervals` through `execute_local_tx`.
    pub(crate) applying_room_delete_row_intervals: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::AxisStructural` through `execute_local_tx`.
    pub(crate) applying_room_axis_structural: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::Subtotal` through `execute_local_tx`.
    pub(crate) applying_room_subtotal: bool,
    /// True only while applying a host-confirmed `RoomTxPatch::DeleteBandRows` through `execute_local_tx`.
    pub(crate) applying_room_band_delete: bool,
    /// Active `(room_tx_id, phase)` while applying a RoomTx via `execute_local_tx` so
    /// `finalize_local_commit` records / replays `xlink_ref_history` under `RoomTx(id)`.
    pub(crate) active_room_tx_xlink: Option<(u64, CellShiftPhase)>,
    /// Optional `PortableMoveRange` staged by cut-paste / drag-move right before
    /// `submit_room_paste_to_cells` / `submit_room_drag`, consumed when building the patch.
    pub(crate) pending_room_move_range: Option<sheetcore::cell_shift_patch::PortableMoveRange>,
    /// Single-slot Host-local cache of the just-prepared or just-validated `RoomTxPatch`
    /// (`AxisStructural` Forward/Undo/Redo and `ConditionalPaste` Forward/Undo/Redo) so
    /// immediate loopback `NetEvent::CheckRoomTx` (and inline `queue_room_paste` self-check)
    /// skips redundant `canonical_forward` / `matches` scans when `self.wb` has not mutated
    /// in between (M9 bounded: 1 slot per doc).
    pub(super) host_validated_room_tx:
        Option<crate::collab_session::HostValidatedRoomTxCache>,
    /// True only across a single `finish_room_tx_history` call whose patch just passed
    /// `can_install` inside `commit_room_tx` (avoids a duplicate `wire_valid()` walk).
    pub(super) history_patch_preverified: bool,
    #[cfg(test)]
    pub(crate) host_prepared_axis_cache_hits: usize,
    #[cfg(test)]
    pub(crate) host_prepared_axis_cache_misses: usize,
    #[cfg(test)]
    pub(crate) host_check_tx_matches_skipped: std::sync::atomic::AtomicUsize,
}

impl ShiftIntro {
    pub(super) fn alloc_pivot_sync_id(&mut self) -> u64 {
        self.next_pivot_sync_id = self.next_pivot_sync_id.wrapping_add(1).max(1);
        self.next_pivot_sync_id
    }

    /// Carry pivot digests across the host's own save receipt.
    pub(super) fn rebase_pivots_after_save(&mut self, before: [u8; 32], after: [u8; 32]) {
        for digest in [&mut self.synced_pivots_digest, &mut self.last_known_pivots_digest] {
            if *digest == Some(before) {
                *digest = Some(after);
            }
        }
        self.pivot_save_bases.record_save(before, after);
    }

    /// Whether a guest operation based on `base` still applies to the host's `live` pivots.
    pub(super) fn accepts_pivot_base(&self, base: &[u8; 32], live: &[u8; 32]) -> bool {
        self.pivot_save_bases.accepts(base, live)
    }

    pub(super) fn begin_welcome(&mut self, room_id: String) {
        self.lost_pivot_generation = None;
        self.overlay = None;
        self.receipt = None;
        self.room_tx_receipt = None;
        self.applied_seq = 0;
        self.last_struct_rev = 0;
        self.baseline_struct_rev = 0;
        self.room_id = room_id;
        self.synced_pivots_digest = None;
        self.last_known_pivots_digest = None;
        self.pivot_save_bases = PivotSaveBases::default();
        self.pending_pivot_sync.clear();
        self.replay_pivot_queue.clear();
        self.held_replay = None;
        self.applying_room_sheet_tab = false;
        self.applying_room_canvas_objects = false;
        self.applying_room_table = false;
        self.applying_room_delete_row_intervals = false;
        self.applying_room_axis_structural = false;
        self.applying_room_subtotal = false;
        self.applying_room_band_delete = false;
        self.active_room_tx_xlink = None;
        self.pending_room_move_range = None;
        self.host_validated_room_tx = None;
        self.history_patch_preverified = false;
        self.clear_peer_shift_tracking();
    }

    pub(super) fn clear_peer_shift_tracking(&mut self) {
        self.checked_copies.clear();
        self.before_local_cells.clear();
        self.unconfirmed_merges.clear();
        self.pre_shift_stale_ts = 0;
        self.pre_shift_seq = 0;
        self.committed_shift_ts_ranges.clear();
        self.host_validated_room_tx = None;
        self.history_patch_preverified = false;
    }

    pub(super) fn sync_struct_rev(&mut self, rev: usize) {
        self.last_struct_rev = rev;
    }

    pub(super) fn is_committed_shift_ts(&self, ts: u64) -> bool {
        self.committed_shift_ts_ranges
            .iter()
            .any(|&(first, last)| first <= ts && ts <= last)
    }

    pub(super) fn record_live_shift(
        &mut self,
        local_author: bool,
        first_ts: u64,
        cell_count: usize,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) {
        if seq != old_seq && pre_clock > 0 {
            if self.pre_shift_stale_ts == 0 {
                self.pre_shift_seq = old_seq;
            }
            self.pre_shift_stale_ts = self.pre_shift_stale_ts.max(pre_clock);
        }
        if local_author && cell_count > 0 {
            let last_ts = first_ts.saturating_add(cell_count as u64 - 1);
            self.committed_shift_ts_ranges.push((first_ts, last_ts));
        }
        self.applied_seq = seq;
    }
}

struct DeferredPasteWrites {
    coord: OutboxCoord,
    first_exclusive: u64,
    through: u64,
}

pub(super) fn shift_cell_shift_coord(
    r: u32,
    c: u32,
    rect: (u32, u32, u32, u32),
    horizontal: bool,
    effective_insert: bool,
) -> Option<(u32, u32)> {
    let (r1, c1, r2, c2) = rect;
    if horizontal {
        if r < r1 || r > r2 {
            return Some((r, c));
        }
        let n = c2 - c1 + 1;
        if effective_insert {
            if c < c1 {
                Some((r, c))
            } else {
                c.checked_add(n)
                    .filter(|&nc| nc < sheetcore::sync::MAX_COLS)
                    .map(|nc| (r, nc))
            }
        } else if c < c1 {
            Some((r, c))
        } else if c <= c2 {
            None
        } else {
            Some((r, c - n))
        }
    } else {
        if c < c1 || c > c2 {
            return Some((r, c));
        }
        let n = r2 - r1 + 1;
        if effective_insert {
            if r < r1 {
                Some((r, c))
            } else {
                r.checked_add(n)
                    .filter(|&nr| nr < sheetcore::sync::MAX_ROWS)
                    .map(|nr| (nr, c))
            }
        } else if r < r1 {
            Some((r, c))
        } else if r <= r2 {
            None
        } else {
            Some((r - n, c))
        }
    }
}

impl SheetApp {
    pub(super) fn current_coord_epoch(&self) -> CoordEpoch {
        if let Some(net) = self.net.as_ref() {
            CoordEpoch {
                struct_rev: net.structure_seen(),
                shift_seq: self.doc.collab.shift_intro.applied_seq,
            }
        } else {
            CoordEpoch {
                struct_rev: self.doc.collab.shift_intro.last_struct_rev,
                shift_seq: self.doc.collab.shift_intro.applied_seq,
            }
        }
    }

    pub(super) fn current_outbox_coord(&self) -> OutboxCoord {
        let room_id = if !self.doc.collab.shift_intro.room_id.is_empty() {
            self.doc.collab.shift_intro.room_id.clone()
        } else {
            self.net
                .as_ref()
                .map(|n| n.connected_room_id())
                .unwrap_or_default()
        };
        OutboxCoord {
            room_id,
            epoch: self.current_coord_epoch(),
        }
    }

    /// Unacknowledged writes can survive a dropped socket in the rejoin outbox.
    /// Remember which ones came from an asynchronous paste tied to a coordinate frame.
    pub(super) fn track_deferred_paste(&mut self, first_exclusive: u64, through: u64) {
        let Some(net) = self.net.as_ref().filter(|net| !net.hosting) else {
            return;
        };
        if through <= first_exclusive {
            return;
        }
        let acked = net.acked_op_ts();
        let coord = self.current_outbox_coord();
        let pastes = &mut self.doc.collab.shift_intro.deferred_pastes;
        pastes.retain(|p| p.coord.room_id != coord.room_id || p.through > acked);
        if through > acked {
            pastes.push(DeferredPasteWrites {
                coord,
                first_exclusive,
                through,
            });
        }
    }

    pub(super) fn advance_deferred_paste_struct_rev(
        &mut self,
        cur_room: &str,
        target_rev: Option<usize>,
    ) {
        for p in &mut self.doc.collab.shift_intro.deferred_pastes {
            if p.coord.matches_room(cur_room) {
                if let Some(rev) = target_rev {
                    if p.coord.epoch.struct_rev < rev {
                        p.coord.epoch.struct_rev = rev;
                    }
                } else {
                    p.coord.epoch.struct_rev = p.coord.epoch.struct_rev.saturating_add(1);
                }
            }
        }
    }

    pub(crate) fn draft_sheet_name(&self, sheet: usize) -> String {
        self.wb
            .sheets
            .get(sheet)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| format!("Sheet{}", sheet + 1))
    }

    fn cancellation_reason(coord: &OutboxCoord, cur_room: &str) -> String {
        if !coord.room_id.is_empty() && !cur_room.is_empty() && coord.room_id != cur_room {
            "协作会话已切换".into()
        } else {
            "工作表坐标已改变".into()
        }
    }

    pub(crate) fn push_cancelled_offline_draft(
        &mut self,
        draft: CancelledOfflineDraft,
    ) -> DraftArchiveOutcome {
        // Even an in-place replacement of the same coordinate invalidates
        // both an earlier copy and an unconfirmed request to clear.
        self.doc.collab.draft_receipt = DraftReceipt::Uncopied;
        let key: CancelledDraftKey = (
            draft.room_id.clone(),
            draft.coord_epoch,
            draft.sheet,
            draft.row,
            draft.col,
        );
        if let Some(&idx) = self.doc.collab.cancelled_offline_draft_index.get(&key) {
            if let Some(existing) = self.doc.collab.cancelled_offline_drafts.get_mut(idx) {
                match draft.value {
                    CancelledDraftValue::Unchanged => {}
                    CancelledDraftValue::Cleared | CancelledDraftValue::Value { .. } => {
                        existing.value = draft.value;
                    }
                }
                existing.style_changed |= draft.style_changed;
                if draft.merge_rect.is_some() {
                    existing.merge_rect = draft.merge_rect;
                    existing.merge_on = draft.merge_on;
                }
                if existing.sheet_name.is_empty() {
                    existing.sheet_name = draft.sheet_name;
                }
                existing.reason = draft.reason;
                return DraftArchiveOutcome::Updated;
            }
        }
        if self.doc.collab.cancelled_offline_drafts.len() >= MAX_CANCELLED_OFFLINE_DRAFTS {
            self.doc.collab.cancelled_offline_drafts_dropped =
                self.doc.collab.cancelled_offline_drafts_dropped.saturating_add(1);
            return DraftArchiveOutcome::Truncated;
        }
        let idx = self.doc.collab.cancelled_offline_drafts.len();
        self.doc.collab.cancelled_offline_drafts.push(draft);
        self.doc.collab.cancelled_offline_draft_index.insert(key, idx);
        DraftArchiveOutcome::Stored
    }

    pub(super) fn archive_cancelled_offline_op(
        &mut self,
        room_id: String,
        coord_epoch: CoordEpoch,
        op: &sheetcore::sync::Op,
        reason: String,
    ) -> DraftArchiveOutcome {
        let sheet_name = self.draft_sheet_name(op.sheet);
        self.archive_offline_op_on(sheet_name, room_id, coord_epoch, op, reason)
    }

    pub(super) fn archive_offline_op_on(
        &mut self,
        sheet_name: String,
        room_id: String,
        coord_epoch: CoordEpoch,
        op: &sheetcore::sync::Op,
        reason: String,
    ) -> DraftArchiveOutcome {
        let formula = op.formula.as_deref().map(str::to_string);
        let value = if matches!(op.value, sheetcore::sync::ValueWire::Empty) && formula.is_none() {
            CancelledDraftValue::Cleared
        } else {
            CancelledDraftValue::Value {
                raw: op.value.clone(),
                formula,
            }
        };
        self.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id,
            coord_epoch,
            sheet: op.sheet,
            sheet_name,
            row: op.row,
            col: op.col,
            value,
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason,
        })
    }

    pub(crate) fn clear_cancelled_offline_drafts(&mut self) {
        self.doc.collab.cancelled_offline_drafts.clear();
        self.doc.collab.cancelled_offline_draft_index.clear();
        self.doc.collab.cancelled_offline_drafts_dropped = 0;
        self.doc.collab.draft_receipt = DraftReceipt::Uncopied;
    }

    pub(crate) fn conflict_drafts_button_label(&self) -> String {
        let retained = self.doc.collab.cancelled_offline_drafts.len();
        let dropped = self.doc.collab.cancelled_offline_drafts_dropped;
        if dropped > 0 {
            format!("复制冲突草稿({retained}，已丢弃{dropped})")
        } else {
            format!("复制冲突草稿({retained})")
        }
    }

    pub(crate) fn format_cancelled_edits_status(&self, cancelled: usize) -> String {
        let retained = self.doc.collab.cancelled_offline_drafts.len();
        let dropped = self.doc.collab.cancelled_offline_drafts_dropped;
        if dropped > 0 {
            format!(
                "工作表坐标已改变，已取消断线前未确认的 {cancelled} 处修改（本地冲突草稿已达上限：保留 {retained} 条，已丢弃 {dropped} 条）"
            )
        } else {
            format!(
                "工作表坐标已改变，已取消断线前未确认的 {cancelled} 处修改（已暂存至本地冲突草稿，当前 {retained} 条）"
            )
        }
    }

    pub(crate) fn export_cancelled_offline_drafts_tsv(&self) -> String {
        if self.doc.collab.cancelled_offline_drafts.is_empty() && self.doc.collab.cancelled_offline_drafts_dropped == 0 {
            return String::new();
        }
        use std::fmt::Write as _;
        let mut out =
            String::from("房间\t坐标纪元\t工作表\t单元格\t原值\t公式\t样式变更\t合并区域\t原因\t原始输入(JSON)");
        for d in &self.doc.collab.cancelled_offline_drafts {
            let cell = sheetcore::cell_name(d.row, d.col);
            let epoch = format!("s{}/m{}", d.coord_epoch.struct_rev, d.coord_epoch.shift_seq);
            let merge = d
                .merge_rect
                .map(|(r1, c1, r2, c2)| {
                    let span = format!(
                        "{}:{}",
                        sheetcore::cell_name(r1, c1),
                        sheetcore::cell_name(r2, c2)
                    );
                    match d.merge_on {
                        Some(true) => format!("合并 {span}"),
                        Some(false) => format!("取消合并 {span}"),
                        None => span,
                    }
                })
                .unwrap_or_default();
            let style = if d.style_changed { "是" } else { "否" };
            let (value_col, formula_col) = match &d.value {
                CancelledDraftValue::Unchanged => ("[仅样式/合并]".to_string(), String::new()),
                CancelledDraftValue::Cleared => ("[清空]".to_string(), String::new()),
                CancelledDraftValue::Value { raw, formula } => (
                    match raw {
                        sheetcore::sync::ValueWire::Number(n) => n.to_string(),
                        sheetcore::sync::ValueWire::Empty => String::new(),
                        sheetcore::sync::ValueWire::Text(s) => sanitize_tsv_field(s),
                        sheetcore::sync::ValueWire::Bool(v) => if *v { "TRUE" } else { "FALSE" }.into(),
                        sheetcore::sync::ValueWire::Error(e) => sanitize_tsv_field(e),
                    },
                    sanitize_tsv_field(formula.as_deref().unwrap_or("")),
                ),
            };
            // The existing nine columns remain suitable for single-line previews.
            // JSON also preserves the input type, embedded delimiters and formula.
            let raw = serde_json::to_string(&d.value).expect("serializable draft value");
            let input = sanitize_tsv_field(&raw);
            let _ = write!(
                out,
                "\n{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{input}",
                sanitize_tsv_field(&d.room_id),
                epoch,
                sanitize_tsv_field(&d.sheet_name),
                cell,
                value_col,
                formula_col,
                style,
                merge,
                sanitize_tsv_field(&d.reason),
            );
        }
        if self.doc.collab.cancelled_offline_drafts_dropped > 0 {
            let _ = write!(
                out,
                "\n# 截断提示\t\t\t\t\t\t\t\t已保留 {} 条本地冲突草稿，超出上限 {} 条，已丢弃 {} 条\t",
                self.doc.collab.cancelled_offline_drafts.len(),
                MAX_CANCELLED_OFFLINE_DRAFTS,
                self.doc.collab.cancelled_offline_drafts_dropped,
            );
        }
        out
    }

    pub(crate) fn copy_cancelled_offline_drafts_to_clipboard(&mut self) -> bool {
        let tsv = self.export_cancelled_offline_drafts_tsv();
        if tsv.is_empty() {
            return false;
        }
        let ok_status = if self.doc.collab.cancelled_offline_drafts_dropped > 0 {
            format!(
                "已复制 {} 条本地冲突草稿到剪贴板（TSV；另有 {} 条超出上限已丢弃）",
                self.doc.collab.cancelled_offline_drafts.len(),
                self.doc.collab.cancelled_offline_drafts_dropped,
            )
        } else {
            format!(
                "已复制 {} 条本地冲突草稿到剪贴板（TSV）",
                self.doc.collab.cancelled_offline_drafts.len()
            )
        };
        #[cfg(test)]
        let copied = !FAIL_NEXT_DRAFT_COPY.with(|fail| fail.replace(false));
        #[cfg(test)]
        if copied {
            crate::clipboard::set_test_clipboard(&tsv);
        }
        #[cfg(not(test))]
        let copied = arboard::Clipboard::new().and_then(|mut c| c.set_text(tsv)).is_ok();
        self.doc.collab.draft_receipt = if copied {
            DraftReceipt::Copied
        } else {
            DraftReceipt::CopyFailed
        };
        self.status = if copied {
            ok_status
        } else {
            "复制本地冲突草稿失败：系统剪贴板不可用".into()
        };
        copied
    }

    /// Discard ALL stale unacknowledged outbox entries (ordinary cell edits, style edits,
    /// merge edits, and deferred background pastes) whose room or unified coordinate epoch
    /// no longer matches the settled snapshot, archiving them into `cancelled_offline_drafts`.
    pub(super) fn discard_stale_rejoin_outboxes(&mut self) -> usize {
        let Some(net) = &self.net else { return 0 };
        if net.hosting {
            return 0;
        }
        let uid = self.doc_uid;
        let cur_room = net.connected_room_id();
        let cur_epoch = self.current_coord_epoch();
        let acked = net.acked_op_ts();
        let mut discarded = 0usize;

        // Reports come first, because queued cells are numbered by the sheets these add.
        if !self.doc.collab.rejoin_pivot_outbox.is_empty() {
            let mut keep = Vec::with_capacity(self.doc.collab.rejoin_pivot_outbox.len());
            let mut expected_sheets: Vec<String> =
                self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let mut layout = Vec::new();
            let mut missing = Vec::new();
            for entry in std::mem::take(&mut self.doc.collab.rejoin_pivot_outbox) {
                if entry.doc_uid != uid {
                    keep.push(entry);
                    continue;
                }
                layout.clone_from(&entry.after_sheet_names);
                if !missing.is_empty()
                    || entry.coord.is_stale(&cur_room, cur_epoch)
                    || entry.base_sheet_names != expected_sheets
                {
                    missing.push(entry.patch);
                    discarded += 1;
                } else {
                    expected_sheets = entry.after_sheet_names.clone();
                    keep.push(entry);
                }
            }
            self.doc.collab.rejoin_pivot_outbox = keep;
            if !missing.is_empty() {
                let missing: Vec<String> = missing
                    .iter()
                    .flat_map(|p| p.inserted_sheets.iter().map(|s| s.name.clone()))
                    .collect();
                discarded += self.renumber_queued_edits(&layout, &expected_sheets, &missing, true);
            }
        }

        // 1. Check ordinary cell outbox against its bound room & unified CoordEpoch.
        let (ops_stale, ops_room, ops_epoch, ops_reason) =
            match (&self.doc.collab.rejoin_outbox, &self.doc.collab.rejoin_outbox_meta) {
                (Some((owner, _)), Some(meta)) if *owner == uid && meta.doc_uid == uid => {
                    let stale = meta.coord.is_stale(&cur_room, cur_epoch);
                    let room = if meta.coord.room_id.is_empty() {
                        cur_room.clone()
                    } else {
                        meta.coord.room_id.clone()
                    };
                    let reason = Self::cancellation_reason(&meta.coord, &cur_room);
                    (stale, room, meta.coord.epoch, reason)
                }
                (Some((owner, _)), None) if *owner == uid => (
                    cur_epoch.shift_seq != 0,
                    cur_room.clone(),
                    CoordEpoch::default(),
                    "工作表坐标已改变".to_string(),
                ),
                _ => (false, String::new(), CoordEpoch::default(), String::new()),
            };
        if ops_stale {
            if let Some((_, ops)) = self.doc.collab.rejoin_outbox.take() {
                for op in ops {
                    if op.ts > acked {
                        discarded += 1;
                        self.archive_cancelled_offline_op(
                            ops_room.clone(),
                            ops_epoch,
                            &op,
                            ops_reason.clone(),
                        );
                    }
                }
            }
            self.doc.collab.rejoin_outbox_meta = None;
        } else if self
            .doc.collab.rejoin_outbox_meta
            .as_ref()
            .is_some_and(|meta| meta.doc_uid == uid && meta.coord.is_stale(&cur_room, cur_epoch))
        {
            self.doc.collab.rejoin_outbox_meta = None;
        }

        // 2. Check deferred background pastes (in case a paste predated a shift while other ops didn't).
        let pastes = &mut self.doc.collab.shift_intro.deferred_pastes;
        let stale_pastes: Vec<_> = pastes
            .iter()
            .filter(|p| p.coord.is_stale(&cur_room, cur_epoch))
            .map(|p| {
                let room = if p.coord.room_id.is_empty() {
                    cur_room.clone()
                } else {
                    p.coord.room_id.clone()
                };
                let reason = Self::cancellation_reason(&p.coord, &cur_room);
                (p.first_exclusive, p.through, room, p.coord.epoch, reason)
            })
            .collect();
        pastes.retain(|p| !p.coord.is_stale(&cur_room, cur_epoch) && p.through > acked);
        if !stale_pastes.is_empty() {
            let mut removed_paste_ops = Vec::new();
            if let Some((owner, ops)) = &mut self.doc.collab.rejoin_outbox {
                if *owner == uid {
                    let mut keep = Vec::with_capacity(ops.len());
                    for op in ops.drain(..) {
                        if let Some((_, _, room, epoch, reason)) = stale_pastes
                            .iter()
                            .find(|(prior, last, _, _, _)| *prior < op.ts && op.ts <= *last)
                        {
                            discarded += 1;
                            if op.ts > acked {
                                removed_paste_ops.push((room.clone(), *epoch, op, reason.clone()));
                            }
                        } else {
                            keep.push(op);
                        }
                    }
                    *ops = keep;
                    if ops.is_empty() {
                        self.doc.collab.rejoin_outbox = None;
                        self.doc.collab.rejoin_outbox_meta = None;
                    }
                }
            }
            for (room, epoch, op, reason) in removed_paste_ops {
                self.archive_cancelled_offline_op(room, epoch, &op, reason);
            }
        }

        // 3. Check style outbox entries against their bound room & unified CoordEpoch.
        if !self.doc.collab.rejoin_style_outbox.is_empty() {
            let mut keep = Vec::with_capacity(self.doc.collab.rejoin_style_outbox.len());
            let mut archived = Vec::new();
            for entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
                if entry.doc_uid == uid && entry.coord.is_stale(&cur_room, cur_epoch) {
                    discarded += entry.items.len();
                    let room = if entry.coord.room_id.is_empty() {
                        cur_room.clone()
                    } else {
                        entry.coord.room_id.clone()
                    };
                    let reason = Self::cancellation_reason(&entry.coord, &cur_room);
                    archived.push((room, entry.coord.epoch, entry.sheet, entry.items, reason));
                } else {
                    keep.push(entry);
                }
            }
            self.doc.collab.rejoin_style_outbox = keep;
            for (room, epoch, sheet, items, reason) in archived {
                let sheet_name = self.draft_sheet_name(sheet);
                for (row, col, _, _) in items {
                    self.push_cancelled_offline_draft(CancelledOfflineDraft {
                        room_id: room.clone(),
                        coord_epoch: epoch,
                        sheet,
                        sheet_name: sheet_name.clone(),
                        row,
                        col,
                        value: CancelledDraftValue::Unchanged,
                        style_changed: true,
                        merge_rect: None,
                        merge_on: None,
                        reason: reason.clone(),
                    });
                }
            }
        }

        // 4. Check merge outbox entries against their bound room & unified CoordEpoch.
        if !self.doc.collab.rejoin_merge_outbox.is_empty() {
            let mut keep = Vec::with_capacity(self.doc.collab.rejoin_merge_outbox.len());
            let mut archived = Vec::new();
            for entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
                if entry.doc_uid == uid && entry.coord.is_stale(&cur_room, cur_epoch) {
                    discarded += 1;
                    let room = if entry.coord.room_id.is_empty() {
                        cur_room.clone()
                    } else {
                        entry.coord.room_id.clone()
                    };
                    let reason = Self::cancellation_reason(&entry.coord, &cur_room);
                    archived.push((
                        room,
                        entry.coord.epoch,
                        entry.sheet,
                        entry.rect,
                        entry.on,
                        reason,
                    ));
                } else {
                    keep.push(entry);
                }
            }
            self.doc.collab.rejoin_merge_outbox = keep;
            for (room, epoch, sheet, rect, on, reason) in archived {
                let sheet_name = self.draft_sheet_name(sheet);
                self.push_cancelled_offline_draft(CancelledOfflineDraft {
                    room_id: room,
                    coord_epoch: epoch,
                    sheet,
                    sheet_name,
                    row: rect.0,
                    col: rect.1,
                    value: CancelledDraftValue::Unchanged,
                    style_changed: false,
                    merge_rect: Some(rect),
                    merge_on: Some(on),
                    reason,
                });
            }
        }

        discarded
    }

    fn isolate_shift_conflicts(&mut self, op: &sheetcore::structural::CellShift, sheet: usize, old_seq: u64) {
        use crate::collab_outbox::OutboxPayload;
        if self.doc.collab.outbox.is_empty() { return; }
        let Some(net) = self.net.as_ref().filter(|n| !n.hosting) else { return };
        let shift = sheetcore::transform::CoordTransform::from_cell_shift(sheet, op);
        let names: Vec<_> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let doc_uid = self.doc_uid;
        let conflicts = self.doc.collab.outbox.take_shift_conflicts(
            doc_uid, &net.outbox_session_id(), &names, &shift,
        );
        if conflicts.is_empty() { return; }

        let mut coord = self.current_outbox_coord();
        coord.epoch.shift_seq = old_seq;
        for (payload, before_styles) in conflicts {
            match payload {
                OutboxPayload::Cells(ops) => {
                    for op in ops {
                        self.archive_cancelled_offline_op(
                            coord.room_id.clone(), coord.epoch, &op, "工作表坐标已改变".into(),
                        );
                        self.doc.collab.shift_intro.pending_cancelled_edits += 1;
                    }
                }
                OutboxPayload::Styles { sheet, items } => {
                    let paired = self.pair_rejoin_style_baselines(sheet, items, before_styles);
                    self.doc.collab.rejoin_style_outbox.push(
                        RejoinStyleEntry { doc_uid, coord: coord.clone(), sheet, items: paired },
                    );
                }
                OutboxPayload::Merge { sheet, rect, on } => self.doc.collab.rejoin_merge_outbox.push(
                    RejoinMergeEntry { doc_uid, coord: coord.clone(), sheet, rect, before_present: !on, on },
                ),
                OutboxPayload::SheetMeta { .. } => self.doc.collab.shift_intro.pending_cancelled_edits += 1,
            }
        }
        // A sparse host patch omits cells that were blank on the host. A full
        // snapshot is necessary to remove optimistic values at those old keys.
        self.doc.collab.room_lost = true;
        self.resync_room_cell_shift();
    }

    /// The host's patch only lists flags the host already had. Flags still waiting to be sent
    /// have to move here as well, or this workbook keeps them on the old cells.
    fn move_queued_error_flags(
        &mut self,
        patch: &CellShiftPatch,
        op: &sheetcore::structural::CellShift,
        sheet: usize,
    ) {
        let Some(net) = self.net.as_ref() else { return };
        let shift = sheetcore::transform::CoordTransform::from_cell_shift(sheet, op);
        let moved =
            self.doc.collab.outbox.moved_error_flags(self.doc_uid, &net.outbox_session_id(), &shift);
        if moved.is_empty() {
            return;
        }
        self.wb.apply_move_error_flags(sheet, &moved, |(r, c)| patch.sets_ignored_error(r, c));
    }

    /// Keep live collaboration coordinates, locks, active editing state, remote cursors,
    /// and any queued rejoin outboxes consistent when a `CellShift` commits live.
    pub(super) fn on_live_cell_shift_committed(
        &mut self,
        site: u32,
        phase: CellShiftPhase,
        patch: &CellShiftPatch,
        first_ts: u64,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) {
        let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
        let target_sheet = patch.target_sheet();
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let effective_insert = patch.insert == forward;

        self.doc.collab.shift_intro.record_live_shift(
            !hosting && site == my_site,
            first_ts,
            patch.cells.len(),
            seq,
            old_seq,
            pre_clock,
        );
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
        }

        let in_shifted_band = |si: usize, r: u32, c: u32| -> bool {
            si == target_sheet
                && shift_cell_shift_coord(r, c, patch.rect, patch.horizontal, effective_insert)
                    != Some((r, c))
        };
        let touched_by_patch = |si: usize, r: u32, c: u32| -> bool {
            in_shifted_band(si, r, c)
                || patch
                    .cells
                    .iter()
                    .any(|cell| cell.sheet == si && cell.row == r && cell.col == c)
        };

        // A delayed reply may no longer hold a lock. Even an equal value
        // shifted into the old address is a different destination.
        if let Some(target) = self.editor.dv_alert.as_mut().and_then(|a| a.target.as_mut())
            && target.moved_by(touched_by_patch)
        {
            target.moved = true;
        }

        // Release any local lock entries in the shifted band / touched cells (host does not
        // shift locks across partial CellShift and already fenced other peers' active locks).
        let stale_locks: Vec<(usize, u32, u32, u32)> = self
            .doc.collab.locks
            .iter()
            .filter_map(|((ls, lr, lc), holder)| {
                touched_by_patch(ls, lr, lc).then_some((ls, lr, lc, holder.site))
            })
            .collect();
        for (ls, lr, lc, lsite) in stale_locks {
            self.doc.collab.locks.release(ls, lr, lc, lsite);
        }

        let mut cancelled_edit = false;
        if let Some((ls, lr, lc)) = self.doc.collab.my_lock {
            if touched_by_patch(ls, lr, lc) {
                self.doc.collab.my_lock = None;
                if let Some(net) = self.net.as_ref() {
                    net.release_lock(ls, lr, lc);
                }
                if self.is_on_edit_origin_doc()
                    && self.editor.edit_sheet.unwrap_or(self.sheet_idx) == ls
                    && self.editor.edit_sel == Some((lr, lc))
                {
                    if self.editing.take().is_some() {
                        cancelled_edit = true;
                    }
                    self.doc.collab.pending_edit = None;
                    self.editor.edit_doc_uid = None;
                    self.editor.edit_sel = None;
                    self.editor.edit_sheet = None;
                }
            }
        }
        if let Some((ls, lr, lc)) = self.doc.collab.requested_lock {
            if touched_by_patch(ls, lr, lc) {
                self.doc.collab.requested_lock = None;
                self.doc.collab.pending_edit = None;
                if let Some(net) = self.net.as_ref() {
                    net.release_lock(ls, lr, lc);
                }
                if self.is_on_edit_origin_doc()
                    && self.editor.edit_sheet.unwrap_or(self.sheet_idx) == ls
                    && self.editor.edit_sel == Some((lr, lc))
                {
                    if self.editing.take().is_some() {
                        cancelled_edit = true;
                    }
                    self.editor.edit_doc_uid = None;
                    self.editor.edit_sel = None;
                    self.editor.edit_sheet = None;
                }
            }
        }
        if self.is_on_edit_origin_doc() {
            let edit_sheet = self.editor.edit_sheet.unwrap_or(self.sheet_idx);
            let active_edit_cell = self
                .editor.edit_sel
                .or_else(|| self.editing.is_some().then_some(self.sel));
            if let Some((er, ec)) = active_edit_cell {
                if touched_by_patch(edit_sheet, er, ec) {
                    if self.editing.take().is_some() {
                        cancelled_edit = true;
                    }
                    self.doc.collab.pending_edit = None;
                    self.editor.edit_doc_uid = None;
                    self.editor.edit_sel = None;
                    self.editor.edit_sheet = None;
                }
            }
        }

        // Shift or remove remote cursors on the target sheet.
        let old_remote = std::mem::take(&mut self.doc.collab.remote);
        for (rsite, (rsh, rname, rcol, rr, rc, er, ec)) in old_remote {
            if rsh == target_sheet {
                if let Some((nr, nc)) =
                    shift_cell_shift_coord(rr, rc, patch.rect, patch.horizontal, effective_insert)
                {
                    let (ner, nec) = shift_cell_shift_coord(
                        er,
                        ec,
                        patch.rect,
                        patch.horizontal,
                        effective_insert,
                    )
                    .unwrap_or((nr, nc));
                    self.doc.collab.remote
                        .insert(rsite, (rsh, rname, rcol, nr, nc, ner, nec));
                }
            } else {
                self.doc.collab.remote
                    .insert(rsite, (rsh, rname, rcol, rr, rc, er, ec));
            }
        }

        if !hosting && site != my_site && !self.doc.collab.outbox.is_empty() {
            let op = sheetcore::structural::CellShift::new(
                patch.rect,
                if patch.horizontal { sheetcore::cells::Shift::Horizontal } else { sheetcore::cells::Shift::Vertical },
                effective_insert,
            );
            self.move_queued_error_flags(patch, &op, target_sheet);
            self.isolate_shift_conflicts(&op, target_sheet, old_seq);
        }

        // Discard any queued rejoin outboxes from older shift epochs.
        let discarded = self.discard_stale_rejoin_outboxes();
        if discarded > 0 {
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc.collab.shift_intro
                .pending_cancelled_edits
                .saturating_add(discarded);
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
        }
        if cancelled_edit {
            self.status.push_str("；当前编辑单元格受位移影响，已取消编辑");
        }
    }

    /// 插入/删除单元格（down_or_up: true=插入；horizontal: true=右移/左移）
    pub(super) fn shift_cells(&mut self, insert: bool, horizontal: bool) {
        if self.edit_blocked() {
            return;
        }
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let mut rect = self.sel_rect();
        if !insert && !horizontal {
            let Some(next) = self.delete_blocks_shift_up(rect) else {
                return;
            };
            rect = next;
        }
        // 整行/整列选择时直接走稀疏结构变更，避免展开千万格坐标卡死
        if rect.1 == 0 && rect.3 >= 16_383 {
            if insert {
                let n = rect.2 - rect.0 + 1;
                self.structural(sheetcore::structural::Structural::InsertRows { at: rect.0, n });
            } else {
                self.delete_rows_range(rect.0, rect.2);
            }
            return;
        }
        if rect.0 == 0 && rect.2 >= 1_048_575 {
            let n = rect.3 - rect.1 + 1;
            self.structural(if insert {
                sheetcore::structural::Structural::InsertCols { at: rect.1, n }
            } else {
                sheetcore::structural::Structural::DeleteCols { at: rect.1, n }
            });
            return;
        }
        let si = self.sheet_idx;
        let direction = if horizontal {
            sheetcore::cells::Shift::Horizontal
        } else {
            sheetcore::cells::Shift::Vertical
        };
        let op = sheetcore::structural::CellShift::new(rect, direction, insert);
        if let Err(msg) =
            crate::doc_io::xls_bounds_guard::check_cell_shift_bounds(&self.wb, si, &op)
        {
            self.status = msg.clone();
            self.doc.load.push_notice(
                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
            );
            return;
        }
        let intent = TxIntent::from_cell_shift(si, &op);
        if let Err(err) = WorkbookTx::preflight(&self.wb, &intent) {
            self.status = err.message().into();
            return;
        }
        let sh = self.wb.sheet(si);

        let (r1, c1, last_row, last_col) =
            moved_extent(sh, rect, horizontal, if insert { op.count() } else { 0 });
        let area = u64::from(last_row - r1 + 1) * u64::from(last_col - c1 + 1);
        if area > MAX_SPARSE_SHIFT_CELLS {
            self.status = "插入/删除单元格影响范围过大，请改用整行或整列插入/删除".into();
            return;
        }
        let mut keys = sheetcore::undo::rect_keys(r1, c1, last_row, last_col);
        let affected = op.affected_formula_positions(sh, &sh.name);
        let rewrites_local_formula = !affected.is_empty();
        keys.extend(affected);
        keys.sort_unstable();
        keys.dedup();
        let label = if insert {
            "插入单元格"
        } else {
            "删除单元格"
        };
        if !self.write_preflight_on(si, &keys, label) {
            return;
        }
        if self.net.is_some() {
            self.request_room_shift(si, op);
            return;
        }
        if !self.doc.collab.room_lost
            && !self.has_external_ref_candidates()
            && !rewrites_local_formula
            && op.has_empty_ray_and_no_foreign_targets(&self.wb, si)
        {
            self.status = "所选方向没有需要移动的内容或引用".into();
            return;
        }
        let focus = (si, self.sel.0, self.sel.1);
        let (_entry_id, effects) = match self.execute_local_tx(intent, Some(label.to_string()), focus) {
            Ok(ok) => ok,
            Err(TxError::NoOp) => return,
            Err(err) => {
                self.status = err.message().into();
                return;
            }
        };
        self.status = if insert {
            if horizontal {
                "已插入单元格（右侧右移）"
            } else {
                "已插入单元格（下方下移）"
            }
            .into()
        } else if horizontal {
            "已删除单元格（左侧左移）".into()
        } else {
            "已删除单元格（上方上移）".into()
        };
        if effects.detached_sources {
            self.status
                .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
        }
        if self.wb.biff8_source.is_some() {
            let reason = if insert {
                "局部插入单元格移位"
            } else {
                "局部删除单元格移位"
            };
            let (tail, _) = crate::doc_io::xls_bounds_guard::biff8_structural_ceiling_notice(
                &self.wb,
                self.doc_uid,
                reason,
            );
            self.status.push_str(&tail);
        }
    }

    /// “下方单元格上移”只删除筛选后可见的单元格，多段选区合成一次事务。
    ///
    /// 选区整理后仍是一个普通矩形、且单次位移能够处理时返回该矩形，由 [`Self::shift_cells`]
    /// 继续走逐格历史与协作通道。返回 `None` 表示已处理完毕或已给出原因。
    fn delete_blocks_shift_up(
        &mut self,
        primary: (u32, u32, u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        let picked = if self.doc.view.extra_sel.is_empty() {
            vec![primary]
        } else {
            self.sel_rects()
        };
        let full_rows = |b: &BandRowIntervals| b.cols == (0, sheetcore::sync::MAX_COLS - 1);
        let full_cols = |b: &BandRowIntervals| b.rows == [(0, sheetcore::sync::MAX_ROWS - 1)];
        let picked_bands = BandRowIntervals::from_rects(&picked);
        // 整行、整列由各自的结构命令处理，它们同样会保留筛选隐藏行。
        if picked_bands.iter().all(full_rows) || picked_bands.iter().all(full_cols) {
            if picked.len() == 1 {
                return Some(primary);
            }
            let is_col = !picked_bands.iter().all(full_rows);
            let intervals = if is_col {
                picked_bands.iter().map(|b| b.cols).collect()
            } else {
                picked_bands.into_iter().flat_map(|b| b.rows).collect()
            };
            crate::structural_ops::delete_axis_intervals(self, is_col, intervals);
            return None;
        }

        let si = self.sheet_idx;
        let blocks = self.visible_rects_for_filter(&picked);
        let bands = BandRowIntervals::from_rects(&blocks);
        if bands.is_empty() {
            self.status = "选区内没有可删除的可见单元格（筛选隐藏行已保留）".into();
            return None;
        }
        if let [band] = bands.as_slice()
            && let [(top, bottom)] = band.rows[..]
        {
            let rect = (top, band.cols.0, bottom, band.cols.1);
            if self.single_shift_up_fits(si, rect) {
                return Some(rect);
            }
        }
        if bands.len() > MAX_DELETE_BANDS {
            self.status = "选区的列分布过于零散，请缩小选区后再删除单元格".into();
            return None;
        }
        self.execute_band_delete(si, bands);
        None
    }

    /// 单次位移会逐格记录撤销，影响面过大，或碰到筛选、透视表时改用批量事务。
    fn single_shift_up_fits(&self, si: usize, rect: (u32, u32, u32, u32)) -> bool {
        use sheetcore::structural::{CellShift, CellShiftConflict};
        let op = CellShift::new(rect, sheetcore::cells::Shift::Vertical, false);
        let batch_only = matches!(
            WorkbookTx::preflight(&self.wb, &TxIntent::from_cell_shift(si, &op)),
            Err(TxError::Conflict(CellShiftConflict::Pivot | CellShiftConflict::AutoFilter))
        );
        let (r1, c1, r2, c2) = moved_extent(self.wb.sheet(si), rect, false, 0);
        !batch_only && u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) <= MAX_SPARSE_SHIFT_CELLS
    }

    /// 离线时立即提交。协作时先由主持人确认，各成员再各自重放同一组列带。
    fn execute_band_delete(&mut self, si: usize, bands: Vec<BandRowIntervals>) {
        const LABEL: &str = "删除单元格";
        let intent = TxIntent::from_delete_band_row_intervals(si, bands.clone());
        if let Err(err) = WorkbookTx::preflight(&self.wb, &intent) {
            self.status = err.message().into();
            return;
        }
        for band in &bands {
            let (top, bottom) = (band.first_row(), band.rows.last().map_or(0, |r| r.1));
            let rect = (top, band.cols.0, bottom, band.cols.1);
            let sh = self.wb.sheet(si);
            // 只有受保护的工作表才需要知道上移会波及哪些单元格和公式。
            let (extent, formulas) = if sh.protection.is_some() {
                let op = sheetcore::structural::CellShift::new(
                    rect,
                    sheetcore::cells::Shift::Vertical,
                    false,
                );
                (moved_extent(sh, rect, false, 0), op.affected_formula_positions(sh, &sh.name))
            } else {
                (rect, Vec::new())
            };
            if !self.check_sparse_rect_preflight(si, extent, &formulas, LABEL) {
                return;
            }
        }

        if self.net.is_some() {
            let sent = DeleteBandRowsPatch::prepare(&self.wb, si, bands, "")
                .and_then(|patch| self.request_room_tx(RoomTxPatch::DeleteBandRows(patch)));
            self.status = match sent {
                Ok(_) => format!("正在等待主持人确认{LABEL}"),
                Err(reason) => reason,
            };
            return;
        }
        let before = BandDeleteReport::before(&self.wb, si);
        let focus = (si, self.sel.0, self.sel.1);
        match self.execute_local_tx(intent, Some(LABEL.into()), focus) {
            Ok((_, effects)) => {
                self.finish_band_delete(si, &bands, &before, effects.detached_sources, true);
            }
            Err(TxError::NoOp) => {}
            Err(err) => self.status = err.message().into(),
        }
    }

    /// 删除完成后收起选区并说明连带变化，离线提交和主持人确认后共用。
    fn finish_band_delete(
        &mut self,
        si: usize,
        bands: &[BandRowIntervals],
        before: &BandDeleteReport,
        detached_sources: bool,
        collapse_selection: bool,
    ) {
        if collapse_selection {
            // 原来的多段选区已失去意义，停在删除起点之后的第一行可见行。
            let top = bands.iter().map(BandRowIntervals::first_row).min().unwrap_or(0);
            let cols = bands.first().map_or((0, 0), |b| b.cols);
            let last_row = sheetcore::sync::MAX_ROWS - 1;
            let row = self
                .wb
                .sheet(si)
                .hidden_rows
                .complement_in(top, last_row)
                .first()
                .map_or(top, |r| r.0);
            self.interaction.nav_rect = None;
            self.doc.view.extra_sel.clear();
            self.doc.view.bump_extra_sel_rev();
            self.sel = (row, cols.0);
            self.sel_end = (row, cols.1);
            self.ensure_visible();
        }

        let count = sheetcore::band_delete::deleted_cell_count(bands);
        self.status = format!("已删除 {count} 个单元格，下方单元格已上移");
        if before.kept_hidden {
            self.status.push_str("（筛选隐藏行已保留）");
        }
        let removed = before.pivots.len().saturating_sub(self.wb.pivots.len());
        let resized = self.wb.pivots.iter().any(|p| {
            before.pivots.iter().any(|&(id, source)| id == p.id && source != p.spec.source)
        });
        if resized {
            self.status.push_str("；透视表数据源范围已同步，刷新透视表后更新结果");
        }
        if removed > 0 {
            self.status
                .push_str(&format!("；已移除 {removed} 个报表区域被删除的透视表"));
        }
        if detached_sources {
            self.status
                .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
        }
    }

    fn request_room_shift(&mut self, sheet: usize, op: sheetcore::structural::CellShift) {
        if self.flush_before_ordered_change().is_err() {
            return;
        }
        let intent = TxIntent::from_cell_shift(sheet, &op);
        if let Err(err) = WorkbookTx::preflight(&self.wb, &intent) {
            self.status = err.message().into();
            return;
        }
        let Some(patch) = TxPatch::prepare(&self.wb, &intent).and_then(TxPatch::into_cell_shift) else {
            self.status = "单元格位移范围无效，未执行操作".into();
            return;
        };
        if let Err(reason) = self.check_room_cell_shift(
            self.net.as_ref().unwrap().site,
            CellShiftPhase::Forward,
            &patch,
        ) {
            self.status = reason;
            return;
        }
        let Ok(id) = getrandom::u64() else {
            self.status = "无法创建本次协作操作，请重试".into();
            return;
        };
        if let Err(reason) = self.net.as_ref().unwrap().request_cell_shift(
            id,
            CellShiftPhase::Forward,
            Arc::new(patch),
        ) {
            self.status = reason;
        } else {
            self.status = "正在等待主持人确认单元格位移".into();
        }
    }

    pub(super) fn request_room_shift_replay(
        &mut self,
        id: u64,
        patch: Arc<CellShiftPatch>,
        redo: bool,
    ) -> bool {
        if !self
            .undo
            .room_shift_history_matches(&self.wb, redo, self.net.is_none())
        {
            self.status = "关联工作表或单元格已更改，已保留历史记录".into();
            return false;
        }
        let phase = if redo {
            CellShiftPhase::Redo
        } else {
            CellShiftPhase::Undo
        };
        let Some(net) = &self.net else {
            if let Err(reason) = self.check_room_cell_shift_protection(0, phase, &patch) {
                self.status = reason;
                return false;
            }
            let effective_op = sheetcore::structural::CellShift::new(
                patch.rect,
                if patch.horizontal {
                    sheetcore::cells::Shift::Horizontal
                } else {
                    sheetcore::cells::Shift::Vertical
                },
                patch.insert == redo,
            );
            if let Err(err) = WorkbookTx::preflight(
                &self.wb,
                &TxIntent::from_cell_shift(patch.target_sheet(), &effective_op),
            ) {
                self.status = err.message().into();
                return false;
            }
            let tx_patch = TxPatch::from_cell_shift((*patch).clone());
            if !tx_patch.matches_replica(&self.wb, redo)
                || !tx_patch.apply_committed(&mut self.wb, redo)
            {
                self.status = "关联单元格、批注或数据源已更改，已保留历史记录".into();
                return false;
            }
            self.finish_shift_edit();
            let ext_changes: Vec<_> =
                sheetcore::xlinks::ExternalRefChange::from_cell_shift_patch(&patch, redo)
                    .into_iter()
                    .collect();
            self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
            self.finish_room_shift_history(id, phase, patch);
            self.status = if redo {
                "已重做单元格位移"
            } else {
                "已撤销单元格位移"
            }
            .into();
            return true;
        };
        let site = net.site;
        let result = self
            .check_room_cell_shift(site, phase, &patch)
            .and_then(|()| {
                self.net
                    .as_ref()
                    .unwrap()
                    .request_cell_shift(id, phase, patch)
            });
        if let Err(reason) = result {
            self.status = reason;
            return false;
        }
        self.status = "正在等待主持人确认单元格位移".into();
        true
    }

    pub(super) fn validate_room_shift_request(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: Arc<CellShiftPatch>,
    ) -> Result<Arc<CellShiftPatch>, String> {
        if matches!(phase, CellShiftPhase::Forward) {
            let intent = TxIntent::from_cell_shift(patch.target_sheet(), &patch.operation());
            if let Err(err) = WorkbookTx::preflight(&self.wb, &intent) {
                return Err(err.message().into());
            }
        }
        let canonical = if matches!(phase, CellShiftPhase::Forward) {
            use sheetcore::cell_shift_patch::ShiftRequestError;
            let native = self
                .net
                .as_ref()
                .is_none_or(|net| net.supports_native_shift());
            Arc::new(patch.canonical_forward_for_room(&self.wb, native).map_err(
                |err| match err {
                    ShiftRequestError::Changed => "目标区域已更改，请重新执行插删操作",
                    ShiftRequestError::NeedsUpgrade => crate::net::NATIVE_SHIFT_NEEDS_UPGRADE,
                },
            )?)
        } else {
            patch
        };
        self.check_room_cell_shift(site, phase, &canonical)?;
        Ok(canonical)
    }

    fn check_room_cell_shift(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &CellShiftPatch,
    ) -> Result<(), String> {
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let sheet = patch.target_sheet();
        let target = self
            .wb
            .sheets
            .get(sheet)
            .ok_or("目标工作表已更改，已保留历史记录")?;
        if self.doc.calc.deps_pending {
            return Err("工作簿正在建立依赖关系，请稍后重试".into());
        }
        if patch.needs_native_shift() && self.net.as_ref().is_some_and(|n| !n.supports_native_shift()) {
            return Err(crate::net::NATIVE_SHIFT_NEEDS_UPGRADE.into());
        }
        if !patch.declared_dynamic.is_empty()
            && self.net.as_ref().is_some_and(|n| !n.supports_dynamic_array_tx())
        {
            return Err(
                "当前协作房间存在旧版客户端，暂不支持位移包含动态数组公式的单元格，请升级客户端后再试"
                    .into(),
            );
        }
        let effective_op = sheetcore::structural::CellShift::new(
            patch.rect,
            if patch.horizontal {
                sheetcore::cells::Shift::Horizontal
            } else {
                sheetcore::cells::Shift::Vertical
            },
            patch.insert == forward,
        );
        if !self.doc.collab.outbox.is_empty()
            && let Some(net) = self.net.as_ref().filter(|n| n.hosting && n.site != site)
        {
            let shift = sheetcore::transform::CoordTransform::from_cell_shift(sheet, &effective_op);
            let names: Vec<_> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            if self.doc.collab.outbox.intersects_shift(self.doc_uid, &net.outbox_session_id(), &names, &shift) {
                return Err("主持人正在同步受影响区域的编辑，请稍后重试".into());
            }
        }
        if let Err(err) =
            WorkbookTx::preflight(&self.wb, &TxIntent::from_cell_shift(sheet, &effective_op))
        {
            return Err(err.message().into());
        }
        if !matches!(phase, CellShiftPhase::Forward) {
            let matches = if self.net.as_ref().is_some_and(|net| net.hosting) {
                patch.matches(&self.wb, forward)
            } else {
                patch.matches_replica(&self.wb, forward)
            };
            if !matches {
                return Err("关联单元格、批注或数据源已更改，已保留历史记录".into());
            }
        }
        let (r1, c1, r2, c2) = patch.rect;
        let distance = if patch.insert == forward {
            if patch.horizontal {
                c2 - c1 + 1
            } else {
                r2 - r1 + 1
            }
        } else {
            0
        };
        let rect = moved_extent(target, patch.rect, patch.horizontal, distance);
        // Inserted and vacated cells fall back to the locked default, so an undo is judged by
        // the styles the original shift was allowed to move.
        let locked = if matches!(phase, CellShiftPhase::Undo) {
            target.protection.as_ref().is_some_and(|p| p.sheet)
                && patch.cells.iter().filter(|c| c.sheet == sheet).any(|c| {
                    let style = c.resolve_style(false, &patch.style_palette).0;
                    self.original_cell_locked(Some(site), sheet, c.row, c.col, style)
                })
        } else {
            target.protection.as_ref().is_some_and(|p| p.sheet)
                && crate::column_clip::rect_has_any_locked_with_ranges(
                    &self.wb,
                    target,
                    rect,
                    |pr| self.range_edit_allowed_for_site(site, target.identity, pr),
                )
        };
        if locked {
            return Err("位移区域包含受保护的单元格".into());
        }
        if self.doc.collab.locks.iter().any(|((si, r, c), _)| {
            si == sheet
                && (rect.0..=rect.2).contains(&r)
                && (rect.1..=rect.3).contains(&c)
                && self.doc.collab.locks.is_locked_by_other(si, r, c, site)
        }) {
            return Err("位移区域正由其他成员编辑，已保留历史记录".into());
        }
        for cell in &patch.cells {
            let (si, r, c) = (cell.sheet, cell.row, cell.col);
            // Formulas on other sheets only follow the moved cells, as in Excel.
            let protected = si == sheet
                && !matches!(phase, CellShiftPhase::Undo)
                && target.protection.as_ref().is_some_and(|p| p.sheet)
                && self.cell_locked_for_site(site, si, r, c);
            if protected || self.doc.collab.locks.is_locked_by_other(si, r, c, site)
            {
                return Err("关联单元格已锁定，已保留历史记录".into());
            }
            if !matches!(phase, CellShiftPhase::Forward)
                && self
                    .doc.collab.peer
                    .as_ref()
                    .is_some_and(|peer| peer.cells.changed_by_other(&(si, r, c), site))
            {
                return Err("关联单元格已由其他成员修改，已保留历史记录".into());
            }
        }
        Ok(())
    }

    /// Whether a cell with its recorded `style` (`None` inherits its row, column or default)
    /// is locked under the current protection of `si`.
    fn original_cell_locked(
        &self,
        site: Option<u32>,
        si: usize,
        r: u32,
        c: u32,
        style: Option<&sheetcore::style::CellStyle>,
    ) -> bool {
        let sh = self.wb.sheet(si);
        let locked = style.map_or_else(
            || {
                let inherited = sh.row_styles.get(&r).or_else(|| sh.col_styles.get(&c));
                self.wb.styles.get(inherited.copied().unwrap_or(0)).locked
            },
            |st| st.locked,
        );
        locked
            && !sh
                .protected_ranges
                .iter()
                .any(|pr| pr.contains(r, c) && site.map_or_else(
                    || self.range_edit_allowed(sh.identity, pr),
                    |site| self.range_edit_allowed_for_site(site, sh.identity, pr),
                ))
    }

    pub(super) fn commit_room_cell_shift(
        &mut self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<CellShiftPatch>,
        first_ts: u64,
    ) -> bool {
        let forward = !matches!(phase, CellShiftPhase::Undo);
        if !patch.can_install(&self.wb) {
            self.resync_room_cell_shift();
            return false;
        }
        if self
            .net
            .as_ref()
            .is_some_and(|n| !n.hosting && !n.supports_native_shift())
            && patch.incomplete_legacy_replay(&self.wb)
        {
            self.handle_protocol_mismatch_rejection(crate::net::NATIVE_SHIFT_NEEDS_UPGRADE.into());
            return false;
        }
        let local = self.net.as_ref().is_some_and(|n| n.site == site);
        let sheet = patch.target_sheet();
        let label = if patch.insert {
            "插入单元格"
        } else {
            "删除单元格"
        };
        let mut captured = Vec::new();
        if local && matches!(phase, CellShiftPhase::Forward) {
            for group in patch.cells.chunk_by(|a, b| a.sheet == b.sheet) {
                let si = group[0].sheet;
                let keys: Vec<_> = group.iter().map(|c| (c.row, c.col)).collect();
                captured.push((si, sheetcore::undo::capture(self.wb.sheet(si), si, &keys)));
            }
        }
        let coverage = self.capture_pre_structural_coverage();
        let mut all_applied = true;
        let carries_results = patch.carries_formula_values();
        let ops = crate::net::cell_shift_ops(site, first_ts, &patch, phase);
        let mut newer_on_target = std::collections::HashSet::new();
        let mut changed = Vec::new();
        for (cell, op) in patch.cells.iter().zip(ops) {
            let value = sheetcore::Cell {
                value: (&op.value).into(),
                formula: op.formula.clone(),
            };
            if self.doc.collab.peer.as_mut().is_none_or(|p| p.apply(op)) {
                let sheet = self.wb.sheet_mut(cell.sheet);
                if patch.install_cell_input(sheet, cell, value, carries_results) {
                    changed.push((cell.sheet, cell.row, cell.col));
                }
                cell.apply_style(&mut self.wb, forward);
            } else {
                all_applied = false;
                if cell.sheet == sheet {
                    newer_on_target.insert((cell.row, cell.col));
                }
            }
        }
        patch.replay_metadata_for_cells(&mut self.wb, forward, |row, col| {
            !newer_on_target.contains(&(row, col))
        });
        self.audit_note_room_cells(site, &changed);
        self.finish_shift_edit();
        let ext_changes: Vec<_> =
            sheetcore::xlinks::ExternalRefChange::from_cell_shift_patch(&patch, forward)
                .into_iter()
                .collect();
        self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
        if all_applied {
            self.record_post_structural_coverage(coverage);
        }
        if local {
            if let Some(net) = &self.net {
                net.finish_structure();
            }
            if matches!(phase, CellShiftPhase::Forward) {
                for (si, before) in captured {
                    let deltas = sheetcore::undo::finish(before, self.wb.sheet(si));
                    if !deltas.is_empty() {
                        self.record_revision(label, &deltas);
                    }
                }
            }
            self.finish_room_shift_history(id, phase, patch);
        } else {
            self.record_remote_note_revision(site, "远端单元格位移", sheet, label.into());
        }
        self.status = match phase {
            CellShiftPhase::Forward => format!("已{label}"),
            CellShiftPhase::Undo => format!("已撤销{label}"),
            CellShiftPhase::Redo => format!("已重做{label}"),
        };
        true
    }

    pub(super) fn resync_room_cell_shift(&mut self) {
        self.status = "工作表与主持人快照不一致，正在重新同步".into();
        if let Some(net) = &self.net {
            net.request_snapshot_resync();
        }
    }

    fn finish_shift_edit(&mut self) {
        let effects = TxEffects {
            recalc: RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed: true,
            structural: false,
            detached_sources: false,
            revision_deltas: Default::default(),
            touched_sheets: Vec::new(),
            new_focus: None,
            external_ref_changes: Vec::new(),
        };
        self.apply_tx_effects("", &effects);
    }

    pub(super) fn discard_room_peer(&mut self) {
        if let Some(peer) = self.doc.collab.peer.take() {
            self.undo.preserve_room_shift_ownership(&peer);
        }
    }

    pub(super) fn finish_room_shift_history(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<CellShiftPatch>,
    ) {
        if matches!(phase, CellShiftPhase::Forward) {
            if patch.can_install(&self.wb) {
                self.undo.push_room_cell_shift(id, patch, &self.wb);
            }
            return;
        }
        let redo = matches!(phase, CellShiftPhase::Redo);
        let entry = if redo {
            self.undo.top_redo_id()
        } else {
            self.undo.top_undo_id()
        };
        if !self.undo.confirm_room_cell_shift(id, redo) {
            return;
        }
        if let Some(entry) = entry {
            if redo {
                self.audit_on_redo(entry);
            } else {
                self.audit_on_undo(entry);
            }
        }
        if patch.can_install(&self.wb) {
            if self.sheet_idx != patch.target_sheet() {
                self.switch_sheet_view(patch.target_sheet());
            }
            self.doc.view.extra_sel.clear();
            self.sel = (patch.rect.0, patch.rect.1);
            self.sel_end = self.sel;
            self.interaction.nav_rect = None;
            self.ensure_visible();
        }
    }

    pub(crate) fn request_room_defined_names(
        &mut self,
        intent: DefinedNameIntent,
    ) -> Result<bool, TxError> {
        match self.request_room_defined_names_tracked(intent) {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Ok(false),
            Err(TxError::CollabRejected) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn request_room_defined_names_tracked(
        &mut self,
        intent: DefinedNameIntent,
    ) -> Result<Option<u64>, TxError> {
        let tx_intent = TxIntent::DefinedNames(intent.clone());
        WorkbookTx::preflight(&self.wb, &tx_intent)?;
        let Some(patch) = DefinedNamesPatch::prepare(&self.wb, &intent) else {
            return Ok(None);
        };
        match self.request_room_tx(RoomTxPatch::DefinedNames(patch)) {
            Ok(tx_id) => {
                self.status = "正在等待主持人确认名称更改".into();
                Ok(Some(tx_id))
            }
            Err(reason) => {
                self.status = reason;
                Err(TxError::CollabRejected)
            }
        }
    }

    pub(crate) fn request_room_axis_permute(
        &mut self,
        sheet: usize,
        axis: Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Result<bool, String> {
        let Some(intent) = TxIntent::from_axis_move(sheet, axis, from, n, drop) else {
            return Ok(false);
        };
        if let Err(err) = WorkbookTx::preflight(&self.wb, &intent) {
            return Err(err.message().into());
        }
        let Some(patch) = AxisPermutePatch::from_drop(&self.wb, sheet, axis, from, n, drop) else {
            // Geometrical no-op already returned before preflight.
            return Err("本次移动的引用或对象无法完整恢复，请改为移动完整区域".into());
        };
        self.request_room_tx(RoomTxPatch::AxisPermute(patch))?;
        self.status = if axis == Axis::Row {
            "正在等待主持人确认移动行".into()
        } else {
            "正在等待主持人确认移动列".into()
        };
        Ok(true)
    }

    pub(crate) fn submit_sheet_tab_intent_in_room(
        &mut self,
        tab: sheetcore::tx::SheetTabIntent,
        label: Option<String>,
    ) -> Result<u64, TxError> {
        use sheetcore::tx::{SheetTabIntent, SheetTabPatch};
        match &tab {
            SheetTabIntent::Rename { index, name } => {
                if self
                    .wb
                    .sheets
                    .get(*index)
                    .is_some_and(|s| s.name == name.trim())
                {
                    return Err(TxError::NoOp);
                }
            }
            SheetTabIntent::Visibility { index, visibility } => {
                if self
                    .wb
                    .sheets
                    .get(*index)
                    .is_some_and(|s| s.visibility() == *visibility)
                {
                    return Err(TxError::NoOp);
                }
            }
            _ => {}
        }
        let Some(patch) = SheetTabPatch::prepare_intent(&self.wb, &tab) else {
            return Err(TxError::InvalidSheetName);
        };
        self.submit_room_sheet_tab_patch(patch, label.as_deref()).map_err(|reason| {
            self.status = reason;
            TxError::CollabRejected
        })
    }

    pub(crate) fn submit_room_sheet_tab_ops(
        &mut self,
        ops: Vec<sheetcore::tx::SheetTabOp>,
        label: Option<&str>,
    ) -> Result<(), String> {
        self.submit_room_sheet_tab_ops_tracked(ops, label).map(|_| ())
    }

    pub(crate) fn submit_room_sheet_tab_ops_tracked(
        &mut self,
        ops: Vec<sheetcore::tx::SheetTabOp>,
        label: Option<&str>,
    ) -> Result<u64, String> {
        let Some(patch) = sheetcore::tx::SheetTabPatch::prepare_ops(&self.wb, ops) else {
            return Err("工作表操作无效或名称冲突".into());
        };
        self.submit_room_sheet_tab_patch(patch, label)
    }

    fn submit_room_sheet_tab_patch(
        &mut self,
        patch: sheetcore::tx::SheetTabPatch,
        label: Option<&str>,
    ) -> Result<u64, String> {
        let wait_label = label.unwrap_or_else(|| patch.label());
        let transaction = self.request_room_tx(RoomTxPatch::SheetTab(patch))?;
        self.status = format!("正在等待主持人确认{wait_label}");
        Ok(transaction)
    }

    pub(crate) fn submit_canvas_objects_in_room(
        &mut self,
        patch: sheetcore::tx::CanvasObjectsPatch,
    ) -> Result<u64, String> {
        let wait_label = patch.label().to_owned();
        let transaction = self.request_room_tx(RoomTxPatch::CanvasObjects(patch))?;
        self.status = format!("正在等待主持人确认{wait_label}");
        Ok(transaction)
    }

    /// Execute an Excel Table (`ListObject`) lifecycle or design intent.
    ///
    /// Offline: commits atomically through `WorkbookTx` with 1-step Undo/Redo.
    /// In collaboration (host & guest equal): submits `RoomTxPatch::Table` for
    /// host CAS arbitration, LWW cell-op accounting, broadcast, and room Undo/Redo.
    ///
    /// Returns `Ok(true)` when applied immediately offline, `Ok(false)` when
    /// submitted asynchronously to the collaboration room (or no-op), and `Err`
    /// when blocked or rejected.
    pub(crate) fn execute_table_intent(
        &mut self,
        intent: sheetcore::table_sync::TableIntent,
    ) -> Result<bool, String> {
        self.execute_table_intent_tracked(intent)
            .map(|(applied, _)| applied)
    }

    pub(crate) fn execute_table_intent_tracked(
        &mut self,
        intent: sheetcore::table_sync::TableIntent,
    ) -> Result<(bool, Option<u64>), String> {
        if self.waiting_for_shared_snapshot() {
            return Err(self.status.clone());
        }
        if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
            let msg = "正在等待宿主确认插删操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.calc.deps_pending {
            let msg = "大型工作簿正在后台构建依赖图，请稍候再操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.collab.room_lost {
            let msg = "协作连接已断开，请重连后再修改表格".to_string();
            self.set_status_warn(msg.clone());
            return Err(msg);
        }
        if self.net.is_some() {
            let patch = match sheetcore::table_sync::TablePatch::prepare(&self.wb, &intent) {
                Ok(p) => p,
                Err(sheetcore::table_sync::TablePatchError::NoChange) => return Ok((false, None)),
                Err(err) => {
                    let msg = err.message();
                    self.status = msg.clone();
                    return Err(msg);
                }
            };
            let wait_label = patch.label().to_owned();
            let tx_id = match self.request_room_tx(RoomTxPatch::Table(patch)) {
                Ok(id) => id,
                Err(reason) => {
                    self.status = reason.clone();
                    return Err(reason);
                }
            };
            self.status = format!("正在等待主持人确认{wait_label}");
            return Ok((false, Some(tx_id)));
        }
        let patch = match sheetcore::table_sync::TablePatch::prepare(&self.wb, &intent) {
            Ok(p) => p,
            Err(sheetcore::table_sync::TablePatchError::NoChange) => return Ok((false, None)),
            Err(err) => {
                let msg = err.message();
                self.status = msg.clone();
                return Err(msg);
            }
        };
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        match self.execute_local_tx(TxIntent::from_prepared_table_patch(patch), None, focus) {
            Ok(_) => Ok((true, None)),
            Err(TxError::NoOp) => Ok((false, None)),
            Err(err) => {
                let msg = err.message().to_string();
                self.status = msg.clone();
                Err(msg)
            }
        }
    }

    /// Single-prepare helper for table header rename in `cell_edit.rs`:
    /// prepares `TablePatch` once, returning `Ok(None)` on `NoChange`,
    /// `Ok(Some(applied_offline))` when committed/submitted, or `Err(msg)` on rejection.
    pub(crate) fn execute_table_intent_once(
        &mut self,
        intent: sheetcore::table_sync::TableIntent,
    ) -> Result<Option<bool>, String> {
        let patch = match sheetcore::table_sync::TablePatch::prepare(&self.wb, &intent) {
            Ok(p) => p,
            Err(sheetcore::table_sync::TablePatchError::NoChange) => return Ok(None),
            Err(err) => {
                let msg = err.message();
                self.status = msg.clone();
                return Err(msg);
            }
        };
        if self.waiting_for_shared_snapshot() {
            return Err(self.status.clone());
        }
        if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
            let msg = "正在等待宿主确认插删操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.calc.deps_pending {
            let msg = "大型工作簿正在后台构建依赖图，请稍候再操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.net.is_some() {
            if self.doc.collab.room_lost {
                let msg = "协作连接已断开，请重连后再修改表格".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            let wait_label = patch.label().to_owned();
            if let Err(reason) = self.request_room_tx(RoomTxPatch::Table(patch)) {
                self.status = reason.clone();
                return Err(reason);
            }
            self.status = format!("正在等待主持人确认{wait_label}");
            return Ok(Some(false));
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        match self.execute_local_tx(TxIntent::from_prepared_table_patch(patch), None, focus) {
            Ok(_) => Ok(Some(true)),
            Err(TxError::NoOp) => Ok(None),
            Err(err) => {
                let msg = err.message().to_string();
                self.status = msg.clone();
                Err(msg)
            }
        }
    }

    /// Execute a multi-interval discontiguous row deletion (filtered visible rows or
    /// blank rows). Offline uses `WorkbookTx` with 1-step Undo/Redo; in collaboration
    /// (host & guest equal) submits an atomic Gen-6 `RoomTxPatch::DeleteRowIntervals`.
    ///
    /// Returns `Ok(true)` when applied immediately offline, `Ok(false)` when submitted
    /// asynchronously to the room, and `Err` on validation/protection/lease rejection.
    pub(crate) fn execute_delete_row_intervals(
        &mut self,
        sheet: usize,
        intervals: Vec<(u32, u32)>,
        label: String,
    ) -> Result<bool, String> {
        if self.waiting_for_shared_snapshot() {
            return Err(self.status.clone());
        }
        if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
            let msg = "正在等待宿主确认插删操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.calc.deps_pending {
            let msg = "大型工作簿正在后台构建依赖图，请稍候再操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        let patch = sheetcore::room_tx::DeleteRowIntervalsPatch::prepare(
            &self.wb,
            sheet,
            intervals.clone(),
            Some(label.clone()),
        )?;
        if self.net.is_some() {
            if self.doc.collab.room_lost {
                let msg = "协作连接已断开，请重连后再删除行".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            let wait_label = patch.label().to_owned();
            self.request_room_tx(RoomTxPatch::DeleteRowIntervals(patch))?;
            self.status = format!("正在等待主持人确认{wait_label}");
            return Ok(false);
        }
        let focus = (sheet, self.sel.0, self.sel.1);
        self.execute_local_tx(
            TxIntent::from_delete_row_intervals(sheet, intervals.clone()),
            Some(label),
            focus,
        )
        .map_err(|e| e.message().to_string())?;
        let undo_id = self.undo.top_undo_id();
        self.audit_note_deleted_row_bands(None, sheet, &intervals, undo_id);
        Ok(true)
    }

    fn apply_room_table_locally(
        &mut self,
        patch: &sheetcore::table_sync::TablePatch,
        forward: bool,
        label: &str,
    ) -> bool {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_table = true;
        let res = self.execute_local_tx(
            TxIntent::from_table_patch(Arc::new(patch.clone()), forward),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_table = false;
        res.is_ok()
    }

    pub(super) fn workbook_mutation_fingerprint(&self) -> u64 {
        let peer_clock = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
        crate::collab_session::workbook_mutation_fingerprint(
            &self.wb,
            peer_clock,
            self.doc.collab.shift_intro.applied_seq,
            self.doc.collab.shift_intro.last_struct_rev,
        )
    }

    /// Cheap O(cap) early-bail check before `AxisStructuralPatch::prepare` clones the workbook:
    /// when an unprotected, non-pivot/non-array `DeleteRows`/`DeleteCols` would delete more than
    /// `MAX_STRUCTURAL_UNDO_CELLS` populated cells or explicit styles, `prepare` will deterministically
    /// decline with `AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR`, so we skip straight to legacy fallback.
    fn axis_delete_exceeds_undo_cap(
        wb: &sheetcore::Workbook,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool {
        let deleted_rect = match *op {
            sheetcore::structural::Structural::DeleteRows { at, n }
                if n > 0
                    && at
                        .checked_add(n)
                        .is_some_and(|end| end <= sheetcore::sync::MAX_ROWS) =>
            {
                (at, 0, at + n - 1, sheetcore::sync::MAX_COLS - 1)
            }
            sheetcore::structural::Structural::DeleteCols { at, n }
                if n > 0
                    && at
                        .checked_add(n)
                        .is_some_and(|end| end <= sheetcore::sync::MAX_COLS) =>
            {
                (0, at, sheetcore::sync::MAX_ROWS - 1, at + n - 1)
            }
            _ => return false,
        };
        let Some(sh) = wb.sheets.get(sheet) else {
            return false;
        };
        if sh.protection.as_ref().is_some_and(|p| p.sheet)
            || !sh.arrays.is_empty()
            || !wb.pivots.is_empty()
            || !wb.external_pivots.is_empty()
        {
            return false;
        }
        if WorkbookTx::preflight(wb, &TxIntent::from_structural(sheet, op)).is_err() {
            return false;
        }
        sheetcore::axis_structural_sync::AxisStructuralPatch::deleted_slice_exceeds_cap(
            sh,
            deleted_rect,
        )
    }

    pub(super) fn clear_host_validated_room_tx_cache(&mut self) {
        self.doc.collab.shift_intro.host_validated_room_tx = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn cache_host_validated_room_tx(
        &mut self,
        tx_id: u64,
        site: u32,
        phase: CellShiftPhase,
        doc_uid: u64,
        doc_gen: u64,
        coord_epoch: u64,
        sheet_revs_fingerprint: u64,
        patch: Arc<RoomTxPatch>,
    ) {
        self.doc.collab.shift_intro.host_validated_room_tx = Some(
            crate::collab_session::HostValidatedRoomTxCache {
                tx_id,
                site,
                phase,
                doc_uid,
                doc_gen,
                coord_epoch,
                sheet_revs_fingerprint,
                patch,
            },
        );
    }

    /// Pre-populate the single-slot cache for a freshly built `ConditionalPastePatch::between_reorder`
    /// right before `queue_room_paste` so both the inline `check_room_tx` self-check and (on Host)
    /// the immediate loopback `CheckRoomTx` skip redundant full-region `matches`/`canonical_forward`
    /// scans when `self.wb` has not changed.
    pub(super) fn precache_fresh_reorder_paste(&mut self, tx_id: u64, patch: &Arc<RoomTxPatch>) {
        self.clear_host_validated_room_tx_cache();
        let Some(site) = self.net.as_ref().map(|n| n.site) else {
            return;
        };
        if !matches!(
            &**patch,
            RoomTxPatch::ConditionalPaste(p) if p.image_assets().next().is_none()
        ) {
            return;
        }
        let fp = self.workbook_mutation_fingerprint();
        self.cache_host_validated_room_tx(
            tx_id,
            site,
            CellShiftPhase::Forward,
            self.doc_uid,
            self.doc_gen,
            self.wb.coord_epoch(),
            fp,
            Arc::clone(patch),
        );
    }

    /// Submit a reversible Gen 6 whole-row / whole-column insert or delete via
    /// `RoomTxPatch::AxisStructural` when all room members support Gen 6.
    ///
    /// Returns:
    /// - `Ok(true)` when submitted via Gen 6 `RoomTxPatch::AxisStructural`;
    /// - `Ok(false)` when caller should fall back to legacy `Msg::Structural`
    ///   (Gen 5 mixed-version room OR payload exceeds the single-frame wire cap);
    /// - `Err(msg)` when rejected by protection, lease, conflict, or connection state.
    pub(crate) fn try_request_room_axis_structural(
        &mut self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> Result<bool, String> {
        self.clear_host_validated_room_tx_cache();
        let Some(net) = self.net.as_ref() else {
            return Ok(false);
        };
        if !net.supports_peer_eq_meta() {
            return Ok(false);
        }
        if self.doc.collab.room_lost {
            return Err("协作连接已断开，请重连后再执行行列增删".into());
        }
        if Self::axis_delete_exceeds_undo_cap(&self.wb, sheet, op) {
            return Ok(false);
        }
        // A guest does not have the authoritative roster. Send a legacy forward
        // request; the host chooses the canonical patch after checking all peers.
        let continue_borders = net.hosting && net.supports_inserted_borders();
        self.flush_before_ordered_change()?;
        let pre_doc_uid = self.doc_uid;
        let pre_doc_gen = self.doc_gen;
        let pre_coord_epoch = self.wb.coord_epoch();
        let pre_fp = self.workbook_mutation_fingerprint();
        let prepare = if continue_borders {
            sheetcore::room_tx::AxisStructuralPatch::prepare_with_inserted_borders
        } else {
            sheetcore::room_tx::AxisStructuralPatch::prepare
        };
        let patch = match prepare(&self.wb, sheet, op.clone()) {
            Ok(p) => p,
            Err(err) if sheetcore::room_tx::AxisStructuralPatch::is_payload_too_large_error(&err) => {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        let wait_label = patch.label().to_owned();
        let patch_arc = Arc::new(RoomTxPatch::AxisStructural(patch));
        match self.request_room_tx_arc_inner(patch_arc.clone(), true, true) {
            Ok(tx_id) => {
                if let Some(site) = self.net.as_ref().filter(|n| n.hosting).map(|n| n.site) {
                    self.cache_host_validated_room_tx(
                        tx_id,
                        site,
                        CellShiftPhase::Forward,
                        pre_doc_uid,
                        pre_doc_gen,
                        pre_coord_epoch,
                        pre_fp,
                        patch_arc,
                    );
                }
                self.status = format!("正在等待主持人确认{wait_label}");
                Ok(true)
            }
            Err(err)
                if err.contains("超过单条消息上限")
                    || sheetcore::room_tx::AxisStructuralPatch::is_payload_too_large_error(&err) =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    /// Execute Data Subtotal (create / replace / nested / remove).
    /// Offline: commits atomically via `WorkbookTx` with 1-step Undo/Redo.
    /// In collaboration (host & guest equal): submits reversible Gen 6 `RoomTxPatch::Subtotal`.
    pub(crate) fn execute_subtotal_intent(
        &mut self,
        intent: sheetcore::room_tx::SubtotalIntent,
    ) -> Result<String, String> {
        if !self.finish_pending_edit() {
            return Err(self.status.clone());
        }
        if self.waiting_for_shared_snapshot() {
            return Err(self.status.clone());
        }
        if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
            let msg = "正在等待宿主确认插删操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.calc.deps_pending {
            let msg = "大型工作簿正在后台构建依赖图，请稍候再操作".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.net.is_some() {
            if self.doc.collab.room_lost {
                let msg = "协作连接已断开，请重连后再执行分类汇总".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            let patch = sheetcore::room_tx::SubtotalPatch::prepare(&self.wb, &intent)?;
            let wait_label = patch.label().to_owned();
            if let Err(reason) = self.request_room_tx(RoomTxPatch::Subtotal(patch)) {
                self.status = reason.clone();
                return Err(reason);
            }
            self.status = format!("正在等待主持人确认{wait_label}");
            return Ok(self.status.clone());
        }
        let sheet = intent.sheet();
        if let sheetcore::room_tx::SubtotalIntent::Apply { region, .. } = &intent
            && self
                .wb
                .sheets
                .get(sheet)
                .is_some_and(|sh| sheetcore::subtotal::region_intersects_active_filter(sh, *region))
        {
            let msg = sheetcore::subtotal::FILTER_CONFLICT.to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        let preview = self
            .wb
            .sheets
            .get(sheet)
            .is_some_and(|s| s.len() <= 5_000)
            .then(|| {
                sheetcore::room_tx::SubtotalPatch::prepare(&self.wb, &intent)
                    .ok()
                    .map(|p| (p.report(), p.removed_rows()))
            })
            .flatten();
        let focus = (sheet, self.sel.0, self.sel.1);
        let status_text = match &intent {
            sheetcore::room_tx::SubtotalIntent::Apply { func, .. } => match preview {
                Some((rep, _)) => {
                    format!("分类汇总：{} 组，插了 {} 行（{}）", rep.groups, rep.rows, func.label())
                }
                None => format!("分类汇总已完成（{}）", func.label()),
            },
            sheetcore::room_tx::SubtotalIntent::Remove { .. } => match preview {
                Some((_, removed)) if removed > 0 => format!("已移除 {removed} 行分类汇总"),
                _ => "已移除分类汇总".to_string(),
            },
        };
        self.execute_local_tx(TxIntent::from_subtotal(intent), None, focus)
            .map_err(|e| {
                let msg = if matches!(
                    e,
                    TxError::Conflict(sheetcore::structural::CellShiftConflict::Overflow)
                ) {
                    "插入后将超出工作表最后一行，分类汇总已取消".to_string()
                } else {
                    e.message().to_string()
                };
                self.status = msg.clone();
                msg
            })?;
        self.status = status_text.clone();
        Ok(status_text)
    }

    /// Plan incremental `StructuralRecalc` for a committed `AxisStructuralPatch` so
    /// collaborative row/column inserts, deletes, and small/pure-inverse undos preserve
    /// `DepGraph` instead of triggering a full `RecalcScope::Full` rebuild & `deps_pending` burst.
    fn plan_axis_structural_recalc(
        &self,
        patch: &sheetcore::room_tx::AxisStructuralPatch,
        forward: bool,
    ) -> crate::StructuralRecalc {
        if patch.sheet() >= self.wb.sheets.len() {
            return crate::StructuralRecalc::Full;
        }
        let eff = patch.effective_structural(forward);
        if forward {
            return self.structural_updates(patch.sheet(), &eff);
        }
        let undo = &patch.undo;
        let undo_changes_pivots = undo.pivots.as_ref().is_some_and(|p| {
            !p.models.is_empty()
                || !p.removed_parts.is_empty()
                || !self.wb.pivots.is_empty()
                || !self.wb.external_pivots.is_empty()
        });
        let undo_changes_formula_meta = undo.names.is_some()
            || undo.tables.is_some()
            || undo.arrays.is_some()
            || undo_changes_pivots
            || !undo.declared_dynamic.is_empty()
            || undo.hidden_rows.is_some()
            || undo.hidden_rows_user.is_some()
            || undo.filter.is_some()
            || (self.wb.precision_as_displayed
                && (!undo.row_styles.is_empty()
                    || !undo.col_styles.is_empty()
                    || !undo.restored_cells.is_empty()));
        if undo_changes_formula_meta {
            return crate::StructuralRecalc::Full;
        }
        let restored_input_count = undo
            .restored_cells
            .iter()
            .filter(|c| c.changes_input)
            .count();
        if restored_input_count == 0 {
            return self.structural_updates(patch.sheet(), &eff);
        }
        const MAX_INCREMENTAL_UNDO_RESTORED_CELLS: usize = 4_096;
        if undo.restored_cells.len() > MAX_INCREMENTAL_UNDO_RESTORED_CELLS {
            return crate::StructuralRecalc::Full;
        }
        match self.structural_updates(patch.sheet(), &eff) {
            crate::StructuralRecalc::Local(mut keys) => {
                keys.reserve(restored_input_count + undo.formula_guards.len());
                for c in &undo.restored_cells {
                    if c.changes_input {
                        keys.push((c.sheet, c.row, c.col));
                    }
                }
                for g in &undo.formula_guards {
                    keys.push((g.sheet, g.before_row, g.before_col));
                }
                keys.sort_unstable();
                keys.dedup();
                crate::StructuralRecalc::Local(keys)
            }
            // `Background` (`Deps::recalc_structural`) only models pure structural shifts
            // and does not re-index restored cell/formula payloads, so fall back to Full.
            crate::StructuralRecalc::Background(..) | crate::StructuralRecalc::Full => {
                crate::StructuralRecalc::Full
            }
        }
    }

    fn with_active_room_tx_xlink<R>(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let prev = self.doc.collab.shift_intro.active_room_tx_xlink.replace((id, phase));
        let out = f(self);
        self.doc.collab.shift_intro.active_room_tx_xlink = prev;
        out
    }

    fn apply_room_axis_structural_locally(
        &mut self,
        patch: &Arc<RoomTxPatch>,
        forward: bool,
        label: &str,
    ) -> bool {
        let RoomTxPatch::AxisStructural(ap) = &**patch else {
            return false;
        };
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let updates = self.plan_axis_structural_recalc(ap, forward);
        self.doc.collab.shift_intro.applying_room_axis_structural = true;
        let res = self.execute_local_tx_with_recalc(
            TxIntent::from_committed_room_axis_structural(Arc::clone(patch), forward),
            Some(label.to_string()),
            focus,
            Some(updates),
        );
        self.doc.collab.shift_intro.applying_room_axis_structural = false;
        res.is_ok()
    }

    fn apply_room_subtotal_locally(
        &mut self,
        patch: &sheetcore::room_tx::SubtotalPatch,
        forward: bool,
        label: &str,
    ) -> bool {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_subtotal = true;
        let res = self.execute_local_tx(
            TxIntent::from_subtotal_patch(Arc::new(patch.clone()), forward),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_subtotal = false;
        res.is_ok()
    }

    /// 返回是否有外部数据源的绑定区域因删除而失效。
    fn apply_room_band_delete_locally(
        &mut self,
        patch: &DeleteBandRowsPatch,
        forward: bool,
        label: &str,
    ) -> Option<bool> {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_band_delete = true;
        let res = self.execute_local_tx(
            TxIntent::from_delete_band_rows_patch(Arc::new(patch.clone()), forward),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_band_delete = false;
        res.ok().map(|(_, effects)| effects.detached_sources)
    }

    fn apply_room_delete_row_intervals_locally(
        &mut self,
        patch: &sheetcore::room_tx::DeleteRowIntervalsPatch,
        label: &str,
    ) -> bool {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_delete_row_intervals = true;
        let res = self.execute_local_tx(
            TxIntent::from_delete_row_intervals_patch(Arc::new(patch.clone())),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_delete_row_intervals = false;
        res.is_ok()
    }

    fn apply_room_canvas_objects_locally(
        &mut self,
        patch: &sheetcore::tx::CanvasObjectsPatch,
        forward: bool,
        label: &str,
    ) -> bool {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_canvas_objects = true;
        let res = self.execute_local_tx(
            TxIntent::from_canvas_objects(Arc::new(patch.clone()), forward),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_canvas_objects = false;
        res.is_ok()
    }

    fn apply_room_sheet_tab_locally(
        &mut self,
        patch: &sheetcore::tx::SheetTabPatch,
        forward: bool,
        label: &str,
        copy_sources: Vec<sheetcore::Sheet>,
    ) -> bool {
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.doc.collab.shift_intro.applying_room_sheet_tab = true;
        let res = self.execute_local_tx(
            TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::ApplyRoomPatch {
                patch: Arc::new(patch.clone()),
                forward,
                copy_sources,
            }),
            Some(label.to_string()),
            focus,
        );
        self.doc.collab.shift_intro.applying_room_sheet_tab = false;
        res.is_ok()
    }

    fn request_room_tx(&mut self, patch: RoomTxPatch) -> Result<u64, String> {
        self.request_room_tx_arc(Arc::new(patch))
    }

    fn request_room_tx_arc(&mut self, patch: Arc<RoomTxPatch>) -> Result<u64, String> {
        self.request_room_tx_arc_inner(patch, false, false)
    }

    fn request_room_tx_arc_inner(
        &mut self,
        patch: Arc<RoomTxPatch>,
        already_flushed: bool,
        skip_wb_matches: bool,
    ) -> Result<u64, String> {
        self.clear_host_validated_room_tx_cache();
        // Reject an unrepresentable move before consuming pending input or a history id.
        if patch.required_axis_version() >= sheetcore::sync::AXIS_INVERSE_VERSION
            && self.net.as_ref().is_some_and(|n| !n.supports_axis_version(patch.required_axis_version()))
        {
            return Err(crate::net::AXIS_INVERSE_NEEDS_UPGRADE.into());
        }
        if !already_flushed {
            self.flush_before_ordered_change()?;
        }
        let Some(net) = &self.net else {
            return Err("当前未处于协作会话".into());
        };
        if !net.supports_room_tx() {
            return Err("协作主持人版本较旧，请升级后再执行该协作操作".into());
        }
        if matches!(*patch, RoomTxPatch::AxisPermute(_)) && !net.supports_full_tx_overlay() {
            return Err("协作主持人版本较旧，不支持完整元数据快照，请升级主持人后再移动行或列".into());
        }
        if matches!(*patch, RoomTxPatch::SheetTab(_)) && !net.supports_sheet_tab_tx() {
            return Err(
                "协作主持人或房间成员版本较旧，请所有成员升级后再增删、改名、移动、复制或隐藏工作表"
                    .into(),
            );
        }
        if matches!(*patch, RoomTxPatch::CanvasObjects(_)) && !net.supports_canvas_object_tx() {
            return Err(
                "协作主持人或房间成员版本较旧，请所有成员升级客户端后再编辑形状、图表或图片".into(),
            );
        }
        if patch.needs_chart_filter_sync() && !net.supports_chart_filter_sync() {
            return Err(
                "协作主持人或房间成员版本较旧，请所有成员升级客户端后再使用图表筛选".into(),
            );
        }
        if patch.needs_cell_float() && !net.supports_cell_float() {
            return Err(crate::net::CELL_FLOAT_NEEDS_UPGRADE.into());
        }
        if patch.needs_peer_eq_gen6() && !net.supports_peer_eq_meta() {
            return Err(format!(
                "协作主持人或房间成员版本较旧，请所有成员升级客户端后再执行{}",
                patch.label()
            ));
        }
        if patch.needs_band_delete_gen10() && !net.supports_band_delete_tx() {
            return Err(crate::net::BAND_DELETE_NEEDS_UPGRADE.into());
        }
        if patch.needs_atomic_xlinks() && !net.supports_atomic_xlinks() {
            return Err(crate::net::ATOMIC_XLINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_arrays_links_gen13() && !net.supports_paste_arrays_links() {
            return Err(crate::net::PASTE_ARRAYS_LINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_native_shift() && !net.supports_native_shift() {
            return Err(crate::net::NATIVE_SHIFT_NEEDS_UPGRADE.into());
        }
        self.check_room_tx_inner(net.site, CellShiftPhase::Forward, &patch, skip_wb_matches)?;
        let Ok(id) = getrandom::u64() else {
            return Err("无法创建本次协作操作，请重试".into());
        };
        net.request_room_tx(id, CellShiftPhase::Forward, patch)?;
        Ok(id)
    }

    pub(super) fn request_room_tx_replay(
        &mut self,
        id: u64,
        patch: Arc<RoomTxPatch>,
        redo: bool,
    ) -> bool {
        self.clear_host_validated_room_tx_cache();
        if !self
            .undo
            .room_shift_history_matches(&self.wb, redo, self.net.is_none())
        {
            self.status = patch
                .as_axis_structural()
                .filter(|p| redo && p.matches(&self.wb, true))
                .and_then(|p| p.check_redo(&self.wb).err())
                .unwrap_or_else(|| "关联工作表或内容已更改，已保留历史记录".into());
            return false;
        }
        let phase = if redo {
            CellShiftPhase::Redo
        } else {
            CellShiftPhase::Undo
        };
        let Some(net) = &self.net else {
            if let Err(reason) = self.check_room_tx_protection(0, phase, &patch) {
                self.status = reason;
                return false;
            }
            let label = patch.label().to_owned();
            if let RoomTxPatch::SheetTab(st) = &*patch {
                if !st.matches_replica(&self.wb, redo)
                    || !self.with_active_room_tx_xlink(id, phase, |app| {
                        app.apply_room_sheet_tab_locally(st, redo, &label, Vec::new())
                    })
                {
                    self.status = "关联工作表已更改，已保留历史记录".into();
                    return false;
                }
                self.finish_room_tx_history_owned(id, phase, patch, false);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            if let RoomTxPatch::CanvasObjects(co) = &*patch {
                let sheets = co.referenced_sheets();
                let any_shapes = sheets.iter().any(|&s| co.affects_textboxes(s));
                let any_charts = sheets.iter().any(|&s| co.affects_charts(s));
                let any_pics = sheets.iter().any(|&s| co.affects_pictures(s));
                let ui_guard = self.capture_canvas_ui_before_remote_mutation(
                    &sheets,
                    any_shapes,
                    any_charts,
                    any_pics,
                );
                if !co.matches_replica(&self.wb, redo)
                    || !self.apply_room_canvas_objects_locally(co, redo, &label)
                {
                    self.reconcile_canvas_ui_after_remote_mutation(ui_guard, None, redo, false);
                    self.status = "关联画布对象已更改，已保留历史记录".into();
                    return false;
                }
                if !redo {
                    self.reconcile_canvas_undo_media(&co.deleted_unlined_picture_digests(), None);
                }
                self.reconcile_canvas_ui_after_remote_mutation(ui_guard, Some(co), redo, true);
                self.finish_room_tx_history_owned(id, phase, patch, false);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            if let RoomTxPatch::Table(tp) = &*patch {
                if let Err(reason) = tp.check_protection_and_conflicts(&self.wb, redo) {
                    self.status = reason;
                    return false;
                }
                if !tp.matches_replica(&self.wb, redo)
                    || !self.apply_room_table_locally(tp, redo, &label)
                {
                    self.status = "关联表格或单元格已更改，已保留历史记录".into();
                    return false;
                }
                self.finish_room_tx_history_owned(id, phase, patch, false);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            if matches!(*patch, RoomTxPatch::DeleteRowIntervals(_)) {
                self.status = "批量删行不支持历史回放".into();
                return false;
            }
            if matches!(*patch, RoomTxPatch::AxisStructural(_)) {
                if !self.with_active_room_tx_xlink(id, phase, |app| {
                    app.apply_room_axis_structural_locally(&patch, redo, &label)
                }) {
                    self.status = "关联行列或公式已更改，已保留历史记录".into();
                    return false;
                }
                self.finish_room_tx_history_owned(id, phase, patch, true);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            if let RoomTxPatch::Subtotal(sp) = &*patch {
                if let Err(reason) = sp.check_protection_and_conflicts(&self.wb, redo) {
                    self.status = reason;
                    return false;
                }
                if !sp.matches_replica(&self.wb, redo)
                    || !self.with_active_room_tx_xlink(id, phase, |app| {
                        app.apply_room_subtotal_locally(sp, redo, &label)
                    })
                {
                    self.status = "分类汇总区域或关联内容已更改，已保留历史记录".into();
                    return false;
                }
                self.finish_room_tx_history_owned(id, phase, patch, false);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            if let RoomTxPatch::DeleteBandRows(bd) = &*patch {
                let checked = self.check_band_delete(bd, redo);
                if checked.is_err()
                    || self
                        .with_active_room_tx_xlink(id, phase, |app| {
                            app.apply_room_band_delete_locally(bd, redo, &label)
                        })
                        .is_none()
                {
                    self.status = checked
                        .err()
                        .unwrap_or_else(|| "关联工作表已更改，已保留历史记录".into());
                    return false;
                }
                self.finish_room_tx_history_owned(id, phase, patch, false);
                self.status = if redo {
                    format!("已重做{label}")
                } else {
                    format!("已撤销{label}")
                };
                return true;
            }
            let is_coord = matches!(*patch, RoomTxPatch::AxisPermute(_) | RoomTxPatch::CellShift(_));
            if !patch.matches_replica(&self.wb, redo) || !patch.apply_committed(&mut self.wb, redo)
            {
                self.status = "关联内容已更改，已保留历史记录".into();
                return false;
            }
            if is_coord {
                self.finish_shift_edit();
                let ext_changes: Vec<_> = match &*patch {
                    RoomTxPatch::AxisPermute(ap) => {
                        sheetcore::xlinks::ExternalRefChange::from_axis_permute_patch(ap, redo)
                    }
                    RoomTxPatch::CellShift(cs) => {
                        sheetcore::xlinks::ExternalRefChange::from_cell_shift_patch(cs, redo)
                    }
                    _ => None,
                }
                .into_iter()
                .collect();
                self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
            } else {
                let effects = TxEffects {
                    recalc: RecalcScope::Full,
                    invalidate_deps: true,
                    invalidate_render_caches: true,
                    ..TxEffects::default()
                };
                self.apply_tx_effects(&label, &effects);
                if let RoomTxPatch::ConditionalPaste(cp) = &*patch
                    && cp.move_range().is_some()
                {
                    let ext_changes: Vec<_> =
                        sheetcore::xlinks::ExternalRefChange::from_conditional_paste_patch(cp, redo)
                            .into_iter()
                            .collect();
                    self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
                }
            }
            self.finish_room_tx_history_owned(id, phase, patch, false);
            self.status = if redo {
                format!("已重做{label}")
            } else {
                format!("已撤销{label}")
            };
            return true;
        };
        if matches!(*patch, RoomTxPatch::ConditionalPaste(_)) {
            let host_submit = (net.hosting
                && net.is_live()
                && !self.doc.collab.room_lost
                && self.doc.collab.shift_intro.conditional_queue.is_empty())
            .then_some(net.site);
            let pre_cache = host_submit.map(|site| {
                (
                    site,
                    self.doc_uid,
                    self.doc_gen,
                    self.wb.coord_epoch(),
                    self.workbook_mutation_fingerprint(),
                )
            });
            let ok = self.queue_room_paste(id, phase, patch.clone(), None);
            if ok
                && let Some((site, du, dg, ce, fp)) = pre_cache
                && self.doc_uid == du
                && self.doc_gen == dg
                && self.wb.coord_epoch() == ce
                && matches!(
                    &*patch,
                    RoomTxPatch::ConditionalPaste(p) if p.image_assets().next().is_none()
                )
            {
                self.cache_host_validated_room_tx(id, site, phase, du, dg, ce, fp, patch);
            }
            return ok;
        }
        let site = net.site;
        let is_hosting = net.hosting;
        let is_axis_structural = matches!(*patch, RoomTxPatch::AxisStructural(_));
        let pre_cache = (is_hosting && is_axis_structural).then(|| {
            (
                self.doc_uid,
                self.doc_gen,
                self.wb.coord_epoch(),
                self.workbook_mutation_fingerprint(),
            )
        });
        // `room_shift_history_matches` above already validated `ap.matches(&self.wb, redo)`
        // (including `ap.check_protection_and_conflicts`) for `AxisStructural`, so skip the
        // duplicate workbook scan here while still checking `deps_pending`, locks, and LWW.
        let result = self
            .check_room_tx_inner(site, phase, &patch, is_axis_structural)
            .and_then(|()| {
                self.net
                    .as_ref()
                    .unwrap()
                    .request_room_tx(id, phase, patch.clone())
            });
        if let Err(reason) = result {
            self.status = reason;
            return false;
        }
        if let Some((du, dg, ce, fp)) = pre_cache {
            self.cache_host_validated_room_tx(id, site, phase, du, dg, ce, fp, patch);
        }
        // A manual retry must never inherit a previous AI undo chain.
        self.doc.collab.shift_intro.sheet_ai_undo = None;
        self.status = "正在等待主持人确认协作事务".into();
        true
    }

    pub(super) fn validate_room_tx_request(
        &mut self,
        site: u32,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
    ) -> Result<Arc<RoomTxPatch>, String> {
        let my_host_site = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.site);
        let cache_eligible = my_host_site == Some(site)
            && match &*patch {
                RoomTxPatch::AxisStructural(_) => true,
                RoomTxPatch::ConditionalPaste(p) => p.image_assets().next().is_none(),
                _ => false,
            };
        let mut skip_wb_matches = false;
        let mut fresh_paste = false;
        let canonical = if cache_eligible {
            let fp = self.workbook_mutation_fingerprint();
            let cached = self.doc.collab.shift_intro.host_validated_room_tx.take();
            if let Some(entry) = cached
                && entry.matches_request(
                    site,
                    phase,
                    self.doc_uid,
                    self.doc_gen,
                    self.wb.coord_epoch(),
                    fp,
                    &patch,
                )
            {
                if let RoomTxPatch::AxisStructural(ap) = &*entry.patch
                    && !ap.deletion_attributes_match(&self.wb, phase != CellShiftPhase::Undo)
                {
                    return Err("待删除的行列中有批注或其他内容已更改，请重新操作".into());
                }
                #[cfg(test)]
                {
                    self.doc.collab.shift_intro.host_prepared_axis_cache_hits += 1;
                }
                skip_wb_matches = true;
                entry.patch
            } else {
                #[cfg(test)]
                {
                    self.doc.collab.shift_intro.host_prepared_axis_cache_misses += 1;
                }
                if matches!(phase, CellShiftPhase::Forward) {
                    match &*patch {
                        RoomTxPatch::AxisStructural(ap) => {
                            if let Some(next) = ap.canonical_forward(&self.wb) {
                                // `canonical_forward` just ran `ap.matches(&self.wb, true)` and
                                // prepared `next` directly from unchanged `&self.wb`; skip the
                                // duplicate full-slice `matches` scan while still checking locks.
                                skip_wb_matches = true;
                                Arc::new(RoomTxPatch::AxisStructural(next))
                            } else {
                                ap.check_protection_and_conflicts(&self.wb, true)?;
                                return Err("目标行列或关联内容已由其他成员修改，请重新操作".into());
                            }
                        }
                        _ => {
                            let next = patch
                                .canonical_forward(&self.wb)
                                .ok_or("工作簿状态已变更，请重新执行操作")?;
                            // As above: this has just compared the whole request.
                            fresh_paste = matches!(next, RoomTxPatch::ConditionalPaste(_));
                            Arc::new(next)
                        }
                    }
                } else {
                    patch
                }
            }
        } else if matches!(phase, CellShiftPhase::Forward) {
            match &*patch {
                RoomTxPatch::AxisPermute(ap) => {
                    let Some(next) = ap.canonical_forward(&self.wb) else {
                        return Err("行列引用或对象已变化，无法完整恢复，请核对版本和内容后再移动".into());
                    };
                    skip_wb_matches = true;
                    Arc::new(RoomTxPatch::AxisPermute(next))
                }
                RoomTxPatch::Table(tp) => {
                    if let Some(next) = tp.canonical_forward(&self.wb) {
                        Arc::new(RoomTxPatch::Table(next))
                    } else {
                        tp.check_protection_and_conflicts(&self.wb, true)?;
                        return Err("表格或关联单元格已由其他成员修改，请重新操作".into());
                    }
                }
                RoomTxPatch::DeleteRowIntervals(dr) => {
                    dr.validate(&self.wb)?;
                    Arc::new(
                        patch
                            .canonical_forward(&self.wb)
                            .ok_or("工作表结构已变更，请重新删除行")?,
                    )
                }
                RoomTxPatch::AxisStructural(ap) => {
                    let with_borders = self.net.as_ref().is_some_and(|n| n.hosting && n.supports_inserted_borders());
                    let next = if with_borders && !ap.has_inserted_borders() && ap.matches(&self.wb, true) {
                        match sheetcore::room_tx::AxisStructuralPatch::prepare_with_inserted_borders(&self.wb, ap.sheet, ap.op.clone()) {
                            Ok(next) => Some(next),
                            Err(err) if sheetcore::room_tx::AxisStructuralPatch::is_payload_too_large_error(&err) => ap.canonical_forward(&self.wb),
                            Err(err) => return Err(err),
                        }
                    } else {
                        ap.canonical_forward(&self.wb)
                    };
                    if let Some(next) = next {
                        skip_wb_matches = true;
                        Arc::new(RoomTxPatch::AxisStructural(next))
                    } else {
                        ap.check_protection_and_conflicts(&self.wb, true)?;
                        return Err("目标行列或关联内容已由其他成员修改，请重新操作".into());
                    }
                }
                RoomTxPatch::DeleteBandRows(bd) => {
                    if let Some(next) = bd.canonical_forward(&self.wb) {
                        skip_wb_matches = true;
                        Arc::new(RoomTxPatch::DeleteBandRows(next))
                    } else {
                        bd.check_conflicts(&self.wb, true)?;
                        return Err(BAND_DELETE_CHANGED.into());
                    }
                }
                RoomTxPatch::Subtotal(sp) => {
                    if let Some(next) = sp.canonical_forward(&self.wb) {
                        Arc::new(RoomTxPatch::Subtotal(next))
                    } else {
                        sp.check_protection_and_conflicts(&self.wb, true)?;
                        return Err("分类汇总区域或关联内容已由其他成员修改，请重新操作".into());
                    }
                }
                RoomTxPatch::ConditionalPaste(_) => {
                    // A sort's digest reads its whole range, so compare it only once.
                    let next = patch
                        .canonical_forward(&self.wb)
                        .ok_or("工作簿状态已变更，请重新执行操作")?;
                    fresh_paste = true;
                    Arc::new(next)
                }
                _ => Arc::new(
                    patch
                        .canonical_forward(&self.wb)
                        .ok_or("工作簿状态已变更，请重新执行操作")?,
                ),
            }
        } else {
            patch
        };
        // `canonical_forward` leaves the formula results a sort relied on unchecked.
        self.check_room_tx_parts(site, phase, &canonical, skip_wb_matches || fresh_paste, skip_wb_matches)?;
        if let RoomTxPatch::SheetTab(st) = &*canonical
            && phase == CellShiftPhase::Forward
        {
            let copies = &mut self.doc.collab.shift_intro.checked_copies;
            copies.retain(|(key, ..)| key.strong_count() != 0);
            let mut sources = Vec::new();
            for op in &st.ops {
                if let sheetcore::tx::SheetTabOp::Duplicate { from_name, .. } = op
                    && let Some(sh) = self.wb.sheets.iter().find(|s| &s.name == from_name)
                    && !sources.iter().any(|other: &sheetcore::Sheet| other.identity == sh.identity)
                {
                    sources.push(sh.clone());
                }
            }
            if !sources.is_empty() {
                let clock = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
                copies.push((Arc::downgrade(&canonical), sources, clock));
                // If anything is still queued, publish it first. The watermark change makes
                // the orderer repeat the check against that newly accepted version.
                self.drain_collab_outbox_all();
                if !self.doc.collab.outbox.is_empty() {
                    return Err("正在同步工作表，请稍后重试复制".into());
                }
            }
        }
        Ok(canonical)
    }

    fn check_room_cell_shift_protection(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &CellShiftPatch,
    ) -> Result<(), String> {
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let sheet = patch.target_sheet();
        let target = self
            .wb
            .sheets
            .get(sheet)
            .ok_or("目标工作表已更改，已保留历史记录")?;
        if !target.protection.as_ref().is_some_and(|p| p.sheet) {
            return Ok(());
        }
        let (r1, c1, r2, c2) = patch.rect;
        let distance = if patch.insert == forward {
            if patch.horizontal {
                c2 - c1 + 1
            } else {
                r2 - r1 + 1
            }
        } else {
            0
        };
        let rect = moved_extent(target, patch.rect, patch.horizontal, distance);
        let locked = if matches!(phase, CellShiftPhase::Undo) {
            patch.cells.iter().filter(|c| c.sheet == sheet).any(|c| {
                let style = c.resolve_style(false, &patch.style_palette).0;
                self.original_cell_locked(Some(site), sheet, c.row, c.col, style)
            })
        } else {
            crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, target, rect, |pr| {
                self.range_edit_allowed_for_site(site, target.identity, pr)
            })
        };
        if locked {
            return Err("位移区域包含受保护的单元格".into());
        }
        if !matches!(phase, CellShiftPhase::Undo)
            && patch
                .cells
                .iter()
                .filter(|c| c.sheet == sheet)
                .any(|c| self.cell_locked_for_site(site, c.sheet, c.row, c.col))
        {
            return Err("关联单元格已锁定，已保留历史记录".into());
        }
        Ok(())
    }

    fn check_room_axis_permute_protection(
        &self,
        site: u32,
        forward: bool,
        ap: &AxisPermutePatch,
    ) -> Result<(), String> {
        let Some(sh) = self.wb.sheets.get(ap.sheet) else {
            return Err("目标工作表已变更，无法移动行或列".into());
        };
        for g in ap.formula_repairs() {
            let Some(observer) = self.wb.sheets.get(g.sheet) else {
                return Err("关联工作表已变更，无法移动行或列".into());
            };
            let (r,c) = if forward { (g.before_row,g.before_col) } else { (g.after_row,g.after_col) };
            if observer.protection.as_ref().is_some_and(|p| p.sheet)
                && crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, observer, (r,c,r,c), |pr| {
                    self.range_edit_allowed_for_site(site, observer.identity, pr)
                })
            {
                return Err("受保护的引用不能随本次操作还原".into());
            }
        }
        let Some(p) = sh.protection.as_ref().filter(|p| p.sheet) else {
            return Ok(());
        };
        let (axis, eff_from, eff_n, eff_at) = ap.effective_move(forward);
        let (ins_op, del_op, perm_msg, lock_msg) = match axis {
            Axis::Row => (
                sheetcore::protection::ProtOp::InsertRows,
                sheetcore::protection::ProtOp::DeleteRows,
                "工作表受保护：移动行需要同时授予「插入行」和「删除行」权限",
                "工作表受保护：移动范围包含锁定单元格，不能移动行",
            ),
            Axis::Col => (
                sheetcore::protection::ProtOp::InsertColumns,
                sheetcore::protection::ProtOp::DeleteColumns,
                "工作表受保护：移动列需要同时授予「插入列」和「删除列」权限",
                "工作表受保护：移动范围包含锁定单元格，不能移动列",
            ),
        };
        if !p.can(ins_op) || !p.can(del_op) {
            return Err(perm_msg.into());
        }
        let lo = eff_from.min(eff_at);
        let hi = eff_from
            .saturating_add(eff_n)
            .max(eff_at.saturating_add(eff_n))
            .saturating_sub(1);
        let span_rect = match axis {
            Axis::Row => (lo, 0, hi, sheetcore::sync::MAX_COLS - 1),
            Axis::Col => (0, lo, sheetcore::sync::MAX_ROWS - 1, hi),
        };
        if crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, sh, span_rect, |pr| {
            self.range_edit_allowed_for_site(site, sh.identity, pr)
        }) {
            return Err(lock_msg.into());
        }
        Ok(())
    }

    fn check_room_conditional_paste_protection(
        &self,
        site: u32,
        p: &sheetcore::cell_shift_patch::ConditionalPastePatch,
    ) -> Result<(), String> {
        if let Some(rect) = p.reorder_rect() {
            let Some(sh) = self.wb.sheets.get(p.destination) else {
                return Err("数据重排的目标工作表已变更".into());
            };
            if p.reorder_is_sort()
                && sh
                    .protection
                    .as_ref()
                    .is_some_and(|prot| prot.sheet && !prot.can(sheetcore::protection::ProtOp::Sort))
            {
                return Err("工作表受保护，不能排序".into());
            }
            if sh.protection.as_ref().is_some_and(|prot| prot.sheet)
                && crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, sh, rect, |pr| {
                    self.range_edit_allowed_for_site(site, sh.identity, pr)
                })
            {
                return Err("数据重排选区包含受保护单元格".into());
            }
        }
        if !p.references_allowed(&self.wb) {
            return Err("工作簿或图表受保护，无法更新其引用".into());
        }
        for s in &p.sheets {
            let Some(sheet_ref) = self.wb.sheets.get(s.sheet) else {
                continue;
            };
            if let Some(protection) = sheet_ref.protection.as_ref().filter(|pr| pr.sheet) {
                if s.clears_axis_styles() {
                    return Err("工作表受保护，不能清除行列默认格式".into());
                }
                let rest = p.beyond_move(s);
                let s = &*rest;
                if s.table_edit.is_some() {
                    return Err("工作表受保护，不能扩展表格或更改计算列".into());
                }
                if s.validations.is_some() {
                    return Err("工作表受保护，无法更改数据验证".into());
                }
                if ((p.adds_images() && s.sheet == p.destination) || (p.move_range().is_none() && p.reorder_rect().is_none() && s.assigns_native_binding()))
                    && !protection.can(sheetcore::protection::ProtOp::EditObjects)
                {
                    return Err("工作表受保护，不能插入单元格图片".into());
                }
                let rich_requires_format_perm =
                    s.changes_rich_text() && (!p.rich_edit || s.rich_changes_formatting());
                if (s.rules.is_some()
                    || s.merges.is_some()
                    || rich_requires_format_perm
                    || p.cells
                        .iter()
                        .any(|c| c.sheet == s.sheet && c.changes_style()))
                    && !protection.can(sheetcore::protection::ProtOp::FormatCells)
                {
                    return Err("工作表受保护，不能更改粘贴格式".into());
                }
                if p.cells.iter().filter(|c| c.sheet == s.sheet).any(|c| {
                    if !c.changes_style() {
                        return false;
                    }
                    let b = c.resolve_style(false, &p.style_palette).0;
                    let a = c.resolve_style(true, &p.style_palette).0;
                    let inherited_sid = sheet_ref
                        .row_styles
                        .get(&c.row)
                        .or_else(|| sheet_ref.col_styles.get(&c.col))
                        .copied()
                        .unwrap_or(0);
                    let inherited_st = self.wb.styles.get(inherited_sid);
                    let b_bits = b.map_or(
                        (inherited_st.locked, inherited_st.hidden),
                        |st| (st.locked, st.hidden),
                    );
                    let a_bits = a.map_or(
                        (inherited_st.locked, inherited_st.hidden),
                        |st| (st.locked, st.hidden),
                    );
                    b_bits != a_bits
                }) {
                    return Err("工作表受保护，不能更改单元格保护属性".into());
                }
                if s.changed_format_ranges().into_iter().any(|area| {
                    crate::column_clip::rect_has_any_locked_with_ranges(
                        &self.wb,
                        sheet_ref,
                        area,
                        |pr| self.range_edit_allowed_for_site(site, sheet_ref.identity, pr),
                    )
                }) {
                    return Err("受保护工作表的条件格式或合并区域包含锁定单元格".into());
                }
                if s.changed_array_ranges().any(|area| {
                    crate::column_clip::rect_has_any_locked_with_ranges(
                        &self.wb,
                        sheet_ref,
                        area,
                        |pr| self.range_edit_allowed_for_site(site, sheet_ref.identity, pr),
                    )
                }) {
                    return Err("工作表受保护，无法更改锁定单元格上的数组公式区域".into());
                }
                if !s.widths.is_empty()
                    && !protection.can(sheetcore::protection::ProtOp::FormatColumns)
                {
                    return Err("工作表受保护，不能更改列宽".into());
                }
                if !s.row_heights.is_empty()
                    && !protection.can(sheetcore::protection::ProtOp::FormatRows)
                {
                    return Err("工作表受保护，不能更改行高".into());
                }
                if !s.hidden_rows_user.is_empty()
                    && !protection.can(sheetcore::protection::ProtOp::FormatRows)
                {
                    return Err("工作表受保护，不能更改隐藏行".into());
                }
                if !s.hyperlinks.is_empty() && !protection.can(sheetcore::protection::ProtOp::InsertHyperlinks) {
                    return Err("工作表受保护，不能修改超链接".into());
                }
                if s.hyperlinks.iter().any(|hp| {
                    hp.before.iter().chain(&hp.after).any(|link| {
                        crate::column_clip::rect_has_any_locked_with_ranges(
                            &self.wb,
                            sheet_ref,
                            link.rect((hp.row, hp.col)),
                            |pr| self.range_edit_allowed_for_site(site, sheet_ref.identity, pr),
                        )
                    })
                }) {
                    return Err("受保护的超链接区域包含锁定单元格".into());
                }
                if p.cells
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.sheet == s.sheet)
                    .any(|(idx, c)| {
                        (c.before != c.after
                            || s.changes_native_binding(c.row, c.col)
                            || p.declaration_at(idx, false) != p.declaration_at(idx, true))
                            && self.cell_locked_for_site(site, c.sheet, c.row, c.col)
                    })
                    || (p.rich_edit
                        && s.rich_positions()
                            .any(|(r, c)| self.cell_locked_for_site(site, s.sheet, r, c)))
                    || s.notes
                        .iter()
                        .any(|np| self.cell_locked_for_site(site, s.sheet, np.row, np.col))
                    || s.threads
                        .iter()
                        .any(|tp| self.cell_locked_for_site(site, s.sheet, tp.row, tp.col))
                {
                    return Err("工作表受保护，不能编辑锁定单元格".into());
                }
            }
        }
        Ok(())
    }

    fn check_room_tx_protection(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &RoomTxPatch,
    ) -> Result<(), String> {
        let forward = !matches!(phase, CellShiftPhase::Undo);
        match patch {
            RoomTxPatch::ConditionalPaste(p) => self.check_room_conditional_paste_protection(site, p),
            RoomTxPatch::DefinedNames(_) => Ok(()),
            RoomTxPatch::AxisPermute(ap) => {
                self.check_room_axis_permute_protection(site, forward, ap)
            }
            RoomTxPatch::CellShift(cs) => self.check_room_cell_shift_protection(site, phase, cs),
            RoomTxPatch::SheetTab(_) => {
                if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return Err("工作簿结构已受保护，无法增删、改名、移动、复制或隐藏工作表".into());
                }
                Ok(())
            }
            RoomTxPatch::CanvasObjects(co) => {
                for (si, name) in &co.sheet_names {
                    let Some(sh) = self.wb.sheets.get(*si) else {
                        return Err("目标工作表已变更，请重新操作".into());
                    };
                    if sh.name != *name {
                        return Err("目标工作表已变更，请重新操作".into());
                    }
                    if sh.protection.as_ref().is_some_and(|p| {
                        p.sheet && !p.can(sheetcore::protection::ProtOp::EditObjects)
                    }) {
                        return Err("工作表已受保护，不允许编辑对象".into());
                    }
                }
                co.check_cells_writable(&self.wb).map_err(Into::into)
            }
            RoomTxPatch::Table(tp) => tp.check_protection_and_conflicts(&self.wb, forward),
            RoomTxPatch::DeleteRowIntervals(_) => Ok(()),
            RoomTxPatch::AxisStructural(ap) => ap.check_protection_and_conflicts(&self.wb, forward),
            RoomTxPatch::Subtotal(sp) => sp.check_protection_and_conflicts(&self.wb, forward),
            RoomTxPatch::DeleteBandRows(bd) => self.check_band_delete(bd, forward),
        }
    }

    pub(super) fn check_room_tx(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &RoomTxPatch,
    ) -> Result<(), String> {
        let skip_wb_matches = matches!(
            patch,
            RoomTxPatch::ConditionalPaste(p) if p.image_assets().next().is_none()
        ) && self
            .doc
            .collab
            .shift_intro
            .host_validated_room_tx
            .as_ref()
            .is_some_and(|entry| {
                entry.matches_ptr(
                    site,
                    phase,
                    self.doc_uid,
                    self.doc_gen,
                    self.wb.coord_epoch(),
                    self.workbook_mutation_fingerprint(),
                    patch,
                )
            });
        self.check_room_tx_inner(site, phase, patch, skip_wb_matches)
    }

    fn check_room_tx_inner(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &RoomTxPatch,
        skip_wb_matches: bool,
    ) -> Result<(), String> {
        self.check_room_tx_parts(site, phase, patch, skip_wb_matches, skip_wb_matches)
    }

    fn check_room_tx_parts(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &RoomTxPatch,
        skip_wb_matches: bool,
        skip_formula_values: bool,
    ) -> Result<(), String> {
        if self.doc.calc.deps_pending {
            return Err("工作簿正在建立依赖关系，请稍后重试".into());
        }
        let forward = !matches!(phase, CellShiftPhase::Undo);
        match patch {
            RoomTxPatch::ConditionalPaste(p) => {
                if let Some(rect) = p.reorder_rect() {
                    let Some(sh) = self.wb.sheets.get(p.destination) else {
                        return Err("数据重排的目标工作表已变更".into());
                    };
                    sheetcore::sort_filter::validate_sort_region(sh, rect)?;
                    if p.reorder_is_sort() && sh.protection.as_ref().is_some_and(|p| !p.can(sheetcore::protection::ProtOp::Sort)) {
                        return Err("工作表受保护，不能排序".into());
                    }
                    if sh.protection.is_some()
                        && crate::column_clip::rect_has_any_locked_with_ranges(&self.wb, sh, rect, |pr| {
                            self.range_edit_allowed_for_site(site, sh.identity, pr)
                        })
                    {
                        return Err("数据重排选区包含受保护单元格".into());
                    }
                    // The rows hidden by an Advanced Filter stay in place, so moving records
                    // under them would hide the wrong ones.
                    if p.reorder_moves_rows()
                        && sh.has_active_in_place_advanced_filter()
                        && sh.hidden_rows.intersects_range(rect.0, rect.2)
                    {
                        return Err("排序区域包含就地高级筛选隐藏行，请先清除高级筛选".into());
                    }
                    if phase == CellShiftPhase::Forward && (self.reorder_formula_results_pending(p.destination, rect)
                        || (!skip_formula_values && !p.reorder_formula_values_match(&self.wb))) {
                        return Err("数据重排所依据的公式结果已改变，请重新执行".into());
                    }
                }
                for (id, asset) in p.image_assets() {
                    if !self.wb.cell_images.contains_key(id) {
                        crate::cell_images::check_shared_asset(asset).map_err(|e| e.to_string())?;
                    }
                }
                if !p.references_allowed(&self.wb) {
                    return Err("工作簿或图表受保护，无法更新其引用".into());
                }
                if !skip_wb_matches {
                    if !p.matches(&self.wb, forward) {
                        return Err("粘贴或编辑所依据的内容已更改，请核对后重试".into());
                    }
                } else {
                    #[cfg(test)]
                    self.doc
                        .collab
                        .shift_intro
                        .host_check_tx_matches_skipped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                for s in &p.sheets {
                    if let Some(protection) = &self.wb.sheet(s.sheet).protection {
                        if s.clears_axis_styles() {
                            return Err("工作表受保护，不能清除行列默认格式".into());
                        }
                        // Texts that only follow the moved cells need no permission here.
                        let rest = p.beyond_move(s);
                        let s = &*rest;
                        if s.table_edit.is_some() {
                            return Err("工作表受保护，不能扩展表格或更改计算列".into());
                        }
                        if s.validations.is_some() && protection.sheet {
                            return Err("工作表受保护，无法更改数据验证".into());
                        }
                        if p.adds_images() && s.sheet == p.destination
                            && !protection.can(sheetcore::protection::ProtOp::EditObjects) {
                            return Err("工作表受保护，不能插入单元格图片".into());
                        }
                        let rich_requires_format_perm = s.changes_rich_text()
                            && (!p.rich_edit || s.rich_changes_formatting());
                        if (s.rules.is_some()
                            || s.merges.is_some()
                            || rich_requires_format_perm
                            || p.cells
                                .iter()
                                .any(|c| c.sheet == s.sheet && c.changes_style()))
                            && !protection.can(sheetcore::protection::ProtOp::FormatCells)
                        {
                            return Err("工作表受保护，不能更改粘贴格式".into());
                        }
                        if protection.sheet {
                            let sheet_ref = self.wb.sheet(s.sheet);
                            if p.cells.iter().filter(|c| c.sheet == s.sheet).any(|c| {
                                if !c.changes_style() {
                                    return false;
                                }
                                let b = c.resolve_style(false, &p.style_palette).0;
                                let a = c.resolve_style(true, &p.style_palette).0;
                                let inherited_sid = sheet_ref
                                    .row_styles
                                    .get(&c.row)
                                    .or_else(|| sheet_ref.col_styles.get(&c.col))
                                    .copied()
                                    .unwrap_or(0);
                                let inherited_st = self.wb.styles.get(inherited_sid);
                                let b_bits = b.map_or(
                                    (inherited_st.locked, inherited_st.hidden),
                                    |st| (st.locked, st.hidden),
                                );
                                let a_bits = a.map_or(
                                    (inherited_st.locked, inherited_st.hidden),
                                    |st| (st.locked, st.hidden),
                                );
                                b_bits != a_bits
                            }) {
                                return Err("工作表受保护，不能更改单元格保护属性".into());
                            }
                        }
                        if s.changed_format_ranges().into_iter().any(|area| {
                            let sheet = self.wb.sheet(s.sheet);
                            crate::column_clip::rect_has_any_locked_with_ranges(
                                &self.wb, sheet, area,
                                |pr| self.range_edit_allowed_for_site(site, sheet.identity, pr),
                            )
                        }) {
                            return Err("受保护工作表的条件格式或合并区域包含锁定单元格".into());
                        }
                        let sheet = self.wb.sheet(s.sheet);
                        if s.changed_array_ranges().any(|area| {
                            crate::column_clip::rect_has_any_locked_with_ranges(
                                &self.wb,
                                sheet,
                                area,
                                |pr| self.range_edit_allowed_for_site(site, sheet.identity, pr),
                            )
                        }) {
                            return Err("工作表受保护，无法更改锁定单元格上的数组公式区域".into());
                        }
                        if !s.widths.is_empty()
                            && !protection.can(sheetcore::protection::ProtOp::FormatColumns)
                        {
                            return Err("工作表受保护，不能更改列宽".into());
                        }
                        if !s.row_heights.is_empty()
                            && !protection.can(sheetcore::protection::ProtOp::FormatRows)
                        {
                            return Err("工作表受保护，不能更改行高".into());
                        }
                        if !s.hidden_rows_user.is_empty()
                            && !protection.can(sheetcore::protection::ProtOp::FormatRows)
                        {
                            return Err("工作表受保护，不能更改隐藏行".into());
                        }
                        if !s.hyperlinks.is_empty() && !protection.can(sheetcore::protection::ProtOp::InsertHyperlinks) {
                            return Err("工作表受保护，不能修改超链接".into());
                        }
                        if s.hyperlinks.iter().any(|p| p.before.iter().chain(&p.after).any(|link| {
                            crate::column_clip::rect_has_any_locked_with_ranges(
                                &self.wb, sheet, link.rect((p.row, p.col)),
                                |pr| self.range_edit_allowed_for_site(site, sheet.identity, pr),
                            )
                        })) {
                            return Err("受保护的超链接区域包含锁定单元格".into());
                        }
                        if p.cells
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.sheet == s.sheet)
                            .any(|(idx, c)| {
                                (c.before != c.after
                                    || p.declaration_at(idx, false)
                                        != p.declaration_at(idx, true))
                                    && self.cell_locked_for_site(site, c.sheet, c.row, c.col)
                            })
                            || (p.rich_edit
                                && s.rich_positions()
                                    .any(|(r, c)| self.cell_locked_for_site(site, s.sheet, r, c)))
                            || s.notes
                                .iter()
                                .any(|p| self.cell_locked_for_site(site, s.sheet, p.row, p.col))
                            || s.threads
                                .iter()
                                .any(|p| self.cell_locked_for_site(site, s.sheet, p.row, p.col))
                        {
                            return Err("工作表受保护，不能编辑锁定单元格".into());
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::DefinedNames(dn) => {
                if !dn.matches(&self.wb, forward) {
                    return Err("定义名称已由其他成员修改，请重新操作".into());
                }
                Ok(())
            }
            RoomTxPatch::AxisPermute(ap) => {
                if !ap.can_install(&self.wb) {
                    return Err("目标工作表已变更，无法移动行或列".into());
                }
                if let Some(tx) = ap.effective_transform(forward) {
                    if let Err(err) = tx.preflight(&self.wb) {
                        return Err(err.message().into());
                    }
                } else {
                    return Err("移动范围无效".into());
                }
                if !skip_wb_matches {
                    let ok = if phase == CellShiftPhase::Redo {
                        ap.matches(&self.wb, true)
                    } else { ap.matches_replica(&self.wb, forward) };
                    if !ok { return Err("关联引用或对象已变更，已保留历史记录".into()); }
                }
                self.check_room_axis_permute_protection(site, forward, ap)?;
                let now = self.lock_now();
                for g in ap.formula_repairs() {
                    let (r,c) = if forward { (g.before_row,g.before_col) } else { (g.after_row,g.after_col) };
                    if self.doc.collab.locks.holder_other(g.sheet,r,c,site,now).is_some() {
                        return Err("引用该区域的单元格正由其他成员编辑".into());
                    }
                }
                let (axis, eff_from, eff_n, eff_at) = ap.effective_move(forward);
                if let Some(((r, c), holder)) = self.doc.collab.locks.conflicts_axis_permute(
                    ap.sheet,
                    axis,
                    eff_from,
                    eff_n,
                    eff_at,
                    site,
                    self.lock_now(),
                ) {
                    return Err(format!(
                        "{} 正在编辑 {}，无法移动行或列",
                        holder.name,
                        sheetcore::cell_name(r, c)
                    ));
                }
                Ok(())
            }
            RoomTxPatch::CellShift(cs) => self.check_room_cell_shift(site, phase, cs),
            RoomTxPatch::SheetTab(st) => {
                if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return Err("工作簿结构已受保护，无法增删、改名、移动、复制或隐藏工作表".into());
                }
                if !st.matches(&self.wb, forward) {
                    return Err("工作表已变更或该步骤已不可撤销，请刷新后重试".into());
                }
                if forward {
                    crate::doc_io::xls_bounds_guard::check_sheet_tab_patch_bounds(
                        &self.wb,
                        st,
                        st.label(),
                    )?;
                }
                for (pre_idx, name) in st.deleted_sheets_pre_tx(forward) {
                    if let Some(((r, c), holder)) =
                        self.doc
                            .collab
                            .locks
                            .conflicts_sheet(pre_idx, site, self.lock_now())
                    {
                        return Err(format!(
                            "{} 正在编辑工作表「{}」的 {}，请等其结束编辑后再删除",
                            holder.name,
                            name,
                            sheetcore::cell_name(r, c)
                        ));
                    }
                }
                Ok(())
            }
            RoomTxPatch::CanvasObjects(co) => {
                for (si, name) in &co.sheet_names {
                    let Some(sh) = self.wb.sheets.get(*si) else {
                        return Err("目标工作表已变更，请重新操作".into());
                    };
                    if sh.name != *name {
                        return Err("目标工作表已变更，请重新操作".into());
                    }
                    if sh.protection.as_ref().is_some_and(|p| {
                        p.sheet && !p.can(sheetcore::protection::ProtOp::EditObjects)
                    }) {
                        return Err("工作表已受保护，不允许编辑对象".into());
                    }
                }
                co.check_cells_writable(&self.wb)?;
                if let Some(embed) = &co.cell_embed
                    && !self.wb.cell_images.contains_key(&embed.image_id)
                {
                    crate::cell_images::check_shared_asset(&embed.image_asset).map_err(|e| e.to_string())?;
                }
                let collab = &self.doc.collab;
                for (sheet, row, col) in co.cell_coords() {
                    if collab.locks.is_locked_by_other(sheet, row, col, site) {
                        return Err(format!(
                            "{} 正由其他成员编辑，无法{}",
                            sheetcore::cell_name(row, col),
                            co.label()
                        ));
                    }
                    if !matches!(phase, CellShiftPhase::Forward)
                        && collab
                            .peer
                            .as_ref()
                            .is_some_and(|p| p.cells.changed_by_other(&(sheet, row, col), site))
                    {
                        return Err("图片所在单元格已由其他成员修改，已保留历史记录".into());
                    }
                }
                if !co.matches(&self.wb, forward) {
                    return Err("画布对象已由其他成员修改，请重新操作".into());
                }
                Ok(())
            }
            RoomTxPatch::Table(tp) => {
                tp.check_protection_and_conflicts(&self.wb, forward)?;
                if !tp.matches(&self.wb, forward) {
                    return Err("表格或关联内容已由其他成员修改，请重新操作".into());
                }
                let now = self.lock_now();
                for c in tp.cells() {
                    if self
                        .doc
                        .collab
                        .locks
                        .holder_other(c.sheet, c.row, c.col, site, now)
                        .is_some()
                    {
                        return Err("关联单元格正由其他成员编辑，请稍后再操作表格".into());
                    }
                    if !matches!(phase, CellShiftPhase::Forward)
                        && self
                            .doc
                            .collab
                            .peer
                            .as_ref()
                            .is_some_and(|p| p.cells.changed_by_other(&(c.sheet, c.row, c.col), site))
                    {
                        return Err("表格关联单元格已由其他成员修改，已保留历史记录".into());
                    }
                }
                for ((si, r, c), _) in self.doc.collab.locks.iter() {
                    if self
                        .doc
                        .collab
                        .locks
                        .holder_other(si, r, c, site, now)
                        .is_some()
                        && tp.conflicts_cell_lock(si, r, c, forward)
                    {
                        return Err("表格区域正由其他成员编辑，请稍后再操作表格".into());
                    }
                }
                Ok(())
            }
            RoomTxPatch::DeleteRowIntervals(dr) => {
                if !forward {
                    return Err("批量删行协作期间不支持撤销".into());
                }
                dr.validate(&self.wb)?;
                if let Some(((r, c), holder)) =
                    self.doc.collab.locks.conflicts_delete_row_intervals(
                        dr.sheet(),
                        dr.intervals(),
                        site,
                        self.lock_now(),
                    )
                {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再删除行",
                        holder.name,
                        sheetcore::cell_name(r, c)
                    ));
                }
                Ok(())
            }
            RoomTxPatch::AxisStructural(ap) => {
                if !skip_wb_matches {
                    ap.check_protection_and_conflicts(&self.wb, forward)?;
                    if !ap.matches(&self.wb, forward) {
                        return Err(if forward {
                            "目标行列或关联内容已由其他成员修改，请重新操作".into()
                        } else {
                            "关联行列或插入区域已由其他成员修改，无法撤销，已保留历史记录".into()
                        });
                    }
                    if phase == CellShiftPhase::Redo {
                        ap.check_redo(&self.wb)?;
                    }
                } else {
                    #[cfg(test)]
                    self.doc
                        .collab
                        .shift_intro
                        .host_check_tx_matches_skipped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let eff = ap.effective_structural(forward);
                let now = self.lock_now();
                if let Some(((r, c), holder)) =
                    self.doc
                        .collab
                        .locks
                        .conflicts_structural(ap.sheet(), &eff, site, now)
                {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再{}",
                        holder.name,
                        sheetcore::cell_name(r, c),
                        ap.label()
                    ));
                }
                for (si, r, c) in ap.formula_guard_coords(forward) {
                    if let Some(holder) =
                        self.doc.collab.locks.holder_other(si, r, c, site, now)
                    {
                        return Err(format!(
                            "{} 正在编辑 {}，请待其完成后再{}",
                            holder.name,
                            sheetcore::cell_name(r, c),
                            ap.label()
                        ));
                    }
                }
                if matches!(phase, CellShiftPhase::Undo)
                    && let Some(peer) = self.doc.collab.peer.as_ref()
                {
                    let sheet = ap.sheet();
                    if peer
                        .cells
                        .any_changed_by_other(sheet, site, |r, c| ap.in_inserted_slice(sheet, r, c))
                    {
                        return Err(
                            "插入的行列已有其他成员修改，无法撤销，已保留历史记录".into(),
                        );
                    }
                    for coord in ap.affected_band_cells_for_undo_lww() {
                        if peer.cells.changed_by_other(&coord, site) {
                            return Err(
                                "插入的行列已有其他成员修改，无法撤销，已保留历史记录".into(),
                            );
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::DeleteBandRows(bd) => {
                if skip_wb_matches {
                    self.check_band_delete_protection(bd, forward)?;
                } else {
                    self.check_band_delete(bd, forward)?;
                }
                let now = self.lock_now();
                let locks = &self.doc.collab.locks;
                let moved = locks
                    .conflicts_band_rows(bd.target_sheet(), &bd.bands, site, now)
                    .map(|((r, c), holder)| (r, c, holder));
                let guarded = || {
                    bd.formula_guard_coords(forward).into_iter().find_map(|(si, r, c)| {
                        locks.holder_other(si, r, c, site, now).map(|holder| (r, c, holder))
                    })
                };
                if let Some((r, c, holder)) = moved.or_else(guarded) {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再{}",
                        holder.name,
                        sheetcore::cell_name(r, c),
                        bd.label()
                    ));
                }
                Ok(())
            }
            RoomTxPatch::Subtotal(sp) => {
                sp.check_protection_and_conflicts(&self.wb, forward)?;
                if !sp.matches(&self.wb, forward) {
                    return Err(if forward {
                        "分类汇总区域或关联内容已由其他成员修改，请重新操作".into()
                    } else {
                        "分类汇总行或关联内容已由其他成员修改，无法撤销，已保留历史记录".into()
                    });
                }
                let now = self.lock_now();
                let row_probe = sheetcore::structural::Structural::DeleteRows {
                    at: sp.affected_row_start(forward),
                    n: 1,
                };
                if let Some(((r, c), holder)) =
                    self.doc
                        .collab
                        .locks
                        .conflicts_structural(sp.sheet(), &row_probe, site, now)
                {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再{}",
                        holder.name,
                        sheetcore::cell_name(r, c),
                        sp.label()
                    ));
                }
                for (si, r, c) in sp.formula_guard_coords(forward) {
                    if let Some(holder) =
                        self.doc.collab.locks.holder_other(si, r, c, site, now)
                    {
                        return Err(format!(
                            "{} 正在编辑 {}，请待其完成后再{}",
                            holder.name,
                            sheetcore::cell_name(r, c),
                            sp.label()
                        ));
                    }
                }
                if matches!(phase, CellShiftPhase::Undo)
                    && let Some(peer) = self.doc.collab.peer.as_ref()
                    && peer.cells.any_changed_by_other(sp.sheet(), site, |r, _| {
                        sp.in_inserted_rows(sp.sheet(), r)
                    })
                {
                    return Err("分类汇总行已有其他成员修改，无法撤销，已保留历史记录".into());
                }
                Ok(())
            }
        }
    }

    /// 发起人、主持人和离线历史回放共用的内容与保护校验。
    fn check_band_delete(&self, patch: &DeleteBandRowsPatch, forward: bool) -> Result<(), String> {
        patch.check_conflicts(&self.wb, forward)?;
        if !patch.matches(&self.wb, forward) {
            return Err(if forward {
                BAND_DELETE_CHANGED.into()
            } else {
                "删除后关联公式或工作表对象已更改，无法撤销，已保留历史记录".into()
            });
        }
        self.check_band_delete_protection(patch, forward)
    }

    /// 受保护的目标工作表上，位移经过的锁定单元格和会被改写的锁定公式都不允许改动。
    /// 其他工作表的公式只是跟随引用，与 Excel 一致，不受保护限制。
    fn check_band_delete_protection(
        &self,
        patch: &DeleteBandRowsPatch,
        forward: bool,
    ) -> Result<(), String> {
        let si = patch.target_sheet();
        let sh = self.wb.sheets.get(si).ok_or("目标工作表已更改，请重新操作")?;
        for band in patch.bands.iter().filter(|_| sh.protection.is_some()) {
            let bottom = band.rows.last().map_or(0, |r| r.1);
            let rect = (band.first_row(), band.cols.0, bottom, band.cols.1);
            let op = sheetcore::structural::CellShift::new(
                rect,
                sheetcore::cells::Shift::Vertical,
                !forward,
            );
            let locked = if forward {
                Self::rect_has_protected_locked_cell(
                    &self.wb,
                    sh,
                    moved_extent(sh, rect, false, 0),
                )
            } else {
                // Vacated cells fall back to the locked default, so look at the cells that
                // move back and at the original styles of the restored ones.
                let ray = (rect.0, rect.1, sheetcore::sync::MAX_ROWS - 1, rect.3);
                sh.iter_rect_views(ray).any(|(k, _)| self.cell_locked_on(si, k.row, k.col))
                    || sh.styles.iter_rect(ray).any(|(k, _)| self.cell_locked_on(si, k.row, k.col))
                    || patch.restored_cells(false).iter().filter(|c| !c.keeps_style).any(|c| {
                        let style = c
                            .style_idx
                            .and_then(|i| patch.style_palette.get(usize::from(i)))
                            .map(|(style, _)| style);
                        c.sheet == si
                            && (rect.1..=rect.3).contains(&c.col)
                            && self.original_cell_locked(None, si, c.row, c.col, style)
                    })
            };
            let formulas = op.affected_formula_positions(sh, &sh.name);
            if locked || formulas.iter().any(|&(r, c)| self.cell_locked_on(si, r, c)) {
                return Err("工作表受保护：目标区域含锁定单元格，不能删除单元格".into());
            }
        }
        Ok(())
    }

    pub(super) fn commit_room_tx(
        &mut self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
        first_ts: u64,
    ) -> bool {
        self.clear_host_validated_room_tx_cache();
        let forward = !matches!(phase, CellShiftPhase::Undo);
        if !matches!(&*patch, RoomTxPatch::AxisStructural(_)) && !patch.can_install(&self.wb) {
            self.resync_room_cell_shift();
            return false;
        }
        let local = self.net.as_ref().is_some_and(|n| n.site == site);
        if matches!(&*patch, RoomTxPatch::AxisStructural(_)) {
            let label = patch.label().to_owned();
            let (sheet, op_count, eff) = {
                let RoomTxPatch::AxisStructural(ap) = &*patch else {
                    unreachable!()
                };
                (
                    ap.sheet(),
                    ap.cell_op_count_for_phase(forward),
                    ap.effective_structural(forward),
                )
            };
            let pre_cov = self.capture_pre_structural_coverage();
            let names_before: Vec<String> =
                self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let biff8 = self.wb.biff8_source.is_some();
            let start_axis = self.wb.sheets.get(sheet).map(|s| (s.identity,s.coordinate_revision()));
            if !self.with_active_room_tx_xlink(id, phase, |app| {
                app.apply_room_axis_structural_locally(&patch, forward, &label)
            }) {
                if local
                    && matches!(phase, CellShiftPhase::Forward)
                    && !self.workspace.polling_parked_collab
                {
                    self.ai_structural_reply(None, Some("工作表与主持人快照不一致，正在重新同步"));
                }
                self.resync_room_cell_shift();
                return false;
            }
            if let Some(source) = start_axis { self.follow_revision_axis(sheet, source, &eff); }
            let ops = if op_count > 0 && first_ts > 0 {
                let RoomTxPatch::AxisStructural(ap) = &*patch else {
                    unreachable!()
                };
                ap.cell_ops(site, first_ts, phase)
            } else {
                Vec::new()
            };
            let cancelled_edit = self.on_live_reversible_structural_committed(
                site,
                sheet,
                &[eff.clone()],
                ops,
                &names_before,
                biff8,
                first_ts,
                seq,
                old_seq,
                pre_clock,
            );
            self.record_post_structural_coverage(pre_cov);
            if local {
                if let Some(net) = &self.net {
                    net.finish_structure();
                }
                self.finish_room_tx_history_owned(id, phase, patch, true);
                let tx_undo_id = self.undo.room_tx_undo_id(id);
                let undo_id = tx_undo_id.or_else(|| self.undo.top_undo_id());
                if matches!(phase, CellShiftPhase::Forward) {
                    self.audit_note_structural(None, sheet, &eff, undo_id);
                    if !self.workspace.polling_parked_collab {
                        self.ai_structural_reply(Some((sheet, &eff, tx_undo_id)), None);
                    }
                }
                self.status = match phase {
                    CellShiftPhase::Forward => format!("已{label}（可 Ctrl+Z 撤销）"),
                    CellShiftPhase::Undo => format!("已撤销{label}"),
                    CellShiftPhase::Redo => format!("已重做{label}"),
                };
            } else {
                let (u_depth, r_depth) = self.undo.depth();
                let cleared_local_undo = u_depth > 0 || r_depth > 0;
                self.undo.clear();
                self.audit_note_structural(Some(site), sheet, &eff, None);
                self.record_remote_note_revision(site, "远端结构改动", sheet, label.clone());
                let who = self.peer_display_name(site);
                if cleared_local_undo {
                    self.set_status_warn(format!("{who}：{label}（本地撤销记录已清空）"));
                } else {
                    self.set_status_info(format!("{who}：{label}"));
                }
            }
            if cancelled_edit {
                self.status.push_str("；当前编辑单元格所在行列已被删除，已取消编辑");
            }
            return true;
        }
        let label = patch.label();
        match &*patch {
            RoomTxPatch::ConditionalPaste(p) => {
                let trimmed = local.then(|| self.queued_trim_count(id, phase)).flatten();
                let replayed = local.then(|| self.queued_step_status(id)).flatten();
                let record_move = patch.needs_record_move_sync();
                let has_row_layout = p
                    .sheets
                    .iter()
                    .any(|s| !s.hidden_rows_user.is_empty() || !s.row_heights.is_empty());
                let carries_formula_values = p.carries_formula_values();
                // Grouped typing and formatting use the same ordered cell
                // transaction. Advance coverage only from a fully shared version.
                let plain_cells = !record_move && p.is_plain_cell_edit();
                let carries_native = p.needs_native_shift();
                let clears_axes = patch.needs_conditional_axis_styles();
                let previously_shared = (plain_cells
                    || carries_native
                    || p.uses_table_or_image()
                    || p.uses_validations()
                    || clears_axes
                    || p.uses_cf()
                    || record_move
                    || has_row_layout)
                    && crate::collab_session::doc_room_has_every_edit(
                        self.doc_uid, self.doc_gen, &self.wb, &self.doc.collab,
                    );
                // A column clear must not acknowledge an unrelated dirty row (or vice versa).
                // Capture each axis before applying the receipt, never from its post-edit state.
                let mut covered_axes = Vec::new();
                if clears_axes && previously_shared {
                    for s in &p.sheets {
                        if let Some(axes) = s.axis_styles_before_clear() {
                            let sh = self.wb.sheet(s.sheet);
                            let (rows, cols) = crate::collab_session::sheet_axis_styles_covered(
                                self.doc_uid, sh, &self.doc.collab,
                            );
                            covered_axes.push((s.sheet, rows && !axes.rows.is_empty(), cols && !axes.cols.is_empty()));
                        }
                    }
                }
                // Names, rules, arrays and links of one edit stay covered by the host's receipt.
                let coverage =
                    (p.needs_arrays_links_gen13() || p.needs_atomic_xlinks()).then(|| self.capture_pre_structural_coverage());
                if local && !p.cells.is_empty() {
                    self.doc.collab.shift_intro
                        .committed_shift_ts_ranges
                        .push((first_ts, first_ts + p.cells.len() as u64 - 1));
                }
                let mut newer = std::collections::HashSet::new();
                let mut local_deltas = Vec::new();
                let mut changed = Vec::new();
                for (i, (c, op)) in p
                    .cells
                    .iter()
                    .zip(crate::net::paste_cell_ops(site, first_ts, &p.cells, phase))
                    .enumerate()
                {
                    let v = if forward { &c.after } else { &c.before };
                    if self.doc.collab.peer.as_mut().is_none_or(|peer| peer.apply(op)) {
                        let sh = self.wb.sheet_mut(c.sheet);
                        // Unchanged tail values on a Gen 6 wire are cached results.
                        // Only Gen 7 array transactions explicitly carry authored inputs.
                        let prev = if p.needs_dynamic_array_sync() {
                            sh.authored_input(c.row, c.col)
                        } else {
                            sh.get(c.row, c.col)
                        }.map(|old| old.into_owned()).unwrap_or_default();
                        let prev_sid = sh.style_of(c.row, c.col);
                        let was_declared = sh.is_declared_dynamic_formula(c.row, c.col);
                        let declared = p.declaration_at(i, forward);
                        let value = v.to_cell();
                        let changed_cell = !prev.same_input(&value)
                            || (carries_formula_values && value.formula.is_some() && prev.value != value.value);
                        if changed_cell {
                            sh.set(c.row, c.col, value.clone());
                            changed.push((c.sheet, c.row, c.col));
                        }
                        c.apply_style(&mut self.wb, forward);
                        let after_sid = self.wb.sheet(c.sheet).style_of(c.row, c.col);
                        if local && (changed_cell || prev_sid != after_sid || was_declared != declared) {
                            local_deltas.push(sheetcore::undo::CellDelta {
                                dynamic: (was_declared || declared).then_some((was_declared, declared)),
                                sheet: c.sheet,
                                row: c.row,
                                col: c.col,
                                before: prev,
                                after: value,
                                before_style: prev_sid,
                                after_style: after_sid,
                            });
                        }
                    } else {
                        newer.insert((c.sheet, c.row, c.col));
                    }
                }
                self.audit_note_room_cells(site, &changed);
                p.apply_metadata(&mut self.wb, forward, |s, r, c| !newer.contains(&(s, r, c)));
                if p.uses_validations() {
                    self.caches.invalid_gen = u64::MAX;
                }
                if p.needs_atomic_xlinks() {
                    // Keep unrelated untitled-source identities. Remove bindings for
                    // indices removed by an inverse instead of lending them to a new link.
                    let uid = self.doc_uid;
                    let count = self.wb.links.len();
                    self.app.xlink_tab_uids.retain(|&(doc, index), _| doc != uid || index <= count);
                    self.app.xlink_resolved.retain(|&(doc, index), _| doc != uid || index <= count);
                    self.app.xlink_tab_gens.retain(|&(doc, _), _| doc != uid);
                    self.app.xlink_stamps.retain(|&(doc, _), _| doc != uid);
                    self.app.xlink_bg_rx = None;
                }
                if p.breaks_link() {
                    // The remaining links were renumbered; they are resolved again on demand.
                    self.clear_doc_xlink_tracking(self.doc_uid);
                }
                if local && !local_deltas.is_empty() {
                    self.record_revision(label, &local_deltas);
                }
                self.apply_tx_effects(
                    label,
                    &TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        ..Default::default()
                    },
                );
                if p.reorder_rect().is_some() {
                    self.recalc_filter_hidden_on(p.destination);
                }
                if p.move_range().is_some() {
                    let ext_changes: Vec<_> =
                        sheetcore::xlinks::ExternalRefChange::from_conditional_paste_patch(
                            p, forward,
                        )
                        .into_iter()
                        .collect();
                    self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
                }
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    if matches!(phase, CellShiftPhase::Forward) {
                        self.doc.collab.shift_intro.history_patch_preverified = true;
                        self.finish_room_tx_history(id, phase, Arc::new(patch.to_tx_patch()));
                    } else {
                        self.finish_room_tx_history_replay_only(id, phase, false);
                    }
                } else {
                    self.record_remote_note_revision(site, label, p.destination, label.into());
                }
                // A newer local operation can win on one sheet. In that case
                // this cell transaction alone cannot certify the new generation.
                if previously_shared && (!(plain_cells || carries_native || p.needs_atomic_xlinks() || clears_axes) || newer.is_empty()) {
                    for (sheet, rows, cols) in covered_axes {
                        crate::collab_session::mark_sheet_axis_styles_synced(
                            self.doc_uid, self.wb.sheet(sheet), &mut self.doc.collab, rows, cols,
                        );
                    }
                    for s in &p.sheets {
                        if record_move {
                            let sh = self.wb.sheet(s.sheet);
                            self.doc.collab.synced_record_metadata.insert((self.doc_uid, sh.identity),
                                crate::data_reorder::SharedRecordMetadata::capture(sh));
                        }
                        if s.table_edit.is_some() || (p.reorder_rect().is_some() && s.sheet == p.destination) {
                            let sh = self.wb.sheet(s.sheet);
                            self.doc.collab.synced_tables.insert(
                                (self.doc_uid, sh.identity),
                                (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()),
                            );
                        }
                        if s.validations.is_some() {
                            let sh = self.wb.sheet(s.sheet);
                            self.doc.collab.synced_validations.insert((self.doc_uid, sh.identity), sh.dv.clone());
                        }
                        if s.rules.is_some() {
                            let sh = self.wb.sheet(s.sheet);
                            self.doc.collab.synced_cf.insert((self.doc_uid, sh.identity), sh.cf.clone());
                        }
                        if !s.hidden_rows_user.is_empty() || !s.row_heights.is_empty() {
                            let sh = self.wb.sheet(s.sheet);
                            self.doc.collab.synced_layout_revs.insert(
                                (self.doc_uid, sh.identity),
                                crate::collab_session::sheet_layout_revs(sh),
                            );
                        }
                    }
                    self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                }
                if let Some(pre) = coverage.filter(|_| !(carries_native || p.needs_atomic_xlinks()) || newer.is_empty()) {
                    self.record_post_structural_coverage(pre);
                }
                self.status = match (trimmed, phase) {
                    (Some(count), CellShiftPhase::Forward) if newer.is_empty() => {
                        format!("已去除 {count} 个单元格的首尾空格")
                    }
                    (Some(_), CellShiftPhase::Forward) => "去除首尾空格已确认，部分单元格已有后续更改".into(),
                    (_, CellShiftPhase::Undo) => format!("已撤销{label}"),
                    (_, CellShiftPhase::Redo) => format!("已重做{label}"),
                    _ => replayed.unwrap_or_else(|| format!("已{label}")),
                };
                true
            }
            RoomTxPatch::DefinedNames(dn) => {
                if !dn.apply_committed(&mut self.wb, forward) {
                    self.resync_room_cell_shift();
                    return false;
                }
                let effects = TxEffects {
                    recalc: RecalcScope::Full,
                    invalidate_deps: true,
                    invalidate_render_caches: true,
                    ..TxEffects::default()
                };
                self.apply_tx_effects(label, &effects);
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.finish_room_tx_history(
                        id,
                        phase,
                        Arc::new(TxPatch::DefinedNames(dn.clone())),
                    );
                    self.status = match phase {
                        CellShiftPhase::Forward => "名称已保存".into(),
                        CellShiftPhase::Undo => format!("已撤销{label}"),
                        CellShiftPhase::Redo => format!("已重做{label}"),
                    };
                } else {
                    self.record_remote_note_revision(site, "远端名称更改", 0, label.into());
                    let who = self.peer_display_name(site);
                    self.status = format!("{who}：{label}");
                }
                true
            }
            RoomTxPatch::AxisPermute(ap) => {
                if !ap.apply_committed(&mut self.wb, forward) {
                    self.resync_room_cell_shift();
                    return false;
                }
                self.on_live_axis_permute_committed(ap, phase, seq, old_seq, pre_clock);
                self.finish_shift_edit();
                let ext_changes: Vec<_> =
                    sheetcore::xlinks::ExternalRefChange::from_axis_permute_patch(ap, forward)
                        .into_iter()
                        .collect();
                self.apply_room_tx_external_ref_changes(id, phase, &ext_changes);
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.finish_room_tx_history(
                        id,
                        phase,
                        Arc::new(TxPatch::AxisPermute(ap.clone())),
                    );
                    self.status = match phase {
                        CellShiftPhase::Forward => format!("已{label}"),
                        CellShiftPhase::Undo => format!("已撤销{label}"),
                        CellShiftPhase::Redo => format!("已重做{label}"),
                    };
                } else {
                    let (u_depth, r_depth) = self.undo.depth();
                    let cleared_local_undo = u_depth > 0 || r_depth > 0;
                    self.undo.clear();
                    self.record_remote_note_revision(site, "远端移动行列", ap.sheet, label.into());
                    let who = self.peer_display_name(site);
                    if cleared_local_undo {
                        self.set_status_warn(format!("{who}：{label}（本地撤销记录已清空）"));
                    } else {
                        self.set_status_info(format!("{who}：{label}"));
                    }
                }
                true
            }
            RoomTxPatch::CellShift(cs) => {
                self.commit_room_cell_shift(site, id, phase, Arc::new(cs.clone()), 0)
            }
            RoomTxPatch::SheetTab(st) => {
                let pre_cov = self.capture_pre_structural_coverage();
                let pre_sheets: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                let pre_edit_sheet = self.editor.edit_sheet.unwrap_or(self.sheet_idx);
                let copies = &mut self.doc.collab.shift_intro.checked_copies;
                let (mut copy_sources, cutoff) = copies.iter().position(|(key, ..)| key.ptr_eq(&Arc::downgrade(&patch)))
                    .map(|i| {
                        let (_, views, clock) = copies.swap_remove(i);
                        (views, clock)
                    }).unwrap_or((Vec::new(), u64::MAX));
                let mut previous = Vec::new();
                if let Some(peer) = self.doc.collab.peer.as_ref()
                    && peer.clock > cutoff
                {
                    for op in self.unconfirmed_own_ops(cutoff) {
                        let Some(source) = pre_sheets.get(op.sheet) else { continue };
                        if !st.ops.iter().any(|step| matches!(step, sheetcore::tx::SheetTabOp::Duplicate { from_name, .. } if from_name == source)) {
                            continue;
                        }
                        let mut version = op;
                        let old = loop {
                            let Some(prev) = self.doc.collab.shift_intro.before_local_cells.get(&version.ts) else {
                                break None;
                            };
                            if prev.site != peer.site || prev.ts <= cutoff || prev.ts >= version.ts {
                                break Some(prev.as_ref().clone());
                            }
                            version = prev;
                        };
                        previous.push((source.clone(), op.row, op.col, old));
                    }
                }
                let pending = &self.doc.collab.shift_intro.unconfirmed_merges;
                if !pending.is_empty() || !previous.is_empty() {
                    for op in &st.ops {
                        if let sheetcore::tx::SheetTabOp::Duplicate { from_name, .. } = op
                            && let Some(sh) = self.wb.sheets.iter().find(|s| &s.name == from_name)
                            && !copy_sources.iter().any(|s| s.identity == sh.identity)
                        {
                            copy_sources.push(sheetcore::tx::SheetTabPatch::copy_source_before_local_edits(
                                sh, &previous, pending,
                            ));
                        }
                    }
                }
                if !self.with_active_room_tx_xlink(id, phase, |app| {
                    app.apply_room_sheet_tab_locally(st, forward, label, copy_sources)
                }) {
                    self.resync_room_cell_shift();
                    return false;
                }
                self.on_live_sheet_tab_committed(
                    site,
                    phase,
                    st,
                    &pre_sheets,
                    &previous,
                    pre_edit_sheet,
                    first_ts,
                    seq,
                    old_seq,
                    pre_clock,
                );
                if local && matches!(phase, CellShiftPhase::Forward) {
                    match st.ops.last() {
                        Some(
                            sheetcore::tx::SheetTabOp::Insert { index, .. }
                            | sheetcore::tx::SheetTabOp::Duplicate { to: index, .. },
                        ) if self.editing.is_none()
                            && self.editor.dv_alert.is_none()
                            && self.wb.sheets.get(*index).is_some_and(|s| !s.is_hidden()) =>
                        {
                            self.switch_sheet_view(*index);
                        }
                        _ => {}
                    }
                }
                self.record_post_sheet_tab_coverage(pre_cov);
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    if matches!(phase, CellShiftPhase::Forward)
                        && self
                            .doc
                            .collab
                            .pending_transfer_move
                            .as_ref()
                            .is_some_and(|p| p.tx_id == id)
                    {
                        self.doc.collab.completed_transfer_move =
                            self.doc.collab.pending_transfer_move.take();
                    }
                    if st.is_reversible() {
                        self.finish_room_tx_history(
                            id,
                            phase,
                            Arc::new(TxPatch::SheetTab(st.clone())),
                        );
                        self.status = match phase {
                            CellShiftPhase::Forward => format!("已{label}"),
                            CellShiftPhase::Undo => format!("已撤销{label}"),
                            CellShiftPhase::Redo => format!("已重做{label}"),
                        };
                    } else {
                        self.undo.clear();
                        self.confirm_ai_room_sheet_without_undo(id);
                        self.status = format!("已{label}（协作期间不支持结构撤销）");
                    }
                } else {
                    let target = st.target_sheet().min(self.wb.sheets.len().saturating_sub(1));
                    self.record_remote_note_revision(site, "远端工作表变更", target, label.into());
                    let who = self.peer_display_name(site);
                    if st.changes_sheet_topology() {
                        let (u_depth, r_depth) = self.undo.depth();
                        let cleared_local_undo = u_depth > 0 || r_depth > 0;
                        self.undo.clear();
                        if cleared_local_undo {
                            self.set_status_warn(format!("{who}：{label}（本地撤销记录已清空）"));
                        } else {
                            self.set_status_info(format!("{who}：{label}"));
                        }
                    } else {
                        self.set_status_info(format!("{who}：{label}"));
                    }
                }
                true
            }
            RoomTxPatch::CanvasObjects(co) => {
                let pre_cov = self.capture_pre_structural_coverage();
                let sheets = co.referenced_sheets();
                let any_shapes = sheets.iter().any(|&s| co.affects_textboxes(s));
                let any_charts = sheets.iter().any(|&s| co.affects_charts(s));
                let any_pics = sheets.iter().any(|&s| co.affects_pictures(s));
                let ui_guard = self.capture_canvas_ui_before_remote_mutation(
                    &sheets,
                    any_shapes,
                    any_charts,
                    any_pics,
                );
                let op_count = co.cell_op_count_for_phase(forward);
                if local && op_count > 0 && first_ts > 0 {
                    self.doc
                        .collab
                        .shift_intro
                        .committed_shift_ts_ranges
                        .push((first_ts, first_ts + op_count as u64 - 1));
                }
                let mut kept = local.then(|| co.clone());
                if let Some(kept) = kept.as_mut().filter(|_| matches!(phase, CellShiftPhase::Forward)) {
                    kept.keep_deleted_media(&self.wb);
                }
                if !self.apply_room_canvas_objects_locally(co, forward, label) {
                    self.reconcile_canvas_ui_after_remote_mutation(ui_guard, None, forward, false);
                    self.resync_room_cell_shift();
                    return false;
                }
                if let Some(peer) = self.doc.collab.peer.as_mut() {
                    for op in co.cell_ops(forward, site, first_ts) {
                        let _ = peer.apply(op);
                    }
                }
                self.record_post_structural_coverage(pre_cov);
                self.reconcile_canvas_ui_after_remote_mutation(ui_guard, Some(co), forward, local);
                if let Some(kept) = kept {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.finish_room_tx_history(
                        id,
                        phase,
                        Arc::new(TxPatch::from_canvas_objects(kept)),
                    );
                    self.status = match phase {
                        CellShiftPhase::Forward => format!("已{label}"),
                        CellShiftPhase::Undo => format!("已撤销{label}"),
                        CellShiftPhase::Redo => format!("已重做{label}"),
                    };
                } else {
                    let target = co
                        .target_sheet()
                        .min(self.wb.sheets.len().saturating_sub(1));
                    self.record_remote_note_revision(site, "远端画布对象变更", target, label.into());
                    let who = self.peer_display_name(site);
                    self.set_status_info(format!("{who}：{label}"));
                }
                true
            }
            RoomTxPatch::Table(tp) => {
                let pre_cov = self.capture_pre_structural_coverage();
                let op_count = tp.cell_op_count_for_phase(forward);
                if local && op_count > 0 && first_ts > 0 {
                    self.doc
                        .collab
                        .shift_intro
                        .committed_shift_ts_ranges
                        .push((first_ts, first_ts + op_count as u64 - 1));
                }
                if !self.apply_room_table_locally(tp, forward, label) {
                    self.resync_room_cell_shift();
                    return false;
                }
                if op_count > 0
                    && first_ts > 0
                    && let Some(peer) = self.doc.collab.peer.as_mut()
                {
                    for op in crate::net::paste_cell_ops(site, first_ts, tp.cells(), phase) {
                        let _ = peer.apply(op);
                    }
                }
                self.record_post_structural_coverage(pre_cov);
                if local
                    && matches!(phase, CellShiftPhase::Forward)
                    && tp.table_op == sheetcore::table_sync::TablePatchOp::ConvertToRange
                {
                    self.chrome.ribbon_tab = 1;
                }
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.finish_room_tx_history(
                        id,
                        phase,
                        Arc::new(TxPatch::from_table(tp.clone())),
                    );
                    self.status = match phase {
                        CellShiftPhase::Forward => format!("已{label}"),
                        CellShiftPhase::Undo => format!("已撤销{label}"),
                        CellShiftPhase::Redo => format!("已重做{label}"),
                    };
                } else {
                    let target = tp
                        .target_sheet()
                        .min(self.wb.sheets.len().saturating_sub(1));
                    self.record_remote_note_revision(site, "远端表格变更", target, label.into());
                    let who = self.peer_display_name(site);
                    self.set_status_info(format!("{who}：{label}"));
                }
                true
            }
            RoomTxPatch::DeleteRowIntervals(dr) => {
                let pre_cov = self.capture_pre_structural_coverage();
                let names_before: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                let biff8 = self.wb.biff8_source.is_some();
                if !self.with_active_room_tx_xlink(id, phase, |app| {
                    app.apply_room_delete_row_intervals_locally(dr, label)
                }) {
                    self.resync_room_cell_shift();
                    return false;
                }
                self.audit_note_deleted_row_bands((!local).then_some(site), dr.sheet(), dr.intervals(), None);
                let cancelled_edit = self.on_live_delete_row_intervals_committed(
                    dr,
                    &names_before,
                    biff8,
                    seq,
                    old_seq,
                    pre_clock,
                );
                self.record_post_structural_coverage(pre_cov);
                let (u_depth, r_depth) = self.undo.depth();
                let cleared_local_undo = u_depth > 0 || r_depth > 0;
                self.undo.clear();
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.set_status_info(format!("已{label}（协作期间不支持结构撤销）"));
                } else {
                    let target = dr
                        .target_sheet()
                        .min(self.wb.sheets.len().saturating_sub(1));
                    self.record_remote_note_revision(site, "远端批量删行", target, label.into());
                    let who = self.peer_display_name(site);
                    if cleared_local_undo {
                        self.set_status_warn(format!("{who}：{label}（本地撤销记录已清空）"));
                    } else {
                        self.set_status_info(format!("{who}：{label}"));
                    }
                }
                if cancelled_edit {
                    self.status.push_str("；当前编辑行已被删除，已取消编辑");
                }
                true
            }
            RoomTxPatch::AxisStructural(_) => unreachable!("handled above"),
            RoomTxPatch::DeleteBandRows(bd) => {
                let sheet = bd.target_sheet();
                let pre_cov = self.capture_pre_structural_coverage();
                let names_before: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                let before = BandDeleteReport::before(&self.wb, sheet);
                let biff8 = self.wb.biff8_source.is_some();
                let ops = if first_ts > 0 { bd.cell_ops(site, first_ts, phase) } else { Vec::new() };
                // 等待确认期间选区已移到别处时，不再把它拉回删除位置。
                let still_selected = self.sheet_idx == sheet
                    && (bd.deletes_within(self.sel_rect())
                        || self.doc.view.extra_sel.iter().any(|&rect| bd.deletes_within(rect)));
                let Some(detached) = self.with_active_room_tx_xlink(id, phase, |app| {
                    app.apply_room_band_delete_locally(bd, forward, label)
                }) else {
                    self.resync_room_cell_shift();
                    return false;
                };
                let cancelled_edit = self.on_live_band_rows_committed(
                    site,
                    bd,
                    phase,
                    ops,
                    &names_before,
                    biff8,
                    first_ts,
                    seq,
                    old_seq,
                    pre_clock,
                );
                self.record_post_structural_coverage(pre_cov);
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    if bd.is_reversible() {
                        self.finish_room_tx_history(
                            id,
                            phase,
                            Arc::new(TxPatch::DeleteBandRows(bd.clone())),
                        );
                    } else {
                        self.undo.clear();
                    }
                    match phase {
                        CellShiftPhase::Undo => self.status = format!("已撤销{label}"),
                        CellShiftPhase::Redo => self.status = format!("已重做{label}"),
                        CellShiftPhase::Forward => {
                            self.finish_band_delete(
                                sheet,
                                &bd.bands,
                                &before,
                                detached,
                                still_selected,
                            );
                            if !bd.is_reversible() {
                                self.status.push_str("；删除内容过多，协作期间不支持撤销");
                            }
                        }
                    }
                } else {
                    let (u_depth, r_depth) = self.undo.depth();
                    let cleared_local_undo = u_depth > 0 || r_depth > 0;
                    self.undo.clear();
                    self.record_remote_note_revision(site, "远端删除单元格", sheet, label.into());
                    let who = self.peer_display_name(site);
                    let action = if forward { label.to_owned() } else { format!("撤销{label}") };
                    if cleared_local_undo {
                        self.set_status_warn(format!("{who}：{action}（本地撤销记录已清空）"));
                    } else {
                        self.set_status_info(format!("{who}：{action}"));
                    }
                }
                if cancelled_edit {
                    self.status.push_str("；当前编辑的单元格已被删除，已取消编辑");
                }
                true
            }
            RoomTxPatch::Subtotal(sp) => {
                let pre_cov = self.capture_pre_structural_coverage();
                let names_before: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                let biff8 = self.wb.biff8_source.is_some();
                let op_count = sp.cell_op_count_for_phase(forward);
                let steps = sp.structural_steps_for_phase(forward);
                let ops = if op_count > 0 && first_ts > 0 {
                    sp.cell_ops(site, first_ts, phase)
                } else {
                    Vec::new()
                };
                if !self.with_active_room_tx_xlink(id, phase, |app| {
                    app.apply_room_subtotal_locally(sp, forward, label)
                }) {
                    self.resync_room_cell_shift();
                    return false;
                }
                let cancelled_edit = self.on_live_reversible_structural_committed(
                    site,
                    sp.sheet(),
                    &steps,
                    ops,
                    &names_before,
                    biff8,
                    first_ts,
                    seq,
                    old_seq,
                    pre_clock,
                );
                self.record_post_structural_coverage(pre_cov);
                if local {
                    if let Some(net) = &self.net {
                        net.finish_structure();
                    }
                    self.finish_room_tx_history(
                        id,
                        phase,
                        Arc::new(TxPatch::from_subtotal(sp.clone())),
                    );
                    self.status = match phase {
                        CellShiftPhase::Forward => match &sp.intent {
                            sheetcore::room_tx::SubtotalIntent::Apply { func, .. } => {
                                let rep = sp.report();
                                format!(
                                    "分类汇总：{} 组，插了 {} 行（{}）",
                                    rep.groups,
                                    rep.rows,
                                    func.label()
                                )
                            }
                            sheetcore::room_tx::SubtotalIntent::Remove { .. } => {
                                format!("已移除 {} 行分类汇总", sp.removed_rows())
                            }
                        },
                        CellShiftPhase::Undo => format!("已撤销{label}"),
                        CellShiftPhase::Redo => format!("已重做{label}"),
                    };
                } else {
                    let (u_depth, r_depth) = self.undo.depth();
                    let cleared_local_undo = u_depth > 0 || r_depth > 0;
                    self.undo.clear();
                    self.record_remote_note_revision(site, "远端分类汇总", sp.sheet(), label.into());
                    let who = self.peer_display_name(site);
                    if cleared_local_undo {
                        self.set_status_warn(format!("{who}：{label}（本地撤销记录已清空）"));
                    } else {
                        self.set_status_info(format!("{who}：{label}"));
                    }
                }
                if cancelled_edit {
                    self.status.push_str("；当前编辑行已被移除，已取消编辑");
                }
                true
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_live_sheet_tab_committed(
        &mut self,
        site: u32,
        phase: CellShiftPhase,
        patch: &sheetcore::tx::SheetTabPatch,
        pre_sheets: &[String],
        previous: &[(String, u32, u32, Option<sheetcore::sync::Op>)],
        pre_edit_sheet: usize,
        first_ts: u64,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) {
        use sheetcore::sync::remap_sheet_index_reorder;
        use sheetcore::tx::{SheetTabOp, SheetTabPatch};

        let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let op_count = if forward { patch.cell_op_count() } else { 0 };

        self.doc.collab.shift_intro.record_live_shift(
            !hosting && site == my_site,
            first_ts,
            op_count,
            seq,
            old_seq,
            pre_clock,
        );
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
        }

        let mut names: Vec<String> = pre_sheets.to_vec();
        let mut next_ts = first_ts;
        let mut edit_sheet_opt: Option<usize> = Some(pre_edit_sheet);
        let mut edit_sheet_hidden = false;

        let map_insert = |slot: &mut Option<(usize, u32, u32)>, at: usize| {
            if let Some((s, _, _)) = slot
                && *s >= at
            {
                *s += 1;
            }
        };
        let map_delete = |slot: &mut Option<(usize, u32, u32)>, at: usize| {
            if let Some((s, _, _)) = *slot {
                if s == at {
                    *slot = None;
                } else if s > at {
                    if let Some((ls, _, _)) = slot {
                        *ls -= 1;
                    }
                }
            }
        };
        let map_reorder = |slot: &mut Option<(usize, u32, u32)>, from: usize, to: usize| {
            if let Some((s, _, _)) = slot {
                *s = remap_sheet_index_reorder(*s, from, to);
            }
        };

        enum LiveStep<'a> {
            Insert {
                idx: usize,
                sheet: &'a sheetcore::tx::PortableNewSheet,
            },
            Delete {
                idx: usize,
            },
            Rename {
                idx: usize,
                old: &'a str,
                new: &'a str,
            },
            Move {
                from: usize,
                to: usize,
            },
            Duplicate {
                from: usize,
                to: usize,
                new_name: &'a str,
            },
            Visibility {
                idx: usize,
                hidden: bool,
                very_hidden: bool,
            },
        }

        let steps: Vec<LiveStep<'_>> = if forward {
            patch
                .ops
                .iter()
                .map(|op| match op {
                    SheetTabOp::Insert { index, sheet } => LiveStep::Insert {
                        idx: *index,
                        sheet,
                    },
                    SheetTabOp::Delete { index, .. } => LiveStep::Delete { idx: *index },
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => LiveStep::Rename {
                        idx: *index,
                        old: old_name,
                        new: new_name,
                    },
                    SheetTabOp::Move { from, to } => LiveStep::Move {
                        from: *from,
                        to: *to,
                    },
                    SheetTabOp::Duplicate {
                        from,
                        to,
                        new_name,
                        ..
                    } => LiveStep::Duplicate {
                        from: *from,
                        to: *to,
                        new_name,
                    },
                    SheetTabOp::Visibility {
                        index,
                        after_hidden,
                        after_very_hidden,
                        ..
                    } => LiveStep::Visibility {
                        idx: *index,
                        hidden: *after_hidden,
                        very_hidden: *after_very_hidden,
                    },
                })
                .collect()
        } else {
            patch
                .ops
                .iter()
                .rev()
                .filter_map(|op| match op {
                    SheetTabOp::Insert { index, .. } => Some(LiveStep::Delete { idx: *index }),
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => Some(LiveStep::Rename {
                        idx: *index,
                        old: new_name,
                        new: old_name,
                    }),
                    SheetTabOp::Move { from, to } => Some(LiveStep::Move {
                        from: *to,
                        to: *from,
                    }),
                    SheetTabOp::Visibility {
                        index,
                        before_hidden,
                        before_very_hidden,
                        ..
                    } => Some(LiveStep::Visibility {
                        idx: *index,
                        hidden: *before_hidden,
                        very_hidden: *before_very_hidden,
                    }),
                    SheetTabOp::Delete { .. } | SheetTabOp::Duplicate { .. } => None,
                })
                .collect()
        };

        for step in steps {
            match step {
                LiveStep::Insert { idx, sheet } => {
                    let pos = idx.min(names.len());
                    names.insert(pos, sheet.name.clone());
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.insert_sheets(idx, 1);
                        for op in
                            SheetTabPatch::insert_cell_ops_for_op(site, &mut next_ts, idx, sheet)
                        {
                            let _ = peer.apply(op);
                        }
                    }
                    self.doc.collab.locks.shift_sheets_insert(idx, 1);
                    map_insert(&mut self.doc.collab.my_lock, idx);
                    map_insert(&mut self.doc.collab.requested_lock, idx);
                    if let Some(es) = edit_sheet_opt.as_mut()
                        && *es >= idx
                    {
                        *es += 1;
                    }
                    for (_, (rsh, ..)) in self.doc.collab.remote.iter_mut() {
                        if *rsh >= idx {
                            *rsh += 1;
                        }
                    }
                }
                LiveStep::Delete { idx } => {
                    let pre_order = names.clone();
                    let old_name = if idx < names.len() {
                        names.remove(idx)
                    } else {
                        String::new()
                    };
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.delete_sheet_with_formulas(idx, &old_name, &pre_order);
                    }
                    self.doc.collab.locks.shift_sheets_delete(idx, 1);
                    map_delete(&mut self.doc.collab.my_lock, idx);
                    map_delete(&mut self.doc.collab.requested_lock, idx);
                    if let Some(es) = edit_sheet_opt {
                        if es == idx {
                            edit_sheet_opt = None;
                        } else if es > idx {
                            edit_sheet_opt = Some(es - 1);
                        }
                    }
                    let clamp_max = names.len().saturating_sub(1);
                    for (_, (rsh, ..)) in self.doc.collab.remote.iter_mut() {
                        if *rsh > idx {
                            *rsh -= 1;
                        } else if *rsh == idx {
                            *rsh = idx.min(clamp_max);
                        }
                    }
                }
                LiveStep::Rename { idx, old, new } => {
                    if let Some(slot) = names.get_mut(idx) {
                        *slot = new.to_string();
                    }
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.rename_sheet_formulas(idx, old, new);
                    }
                }
                LiveStep::Move { from, to } => {
                    if from < names.len() && to < names.len() {
                        let item = names.remove(from);
                        names.insert(to, item);
                    }
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.reorder_sheet(from, to);
                    }
                    self.doc.collab.locks.reorder_sheet(from, to);
                    map_reorder(&mut self.doc.collab.my_lock, from, to);
                    map_reorder(&mut self.doc.collab.requested_lock, from, to);
                    if let Some(es) = edit_sheet_opt.as_mut() {
                        *es = remap_sheet_index_reorder(*es, from, to);
                    }
                    for (_, (rsh, ..)) in self.doc.collab.remote.iter_mut() {
                        *rsh = remap_sheet_index_reorder(*rsh, from, to);
                    }
                }
                LiveStep::Duplicate { from, to, new_name } => {
                    let pos = to.min(names.len());
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.duplicate_sheet(from, to, new_name);
                        // Resending an overtaken write must target the source only.
                        for (source, r, c, old) in previous {
                            if names.get(from) != Some(source) { continue; }
                            let key = (to, *r, *c);
                            if let Some(old) = old {
                                let mut op = old.clone();
                                op.sheet = to;
                                peer.cells.insert(key, Arc::new(op));
                            } else {
                                peer.cells.remove(&key);
                            }
                        }
                    }
                    names.insert(pos, new_name.to_string());
                    self.doc.collab.locks.shift_sheets_insert(to, 1);
                    map_insert(&mut self.doc.collab.my_lock, to);
                    map_insert(&mut self.doc.collab.requested_lock, to);
                    if let Some(es) = edit_sheet_opt.as_mut()
                        && *es >= to
                    {
                        *es += 1;
                    }
                    for (_, (rsh, ..)) in self.doc.collab.remote.iter_mut() {
                        if *rsh >= to {
                            *rsh += 1;
                        }
                    }
                }
                LiveStep::Visibility {
                    idx,
                    hidden,
                    very_hidden,
                } => {
                    if (hidden || very_hidden) && edit_sheet_opt == Some(idx) {
                        edit_sheet_hidden = true;
                    }
                }
            }
        }

        if self.is_on_edit_origin_doc() {
            let cancel_active_edit = edit_sheet_opt.is_none()
                || edit_sheet_hidden
                || edit_sheet_opt.is_some_and(|s| {
                    self.wb.sheets.get(s).is_none_or(|sh| sh.is_hidden())
                });
            if cancel_active_edit {
                if let Some((ls, lr, lc)) = self.doc.collab.my_lock.take() {
                    if let Some(net) = self.net.as_ref() {
                        net.release_lock(ls, lr, lc);
                    }
                    self.doc.collab.locks.release(ls, lr, lc, my_site);
                }
                if let Some((ls, lr, lc)) = self.doc.collab.requested_lock.take() {
                    if let Some(net) = self.net.as_ref() {
                        net.release_lock(ls, lr, lc);
                    }
                    self.doc.collab.locks.release(ls, lr, lc, my_site);
                }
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

        if !self.doc.collab.outbox.is_empty()
            && let Some(net) = &self.net
        {
            self.doc.collab.outbox.remap_sheet_tab(
                self.doc_uid,
                &net.outbox_session_id(),
                pre_sheets,
                patch,
                forward,
            );
        }

        let discarded = self.discard_stale_rejoin_outboxes();
        if discarded > 0 {
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc
                .collab
                .shift_intro
                .pending_cancelled_edits
                .saturating_add(discarded);
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
        }
    }

    fn on_live_axis_permute_committed(
        &mut self,
        patch: &AxisPermutePatch,
        phase: CellShiftPhase,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) {
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let (axis, eff_from, eff_n, eff_at) = patch.effective_move(forward);
        let sheet = patch.sheet;
        let map = |r: u32, c: u32| {
            sheetcore::sync::permute_axis_coord(r, c, axis, eff_from, eff_n, eff_at)
        };

        self.doc.collab.shift_intro
            .record_live_shift(false, 0, 0, seq, old_seq, pre_clock);
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
        }

        self.doc.collab.locks.permute_axis(sheet, axis, eff_from, eff_n, eff_at);
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            let names: Vec<_> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            peer.permute_axis_patch(&names, patch, forward);
            if !self.doc.collab.outbox.is_empty()
                && let Some(net) = &self.net
                && let Some(shift) = sheetcore::transform::CoordTransform::from_axis_permute(
                    sheet, axis, eff_from, eff_n, eff_at,
                )
            {
                self.doc.collab.outbox.rebase_coordinates(
                    self.doc_uid, &net.outbox_session_id(), &names, &shift,
                );
            }
        }
        if let Some((ls, lr, lc)) = self.doc.collab.my_lock {
            if ls == sheet {
                match map(lr, lc) {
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
                self.doc.collab.requested_lock = map(lr, lc).map(|(nr, nc)| (ls, nr, nc));
            }
        }
        if self.is_on_edit_origin_doc() && self.editor.edit_sheet == Some(sheet) {
            if let Some((er, ec)) = self.editor.edit_sel {
                self.editor.edit_sel = map(er, ec);
            }
        }
        let old_remote = std::mem::take(&mut self.doc.collab.remote);
        for (rsite, (rsh, rname, rcol, rr, rc, er, ec)) in old_remote {
            if rsh == sheet {
                if let Some((nr, nc)) = map(rr, rc) {
                    let (ner, nec) = map(er, ec).unwrap_or((nr, nc));
                    self.doc.collab.remote
                        .insert(rsite, (rsh, rname, rcol, nr, nc, ner, nec));
                }
            } else {
                self.doc.collab.remote
                    .insert(rsite, (rsh, rname, rcol, rr, rc, er, ec));
            }
        }

        let discarded = self.discard_stale_rejoin_outboxes();
        if discarded > 0 {
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc.collab.shift_intro
                .pending_cancelled_edits
                .saturating_add(discarded);
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_live_reversible_structural_committed(
        &mut self,
        site: u32,
        sheet: usize,
        steps: &[sheetcore::structural::Structural],
        ops: Vec<sheetcore::sync::Op>,
        names_before: &[String],
        biff8: bool,
        first_ts: u64,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) -> bool {
        let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);

        self.doc.collab.shift_intro.record_live_shift(
            !hosting && site == my_site,
            first_ts,
            ops.len(),
            seq,
            old_seq,
            pre_clock,
        );
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
        }

        let map_opt = |mut r: u32, mut c: u32| -> Option<(u32, u32)> {
            for op in steps {
                let next = sheetcore::sync::shift_structural_coord(r, c, op)?;
                r = next.0;
                c = next.1;
            }
            Some((r, c))
        };
        let clamp_coord = |mut r: u32, mut c: u32| -> (u32, u32) {
            for op in steps {
                if let Some(next) = sheetcore::sync::shift_structural_coord(r, c, op) {
                    r = next.0;
                    c = next.1;
                } else {
                    match *op {
                        sheetcore::structural::Structural::DeleteRows { at, .. } => {
                            r = at.min(sheetcore::sync::MAX_ROWS - 1);
                        }
                        sheetcore::structural::Structural::DeleteCols { at, .. } => {
                            c = at.min(sheetcore::sync::MAX_COLS - 1);
                        }
                        sheetcore::structural::Structural::InsertRows { .. } => {
                            r = sheetcore::sync::MAX_ROWS - 1;
                        }
                        sheetcore::structural::Structural::InsertCols { .. } => {
                            c = sheetcore::sync::MAX_COLS - 1;
                        }
                    }
                }
            }
            (r, c)
        };

        for op in steps {
            self.doc.collab.locks.shift_structural(sheet, op);
            if let Some(peer) = self.doc.collab.peer.as_mut() {
                peer.shift_structural_for_source(names_before, sheet, op, biff8);
            }
        }
        if !self.doc.collab.outbox.is_empty()
            && let Some(net) = &self.net
        {
            self.doc.collab.outbox.shift_structural_steps(
                self.doc_uid,
                &net.outbox_session_id(),
                names_before,
                sheet,
                steps,
                biff8,
            );
        }
        if !ops.is_empty()
            && let Some(peer) = self.doc.collab.peer.as_mut()
        {
            let _ = peer.apply_batch(ops);
        }
        self.follow_committed_coords(sheet, map_opt, clamp_coord)
    }

    #[allow(clippy::too_many_arguments)]
    fn on_live_band_rows_committed(
        &mut self,
        site: u32,
        patch: &DeleteBandRowsPatch,
        phase: CellShiftPhase,
        ops: Vec<sheetcore::sync::Op>,
        names_before: &[String],
        biff8: bool,
        first_ts: u64,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) -> bool {
        let my_site = self.net.as_ref().map_or(0, |n| n.site);
        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
        let forward = !matches!(phase, CellShiftPhase::Undo);
        let sheet = patch.target_sheet();
        self.doc.collab.shift_intro.record_live_shift(
            !hosting && site == my_site,
            first_ts,
            ops.len(),
            seq,
            old_seq,
            pre_clock,
        );
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
            self.doc.collab.outbox.shift_band_rows(
                self.doc_uid,
                &net.outbox_session_id(),
                names_before,
                patch,
                forward,
                biff8,
            );
        }
        let batch = patch.structural_batch(forward);
        self.doc.collab.locks.shift_structural_batch(sheet, &batch);
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            peer.shift_structural_batch_for_source(names_before, sheet, &batch, biff8);
            if !ops.is_empty() {
                let _ = peer.apply_batch(ops);
            }
        }
        self.follow_committed_coords(
            sheet,
            |r, c| batch.map_coord(r, c),
            |r, c| patch.follow_cell(&batch, r, c),
        )
    }

    /// Move the local lock, in-progress edit, remote cursors and selection with their cells.
    /// Returns whether the cell being edited was deleted and its edit cancelled.
    fn follow_committed_coords(
        &mut self,
        sheet: usize,
        map_opt: impl Fn(u32, u32) -> Option<(u32, u32)>,
        clamp_coord: impl Fn(u32, u32) -> (u32, u32),
    ) -> bool {
        let mut cancelled_edit = false;
        if let Some((ls, lr, lc)) = self.doc.collab.my_lock
            && ls == sheet
        {
            match map_opt(lr, lc) {
                Some((nr, nc)) => self.doc.collab.my_lock = Some((ls, nr, nc)),
                None => {
                    self.doc.collab.my_lock = None;
                    self.doc.collab.pending_edit = None;
                    if self.is_on_edit_origin_doc()
                        && self.editor.edit_sheet.unwrap_or(self.sheet_idx) == ls
                        && self.editor.edit_sel == Some((lr, lc))
                    {
                        if self.editing.take().is_some() {
                            cancelled_edit = true;
                        }
                        self.editor.edit_doc_uid = None;
                        self.editor.edit_sel = None;
                        self.editor.edit_sheet = None;
                    }
                }
            }
        }
        if let Some((ls, lr, lc)) = self.doc.collab.requested_lock
            && ls == sheet
        {
            self.doc.collab.requested_lock = map_opt(lr, lc).map(|(nr, nc)| (ls, nr, nc));
            if self.doc.collab.requested_lock.is_none() {
                self.doc.collab.pending_edit = None;
            }
        }
        if self.is_on_edit_origin_doc() && self.editor.edit_sheet == Some(sheet) {
            if let Some((er, ec)) = self.editor.edit_sel {
                match map_opt(er, ec) {
                    Some((nr, nc)) => self.editor.edit_sel = Some((nr, nc)),
                    None => {
                        if self.editing.take().is_some() {
                            cancelled_edit = true;
                        }
                        self.doc.collab.pending_edit = None;
                        self.editor.edit_doc_uid = None;
                        self.editor.edit_sel = None;
                        self.editor.edit_sheet = None;
                    }
                }
            }
        }

        let old_remote = std::mem::take(&mut self.doc.collab.remote);
        for (rsite, (rsh, rname, rcol, rr, rc, er, ec)) in old_remote {
            if rsh == sheet {
                if let Some((nr, nc)) = map_opt(rr, rc) {
                    let (ner, nec) = map_opt(er, ec).unwrap_or((nr, nc));
                    self.doc
                        .collab
                        .remote
                        .insert(rsite, (rsh, rname, rcol, nr, nc, ner, nec));
                }
            } else {
                self.doc
                    .collab
                    .remote
                    .insert(rsite, (rsh, rname, rcol, rr, rc, er, ec));
            }
        }

        if self.sheet_idx == sheet {
            self.sel = clamp_coord(self.sel.0, self.sel.1);
            self.sel_end = clamp_coord(self.sel_end.0, self.sel_end.1);
            for (r1, c1, r2, c2) in &mut self.doc.view.extra_sel {
                let (nr1, nc1) = clamp_coord(*r1, *c1);
                let (nr2, nc2) = clamp_coord(*r2, *c2);
                *r1 = nr1.min(nr2);
                *c1 = nc1.min(nc2);
                *r2 = nr1.max(nr2);
                *c2 = nc1.max(nc2);
            }
        }

        let discarded = self.discard_stale_rejoin_outboxes();
        if discarded > 0 {
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc
                .collab
                .shift_intro
                .pending_cancelled_edits
                .saturating_add(discarded);
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
        }
        cancelled_edit
    }

    fn on_live_delete_row_intervals_committed(
        &mut self,
        patch: &sheetcore::room_tx::DeleteRowIntervalsPatch,
        names_before: &[String],
        biff8: bool,
        seq: u64,
        old_seq: u64,
        pre_clock: u64,
    ) -> bool {
        let sheet = patch.sheet();
        let intervals = patch.intervals();

        self.doc
            .collab
            .shift_intro
            .record_live_shift(false, 0, 0, seq, old_seq, pre_clock);
        if let Some(net) = self.net.as_ref() {
            net.set_shift_seq(seq);
        }

        self.doc
            .collab
            .locks
            .shift_delete_row_intervals(sheet, intervals);
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            peer.delete_row_intervals_for_source(names_before, sheet, intervals, biff8);
        }
        if !self.doc.collab.outbox.is_empty()
            && let Some(net) = &self.net
        {
            self.doc.collab.outbox.shift_delete_row_intervals(
                self.doc_uid,
                &net.outbox_session_id(),
                names_before,
                sheet,
                intervals,
                biff8,
            );
        }

        #[cfg(test)]
        m5p2b_history::BUILDS.with(|v| v.set(v.get() + 1));
        let Some(row_map) = patch.row_mapping() else {
            return false;
        };
        let mut cancelled_edit = false;
        if let Some((ls, lr, lc)) = self.doc.collab.my_lock
            && ls == sheet
        {
            match row_map.map(lr) {
                Some(nr) => self.doc.collab.my_lock = Some((ls, nr, lc)),
                None => {
                    self.doc.collab.my_lock = None;
                    self.doc.collab.pending_edit = None;
                    if self.is_on_edit_origin_doc()
                        && self.editor.edit_sheet.unwrap_or(self.sheet_idx) == ls
                        && self.editor.edit_sel == Some((lr, lc))
                    {
                        if self.editing.take().is_some() {
                            cancelled_edit = true;
                        }
                        self.editor.edit_doc_uid = None;
                        self.editor.edit_sel = None;
                        self.editor.edit_sheet = None;
                    }
                }
            }
        }
        if let Some((ls, lr, lc)) = self.doc.collab.requested_lock
            && ls == sheet
        {
            self.doc.collab.requested_lock = row_map.map(lr).map(|nr| (ls, nr, lc));
            if self.doc.collab.requested_lock.is_none() {
                self.doc.collab.pending_edit = None;
            }
        }
        if self.is_on_edit_origin_doc() && self.editor.edit_sheet == Some(sheet) {
            if let Some((er, ec)) = self.editor.edit_sel {
                match row_map.map(er) {
                    Some(nr) => self.editor.edit_sel = Some((nr, ec)),
                    None => {
                        if self.editing.take().is_some() {
                            cancelled_edit = true;
                        }
                        self.doc.collab.pending_edit = None;
                        self.editor.edit_doc_uid = None;
                        self.editor.edit_sel = None;
                        self.editor.edit_sheet = None;
                    }
                }
            }
        }

        let old_remote = std::mem::take(&mut self.doc.collab.remote);
        for (rsite, (rsh, rname, rcol, rr, rc, er, ec)) in old_remote {
            if rsh == sheet {
                if let Some(nr) = row_map.map(rr) {
                    let ner = row_map.map(er).unwrap_or(nr);
                    self.doc
                        .collab
                        .remote
                        .insert(rsite, (rsh, rname, rcol, nr, rc, ner, ec));
                }
            } else {
                self.doc
                    .collab
                    .remote
                    .insert(rsite, (rsh, rname, rcol, rr, rc, er, ec));
            }
        }

        if self.sheet_idx == sheet {
            self.sel.0 = row_map.map_freeze_or_clamp(self.sel.0);
            self.sel_end.0 = row_map.map_freeze_or_clamp(self.sel_end.0);
            for (r1, _, r2, _) in &mut self.doc.view.extra_sel {
                *r1 = row_map.map_freeze_or_clamp(*r1);
                *r2 = row_map.map_freeze_or_clamp(*r2);
            }
        }

        let discarded = self.discard_stale_rejoin_outboxes();
        if discarded > 0 {
            self.doc.collab.shift_intro.pending_cancelled_edits = self
                .doc
                .collab
                .shift_intro
                .pending_cancelled_edits
                .saturating_add(discarded);
            self.doc.collab.shift_intro.needs_delta_resync_for_stale = true;
        }
        cancelled_edit
    }

    fn finish_room_tx_history_owned(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
        preverified: bool,
    ) {
        if !matches!(phase, CellShiftPhase::Forward) {
            let is_sheet_or_canvas = matches!(
                &*patch,
                RoomTxPatch::SheetTab(_)
                    | RoomTxPatch::CanvasObjects(_)
                    | RoomTxPatch::AxisStructural(_)
            );
            self.finish_room_tx_history_replay_only(id, phase, is_sheet_or_canvas);
            return;
        }
        let tx_patch = match Arc::try_unwrap(patch) {
            Ok(owned) => TxPatch::from(owned),
            Err(shared) => shared.to_tx_patch(),
        };
        self.doc.collab.shift_intro.history_patch_preverified = preverified;
        self.finish_room_tx_history(id, phase, Arc::new(tx_patch));
    }

    fn finish_room_tx_history_replay_only(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        is_sheet_or_canvas: bool,
    ) {
        let ai_undo = if phase == CellShiftPhase::Undo && is_sheet_or_canvas {
            self.doc
                .collab
                .shift_intro
                .sheet_ai_undo
                .take()
                .filter(|(tx, _, _)| *tx == id)
                .map(|(_, message, entry)| (message, entry))
        } else {
            self.queued_ai_undo(id, phase)
        };
        self.finish_queued_paste(id, phase);
        let redo = matches!(phase, CellShiftPhase::Redo);
        let entry = if redo {
            self.undo.top_redo_id()
        } else {
            self.undo.top_undo_id()
        };
        if !self.undo.confirm_room_tx_patch(id, redo) {
            return;
        }
        if let Some(entry) = entry {
            self.settle_replayed_step(entry, redo, ai_undo);
        }
    }

    /// The host accepted the undo or redo of one step. Go on with an AI undo it belongs to.
    fn settle_replayed_step(&mut self, entry: u64, redo: bool, ai_undo: Option<(usize, u64)>) {
        if redo {
            self.audit_on_redo(entry);
            return;
        }
        self.audit_on_undo(entry);
        if let Some((idx, expected)) = ai_undo
            && expected == entry
            && self.ai.bound_doc_uid == Some(self.doc_uid)
            && let Some(message) = self.ai.messages.get_mut(idx)
            && message.undo_ids.last() == Some(&entry)
        {
            message.undo_ids.pop();
            if let Some(&next) = message.undo_ids.last() {
                self.doc.collab.shift_intro.resume_ai_undo = Some((idx, next));
            } else {
                self.ai.status_hint = "已撤销本轮记录的表格编辑".into();
            }
        }
    }

    pub(super) fn finish_room_tx_history(
        &mut self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<TxPatch>,
    ) {
        let preverified = std::mem::take(&mut self.doc.collab.shift_intro.history_patch_preverified);
        let image_redo = self.queued_local_image_redo(id);
        let local_step = self.queued_local_step(id);
        let ai_undo = if phase == CellShiftPhase::Undo
            && matches!(
                &*patch,
                TxPatch::SheetTab(_)
                    | TxPatch::CanvasObjects(_)
                    | TxPatch::AxisStructural(_)
            )
        {
            self.doc.collab.shift_intro.sheet_ai_undo.take()
                .filter(|(tx, _, _)| *tx == id)
                .map(|(_, message, entry)| (message, entry))
        } else {
            self.queued_ai_undo(id, phase)
        };
        self.finish_queued_paste(id,phase);
        if matches!(phase, CellShiftPhase::Forward) {
            if let Some(entry) = image_redo
                && self.undo.commit_local_image_redo(entry,id,patch.clone(),&self.wb) {
                self.audit_on_redo(entry);
                return;
            }
            if let Some((entry, redo)) = local_step && self.undo.confirm_step_from_room(entry, redo) {
                self.settle_replayed_step(entry, redo, ai_undo);
                return;
            }
            if preverified || patch.can_install(&self.wb) {
                self.undo.push_room_tx_patch(id, patch, &self.wb);
            }
            return;
        }
        let redo = matches!(phase, CellShiftPhase::Redo);
        let entry = if redo {
            self.undo.top_redo_id()
        } else {
            self.undo.top_undo_id()
        };
        if !self.undo.confirm_room_tx_patch(id, redo) {
            return;
        }
        if let Some(entry) = entry {
            self.settle_replayed_step(entry, redo, ai_undo);
        }
    }
}

const BAND_DELETE_CHANGED: &str = "要删除的单元格已由其他成员修改，请重新选择后再删除";

/// 删除前的状态，用来说明删除带来的连带变化。
struct BandDeleteReport {
    pivots: Vec<(u64, (u32, u32, u32, u32))>,
    kept_hidden: bool,
}

impl BandDeleteReport {
    fn before(wb: &sheetcore::Workbook, sheet: usize) -> Self {
        Self {
            pivots: wb.pivots.iter().map(|p| (p.id, p.spec.source)).collect(),
            kept_hidden: !wb.sheet(sheet).hidden_rows.is_empty(),
        }
    }
}

fn moved_extent(
    sh: &sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
    horizontal: bool,
    distance: u32,
) -> (u32, u32, u32, u32) {
    // Only content and metadata in the selected band contribute to its movable extent.
    let (r1, c1, r2, c2) = rect;
    let ray = if horizontal {
        (r1, c1, r2, sheetcore::sync::MAX_COLS - 1)
    } else {
        (r1, c1, sheetcore::sync::MAX_ROWS - 1, c2)
    };
    let mut last = if horizontal { c2 } else { r2 };
    let mut include = |r, c| {
        if (ray.0..=ray.2).contains(&r) && (ray.1..=ray.3).contains(&c) {
            last = last.max((if horizontal { c } else { r }) + distance);
        }
    };
    for (key, _) in sh.iter_rect_views(ray) {
        include(key.row, key.col);
    }
    for (key, _) in sh.styles.iter_rect(ray) {
        include(key.row, key.col);
    }
    for key in sh.notes.keys().chain(sh.threads.keys()) {
        include(key.row, key.col);
    }
    for &(r, c) in sh
        .rich
        .keys()
        .chain(sh.hyperlinks.keys())
        .chain(sh.ignored_errors.iter())
    {
        include(r, c);
    }
    for sp in &sh.sparklines {
        include(sp.r, sp.c);
    }
    for &(top, left, bottom, right) in &sh.merges {
        if (horizontal && r1 <= top && bottom <= r2 && left >= c1)
            || (!horizontal && c1 <= left && right <= c2 && top >= r1)
        {
            include(bottom, right);
        }
    }
    if horizontal {
        (r1, c1, r2, last)
    } else {
        (r1, c1, last, c2)
    }
}

#[cfg(test)]
mod track_d_tests {
    use super::*;
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::room_tx::AxisStructuralPatch;
    use sheetcore::structural::Structural;
    use sheetcore::{Cell, Sheet, Value};

    fn formula_cell(f: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(f.into()),
        }
    }

    fn num_cell(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn text_cell(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn assert_values_match_full_recalc(app: &SheetApp, stage: &str) {
        let mut expected = app.wb.clone();
        sheetcore::formula::recalc_all(&mut expected);
        assert_eq!(app.wb.sheets.len(), expected.sheets.len(), "{stage}: sheet count");
        for (si, (actual_sh, exp_sh)) in app.wb.sheets.iter().zip(&expected.sheets).enumerate() {
            for r in 0..32u32 {
                for c in 0..10u32 {
                    assert_eq!(
                        actual_sh.value(r, c),
                        exp_sh.value(r, c),
                        "{stage}: value mismatch at sheet {si} ({r},{c}) formula={:?}",
                        actual_sh.formula_of(r, c)
                    );
                }
            }
        }
    }

    fn reorder_patch(
        app: &SheetApp,
        rect: (u32, u32, u32, u32),
        edit: impl FnOnce(&mut sheetcore::Sheet),
    ) -> sheetcore::cell_shift_patch::ConditionalPastePatch {
        let mut after = app.wb.clone();
        edit(after.sheet_mut(0));
        sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &app.wb, &after, 0, rect, false,
        )
        .expect("reorder patch")
    }

    #[test]
    fn host_refuses_row_sort_across_advanced_filter_rows() {
        let _env = crate::test_env::TestEnv::new("host-sort-advanced-filter");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        for (r, c, v) in [(0, 0, 2.), (0, 1, 1.), (1, 0, 1.), (1, 1, 2.)] {
            app.wb.sheet_mut(0).set(r, c, num_cell(v));
        }
        app.wb.sheet_mut(0).hidden_rows.insert(1);
        app.wb.sheet_mut(0).in_place_advanced_filter = true;
        let swap_rows = reorder_patch(&app, (0, 0, 1, 1), |sh| {
            for (r, c, v) in [(0, 0, 1.), (0, 1, 2.), (1, 0, 2.), (1, 1, 1.)] {
                sh.set(r, c, num_cell(v));
            }
        });
        let mut swap_cols = swap_rows.clone();
        swap_cols.mark_horizontal_reorder();
        let check = |app: &SheetApp, p| {
            app.check_room_tx_inner(2, CellShiftPhase::Forward, &RoomTxPatch::ConditionalPaste(p), false)
        };
        assert!(check(&app, swap_rows.clone()).unwrap_err().contains("高级筛选"));
        // Moving whole columns leaves every record on its row.
        check(&app, swap_cols).expect("left-to-right sort");
        app.wb.sheet_mut(0).in_place_advanced_filter = false;
        check(&app, swap_rows).expect("no Advanced Filter");
    }

    #[test]
    fn host_accepts_sort_only_for_the_site_that_unlocked_the_range() {
        use sheetcore::protection::{ProtectedRange, SheetProtection};
        let _env = crate::test_env::TestEnv::new("host-sort-range-grant");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheet_mut(0).set(0, 0, num_cell(2.));
        app.wb.sheet_mut(0).set(1, 0, num_cell(1.));
        let mut prot = SheetProtection::default();
        prot.perms.sort = true;
        app.wb.sheet_mut(0).protection = Some(prot);
        let range = ProtectedRange::new("Data", vec![(0, 0, 1, 0)], "pw");
        app.wb.sheet_mut(0).protected_ranges.push(range.clone());
        let patch = RoomTxPatch::ConditionalPaste(reorder_patch(&app, (0, 0, 1, 0), |sh| {
            sh.set(0, 0, num_cell(1.));
            sh.set(1, 0, num_cell(2.));
        }));
        let identity = app.wb.sheet(0).identity;
        app.doc.collab.peer_range_grants.insert((2, identity), vec![range]);
        assert!(app.check_room_tx_inner(2, CellShiftPhase::Forward, &patch, false).is_ok());
        assert!(app.check_room_tx_inner(3, CellShiftPhase::Forward, &patch, false).is_err());
    }

    #[test]
    fn host_check_room_tx_axis_structural_cache_hit_and_invalidation_preserves_cas() {
        let env = crate::test_env::TestEnv::new("track-d-host-check-room-tx-cache");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets.push(Sheet::new("Summary"));
            for r in 0..8u32 {
                wb.sheets[0].set(r, 0, num_cell((r + 1) as f64 * 10.0));
                wb.sheets[0].set(r, 1, formula_cell(&format!("=A{}*2", r + 1)));
            }
            wb.sheets[1].set(0, 0, formula_cell("=SUM(Sheet1!A1:A8)"));
            sheetcore::formula::recalc_all(wb);
        });

        // 1. Live Host loopback: `try_request_room_axis_structural` caches the prepared patch
        //    and `CheckRoomTx` hits the cache without re-running `canonical_forward`.
        let ins = Structural::InsertRows { at: 2, n: 2 };
        assert!(host.try_request_room_axis_structural(0, &ins).unwrap());
        let cached = host
            .doc
            .collab
            .shift_intro
            .host_validated_room_tx
            .as_ref()
            .expect("host prepare cache slot should be populated");
        assert_ne!(cached.tx_id, 0);
        assert_eq!(cached.doc_uid, host.doc_uid);

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(4, 0) == Value::Number(30.0)
                && g.wb.sheet(0).value(4, 0) == Value::Number(30.0)
                && h.doc.collab.shift_intro.applied_seq > 0
                && g.doc.collab.shift_intro.applied_seq == h.doc.collab.shift_intro.applied_seq
        });
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 1);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 0);
        assert!(
            host.doc.collab.shift_intro.host_validated_room_tx.is_none(),
            "cache slot must be consumed on hit / cleared on commit"
        );

        // 2. Direct `validate_room_tx_request` hit returns exact `Arc::ptr_eq` cached patch,
        //    and a Guest CheckRoomTx does NOT disturb Host's cached slot.
        let host_site = host.net.as_ref().unwrap().site;
        let guest_site = guest.net.as_ref().unwrap().site;
        let del = Structural::DeleteRows { at: 4, n: 1 };
        let prepared = Arc::new(RoomTxPatch::AxisStructural(
            AxisStructuralPatch::prepare(&host.wb, 0, del.clone()).unwrap(),
        ));
        let fp = host.workbook_mutation_fingerprint();
        host.doc.collab.shift_intro.host_validated_room_tx = Some(
            crate::collab_session::HostValidatedRoomTxCache {
                tx_id: 9001,
                site: host_site,
                phase: CellShiftPhase::Forward,
                doc_uid: host.doc_uid,
                doc_gen: host.doc_gen,
                coord_epoch: host.wb.coord_epoch(),
                sheet_revs_fingerprint: fp,
                patch: prepared.clone(),
            },
        );
        // Guest request for the same op must NOT consume Host's cache slot.
        let guest_res = host
            .validate_room_tx_request(guest_site, CellShiftPhase::Forward, prepared.clone())
            .expect("guest validation succeeds");
        assert!(!Arc::ptr_eq(&guest_res, &prepared));
        assert!(host.doc.collab.shift_intro.host_validated_room_tx.is_some());

        // Host's own loopback request hits the cache and returns the exact same `Arc`.
        let host_res = host
            .validate_room_tx_request(host_site, CellShiftPhase::Forward, prepared.clone())
            .expect("host cache hit validation succeeds");
        assert!(Arc::ptr_eq(&host_res, &prepared));
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 2);
        assert!(host.doc.collab.shift_intro.host_validated_room_tx.is_none());

        // 3a. Intervening edit OUTSIDE deleted slice invalidates cache (even if doc_gen unchanged!)
        //     and falls back cleanly to full `canonical_forward`.
        let fp2 = host.workbook_mutation_fingerprint();
        host.doc.collab.shift_intro.host_validated_room_tx = Some(
            crate::collab_session::HostValidatedRoomTxCache {
                tx_id: 9002,
                site: host_site,
                phase: CellShiftPhase::Forward,
                doc_uid: host.doc_uid,
                doc_gen: host.doc_gen,
                coord_epoch: host.wb.coord_epoch(),
                sheet_revs_fingerprint: fp2,
                patch: prepared.clone(),
            },
        );
        host.wb.sheet_mut(0).set(0, 5, text_cell("intervening-unrelated"));
        let fallback_res = host
            .validate_room_tx_request(host_site, CellShiftPhase::Forward, prepared.clone())
            .expect("non-conflicting intervening edit should fall back to canonical_forward");
        assert!(!Arc::ptr_eq(&fallback_res, &prepared));
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 2);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 1);
        assert!(host.doc.collab.shift_intro.host_validated_room_tx.is_none());

        // 3b. Intervening edit INSIDE deleted slice (CAS conflict!) invalidates cache and REJECTS!
        let fp3 = host.workbook_mutation_fingerprint();
        host.doc.collab.shift_intro.host_validated_room_tx = Some(
            crate::collab_session::HostValidatedRoomTxCache {
                tx_id: 9003,
                site: host_site,
                phase: CellShiftPhase::Forward,
                doc_uid: host.doc_uid,
                doc_gen: host.doc_gen,
                coord_epoch: host.wb.coord_epoch(),
                sheet_revs_fingerprint: fp3,
                patch: prepared.clone(),
            },
        );
        host.wb.sheet_mut(0).set(4, 0, num_cell(9999.0));
        let conflict_err = host
            .validate_room_tx_request(host_site, CellShiftPhase::Forward, prepared.clone())
            .expect_err("intervening edit inside deleted slice must be rejected by CAS");
        assert!(conflict_err.contains("已由其他成员修改"));
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 2);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 2);
        assert!(host.doc.collab.shift_intro.host_validated_room_tx.is_none());

        // 4. `begin_welcome` clears any stale slot (M9 bounded = 1 slot per doc).
        host.doc.collab.shift_intro.host_validated_room_tx = Some(
            crate::collab_session::HostValidatedRoomTxCache {
                tx_id: 9004,
                site: host_site,
                phase: CellShiftPhase::Forward,
                doc_uid: host.doc_uid,
                doc_gen: host.doc_gen,
                coord_epoch: host.wb.coord_epoch(),
                sheet_revs_fingerprint: 0,
                patch: prepared,
            },
        );
        host.doc.collab.shift_intro.begin_welcome("new-room".into());
        assert!(host.doc.collab.shift_intro.host_validated_room_tx.is_none());

        // 5. Early-bail undo cap check skips `prepare` on unprotected >200k-cell deletes.
        let mut big = sheetcore::Workbook::new_blank();
        for r in 0..100_005u32 {
            big.sheets[0].set(r, 0, num_cell(r as f64));
            big.sheets[0].set(r, 1, num_cell(r as f64));
        }
        assert!(SheetApp::axis_delete_exceeds_undo_cap(
            &big,
            0,
            &Structural::DeleteCols { at: 0, n: 2 }
        ));
        assert!(!SheetApp::axis_delete_exceeds_undo_cap(
            &big,
            0,
            &Structural::DeleteCols { at: 0, n: 1 }
        ));
        big.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        assert!(
            !SheetApp::axis_delete_exceeds_undo_cap(
                &big,
                0,
                &Structural::DeleteCols { at: 0, n: 2 }
            ),
            "protected sheet must never early-bail past protection error reporting"
        );
    }

    #[test]
    fn room_axis_structural_preserves_dep_graph_and_matches_full_recalc_across_formulas() {
        let _env = crate::test_env::TestEnv::new("track-d-incremental-axis-recalc");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets[0].name = "Data".into();
        app.wb.sheets.push(Sheet::new("Summary"));

        // Seed Data sheet (rows 0..=10) with region keys, values, and formulas
        app.wb.sheets[0].set(0, 0, text_cell("Region"));
        app.wb.sheets[0].set(0, 1, text_cell("Key"));
        app.wb.sheets[0].set(0, 2, text_cell("Amount"));
        app.wb.sheets[0].set(0, 3, text_cell("Double"));
        for r in 1..=10u32 {
            let reg = if r % 2 == 0 { "North" } else { "South" };
            app.wb.sheets[0].set(r, 0, text_cell(reg));
            app.wb.sheets[0].set(r, 1, text_cell(&format!("K{r}")));
            app.wb.sheets[0].set(r, 2, num_cell(r as f64 * 10.0));
            app.wb.sheets[0].set(r, 3, formula_cell(&format!("=C{}*2", r + 1)));
        }
        // Surviving formula referencing row 4 directly (will turn #REF! on DeleteRows(4, 2) and restore on Undo!)
        app.wb.sheets[0].set(12, 2, formula_cell("=C5+C6+C7"));
        app.wb.sheets[0].set(13, 2, formula_cell("=SUM(C2:C11)"));

        // Cross-sheet SUMIFS, VLOOKUP, and direct reference on Summary
        app.wb.sheets[1].set(0, 0, formula_cell("=SUMIFS(Data!C2:C11,Data!A2:A11,\"North\")"));
        app.wb.sheets[1].set(1, 0, formula_cell("=VLOOKUP(\"K8\",Data!B2:D11,3,FALSE)"));
        app.wb.sheets[1].set(2, 0, formula_cell("=Data!C5+Data!D8"));
        app.wb.sheets[1].set(3, 0, formula_cell("=SUM(Data!D2:D11)"));

        app.recalc_all_and_deps_adaptive();
        assert!(app.doc.calc.deps_built);
        assert!(!app.doc.calc.deps_pending);
        assert_values_match_full_recalc(&app, "initial");

        // 1. InsertRows (forward) preserves DepGraph and converges identically to full recalc.
        let p_ins_rows =
            AxisStructuralPatch::prepare(&app.wb, 0, Structural::InsertRows { at: 4, n: 2 })
                .unwrap();
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_ins_rows, true),
            crate::StructuralRecalc::Local(_)
        ));
        let p_ins_rows_arc = Arc::new(RoomTxPatch::AxisStructural(p_ins_rows.clone()));
        assert!(app.apply_room_axis_structural_locally(&p_ins_rows_arc, true, "插入行"));
        assert!(app.doc.calc.deps_built, "InsertRows forward must preserve DepGraph");
        assert!(!app.doc.calc.deps_pending);
        assert_values_match_full_recalc(&app, "after InsertRows forward");

        // 2. Undo InsertRows (restored_cells is empty!) preserves DepGraph and restores exact values.
        assert!(p_ins_rows.undo.restored_cells.is_empty());
        let undo_ins_plan = app.plan_axis_structural_recalc(&p_ins_rows, false);
        assert!(
            matches!(undo_ins_plan, crate::StructuralRecalc::Local(_)),
            "expected Local for Undo InsertRows, got non-Local; deps_built={} deps_pending={} tasks_pending={} wb_calc_pending={} can_reuse={} supports={} undo={:?}",
            app.doc.calc.deps_built,
            app.doc.calc.deps_pending,
            app.tasks.recalc_pending(),
            app.wb.calc_pending,
            app.doc.calc.deps.can_reuse_calculated_sheets(&app.wb),
            app.doc.calc.deps.supports_structural(&app.wb),
            p_ins_rows.undo,
        );
        assert!(app.apply_room_axis_structural_locally(&p_ins_rows_arc, false, "撤销插入行"));
        assert!(app.doc.calc.deps_built, "Undo InsertRows must preserve DepGraph");
        assert!(!app.doc.calc.deps_pending);
        assert_values_match_full_recalc(&app, "after InsertRows undo");

        // 3. DeleteRows (forward) creates #REF! in Data!C13 & Summary!A3, updates SUMIFS/VLOOKUP, preserves DepGraph.
        let p_del_rows =
            AxisStructuralPatch::prepare(&app.wb, 0, Structural::DeleteRows { at: 4, n: 2 })
                .unwrap();
        let p_del_rows_arc = Arc::new(RoomTxPatch::AxisStructural(p_del_rows.clone()));
        assert!(!p_del_rows.undo.restored_cells.is_empty());
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_del_rows, true),
            crate::StructuralRecalc::Local(_)
        ));
        assert!(app.apply_room_axis_structural_locally(&p_del_rows_arc, true, "删除行"));
        assert!(app.doc.calc.deps_built, "DeleteRows forward must preserve DepGraph");
        assert!(!app.doc.calc.deps_pending);
        assert_values_match_full_recalc(&app, "after DeleteRows forward");

        // 4. Undo small DeleteRows merges restored cell/formula keys into Local StructuralRecalc
        //    and restores #REF! formulas, SUMIFS, VLOOKUP, and cross-sheet refs without wiping DepGraph!
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_del_rows, false),
            crate::StructuralRecalc::Local(_)
        ));
        assert!(app.apply_room_axis_structural_locally(&p_del_rows_arc, false, "撤销删除行"));
        assert!(app.doc.calc.deps_built, "Undo small DeleteRows must preserve DepGraph");
        assert!(!app.doc.calc.deps_pending);
        assert_values_match_full_recalc(&app, "after DeleteRows undo");

        // 5. InsertCols forward + Undo preserves DepGraph and converges identically.
        let p_ins_cols =
            AxisStructuralPatch::prepare(&app.wb, 0, Structural::InsertCols { at: 1, n: 1 })
                .unwrap();
        let p_ins_cols_arc = Arc::new(RoomTxPatch::AxisStructural(p_ins_cols.clone()));
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_ins_cols, true),
            crate::StructuralRecalc::Local(_)
        ));
        assert!(app.apply_room_axis_structural_locally(&p_ins_cols_arc, true, "插入列"));
        assert!(app.doc.calc.deps_built, "InsertCols forward must preserve DepGraph");
        assert_values_match_full_recalc(&app, "after InsertCols forward");

        assert!(matches!(
            app.plan_axis_structural_recalc(&p_ins_cols, false),
            crate::StructuralRecalc::Local(_)
        ));
        assert!(app.apply_room_axis_structural_locally(&p_ins_cols_arc, false, "撤销插入列"));
        assert!(app.doc.calc.deps_built, "Undo InsertCols must preserve DepGraph");
        assert_values_match_full_recalc(&app, "after InsertCols undo");

        // 6. Safety fallback: undo patches modifying names/tables/arrays/real pivots or >4,096 restored cells
        //    must cleanly select `StructuralRecalc::Full`.
        let mut p_names = p_ins_rows.clone();
        p_names.undo.names = Some(vec![("X".into(), None, "=1".into())]);
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_names, false),
            crate::StructuralRecalc::Full
        ));
        let mut p_pivots = p_ins_rows.clone();
        p_pivots.undo.pivots = Some(Box::new(sheetcore::axis_structural_sync::PortablePivotsUndo {
            models: Vec::new(),
            removed_parts: vec!["xl/pivotTables/pivotTable1.xml".into()],
            shifts: Vec::new(),
            removed_after: None,
        }));
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_pivots, false),
            crate::StructuralRecalc::Full
        ));
        let mut p_huge_undo = p_del_rows.clone();
        let sample_cell = p_huge_undo.undo.restored_cells[0].clone();
        while p_huge_undo.undo.restored_cells.len() <= 4_096 {
            p_huge_undo.undo.restored_cells.push(sample_cell.clone());
        }
        assert!(matches!(
            app.plan_axis_structural_recalc(&p_huge_undo, false),
            crate::StructuralRecalc::Full
        ));

        // 7. Large workbook (> 2,000 cells, <= 2,000 affected formulas): incremental StructuralRecalc
        //    MUST keep `deps_built == true`, `!tasks.needs_full`, and populate `dirty_recalc_seeds`
        //    instead of wiping DepGraph and triggering a full recalc!
        let mut large = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        for r in 0..2_500u32 {
            large.wb.sheets[0].set(r, 0, num_cell((r + 1) as f64));
        }
        for r in 0..20u32 {
            large.wb.sheets[0].set(r, 1, formula_cell(&format!("=A{}*3", r + 1)));
        }
        large.wb.sheets[0].set(0, 2, formula_cell("=SUM(A1:A2500)"));
        sheetcore::formula::recalc_all(&mut large.wb);
        large.doc.calc.deps =
            std::sync::Arc::new(sheetcore::formula::deps::Deps::build_after_recalc(&large.wb));
        large.doc.calc.deps_built = true;
        large.doc.calc.deps_pending = false;

        let p_large_ins =
            AxisStructuralPatch::prepare(&large.wb, 0, Structural::InsertRows { at: 5, n: 2 })
                .unwrap();
        assert!(matches!(
            large.plan_axis_structural_recalc(&p_large_ins, true),
            crate::StructuralRecalc::Local(_)
        ));
        let p_large_ins_arc = Arc::new(RoomTxPatch::AxisStructural(p_large_ins));
        assert!(large.apply_room_axis_structural_locally(&p_large_ins_arc, true, "插入行"));
        assert!(
            large.doc.calc.deps_built,
            "large workbook InsertRows with <=2000 affected formulas must NOT wipe DepGraph"
        );
        assert!(!large.doc.calc.deps_pending);
        assert!(
            !large.tasks.needs_full,
            "large workbook incremental structural recalc must queue dirty_recalc_seeds instead of needs_full"
        );
        assert!(!large.tasks.dirty_recalc_seeds.is_empty());
        let seeds: Vec<_> = large.tasks.dirty_recalc_seeds.iter().copied().collect();
        sheetcore::formula::recalc_dirty(&mut large.wb, &large.doc.calc.deps, &seeds);
        let mut expected_large = large.wb.clone();
        sheetcore::formula::recalc_all(&mut expected_large);
        assert_eq!(large.wb.sheets[0].value(0, 2), expected_large.sheets[0].value(0, 2));
        for r in 0..25u32 {
            assert_eq!(
                large.wb.sheets[0].value(r, 1),
                expected_large.sheets[0].value(r, 1),
                "large workbook formula mismatch at row {r}"
            );
        }
    }

    #[test]
    fn host_validated_room_tx_cache_covers_axis_undo_redo_live_locks_and_zero_clone_commit() {
        use std::sync::atomic::Ordering;
        let env = crate::test_env::TestEnv::new("stage25b-axis-cache-undo-redo");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            for r in 0..12u32 {
                wb.sheets[0].set(r, 0, num_cell((r + 1) as f64 * 10.0));
                wb.sheets[0].set(r, 1, formula_cell(&format!("=A{}*2", r + 1)));
            }
            sheetcore::formula::recalc_all(wb);
        });

        let skipped_before = host
            .doc
            .collab
            .shift_intro
            .host_check_tx_matches_skipped
            .load(Ordering::Relaxed);

        // 1. Forward DeleteRows: HostEditUi + Host CheckRoomTx BOTH skip redundant `matches`
        //    and cache hit skips `canonical_forward`.
        let del = Structural::DeleteRows { at: 2, n: 3 };
        assert!(host.try_request_room_axis_structural(0, &del).unwrap());
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 0) == Value::Number(60.0)
                && g.wb.sheet(0).value(2, 0) == Value::Number(60.0)
                && h.doc.collab.shift_intro.applied_seq > 0
                && g.doc.collab.shift_intro.applied_seq == h.doc.collab.shift_intro.applied_seq
        });
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 1);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 0);
        assert_eq!(
            host.doc
                .collab
                .shift_intro
                .host_check_tx_matches_skipped
                .load(Ordering::Relaxed),
            skipped_before + 2,
            "Forward AxisStructural must skip matches in both HostEditUi and HostCheckRoomTx"
        );
        assert_values_match_full_recalc(&host, "after DeleteRows forward");
        assert_values_match_full_recalc(&guest, "guest after DeleteRows forward");

        // 2. Host Undo: request_room_tx_replay skips duplicate matches after history check
        //    AND caches for Host loopback CheckRoomTx.
        let seq_after_fwd = host.doc.collab.shift_intro.applied_seq;
        host.do_undo(false);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 0) == Value::Number(30.0)
                && g.wb.sheet(0).value(2, 0) == Value::Number(30.0)
                && h.doc.collab.shift_intro.applied_seq > seq_after_fwd
                && g.doc.collab.shift_intro.applied_seq == h.doc.collab.shift_intro.applied_seq
        });
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 2);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 0);
        assert_eq!(
            host.doc
                .collab
                .shift_intro
                .host_check_tx_matches_skipped
                .load(Ordering::Relaxed),
            skipped_before + 4,
            "Undo AxisStructural must skip duplicate matches in replay and CheckRoomTx"
        );
        assert_values_match_full_recalc(&host, "after DeleteRows undo");
        assert_values_match_full_recalc(&guest, "guest after DeleteRows undo");

        // 3. Host Redo: cache hit + both matches skipped, exact convergence.
        let seq_after_undo = host.doc.collab.shift_intro.applied_seq;
        host.do_undo(true);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 0) == Value::Number(60.0)
                && g.wb.sheet(0).value(2, 0) == Value::Number(60.0)
                && h.doc.collab.shift_intro.applied_seq > seq_after_undo
                && g.doc.collab.shift_intro.applied_seq == h.doc.collab.shift_intro.applied_seq
        });
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_hits, 3);
        assert_eq!(host.doc.collab.shift_intro.host_prepared_axis_cache_misses, 0);
        assert_eq!(
            host.doc
                .collab
                .shift_intro
                .host_check_tx_matches_skipped
                .load(Ordering::Relaxed),
            skipped_before + 6,
            "Redo AxisStructural must skip duplicate matches in replay and CheckRoomTx"
        );
        assert_values_match_full_recalc(&host, "after DeleteRows redo");
        assert_values_match_full_recalc(&guest, "guest after DeleteRows redo");

        // 4. Live lock MUST still reject even when Host cache hits with matching fingerprint!
        let host_site = host.net.as_ref().unwrap().site;
        let guest_site = guest.net.as_ref().unwrap().site;
        let del2 = Structural::DeleteRows { at: 1, n: 2 };
        let prepared = Arc::new(RoomTxPatch::AxisStructural(
            AxisStructuralPatch::prepare(&host.wb, 0, del2).unwrap(),
        ));
        let fp = host.workbook_mutation_fingerprint();
        host.cache_host_validated_room_tx(
            7701,
            host_site,
            CellShiftPhase::Forward,
            host.doc_uid,
            host.doc_gen,
            host.wb.coord_epoch(),
            fp,
            prepared.clone(),
        );
        let now = host.lock_now();
        host.doc
            .collab
            .locks
            .request(0, 1, 0, guest_site, "Guest", now);
        let lock_err = host
            .validate_room_tx_request(host_site, CellShiftPhase::Forward, prepared.clone())
            .expect_err("live lock held by guest must reject even on Host cache hit");
        assert!(lock_err.contains("正在编辑"), "got: {lock_err}");
        host.doc.collab.locks.release(0, 1, 0, guest_site);

        // 5. `TxIntent::CommittedRoomAxisStructural` commits without cloning, reports `!is_noop()`,
        //    never records local undo / outbound sync, and rejects cleanly when un-installable.
        let mut wb = host.wb.clone();
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_committed_room_axis_structural(prepared.clone(), true),
            (0, 0, 0),
        )
        .expect("CommittedRoomAxisStructural execute succeeds");
        assert!(!commit.is_noop());
        assert!(!commit.should_record_undo());
        assert!(!commit.should_broadcast());
        assert!(commit.effects.structural);
        // Sheet rename makes `can_install` false -> must fail atomically without mutating `wb`.
        let mut renamed = host.wb.clone();
        renamed.sheets[0].name = "RenamedSheet".into();
        let before_v = renamed.sheet(0).value(1, 0);
        let err = WorkbookTx::execute(
            &mut renamed,
            TxIntent::from_committed_room_axis_structural(prepared, true),
            (0, 0, 0),
        )
        .expect_err("sheet mismatch must reject atomically");
        assert_eq!(err, TxError::CollabRejected);
        assert_eq!(renamed.sheet(0).value(1, 0), before_v);
    }

    #[test]
    fn host_conditional_paste_reorder_cache_skips_matches_and_preserves_cas() {
        use std::sync::atomic::Ordering;
        let env = crate::test_env::TestEnv::new("stage25b-cond-paste-reorder-cache");
        let s_accent = sheetcore::style::CellStyle {
            bold: true,
            fill: Some([0xE8, 0xF0, 0xFE]),
            ..Default::default()
        };
        let base_row = 2u32;
        let n_rows = 40u32;
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sid = wb.styles.intern(s_accent.clone());
            let sh = wb.sheet_mut(0);
            sh.set(base_row, 0, text_cell("Key"));
            sh.set(base_row, 1, text_cell("Label"));
            for i in 1..=n_rows {
                let r = base_row + i;
                sh.set(r, 0, num_cell((n_rows + 1 - i) as f64));
                sh.set(r, 1, text_cell(&format!("row-{i}")));
                if i % 2 == 0 {
                    sh.set_style(r, 0, sid);
                }
            }
        });

        let hits_before = host.doc.collab.shift_intro.host_prepared_axis_cache_hits;
        let skipped_before = host
            .doc
            .collab
            .shift_intro
            .host_check_tx_matches_skipped
            .load(Ordering::Relaxed);

        // 1. Live Host shared sort (`ConditionalPaste`): skips redundant `matches` in BOTH
        //    inline `queue_room_paste` AND Host loopback `CheckRoomTx` (and skips `canonical_forward` clone).
        let rect = (base_row, 0, base_row + n_rows, 1);
        host.run_reorder(
            rect,
            crate::data_reorder::Operation::Rows {
                col: 0,
                asc: true,
                detect_header: true,
            },
        );
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(base_row + 1, 0) == Value::Number(1.0)
                && g.wb.sheet(0).value(base_row + 1, 0) == Value::Number(1.0)
                && h.wb.sheet(0).value(base_row + n_rows, 0) == Value::Number(n_rows as f64)
                && g.wb.sheet(0).value(base_row + n_rows, 0) == Value::Number(n_rows as f64)
                && h.doc.collab.shift_intro.conditional_queue.is_empty()
        });
        assert_eq!(
            host.doc.collab.shift_intro.host_prepared_axis_cache_hits,
            hits_before + 1,
            "Host ConditionalPaste CheckRoomTx must hit cache"
        );
        assert_eq!(
            host.doc
                .collab
                .shift_intro
                .host_check_tx_matches_skipped
                .load(Ordering::Relaxed),
            skipped_before + 2,
            "Host ConditionalPaste Forward must skip matches in queue_room_paste and CheckRoomTx"
        );
        for r in base_row..=(base_row + n_rows) {
            for c in 0..=1u32 {
                assert_eq!(host.wb.sheet(0).get(r, c), guest.wb.sheet(0).get(r, c));
                assert_eq!(
                    host.wb.styles.get(host.wb.sheet(0).style_of(r, c)),
                    guest.wb.styles.get(guest.wb.sheet(0).style_of(r, c)),
                );
            }
        }

        // 2. Host Undo & Redo of ConditionalPaste sort hit Host CheckRoomTx cache and converge.
        host.do_undo(false);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(base_row + 1, 0) == Value::Number(n_rows as f64)
                && g.wb.sheet(0).value(base_row + 1, 0) == Value::Number(n_rows as f64)
                && h.doc.collab.shift_intro.conditional_queue.is_empty()
        });
        assert_eq!(
            host.doc.collab.shift_intro.host_prepared_axis_cache_hits,
            hits_before + 2,
            "Host ConditionalPaste Undo CheckRoomTx must hit cache"
        );

        host.do_undo(true);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(base_row + 1, 0) == Value::Number(1.0)
                && g.wb.sheet(0).value(base_row + 1, 0) == Value::Number(1.0)
                && h.doc.collab.shift_intro.conditional_queue.is_empty()
        });
        assert_eq!(
            host.doc.collab.shift_intro.host_prepared_axis_cache_hits,
            hits_before + 3,
            "Host ConditionalPaste Redo CheckRoomTx must hit cache"
        );

        // 3. Intervening edit inside sort rect MUST invalidate ConditionalPaste cache and REJECT!
        let mut draft = host.wb.clone();
        draft.sheet_mut(0).set(base_row + 1, 0, num_cell(999.0));
        let cp = sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &host.wb,
            &draft,
            0,
            rect,
            false,
        )
        .expect("between_reorder");
        let cp_arc = Arc::new(RoomTxPatch::ConditionalPaste(cp));
        host.precache_fresh_reorder_paste(8801, &cp_arc);
        // Mutate a cell inside the sort rect -> fingerprint changes -> cache misses -> CAS rejects!
        host.wb.sheet_mut(0).set(base_row + 2, 0, num_cell(777.0));
        let host_site = host.net.as_ref().unwrap().site;
        let misses_before = host.doc.collab.shift_intro.host_prepared_axis_cache_misses;
        let err = host
            .validate_room_tx_request(host_site, CellShiftPhase::Forward, cp_arc)
            .expect_err("intervening edit in sort rect must invalidate cache and reject");
        assert!(err.contains("已变更") || err.contains("已更改"), "got: {err}");
        assert_eq!(
            host.doc.collab.shift_intro.host_prepared_axis_cache_misses,
            misses_before + 1
        );
    }

    #[test]
    fn axis_delete_union_cap_and_guest_forward_skips_duplicate_matches() {
        use std::sync::atomic::Ordering;

        // 1. `axis_delete_exceeds_undo_cap` uses O(pages) cell+style union bitmask popcount:
        //    110,000 plain value cells + 110,000 disjoint style-only cells = 220,000 > 200,000
        //    (neither side exceeds 200,000 on its own!).
        let mut union_wb = sheetcore::Workbook::new_blank();
        let mut bold = sheetcore::style::CellStyle::default();
        bold.bold = true;
        let bold_id = union_wb.styles.intern(bold);
        {
            let sh = union_wb.sheet_mut(0);
            for r in 0..110_000u32 {
                sh.set(r, 0, num_cell(r as f64));
                sh.set_style(r, 1, bold_id);
            }
        }
        assert!(
            SheetApp::axis_delete_exceeds_undo_cap(
                &union_wb,
                0,
                &Structural::DeleteCols { at: 0, n: 2 }
            ),
            "disjoint 110k cells + 110k styles union must exceed 200k cap"
        );
        assert!(
            !SheetApp::axis_delete_exceeds_undo_cap(
                &union_wb,
                0,
                &Structural::DeleteCols { at: 0, n: 1 }
            ),
            "single 110k-cell column must stay under 200k cap"
        );

        // 2. Guest -> Host Forward AxisStructural skips duplicate post-canonical_forward `matches`
        //    while still enforcing CAS conflicts and live locks.
        let env = crate::test_env::TestEnv::new("guest-axis-skip-dup-matches");
        let (mut host, guest) = sort_apps_with_baseline(&env, |wb| {
            for r in 0..8u32 {
                wb.sheets[0].set(r, 0, num_cell((r + 1) as f64 * 10.0));
                wb.sheets[0].set(r, 1, formula_cell(&format!("=A{}*2", r + 1)));
            }
            sheetcore::formula::recalc_all(wb);
        });
        let guest_site = guest.net.as_ref().unwrap().site;
        let del = Structural::DeleteRows { at: 2, n: 2 };
        let guest_patch = Arc::new(RoomTxPatch::AxisStructural(
            AxisStructuralPatch::prepare(&guest.wb, 0, del).unwrap(),
        ));
        let skipped_before = host
            .doc
            .collab
            .shift_intro
            .host_check_tx_matches_skipped
            .load(Ordering::Relaxed);
        let canonical = host
            .validate_room_tx_request(guest_site, CellShiftPhase::Forward, guest_patch.clone())
            .expect("guest forward AxisStructural succeeds");
        assert!(!Arc::ptr_eq(&canonical, &guest_patch));
        assert_eq!(
            host.doc
                .collab
                .shift_intro
                .host_check_tx_matches_skipped
                .load(Ordering::Relaxed),
            skipped_before + 1,
            "fresh canonical_forward AxisStructural must skip duplicate matches scan"
        );

        // Live lock held by Host still rejects Guest request even when duplicate matches is skipped.
        let host_site = host.net.as_ref().unwrap().site;
        let now = host.lock_now();
        host.doc.collab.locks.request(0, 2, 0, host_site, "Host", now);
        let lock_err = host
            .validate_room_tx_request(guest_site, CellShiftPhase::Forward, guest_patch.clone())
            .expect_err("live lock must still reject guest request");
        assert!(lock_err.contains("正在编辑"), "got: {lock_err}");
        host.doc.collab.locks.release(0, 2, 0, host_site);

        // Mutating a cell inside the deleted slice must still reject via CAS inside canonical_forward.
        host.wb.sheet_mut(0).set(2, 0, num_cell(999.0));
        let cas_err = host
            .validate_room_tx_request(guest_site, CellShiftPhase::Forward, guest_patch)
            .expect_err("CAS conflict inside deleted slice must still reject");
        assert!(cas_err.contains("已由其他成员修改"), "got: {cas_err}");
    }

    #[test]
    fn f08_shift_cells_preserves_deps_on_sparse_shift_and_recalcs_defined_name_formulas() {
        let _env = crate::test_env::TestEnv::new("f08-shift-cells-recalc");

        // 1. Large workbook (> 2,000 cells) without defined-name mutation:
        //    local band CellShift keeps `deps_built == true` and updates formulas accurately.
        let mut large = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        for r in 0..2_500u32 {
            large.wb.sheets[0].set(r, 0, num_cell((r + 1) as f64));
        }
        large.wb.sheets[0].set(0, 1, formula_cell("=SUM(A1:A5)"));
        large.wb.sheets[0].set(1, 1, formula_cell("=A3*10"));
        sheetcore::formula::recalc_all(&mut large.wb);
        large.doc.calc.deps =
            std::sync::Arc::new(sheetcore::formula::deps::Deps::build_after_recalc(&large.wb));
        large.doc.calc.deps_built = true;
        large.doc.calc.deps_pending = false;

        large.sel = (1, 0);
        large.sel_end = (1, 0);
        large.shift_cells(true, false);

        assert!(
            large.doc.calc.deps_built,
            "sparse CellShift without defined-name changes must NOT invalidate DepGraph"
        );
        assert!(
            !large.tasks.needs_full,
            "sparse CellShift must not schedule full background recalc"
        );
        if !large.tasks.dirty_recalc_seeds.is_empty() {
            let seeds: Vec<_> = large.tasks.dirty_recalc_seeds.iter().copied().collect();
            sheetcore::formula::recalc_dirty(&mut large.wb, &large.doc.calc.deps, &seeds);
        }
        assert_eq!(large.wb.sheets[0].formula_of(0, 1), Some("=SUM(A1:A6)"));
        assert_eq!(large.wb.sheets[0].formula_of(1, 1), Some("=A4*10"));
        assert_eq!(large.wb.sheets[0].value(0, 1), Value::Number(15.0));
        assert_eq!(large.wb.sheets[0].value(1, 1), Value::Number(30.0));

        // 2. Workbook with a defined name referencing the shifted band:
        //    formulas `=SUM(MySum)` and `=ROWS(MySum)` do NOT change text, so deps MUST rebuild
        //    and both formulas MUST recalculate cleanly.
        let mut named = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        named.wb.sheets[0].name = "Sheet1".into();
        named.wb.sheets[0].set(0, 0, num_cell(10.0));
        named.wb.sheets[0].set(1, 0, num_cell(20.0));
        named.wb.sheets[0].set(2, 0, num_cell(30.0));
        named
            .wb
            .names
            .push(("MySum".into(), None, "Sheet1!$A$1:$A$3".into()));
        named.wb.sheets[0].set(0, 1, formula_cell("=SUM(MySum)"));
        named.wb.sheets[0].set(1, 1, formula_cell("=ROWS(MySum)"));
        sheetcore::formula::recalc_all(&mut named.wb);
        named.doc.calc.deps =
            std::sync::Arc::new(sheetcore::formula::deps::Deps::build_after_recalc(&named.wb));
        named.doc.calc.deps_built = true;
        assert_eq!(named.wb.sheets[0].value(0, 1), Value::Number(60.0));
        assert_eq!(named.wb.sheets[0].value(1, 1), Value::Number(3.0));

        // Insert a cell at A2 (shift down): MySum becomes Sheet1!$A$1:$A$4; A1=10, A2=empty, A3=20, A4=30.
        named.sel = (1, 0);
        named.sel_end = (1, 0);
        named.shift_cells(true, false);
        assert_eq!(named.wb.names[0].2, "Sheet1!$A$1:$A$4");
        assert_eq!(named.wb.sheets[0].value(0, 1), Value::Number(60.0));
        assert_eq!(
            named.wb.sheets[0].value(1, 1),
            Value::Number(4.0),
            "=ROWS(MySum) must immediately recalculate after MySum expands"
        );

        // Now write 100 into A4 (the newly expanded tail of MySum) and incrementally recalculate:
        // `=SUM(MySum)` MUST observe A4 because DepGraph was rebuilt when MySum shifted!
        named.wb.sheets[0].set(3, 0, num_cell(100.0));
        named.fast_recalc_cells(&[(0, 3, 0)]);
        assert_eq!(
            named.wb.sheets[0].value(0, 1),
            Value::Number(130.0),
            "formula referencing shifted defined name must not silently miss recalculation"
        );
    }

    #[test]
    fn h7_shift_cells_and_band_delete_rewrite_locked_formulas_on_protected_foreign_sheet() {
        let _env = crate::test_env::TestEnv::new("h7-foreign-protected-formulas");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets[0].name = "Sheet1".into();
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        for r in 0..6u32 {
            app.wb.sheets[0].set(r, 0, num_cell((r + 1) as f64));
        }
        app.wb.sheets[1].set(0, 0, formula_cell("=Sheet1!A4*2"));
        app.wb.sheets[1].protection = Some(sheetcore::protection::SheetProtection::default());
        let formula = |app: &SheetApp| app.wb.sheets[1].formula_of(0, 0).map(str::to_owned);

        app.sheet_idx = 0;
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.shift_cells(false, false);
        assert_eq!(formula(&app).as_deref(), Some("=Sheet1!A3*2"), "{}", app.status);
        assert!(app.apply_undo(false), "{}", app.status);
        assert_eq!(formula(&app).as_deref(), Some("=Sheet1!A4*2"));
        assert!(app.apply_undo(true), "{}", app.status);
        assert_eq!(formula(&app).as_deref(), Some("=Sheet1!A3*2"));
        assert!(app.apply_undo(false), "{}", app.status);

        let bands = vec![BandRowIntervals { cols: (0, 0), rows: vec![(0, 0), (2, 2)] }];
        app.execute_band_delete(0, bands.clone());
        assert_eq!(formula(&app).as_deref(), Some("=Sheet1!A2*2"), "{}", app.status);
        assert!(app.apply_undo(false), "{}", app.status);
        assert_eq!(formula(&app).as_deref(), Some("=Sheet1!A4*2"));

        // The room checks follow the same rule in both directions.
        let patch = DeleteBandRowsPatch::prepare(&app.wb, 0, bands.clone(), "删除单元格").unwrap();
        assert_eq!(app.check_band_delete_protection(&patch, true), Ok(()));
        let op = sheetcore::structural::CellShift::new(
            (1, 0, 1, 0),
            sheetcore::cells::Shift::Vertical,
            false,
        );
        let shift = CellShiftPatch::prepare(&app.wb, 0, op).unwrap();
        assert_eq!(app.check_room_cell_shift(0, CellShiftPhase::Forward, &shift), Ok(()));
        assert!(shift.apply(&mut app.wb, true));
        assert_eq!(app.check_room_cell_shift(0, CellShiftPhase::Undo, &shift), Ok(()));
        assert!(shift.apply(&mut app.wb, false));

        // Locked cells of the shifted sheet itself still refuse.
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
        let depth = app.undo.depth();
        app.shift_cells(false, false);
        app.execute_band_delete(0, bands);
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(2.0));
        assert_eq!(app.undo.depth(), depth);
        assert!(app.check_band_delete_protection(&patch, true).is_err());
        assert!(app.check_room_cell_shift(0, CellShiftPhase::Forward, &shift).is_err());
    }

    /// Vacated cells fall back to the locked default, which must not block the way back.
    #[test]
    fn shifting_unlocked_cells_on_a_protected_sheet_can_be_undone_offline_and_in_a_room() {
        let _env = crate::test_env::TestEnv::new("protected-shift-undo");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked = app
            .wb
            .styles
            .intern(sheetcore::style::CellStyle { locked: false, ..Default::default() });
        for c in [0u32, 2] {
            for r in 0..12u32 {
                app.wb.sheets[0].set_style(r, c, unlocked);
                if r < 6 {
                    app.wb.sheets[0].set(r, c, num_cell(f64::from(r + 1)));
                }
            }
        }
        app.wb.sheets[0].set(2, 1, num_cell(50.0));
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(3, 0, 4, 0)],
            ..Default::default()
        });
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
        let column = |app: &SheetApp, c: u32| -> Vec<Value> {
            (0..6).map(|r| app.wb.sheets[0].value(r, c)).collect()
        };
        let original = (column(&app, 0), column(&app, 2), app.wb.sheets[0].dv.clone());
        let same = |app: &SheetApp| {
            assert_eq!((column(app, 0), column(app, 2), app.wb.sheets[0].dv.clone()), original);
        };
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        for insert in [true, false] {
            // An insert also needs the cell past the end, so unlock the whole columns for it.
            for c in [0u32, 2] {
                if insert {
                    app.wb.sheets[0].col_styles.insert(c, unlocked);
                } else {
                    app.wb.sheets[0].col_styles.remove(&c);
                }
            }
            app.shift_cells(insert, false);
            assert_eq!(app.undo.depth().0, 1, "{}", app.status);
            assert_ne!(app.wb.sheets[0].dv, original.2, "the validation follows the cells");
            assert!(app.apply_undo(false), "insert={insert}: {}", app.status);
            same(&app);

            let op = sheetcore::structural::CellShift::new(
                (1, 0, 1, 0),
                sheetcore::cells::Shift::Vertical,
                insert,
            );
            let patch = CellShiftPatch::prepare(&app.wb, 0, op).unwrap();
            assert_eq!(app.check_room_cell_shift(0, CellShiftPhase::Forward, &patch), Ok(()));
            assert!(patch.apply(&mut app.wb, true));
            assert_eq!(app.check_room_cell_shift(0, CellShiftPhase::Undo, &patch), Ok(()));
            assert!(patch.apply(&mut app.wb, false));
            same(&app);
        }

        // Column B is locked but lies between the two bands and does not move.
        let bands = BandRowIntervals::from_rects(&[(1, 0, 1, 0), (3, 0, 3, 0), (2, 2, 2, 2)]);
        app.execute_band_delete(0, bands.clone());
        assert_eq!(app.undo.depth().0, 1, "{}", app.status);
        assert!(app.apply_undo(false), "{}", app.status);
        same(&app);
        let patch = DeleteBandRowsPatch::prepare(&app.wb, 0, bands, "删除单元格").unwrap();
        assert_eq!(app.check_band_delete_protection(&patch, true), Ok(()));
        assert!(patch.apply(&mut app.wb, true));
        assert_eq!(app.check_band_delete_protection(&patch, false), Ok(()));
    }

    #[test]
    fn h11_room_tx_conditional_paste_rejects_hidden_rows_user_without_format_rows() {
        let _env = crate::test_env::TestEnv::new("h11-room-tx-hidden-rows-user");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        for r in 0..3u32 {
            app.wb.sheets[0].set(r, 0, num_cell((r + 1) as f64));
            app.wb.sheets[0].set_style(r, 0, unlocked);
        }
        app.wb.sheets[0].hidden_rows_user.insert(1);
        let mut after_wb = app.wb.clone();
        after_wb.sheets[0].set(1, 0, num_cell(3.0));
        after_wb.sheets[0].set(2, 0, num_cell(2.0));
        after_wb.sheets[0].hidden_rows_user.remove(&1);
        after_wb.sheets[0].hidden_rows_user.insert(2);

        let cp = sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &app.wb,
            &after_wb,
            0,
            (0, 0, 2, 0),
            true,
        )
        .expect("build reorder ConditionalPastePatch with hidden_rows_user");
        assert!(
            cp.sheets.iter().any(|s| !s.hidden_rows_user.is_empty()),
            "patch must record hidden_rows_user"
        );
        let room_patch = RoomTxPatch::ConditionalPaste(cp);

        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.perms.format_rows = false;
        app.wb.sheets[0].protection = Some(prot);
        let err = app
            .check_room_tx_inner(1, CellShiftPhase::Forward, &room_patch, false)
            .expect_err("must reject hidden_rows_user change when FormatRows is denied");
        assert!(err.contains("隐藏行"), "unexpected err: {err}");

        app.wb.sheets[0].protection.as_mut().unwrap().perms.format_rows = true;
        assert!(
            app.check_room_tx_inner(1, CellShiftPhase::Forward, &room_patch, false)
                .is_ok(),
            "must allow hidden_rows_user change when FormatRows is granted"
        );
    }

    #[test]
    fn c5_c8_offline_room_tx_and_axis_permute_enforce_protection_atomically() {
        use sheetcore::protection::{ProtectedRange, SheetProtection, WorkbookProtection};
        use sheetcore::style::CellStyle;

        let _env = crate::test_env::TestEnv::new("c5-c8-offline-room-tx-and-axis-permute");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);

        // 1) C5: Disconnected RoomTxPatch::SheetTab (Append) rejects when lock_structure=true.
        let tab_patch = RoomTxPatch::SheetTab(
            sheetcore::room_tx::SheetTabPatch::prepare_intent(
                &app.wb,
                &sheetcore::tx::SheetTabIntent::Append {
                    sheet: Box::new(sheetcore::Sheet::new("Sheet2")),
                },
            )
            .expect("prepare SheetTabPatch"),
        );
        app.wb.protection = Some(WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &tab_patch)
                .is_err(),
            "disconnected SheetTab replay must enforce WorkbookProtection::lock_structure"
        );
        app.wb.protection = None;
        assert!(app.check_room_tx_protection(0, CellShiftPhase::Forward, &tab_patch).is_ok());

        // 2) C4/C5: RoomTxPatch::ConditionalPaste rejects (locked, hidden) flip on protected sheet
        //    even when FormatCells == true.
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, hidden: false, ..Default::default() });
        let unlocked_hidden = app.wb.styles.intern(CellStyle { locked: false, hidden: true, ..Default::default() });
        app.wb.sheets[0].set_style(0, 0, unlocked);
        let mut after_hidden = app.wb.clone();
        after_hidden.sheets[0].set_style(0, 0, unlocked_hidden);
        let hidden_cp = sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &app.wb,
            &after_hidden,
            0,
            (0, 0, 0, 0),
            false,
        )
        .expect("conditional paste patch changing hidden flag");
        let hidden_room_patch = RoomTxPatch::ConditionalPaste(hidden_cp);
        let mut prot_fmt = SheetProtection::default();
        prot_fmt.perms.format_cells = true;
        prot_fmt.perms.sort = true;
        app.wb.sheets[0].protection = Some(prot_fmt);
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &hidden_room_patch)
                .is_err(),
            "ConditionalPaste must reject Style::hidden flip on protected sheet"
        );

        // 2b) Inherited col_style/row_style resolution in ConditionalPaste protection check:
        //     (i) False-rejection guard: col 2 inherits unlocked (locked=false, hidden=false);
        //         writing explicit unlocked+bold (b=None -> a=Some(unlocked+bold)) MUST be accepted
        //         by BOTH check_room_tx_protection and check_room_tx_inner!
        //     (ii) Security-bypass guard: col 3 inherits (locked=false, hidden=true);
        //         writing explicit default (locked=true, hidden=false) (b=None -> a=Some(default))
        //         MUST be rejected by BOTH check_room_tx_protection and check_room_tx_inner!
        let unlocked_bold = app.wb.styles.intern(CellStyle {
            locked: false,
            hidden: false,
            bold: true,
            ..Default::default()
        });
        let locked_default_bold = app.wb.styles.intern(CellStyle {
            locked: true,
            hidden: false,
            bold: true,
            ..Default::default()
        });
        app.wb.sheets[0].set_col_style(2, unlocked);
        app.wb.sheets[0].set_col_style(3, unlocked_hidden);
        let mut after_ok = app.wb.clone();
        after_ok.sheets[0].set_style(0, 2, unlocked_bold);
        let ok_cp = sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &app.wb,
            &after_ok,
            0,
            (0, 2, 0, 2),
            false,
        )
        .expect("patch from inherited unlocked col_style to explicit unlocked bold");
        let ok_room_patch = RoomTxPatch::ConditionalPaste(ok_cp);
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &ok_room_patch)
                .is_ok(),
            "inherited unlocked col_style -> explicit unlocked bold must not be falsely rejected"
        );
        assert!(
            app.check_room_tx_inner(1, CellShiftPhase::Forward, &ok_room_patch, false)
                .is_ok(),
            "check_room_tx_inner must accept inherited unlocked -> explicit unlocked bold"
        );

        let mut after_bypass = app.wb.clone();
        after_bypass.sheets[0].set_style(0, 3, locked_default_bold);
        let bypass_cp = sheetcore::cell_shift_patch::ConditionalPastePatch::between_reorder(
            &app.wb,
            &after_bypass,
            0,
            (0, 3, 0, 3),
            false,
        )
        .expect("patch attempting to flip inherited (locked=false, hidden=true) to (locked=true, hidden=false)");
        let bypass_room_patch = RoomTxPatch::ConditionalPaste(bypass_cp);
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &bypass_room_patch)
                .is_err(),
            "must reject flipping inherited (locked=false, hidden=true) to (locked=true, hidden=false)"
        );
        assert!(
            app.check_room_tx_inner(1, CellShiftPhase::Forward, &bypass_room_patch, false)
                .is_err(),
            "check_room_tx_inner must reject flipping inherited (locked=false, hidden=true)"
        );

        // 3) C8: RoomTxPatch::AxisPermute (MoveRows) requires BOTH InsertRows + DeleteRows AND
        //    zero locked cells in span [lo..=hi], honoring unlocked ProtectedRange.
        app.wb.sheets[0].protection = None;
        for r in 0..4u32 {
            app.wb.sheets[0].set(r, 0, num_cell(f64::from(r + 1)));
            app.wb.sheets[0].set_row_style(r, unlocked);
        }
        let perm_patch = RoomTxPatch::AxisPermute(
            sheetcore::room_tx::AxisPermutePatch::prepare(
                &app.wb,
                0,
                sheetcore::refs::Axis::Row,
                0,
                1,
                2,
            )
            .expect("prepare AxisPermutePatch"),
        );

        // Only InsertRows -> rejected.
        let mut p_ins = SheetProtection::default();
        p_ins.perms.insert_rows = true;
        app.wb.sheets[0].protection = Some(p_ins);
        assert!(app.check_room_tx_protection(0, CellShiftPhase::Forward, &perm_patch).is_err());

        // Only DeleteRows -> rejected.
        let mut p_del = SheetProtection::default();
        p_del.perms.delete_rows = true;
        app.wb.sheets[0].protection = Some(p_del);
        assert!(app.check_room_tx_protection(0, CellShiftPhase::Forward, &perm_patch).is_err());

        // Both InsertRows + DeleteRows, all rows in span unlocked -> allowed!
        let mut p_both = SheetProtection::default();
        p_both.perms.insert_rows = true;
        p_both.perms.delete_rows = true;
        app.wb.sheets[0].protection = Some(p_both);
        assert!(app.check_room_tx_protection(0, CellShiftPhase::Forward, &perm_patch).is_ok());

        // Lock a single cell (1, 3) in the moved span -> rejected!
        app.wb.sheets[0].set_style(1, 3, 0);
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &perm_patch)
                .is_err(),
            "AxisPermute must reject when a locked cell lies in the moved span"
        );

        // Grant unlocked ProtectedRange over (1, 3) -> allowed!
        let pr = ProtectedRange::new("AllowRowSpan", vec![(1, 3, 1, 3)], "pw");
        app.wb.sheets[0].protected_ranges.push(pr.clone());
        let id = app.wb.sheets[0].identity;
        app.doc.analysis.range_grants.push((app.doc_uid, id, pr));
        assert!(
            app.check_room_tx_protection(0, CellShiftPhase::Forward, &perm_patch)
                .is_ok(),
            "AxisPermute must honor unlocked ProtectedRange"
        );
    }
}

#[cfg(test)]
mod m5p2b_history;
