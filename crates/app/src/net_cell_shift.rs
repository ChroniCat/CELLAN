use super::*;
use std::sync::MutexGuard;

pub(super) fn structural_anchor(op: &sheetcore::structural::Structural) -> (u32, u32) {
    use sheetcore::structural::Structural::*;
    match *op {
        InsertRows { at, .. } | DeleteRows { at, .. } => (at, 0),
        InsertCols { at, .. } | DeleteCols { at, .. } => (0, at),
    }
}

pub(super) fn reject_pending_shift(
    events: &EvtTx,
    pending: &ShiftPending,
    id: u64,
    phase: CellShiftPhase,
    reason: String,
) {
    let mut entry = lock_unpoison(pending);
    if entry
        .as_ref()
        .is_some_and(|(expected, mode, _)| *expected == id && *mode == phase)
    {
        entry.take();
        let _ = events.send(NetEvent::StructuralRejected(reason));
    }
}

pub(super) fn reject_pending_room_tx(
    events: &EvtTx,
    pending: &RoomTxPending,
    id: u64,
    phase: CellShiftPhase,
    reason: String,
) {
    let mut entry = lock_unpoison(pending);
    if entry
        .as_ref()
        .is_some_and(|(expected, mode, _)| *expected == id && *mode == phase)
    {
        entry.take();
        let _ = events.send(NetEvent::StructuralRejected(reason));
    }
}

pub(super) fn finish_shift_snapshot(
    events: &EvtTx,
    pending: &ShiftPending,
    room_tx_pending: &RoomTxPending,
    got_receipt: bool,
    done: NetEvent,
) {
    if !got_receipt {
        let had_shift = lock_unpoison(pending).take().is_some();
        let had_room_tx = lock_unpoison(room_tx_pending).take().is_some();
        if had_shift || had_room_tx {
            let _ = events.send(NetEvent::StructuralRejected(if had_room_tx {
                "重连后宿主未确认此次协作事务，已恢复房间状态，可重新执行".into()
            } else {
                "重连后宿主未确认此次局部插删，已恢复房间状态，可重新执行".into()
            }));
        }
    }
    let _ = events.send(done);
}

type Stamp = (CellShiftPhase, u64, u64);
pub(super) type ShiftPending = Arc<Mutex<Option<(u64, CellShiftPhase, Arc<CellShiftPatch>)>>>;
pub(super) type RoomTxPending = Arc<Mutex<Option<(u64, CellShiftPhase, Arc<RoomTxPatch>)>>>;

const MAX_SHIFT_JOURNAL_ENTRIES: usize = 4_096;
const MAX_SHIFT_JOURNAL_LATEST: usize = 64;
const MAX_DEPARTED_SHIFT_LATEST: usize = 16;
const DEPARTED_SHIFT_RECEIPT_TTL: Duration = Duration::from_secs(120);

enum CommittedPayload {
    CellShift(Arc<CellShiftPatch>),
    RoomTx(Arc<RoomTxPatch>),
}

struct CommittedShift {
    id: u64,
    stamp: Stamp,
    request_digest: [u8; 32],
    payload: CommittedPayload,
    departed_at: Option<std::time::Instant>,
}

#[derive(Default)]
pub(super) struct ShiftJournal {
    entries: HashMap<(u32, u64), ([u8; 32], Stamp)>,
    entry_order: std::collections::VecDeque<((u32, u64), u64)>,
    entries_floor_seq: u64,
    seq: u64,
    coord_ack_seq: u64,
    used_room_tx: bool,
    used_conditional_paste: bool,
    used_reorder_tx: bool,
    used_dynamic_array_tx: bool,
    used_table_image_sync: bool,
    used_validation_sync: bool,
    used_full_overlay_tx: bool,
    used_sheet_tab_tx: bool,
    used_canvas_object_tx: bool,
    used_sheet_filter_sync: bool,
    used_peer_eq_meta_sync: bool,
    used_table_tx: bool,
    used_delete_row_intervals_tx: bool,
    used_axis_structural_tx: bool,
    used_subtotal_tx: bool,
    latest: HashMap<u32, CommittedShift>,
    acks: HashMap<u32, (u64, u64)>,
}

impl ShiftJournal {
    fn record_entry(&mut self, key: (u32, u64), digest: [u8; 32], stamp: Stamp) {
        self.record_entry_with_cap(key, digest, stamp, MAX_SHIFT_JOURNAL_ENTRIES);
    }

    fn record_entry_with_cap(
        &mut self,
        key: (u32, u64),
        digest: [u8; 32],
        stamp: Stamp,
        cap: usize,
    ) {
        let cap = cap.max(1);
        self.entries.insert(key, (digest, stamp));
        self.entry_order.push_back((key, stamp.2));
        while self.entries.len() > cap {
            let Some((old_key, old_seq)) = self.entry_order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&old_key)
                .is_some_and(|(_, (_, _, cur_seq))| *cur_seq == old_seq)
            {
                self.entries.remove(&old_key);
                self.entries_floor_seq = self.entries_floor_seq.max(old_seq);
            }
        }
        if self.entry_order.len() > cap.saturating_mul(2) {
            let entries = &self.entries;
            self.entry_order.retain(|(k, seq)| {
                entries
                    .get(k)
                    .is_some_and(|(_, (_, _, cur_seq))| *cur_seq == *seq)
            });
        }
    }

    fn record_latest(
        &mut self,
        site: u32,
        committed: CommittedShift,
        now: std::time::Instant,
    ) {
        self.latest.insert(site, committed);
        self.prune_latest_at(now, DEPARTED_SHIFT_RECEIPT_TTL);
    }

    fn on_peer_left_at(
        &mut self,
        site: u32,
        conn_id: u64,
        graceful_bye: bool,
        now: std::time::Instant,
    ) {
        if self
            .acks
            .get(&site)
            .is_some_and(|(cid, _)| *cid == conn_id)
        {
            self.acks.remove(&site);
        }
        if graceful_bye {
            self.latest.remove(&site);
        } else if let Some(entry) = self.latest.get_mut(&site) {
            entry.departed_at = Some(now);
        }
        self.prune_latest_at(now, DEPARTED_SHIFT_RECEIPT_TTL);
    }

    fn prune_latest_at(&mut self, now: std::time::Instant, ttl: Duration) {
        self.latest.retain(|_, entry| {
            entry
                .departed_at
                .is_none_or(|at| now.saturating_duration_since(at) < ttl)
        });
        loop {
            let departed_count = self
                .latest
                .values()
                .filter(|e| e.departed_at.is_some())
                .count();
            if departed_count <= MAX_DEPARTED_SHIFT_LATEST {
                break;
            }
            let Some((&victim, _)) = self
                .latest
                .iter()
                .filter(|(_, e)| e.departed_at.is_some())
                .min_by_key(|(_, e)| (e.departed_at.unwrap(), e.stamp.2))
            else {
                break;
            };
            self.latest.remove(&victim);
        }
        while self.latest.len() > MAX_SHIFT_JOURNAL_LATEST {
            let victim = self
                .latest
                .iter()
                .min_by_key(|(_, e)| (e.departed_at.is_none(), e.departed_at, e.stamp.2))
                .map(|(&s, _)| s);
            let Some(site) = victim else {
                break;
            };
            self.latest.remove(&site);
        }
    }

    fn clear_for_drop(&mut self) {
        self.entries.clear();
        self.entry_order.clear();
        self.latest.clear();
        self.acks.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OverlayCacheKey {
    pub(super) overlay_rev: u64,
    pub(super) save_gen: u64,
    pub(super) app_overlay_rev: u64,
    pub(super) coord_ack_seq: u64,
}

enum PreparedOverlayBody {
    Pending(Box<CellShiftOverlay>),
    Encoded(Option<Arc<[Arc<sheetcore::wire::PreparedPayload>]>>),
}

pub(super) struct PreparedOverlayIntro {
    pub(super) key: OverlayCacheKey,
    pub(super) has_cell_images: bool,
    pub(super) legacy_v190_err: Option<&'static str>,
    body: Mutex<PreparedOverlayBody>,
    #[cfg(test)]
    encode_calls: AtomicU64,
}

impl PreparedOverlayIntro {
    pub(super) fn from_overlay(key: OverlayCacheKey, overlay: CellShiftOverlay) -> Self {
        let has_cell_images = overlay.has_cell_images();
        let legacy_v190_err = overlay.check_legacy_v190_compatibility().err();
        Self {
            key,
            has_cell_images,
            legacy_v190_err,
            body: Mutex::new(PreparedOverlayBody::Pending(Box::new(overlay))),
            #[cfg(test)]
            encode_calls: AtomicU64::new(0),
        }
    }

    pub(super) fn encoded_parts(&self) -> Option<Arc<[Arc<sheetcore::wire::PreparedPayload>]>> {
        let mut guard = lock_unpoison(&self.body);
        if let PreparedOverlayBody::Encoded(parts) = &*guard {
            return parts.clone();
        }
        let prev = std::mem::replace(&mut *guard, PreparedOverlayBody::Encoded(None));
        let PreparedOverlayBody::Pending(overlay) = prev else {
            return None;
        };
        #[cfg(test)]
        self.encode_calls.fetch_add(1, Ordering::AcqRel);
        let encoded = (|| {
            let bytes = serde_json::to_vec(&*overlay).ok()?;
            let byte_len = bytes.len();
            let chunks = bytes.chunks(512 * 1024);
            let parts = chunks.len();
            if parts > 4096 {
                return None;
            }
            let mut frames = Vec::with_capacity(parts);
            for (n, buf) in chunks.enumerate() {
                let msg = Msg::CellShiftOverlayPart {
                    seq: self.key.coord_ack_seq,
                    index: n as u32,
                    last: n + 1 == parts,
                    data: hex::encode(buf),
                };
                let line = serde_json::to_string(&msg).ok()?;
                frames.push(sheetcore::wire::prepare_payload(&line, true));
            }
            drop(bytes);
            drop(overlay);
            if byte_len >= 256 * 1024 {
                crate::recalc_sched::collect_current_thread_heap();
            }
            Some(Arc::<[Arc<sheetcore::wire::PreparedPayload>]>::from(frames))
        })();
        *guard = PreparedOverlayBody::Encoded(encoded.clone());
        encoded
    }

    #[cfg(test)]
    pub(super) fn encode_calls(&self) -> u64 {
        self.encode_calls.load(Ordering::Acquire)
    }
}

struct InFlightOverlayCapture {
    key: OverlayCacheKey,
    done: Mutex<Option<Result<Arc<PreparedOverlayIntro>, String>>>,
    cvar: std::sync::Condvar,
}

impl InFlightOverlayCapture {
    fn new(key: OverlayCacheKey) -> Arc<Self> {
        Arc::new(Self {
            key,
            done: Mutex::new(None),
            cvar: std::sync::Condvar::new(),
        })
    }

    fn resolve(&self, result: Result<Arc<PreparedOverlayIntro>, String>) {
        let mut guard = lock_unpoison(&self.done);
        if guard.is_none() {
            *guard = Some(result);
            self.cvar.notify_all();
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> Result<Arc<PreparedOverlayIntro>, String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = lock_unpoison(&self.done);
        loop {
            if let Some(res) = guard.as_ref() {
                return res.clone();
            }
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                return Err("无法取得宿主元数据快照，请重试".into());
            }
            let (next, _) = self
                .cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

#[derive(Default)]
pub(super) struct OverlayCacheState {
    cached: Option<Arc<PreparedOverlayIntro>>,
    in_flight: Option<Arc<InFlightOverlayCapture>>,
}

#[derive(Clone, PartialEq)]
pub(super) struct AppOverlayFingerprint {
    hash: u64,
    style_versions: Vec<sheetcore::store::CellVersion>,
}

struct HashFmtWriter<'a, H: std::hash::Hasher>(&'a mut H);

impl<H: std::hash::Hasher> std::fmt::Write for HashFmtWriter<'_, H> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

fn hash_debug<T: std::fmt::Debug, H: std::hash::Hasher>(h: &mut H, value: &T) {
    use std::fmt::Write;
    let _ = write!(HashFmtWriter(h), "{value:?}");
}

/// Compute a lightweight, zero-cell-scan fingerprint of every field captured by
/// `CellShiftOverlay::capture(wb)` so local host metadata/style/chart/CF/merge/pivot/
/// spill/dirty edits immediately invalidate the cached overlay while plain cell value
/// edits on an already-dirty workbook leave the fingerprint completely unchanged.
pub(super) fn workbook_overlay_fingerprint(
    wb: &sheetcore::Workbook,
    manual_calc: bool,
) -> AppOverlayFingerprint {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    // Workbook-level scalars & flags captured by `CellShiftOverlay::capture`
    wb.dirty.hash(&mut h);
    (wb.calc_manual || manual_calc).hash(&mut h);
    (wb.date_system as u8).hash(&mut h);
    wb.compatibility_version.hash(&mut h);
    wb.precision_as_displayed.hash(&mut h);
    wb.calc_iterate.hash(&mut h);
    wb.calc_max_iterations.hash(&mut h);
    wb.calc_max_change.to_bits().hash(&mut h);
    wb.coord_epoch().hash(&mut h);
    wb.styles.len().hash(&mut h);
    wb.encryption.is_some().hash(&mut h);
    wb.document_signature_source.is_some().hash(&mut h);
    wb.biff8_source.hash(&mut h);
    wb.biff8_row_ops.len().hash(&mut h);
    if !wb.biff8_row_ops.is_empty() {
        hash_debug(&mut h, &wb.biff8_row_ops);
    }
    wb.protection_dirty.hash(&mut h);
    wb.protection.is_some().hash(&mut h);
    if let Some(p) = &wb.protection {
        hash_debug(&mut h, p);
    }
    wb.file_sharing.is_some().hash(&mut h);
    if let Some(fs) = &wb.file_sharing {
        hash_debug(&mut h, fs);
    }
    wb.names_dirty.hash(&mut h);
    wb.names.hash(&mut h);
    wb.links_removed.hash(&mut h);
    wb.links.len().hash(&mut h);
    if !wb.links.is_empty() {
        hash_debug(&mut h, &wb.links);
    }
    wb.sources.len().hash(&mut h);
    if !wb.sources.is_empty() {
        hash_debug(&mut h, &wb.sources);
    }
    wb.cell_images.len().hash(&mut h);
    wb.cell_image_catalog.len().hash(&mut h);
    if !wb.cell_images.is_empty() || !wb.cell_image_catalog.is_empty() {
        for (id, asset) in &wb.cell_images {
            id.hash(&mut h);
            asset.ext.hash(&mut h);
            asset.alt.hash(&mut h);
            asset.width.hash(&mut h);
            asset.height.hash(&mut h);
            asset.data.len().hash(&mut h);
            (Arc::as_ptr(&asset.data) as usize).hash(&mut h);
        }
        for id in &wb.cell_image_catalog {
            id.hash(&mut h);
        }
    }
    if wb.pivots.is_empty()
        && wb.pivots_removed_parts.is_empty()
        && wb.pivot_calc_fields.is_empty()
        && wb.pivot_shifts.is_empty()
    {
        0u8.hash(&mut h);
    } else {
        1u8.hash(&mut h);
        sheetcore::pivot_sync::pivots_digest(wb).hash(&mut h);
    }

    // Per-sheet overlay-relevant metadata (never scans `sh.cells` or `sh.styles` cells)
    wb.sheets.len().hash(&mut h);
    let mut style_versions = Vec::with_capacity(wb.sheets.len());
    for sh in &wb.sheets {
        style_versions.push(sh.styles.version().clone());
        sh.identity.hash(&mut h);
        sh.name.hash(&mut h);
        sh.source_part.hash(&mut h);
        sh.display_style_revision().hash(&mut h);
        sh.coordinate_revision().hash(&mut h);
        sh.formula_revision().hash(&mut h);
        sh.merges.revision().hash(&mut h);
        sh.merges.len().hash(&mut h);
        sh.rows.revision().hash(&mut h);
        sh.cols.revision().hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.hidden_rows_user.revision().hash(&mut h);
        sh.hidden_cols.revision().hash(&mut h);
        sh.styles.len().hash(&mut h);
        sh.row_styles.len().hash(&mut h);
        sh.col_styles.len().hash(&mut h);
        if !sh.row_styles.is_empty() && sh.row_styles.len() <= 4096 {
            let (mut x, mut s) = (0u64, 0u64);
            for (&k, &v) in sh.row_styles.iter() {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }
        if !sh.col_styles.is_empty() && sh.col_styles.len() <= 4096 {
            let (mut x, mut s) = (0u64, 0u64);
            for (&k, &v) in sh.col_styles.iter() {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }

        // Dirty flags (pack into u32 bitmask)
        let dirty_bits: u32 = (u32::from(sh.styles_dirty))
            | (u32::from(sh.row_styles_dirty) << 1)
            | (u32::from(sh.col_styles_dirty) << 2)
            | (u32::from(sh.merges_dirty) << 3)
            | (u32::from(sh.cf_dirty) << 4)
            | (u32::from(sh.dv_dirty) << 5)
            | (u32::from(sh.notes_dirty) << 6)
            | (u32::from(sh.threads_dirty) << 7)
            | (u32::from(sh.rich_dirty) << 8)
            | (u32::from(sh.hyperlinks_dirty) << 9)
            | (u32::from(sh.ignored_errors_dirty) << 10)
            | (u32::from(sh.freeze_dirty) << 11)
            | (u32::from(sh.filter_dirty) << 12)
            | (u32::from(sh.layout_dirty) << 13)
            | (u32::from(sh.scenarios_dirty) << 14)
            | (u32::from(sh.outline_pr_dirty) << 15)
            | (u32::from(sh.page_dirty) << 16)
            | (u32::from(sh.charts_dirty) << 17)
            | (u32::from(sh.tab_color_dirty) << 18)
            | (u32::from(sh.tables_dirty) << 19)
            | (u32::from(sh.protect_dirty) << 20)
            | (u32::from(sh.protected_ranges_dirty) << 21)
            | (u32::from(sh.sparklines_dirty) << 22)
            | (u32::from(sh.pictures_dirty) << 23)
            | (u32::from(sh.textboxes_dirty) << 24)
            | (u32::from(sh.foreign_anchors_dirty) << 25)
            | (u32::from(sh.hidden_dirty) << 26)
            | (u32::from(sh.view_dirty) << 27);
        dirty_bits.hash(&mut h);

        // View / tab / visibility / outline / freeze
        sh.freeze.hash(&mut h);
        sh.tab_color.hash(&mut h);
        sh.hidden.hash(&mut h);
        sh.very_hidden.hash(&mut h);
        sh.zoom_scale.hash(&mut h);
        sh.show_gridlines.hash(&mut h);
        sh.show_headings.hash(&mut h);
        sh.outline_summary_below.hash(&mut h);
        sh.outline_summary_right.hash(&mut h);
        sh.outline_symbols.hash(&mut h);

        // Sparse order-independent metadata maps (bounded to avoid huge scans)
        sh.notes.len().hash(&mut h);
        if !sh.notes.is_empty() {
            if sh.notes.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for (k, v) in sh.notes.iter() {
                    let mut eh = DefaultHasher::new();
                    k.hash(&mut eh);
                    hash_debug(&mut eh, v);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&*sh.notes as *const _ as usize).hash(&mut h);
            }
        }
        sh.threads.len().hash(&mut h);
        if !sh.threads.is_empty() {
            if sh.threads.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for (k, v) in sh.threads.iter() {
                    let mut eh = DefaultHasher::new();
                    k.hash(&mut eh);
                    hash_debug(&mut eh, v);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&sh.threads as *const _ as usize).hash(&mut h);
            }
        }
        sh.rich.len().hash(&mut h);
        if !sh.rich.is_empty() {
            if sh.rich.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for (k, v) in sh.rich.iter() {
                    let mut eh = DefaultHasher::new();
                    k.hash(&mut eh);
                    hash_debug(&mut eh, v);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&*sh.rich as *const _ as usize).hash(&mut h);
            }
        }
        sh.hyperlinks.len().hash(&mut h);
        if !sh.hyperlinks.is_empty() {
            if sh.hyperlinks.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for (k, v) in sh.hyperlinks.iter() {
                    let mut eh = DefaultHasher::new();
                    k.hash(&mut eh);
                    hash_debug(&mut eh, v);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&*sh.hyperlinks as *const _ as usize).hash(&mut h);
            }
        }
        sh.ignored_errors.len().hash(&mut h);
        if !sh.ignored_errors.is_empty() {
            if sh.ignored_errors.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for &k in sh.ignored_errors.iter() {
                    let mut eh = DefaultHasher::new();
                    k.hash(&mut eh);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&*sh.ignored_errors as *const _ as usize).hash(&mut h);
            }
        }
        sh.row_levels.len().hash(&mut h);
        if !sh.row_levels.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for (&k, &v) in &sh.row_levels {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }
        sh.col_levels.len().hash(&mut h);
        if !sh.col_levels.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for (&k, &v) in &sh.col_levels {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }

        // Dynamic arrays & spills (O(anchors), never scans full spilled cell set)
        sh.arrays.len().hash(&mut h);
        if !sh.arrays.is_empty() {
            sh.arrays.hash(&mut h);
        }
        sh.spilled.len().hash(&mut h);
        sh.dynamic_formula_declarations().len().hash(&mut h);
        sh.spill_shapes.len().hash(&mut h);
        if !sh.spill_shapes.is_empty() {
            if sh.spill_shapes.len() <= 4096 {
                let (mut x, mut s) = (0u64, 0u64);
                for (&k, &v) in sh.spill_shapes.iter() {
                    let mut eh = DefaultHasher::new();
                    (k, v).hash(&mut eh);
                    let val = eh.finish();
                    x ^= val;
                    s = s.wrapping_add(val);
                }
                (x, s).hash(&mut h);
            } else {
                (&*sh.spill_shapes as *const _ as usize).hash(&mut h);
            }
        }

        // CF, DV, Tables, Filter, Sparklines, Scenarios, Protection, Page
        sh.cf.blocks.len().hash(&mut h);
        if !sh.cf.blocks.is_empty() {
            hash_debug(&mut h, &sh.cf);
        }
        sh.dv.len().hash(&mut h);
        if !sh.dv.is_empty() {
            hash_debug(&mut h, &sh.dv);
        }
        sh.tables.len().hash(&mut h);
        if !sh.tables.is_empty() {
            hash_debug(&mut h, &sh.tables);
        }
        sh.filter.is_some().hash(&mut h);
        if let Some(f) = &sh.filter {
            hash_debug(&mut h, f);
        }
        sh.sparklines.len().hash(&mut h);
        if !sh.sparklines.is_empty() {
            hash_debug(&mut h, &sh.sparklines);
        }
        sh.scenarios.len().hash(&mut h);
        if !sh.scenarios.is_empty() {
            hash_debug(&mut h, &sh.scenarios);
        }
        if sh.scenario_settings.current.is_some()
            || sh.scenario_settings.show.is_some()
            || sh.scenario_settings.sqref.is_some()
        {
            hash_debug(&mut h, &sh.scenario_settings);
        }
        sh.protection.is_some().hash(&mut h);
        if let Some(p) = &sh.protection {
            hash_debug(&mut h, p);
        }
        sh.protected_ranges.len().hash(&mut h);
        if !sh.protected_ranges.is_empty() {
            hash_debug(&mut h, &sh.protected_ranges);
        }
        if sh.page != sheetcore::page::PageSetup::default() {
            hash_debug(&mut h, &sh.page);
        }

        // Canvas objects: charts, textboxes, pictures (never hashes picture byte buffers!)
        sh.charts.len().hash(&mut h);
        if !sh.charts.is_empty() {
            hash_debug(&mut h, &*sh.charts);
        }
        sh.deleted_charts.len().hash(&mut h);
        if !sh.deleted_charts.is_empty() {
            sh.deleted_charts.hash(&mut h);
        }
        sh.textboxes.len().hash(&mut h);
        if !sh.textboxes.is_empty() {
            hash_debug(&mut h, &sh.textboxes);
        }
        sh.pictures.len().hash(&mut h);
        for pic in &sh.pictures {
            pic.part.hash(&mut h);
            pic.rect.hash(&mut h);
            pic.off.hash(&mut h);
            pic.ext.hash(&mut h);
            pic.name.hash(&mut h);
            pic.rot_deg.to_bits().hash(&mut h);
            for v in pic.crop {
                v.to_bits().hash(&mut h);
            }
            pic.data
                .as_ref()
                .map(|b| (Arc::as_ptr(b) as usize, b.len()))
                .hash(&mut h);
        }
    }

    AppOverlayFingerprint {
        hash: h.finish(),
        style_versions,
    }
}

pub(super) struct CellShiftHost {
    pub(super) order: Arc<Mutex<()>>,
    pub(super) roster: Arc<Mutex<RoomRoster>>,
    pub(super) events: EvtTx,
    pub(super) cmd: Sender<Cmd>,
    pub(super) wm: Arc<Mutex<HostWatermark>>,
    pub(super) clock: Arc<AtomicU64>,
    pub(super) structs: Arc<Mutex<HostStructHistory>>,
    pub(super) locks: Arc<Mutex<sheetcore::sync::LockTable>>,
    pub(super) baseline: SharedBaseline,
    pub(super) base_hash: Arc<Mutex<String>>,
    pub(super) cursors: Arc<Mutex<HashMap<u32, Cursor>>>,
    pub(super) sheet_names: Arc<Mutex<Vec<String>>>,
    pub(super) t0: std::time::Instant,
    pub(super) state: SharedGrid<Op>,
    pub(super) delta: SharedGrid<Op>,
    pub(super) formula_keys: Arc<Mutex<BTreeSet<(usize, u32, u32)>>>,
    pub(super) styles: SharedStyles,
    pub(super) delta_styles: SharedStyles,
    pub(super) threads: HostThreads,
    pub(super) merges: Arc<Mutex<DeltaMergeLog>>,
    pub(super) meta_log: Arc<Mutex<HostMetaLog>>,
    pub(super) acked_ts: Arc<Mutex<HashMap<u32, u64>>>,
    pub(super) transactions: Mutex<ShiftJournal>,
    pub(super) overlay_cache: Mutex<OverlayCacheState>,
    pub(super) has_app: AtomicBool,
    pub(super) app_tracks_overlay: AtomicBool,
    pub(super) app_overlay_rev: AtomicU64,
    pub(super) app_overlay_fp: Mutex<Option<AppOverlayFingerprint>>,
    #[cfg(test)]
    pub(super) overlay_capture_requests: AtomicU64,
    #[cfg(test)]
    pub(super) overlay_cache_hits: AtomicU64,
    #[cfg(test)]
    pub(super) overlay_coalesced_waits: AtomicU64,
}

pub(crate) fn cell_shift_ops(
    site: u32,
    first_ts: u64,
    patch: &CellShiftPatch,
    phase: CellShiftPhase,
) -> Vec<Op> {
    paste_cell_ops(site, first_ts, &patch.cells, phase)
}

pub(crate) fn paste_cell_ops(
    site: u32,
    first_ts: u64,
    cells: &[sheetcore::cell_shift_patch::ShiftCell],
    phase: CellShiftPhase,
) -> Vec<Op> {
    cells
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let input = if phase == CellShiftPhase::Undo {
                &c.before
            } else {
                &c.after
            };
            Op {
                site,
                sheet: c.sheet,
                row: c.row,
                col: c.col,
                ts: first_ts + i as u64,
                value: input.value.clone(),
                formula: input.formula.as_deref().map(Arc::from),
            }
        })
        .collect()
}

fn fingerprint(patch: &CellShiftPatch) -> Result<[u8; 32], String> {
    let bytes = serde_json::to_vec(patch).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_PLAIN_LINE - 1024 {
        return Err("局部插删操作超过协作单条消息上限".into());
    }
    Ok(sha256_bytes(&bytes))
}

fn fingerprint_room_tx(patch: &RoomTxPatch) -> Result<[u8; 32], String> {
    let bytes = serde_json::to_vec(patch).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_PLAIN_LINE - 1024 {
        return Err("协作事务操作超过单条消息上限".into());
    }
    Ok(sha256_bytes(&bytes))
}

fn fingerprint_pivot_sync(patch: &sheetcore::pivot_sync::PivotSyncPatch) -> Result<[u8; 32], String> {
    let bytes = serde_json::to_vec(patch).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_PLAIN_LINE - 1024 {
        return Err("透视表同步操作超过单条消息上限".into());
    }
    Ok(sha256_bytes(&bytes))
}

pub(crate) fn pivot_sync_ops(
    site: u32,
    first_ts: u64,
    patch: &sheetcore::pivot_sync::PivotSyncPatch,
) -> Vec<Op> {
    let mut ops = Vec::with_capacity(patch.cell_op_count());
    let mut next_ts = first_ts;
    for ins in &patch.inserted_sheets {
        for c in &ins.cells {
            ops.push(Op {
                site,
                sheet: ins.index,
                row: c.row,
                col: c.col,
                ts: next_ts,
                value: c.value.value.clone(),
                formula: c.value.formula.as_deref().map(Arc::from),
            });
            next_ts = next_ts.saturating_add(1);
        }
    }
    for c in &patch.cells {
        ops.push(Op {
            site,
            sheet: c.sheet,
            row: c.row,
            col: c.col,
            ts: next_ts,
            value: c.value.value.clone(),
            formula: c.value.formula.as_deref().map(Arc::from),
        });
        next_ts = next_ts.saturating_add(1);
    }
    ops
}

impl CellShiftHost {
    pub(super) fn on_peer_left(&self, site: u32, conn_id: u64, graceful_bye: bool) {
        lock_unpoison(&self.transactions).on_peer_left_at(
            site,
            conn_id,
            graceful_bye,
            std::time::Instant::now(),
        );
    }

    pub(super) fn clear_for_drop(&self) {
        {
            let mut cache = lock_unpoison(&self.overlay_cache);
            cache.cached = None;
            if let Some(flight) = cache.in_flight.take() {
                flight.resolve(Err("宿主已关闭".into()));
            }
        }
        *lock_unpoison(&self.app_overlay_fp) = None;
        lock_unpoison(&self.transactions).clear_for_drop();
    }

    pub(super) fn store_seeded_overlay(
        &self,
        overlay_rev: u64,
        save_gen: u64,
        overlay: CellShiftOverlay,
    ) {
        let coord_ack_seq = lock_unpoison(&self.transactions).coord_ack_seq;
        let app_overlay_rev = self.app_overlay_rev.load(Ordering::Acquire);
        let key = OverlayCacheKey {
            overlay_rev,
            save_gen,
            app_overlay_rev,
            coord_ack_seq,
        };
        let prepared = Arc::new(PreparedOverlayIntro::from_overlay(key, overlay));
        let mut cache = lock_unpoison(&self.overlay_cache);
        cache.cached = Some(prepared);
        if let Some(flight) = cache.in_flight.take() {
            flight.resolve(Err("房间持续更新，请稍后重试".into()));
        }
    }

    fn current_overlay_key(&self, coord_ack_seq: u64) -> OverlayCacheKey {
        let g = lock_unpoison(&self.wm);
        OverlayCacheKey {
            overlay_rev: g.overlay_rev,
            save_gen: g.save_gen,
            app_overlay_rev: self.app_overlay_rev.load(Ordering::Acquire),
            coord_ack_seq,
        }
    }

    pub(super) fn sync_app_overlay_state(
        &self,
        wb: &sheetcore::Workbook,
        manual_calc: bool,
        is_capture_point: bool,
    ) {
        let fp = workbook_overlay_fingerprint(wb, manual_calc);
        let mut prev_guard = lock_unpoison(&self.app_overlay_fp);
        let first_sync = prev_guard.is_none();
        let changed = prev_guard.as_ref().is_some_and(|prev| *prev != fp);
        if first_sync || changed {
            *prev_guard = Some(fp);
        }
        drop(prev_guard);
        self.app_tracks_overlay.store(true, Ordering::Release);
        if changed {
            // If we are right at a `CaptureCellShiftOverlay` point and the cached overlay is
            // already stale due to a room `overlay_rev`/`save_gen` bump (for example, a remote
            // merge/style/meta event applied earlier in this same FIFO batch), avoid bumping
            // `app_overlay_rev` redundantly so the in-flight leader succeeds on attempt 1.
            let suppress_bump = is_capture_point && {
                let (wm_ov, save_gen) = {
                    let g = lock_unpoison(&self.wm);
                    (g.overlay_rev, g.save_gen)
                };
                let cache = lock_unpoison(&self.overlay_cache);
                cache
                    .cached
                    .as_ref()
                    .is_none_or(|c| c.key.overlay_rev != wm_ov || c.key.save_gen != save_gen)
            };
            if !suppress_bump {
                self.app_overlay_rev.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    pub(super) fn ack(&self, site: u32, conn: u64, seq: u64) {
        let mut journal = lock_unpoison(&self.transactions);
        if seq != 0 && seq == journal.coord_ack_seq {
            journal.acks.insert(site, (conn, seq));
        }
    }
    pub(super) fn needs_ack(&self, site: u32, conn: u64) -> bool {
        let journal = lock_unpoison(&self.transactions);
        journal.coord_ack_seq != 0 && journal.acks.get(&site) != Some(&(conn, journal.coord_ack_seq))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_room_tx(
        &self,
        site: u32,
        conn: Option<u64>,
        revision: usize,
        requires_full_overlay: bool,
        patch: &RoomTxPatch,
    ) -> Result<(), String> {
        let roster = lock_unpoison(&self.roster);
        if conn.is_some_and(|id| roster.peers.get(&site).is_none_or(|peer| peer.0 != id)) {
            return Err("协作连接已更换，请重试".into());
        }
        if !roster.all_peers_have_cap(|c| c.room_tx) {
            return Err("房间中有旧版本客户端，请所有成员升级后再执行该协作操作".into());
        }
        if patch.needs_dynamic_array_sync() && !roster.all_peers_have_cap(|c| c.supports_dynamic_array_tx()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再移动动态数组公式".into());
        }
        if patch.needs_peer_eq_gen6() && !roster.all_peers_have_cap(|c| c.supports_peer_eq_meta()) {
            return Err(
                "房间中有旧版本客户端，请所有成员升级后再执行该新版协作操作".into(),
            );
        }
        if patch.needs_sheet_tab_sync() && !roster.all_peers_have_cap(|c| c.supports_sheet_tab_tx()) {
            return Err(
                "房间中有旧版本客户端，请所有成员升级后再增删、改名、移动、复制或隐藏工作表".into(),
            );
        }
        if patch.needs_canvas_object_sync() && !roster.all_peers_have_cap(|c| c.supports_canvas_object_tx()) {
            return Err(
                "房间中有旧版本客户端，请所有成员升级客户端后再编辑形状、图表或图片".into(),
            );
        }
        if patch.needs_table_image_sync() && !roster.all_peers_have_cap(|c| c.supports_table_image_bundle()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再同步表格和单元格图片".into());
        }
        if patch.needs_validation_sync() && !roster.all_peers_have_cap(|c| c.supports_validation_bundle()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再同步数据验证".into());
        }
        if patch.needs_record_move_sync() && !roster.all_peers_have_cap(|c| c.supports_full_reorder_tx()) {
            return Err("房间中有旧版本客户端，请升级后再执行共享数据重排".into());
        }
        if matches!(patch, RoomTxPatch::ConditionalPaste(_)) && !roster.all_peers_have_cap(|c| c.supports_conditional_paste_bundle()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再粘贴条件格式".into());
        }
        if requires_full_overlay && !roster.all_peers_have_cap(|c| c.full_tx_overlay) {
            return Err(
                "房间中有旧版本客户端不支持完整元数据快照，请所有成员升级后再移动行或列".into(),
            );
        }
        if self.needs_ack(site, conn.unwrap_or(0)) {
            return Err("正在同步新的工作表位置，请稍后重试".into());
        }
        if revision != lock_unpoison(&self.structs).len() {
            return Err("工作表已变更，请重新执行操作".into());
        }
        Ok(())
    }

    fn check_room_tx_locks(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &RoomTxPatch,
    ) -> Result<(), String> {
        match patch {
            RoomTxPatch::ConditionalPaste(p) => {
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                let state = lock_unpoison(&self.state);
                for c in &p.cells {
                    if locks
                        .holder_other(c.sheet, c.row, c.col, site, now)
                        .is_some()
                    {
                        return Err("关联单元格正由其他成员编辑".into());
                    }
                    if phase != CellShiftPhase::Forward
                        && state
                            .get(&(c.sheet, c.row, c.col))
                            .is_none_or(|op| op.site != site)
                    {
                        return Err("粘贴区域已由其他成员更改，已保留历史记录".into());
                    }
                }
                for ((si, r, c), _) in locks.iter() {
                    if locks.holder_other(si, r, c, site, now).is_some()
                        && p.affects_metadata(si, r, c)
                    {
                        return Err("粘贴区域正由其他成员编辑".into());
                    }
                }
                Ok(())
            }
            RoomTxPatch::DefinedNames(_) => Ok(()),
            RoomTxPatch::AxisPermute(ap) => {
                let (axis, eff_from, eff_n, eff_at) =
                    ap.effective_move(phase != CellShiftPhase::Undo);
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                if let Some(((r, c), holder)) =
                    locks.conflicts_axis_permute(ap.sheet, axis, eff_from, eff_n, eff_at, site, now)
                {
                    return Err(format!(
                        "{} 正在编辑 {}，无法移动行或列",
                        holder.name,
                        sheetcore::cell_name(r, c)
                    ));
                }
                Ok(())
            }
            RoomTxPatch::CellShift(cs) => self.check_cells(site, phase, cs),
            RoomTxPatch::SheetTab(st) => {
                let forward = phase != CellShiftPhase::Undo;
                let deleted = st.deleted_sheets_pre_tx(forward);
                if !deleted.is_empty() {
                    let locks = lock_unpoison(&self.locks);
                    let now = self.t0.elapsed().as_millis() as u64;
                    for (pre_idx, name) in deleted {
                        if let Some(((r, c), holder)) = locks.conflicts_sheet(pre_idx, site, now) {
                            return Err(format!(
                                "{} 正在编辑工作表「{}」的 {}，请等其结束编辑后再删除",
                                holder.name,
                                name,
                                sheetcore::cell_name(r, c)
                            ));
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::CanvasObjects(co) => {
                if let Some((sheet, row, col)) = co.embed_cell_coord() {
                    let locks = lock_unpoison(&self.locks);
                    let now = self.t0.elapsed().as_millis() as u64;
                    if let Some(holder) = locks.holder_other(sheet, row, col, site, now) {
                        return Err(format!(
                            "{} 正在编辑 {}，无法将图片嵌入单元格",
                            holder.name,
                            sheetcore::cell_name(row, col)
                        ));
                    }
                    if phase != CellShiftPhase::Forward {
                        let state = lock_unpoison(&self.state);
                        if state
                            .get(&(sheet, row, col))
                            .is_none_or(|op| op.site != site)
                        {
                            return Err("嵌入目标单元格已由其他成员更改，已保留历史记录".into());
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::Table(tp) => {
                let forward = phase != CellShiftPhase::Undo;
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                let state = lock_unpoison(&self.state);
                for c in tp.cells() {
                    if locks
                        .holder_other(c.sheet, c.row, c.col, site, now)
                        .is_some()
                    {
                        return Err("关联单元格正由其他成员编辑".into());
                    }
                    if phase != CellShiftPhase::Forward
                        && state
                            .get(&(c.sheet, c.row, c.col))
                            .is_none_or(|op| op.site != site)
                    {
                        return Err("表格关联单元格已由其他成员更改，已保留历史记录".into());
                    }
                }
                for ((si, r, c), _) in locks.iter() {
                    if locks.holder_other(si, r, c, site, now).is_some()
                        && tp.conflicts_cell_lock(si, r, c, forward)
                    {
                        return Err("表格区域正由其他成员编辑".into());
                    }
                }
                Ok(())
            }
            RoomTxPatch::DeleteRowIntervals(dr) => {
                if phase != CellShiftPhase::Forward {
                    return Err("批量删行协作期间不支持撤销".into());
                }
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                if let Some(((r, c), holder)) =
                    locks.conflicts_delete_row_intervals(dr.sheet(), dr.intervals(), site, now)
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
                let forward = phase != CellShiftPhase::Undo;
                let eff = ap.effective_structural(forward);
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                if let Some(((r, c), holder)) =
                    locks.conflicts_structural(ap.sheet(), &eff, site, now)
                {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再{}",
                        holder.name,
                        sheetcore::cell_name(r, c),
                        ap.label()
                    ));
                }
                for (si, r, c) in ap.formula_guard_coords(forward) {
                    if let Some(holder) = locks.holder_other(si, r, c, site, now) {
                        return Err(format!(
                            "{} 正在编辑 {}，请待其完成后再{}",
                            holder.name,
                            sheetcore::cell_name(r, c),
                            ap.label()
                        ));
                    }
                }
                drop(locks);
                if phase == CellShiftPhase::Undo {
                    let state = lock_unpoison(&self.state);
                    let sheet = ap.sheet();
                    for (&(si, r, c), op) in
                        state.range((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX))
                    {
                        if ap.in_inserted_slice(si, r, c) && op.site != site {
                            return Err(
                                "插入的行列已有其他成员修改，无法撤销，已保留历史记录".into(),
                            );
                        }
                    }
                    for coord in ap.affected_band_cells_for_undo_lww() {
                        if state.get(&coord).is_some_and(|op| op.site != site) {
                            return Err(
                                "插入的行列已有其他成员修改，无法撤销，已保留历史记录".into(),
                            );
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::Subtotal(sp) => {
                let forward = phase != CellShiftPhase::Undo;
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                let row_probe = sheetcore::structural::Structural::DeleteRows {
                    at: sp.affected_row_start(forward),
                    n: 1,
                };
                if let Some(((r, c), holder)) =
                    locks.conflicts_structural(sp.sheet(), &row_probe, site, now)
                {
                    return Err(format!(
                        "{} 正在编辑 {}，请待其完成后再{}",
                        holder.name,
                        sheetcore::cell_name(r, c),
                        sp.label()
                    ));
                }
                for (si, r, c) in sp.formula_guard_coords(forward) {
                    if let Some(holder) = locks.holder_other(si, r, c, site, now) {
                        return Err(format!(
                            "{} 正在编辑 {}，请待其完成后再{}",
                            holder.name,
                            sheetcore::cell_name(r, c),
                            sp.label()
                        ));
                    }
                }
                drop(locks);
                if phase == CellShiftPhase::Undo {
                    let state = lock_unpoison(&self.state);
                    let sheet = sp.sheet();
                    for (&(si, r, _), op) in
                        state.range((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX))
                    {
                        if sp.in_inserted_rows(si, r) && op.site != site {
                            return Err(
                                "分类汇总行已有其他成员修改，无法撤销，已保留历史记录".into(),
                            );
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn check_room(&self, site: u32, conn: Option<u64>, revision: usize) -> Result<(), String> {
        let roster = lock_unpoison(&self.roster);
        if conn.is_some_and(|id| roster.peers.get(&site).is_none_or(|peer| peer.0 != id)) {
            return Err("协作连接已更换，请重试".into());
        }
        if !roster.all_peers_have_cap(|c| c.cell_shifts) {
            return Err("房间中有旧版本客户端，请所有成员升级后再局部插删".into());
        }
        if self.needs_ack(site, conn.unwrap_or(0)) {
            return Err("正在同步新的工作表位置，请稍后重试".into());
        }
        if revision != lock_unpoison(&self.structs).len() {
            return Err("工作表已变更，请重新执行局部插删".into());
        }
        Ok(())
    }

    fn check_cells(
        &self,
        site: u32,
        phase: CellShiftPhase,
        patch: &CellShiftPatch,
    ) -> Result<(), String> {
        let locks = lock_unpoison(&self.locks);
        let now = self.t0.elapsed().as_millis() as u64;
        let cells = lock_unpoison(&self.state);
        for c in &patch.cells {
            if locks
                .holder_other(c.sheet, c.row, c.col, site, now)
                .is_some()
            {
                return Err("关联单元格正由其他成员编辑".into());
            }
            if phase != CellShiftPhase::Forward
                && cells
                    .get(&(c.sheet, c.row, c.col))
                    .is_none_or(|op| op.site != site)
            {
                return Err("关联单元格已由其他成员更改，已保留历史记录".into());
            }
        }
        let (r1, c1, r2, c2) = patch.rect;
        for ((si, r, c), _) in locks.iter() {
            if si == patch.target_sheet()
                && locks.holder_other(si, r, c, site, now).is_some()
                && if patch.horizontal {
                    (r1..=r2).contains(&r) && c >= c1
                } else {
                    (c1..=c2).contains(&c) && r >= r1
                }
            {
                return Err("移动区域正由其他成员编辑".into());
            }
        }
        Ok(())
    }

    pub(super) fn validate_and_commit(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<CellShiftPatch>,
        conn: Option<u64>,
    ) -> Result<(), String> {
        if id == 0 || !patch.wire_valid() {
            return Err("无效的单元格移动操作".into());
        }
        let digest = fingerprint(&patch)?;
        let (tx, rx) = channel();
        let observed = {
            let _order = lock_unpoison(&self.order);
            // Reliable delivery already queued the live commit; reconnection uses its receipt.
            if lock_unpoison(&self.transactions)
                .latest
                .get(&site)
                .is_some_and(|receipt| {
                    receipt.id == id && receipt.stamp.0 == phase && receipt.request_digest == digest
                })
            {
                return Ok(());
            }
            self.check_room(site, conn, revision)?;
            self.check_cells(site, phase, &patch)?;
            let journal = lock_unpoison(&self.transactions);
            match (phase, journal.entries.get(&(site, id))) {
                (CellShiftPhase::Forward, None) => {}
                (CellShiftPhase::Undo, Some((original, (previous, ..))))
                    if *original == digest && *previous != CellShiftPhase::Undo => {}
                (CellShiftPhase::Redo, Some((original, (CellShiftPhase::Undo, ..))))
                    if *original == digest => {}
                _ => return Err("该协作历史步骤已处理或与宿主记录不一致".into()),
            }
            let seq = lock_unpoison(&self.wm).seq;
            self.events
                .send(NetEvent::CheckCellShift {
                    site,
                    id,
                    phase,
                    patch: patch.clone(),
                    reply: tx,
                })
                .map_err(|_| "宿主已关闭".to_string())?;
            seq
        };
        let canonical = rx
            .recv_timeout(Duration::from_secs(12))
            .map_err(|_| "宿主未能及时核对工作簿，请重试".to_string())??;
        let canonical_digest = fingerprint(&canonical)?;
        if !canonical.wire_valid()
            || (phase != CellShiftPhase::Forward && canonical_digest != digest)
        {
            return Err("宿主历史与操作不匹配".into());
        }
        let _order = lock_unpoison(&self.order);
        self.check_room(site, conn, revision)?;
        self.check_cells(site, phase, &canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            return Err("核对期间工作簿已有新编辑，请重新执行".into());
        }
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts + canonical.cells.len() as u64 > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        self.record_paste_cells(&mut wm, site, first_ts, &canonical.cells, phase);
        let forward = phase != CellShiftPhase::Undo;
        let sheet = canonical.target_sheet();
        let mut comments = lock_unpoison(&self.threads);
        for change in &canonical.threads {
            let key = (sheet, change.row, change.col);
            comments.remove(&key);
            if let Some(tc) = if forward {
                &change.after
            } else {
                &change.before
            } {
                comments.insert(key, HostComment::Thread(tc.clone()));
            }
        }
        for change in &canonical.notes {
            let key = (sheet, change.row, change.col);
            if !matches!(comments.get(&key), Some(HostComment::Thread(_))) {
                if let Some(note) = if forward {
                    &change.after
                } else {
                    &change.before
                } {
                    comments.insert(key, HostComment::Note(note.clone()));
                } else {
                    comments.remove(&key);
                }
            }
        }
        drop(comments);
        let mut merges = lock_unpoison(&self.merges);
        for m in &canonical.merges {
            let (old, new) = if forward {
                (m.before, m.after)
            } else {
                (m.after, m.before)
            };
            for (rect, on) in old
                .into_iter()
                .map(|m| (m, false))
                .chain(new.into_iter().map(|m| (m, true)))
            {
                merges.push_back((sheet, rect.0, rect.1, rect.2, rect.3, on));
                wm.record_merge(sheet, rect, on);
            }
        }
        let evicted_merges = maybe_compact_delta_merges(&mut merges);
        drop(merges);
        if evicted_merges {
            lock_unpoison(&self.base_hash).clear();
        }
        let last_ts = (!canonical.cells.is_empty())
            .then(|| first_ts.saturating_add(canonical.cells.len() as u64 - 1));
        if let Some(ack_ts) = last_ts {
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_insert(0);
            if ack_ts > *entry {
                *entry = ack_ts;
            }
        }
        let seq = wm.bump();
        let mut journal = lock_unpoison(&self.transactions);
        journal.record_entry((site, id), canonical_digest, (phase, first_ts, seq));
        journal.seq = seq;
        journal.coord_ack_seq = seq;
        journal.record_latest(
            site,
            CommittedShift {
                id,
                stamp: (phase, first_ts, seq),
                request_digest: digest,
                payload: CommittedPayload::CellShift(canonical.clone()),
                departed_at: None,
            },
            std::time::Instant::now(),
        );
        drop(journal);
        drop(wm);
        let msg = Msg::CellShiftCommitted {
            site,
            id,
            phase,
            first_ts,
            seq,
            patch: canonical.clone(),
        };
        queue_room_change(&self.cmd, &self.roster, None, RoomChange::Message(msg));
        let _ = self.events.send(NetEvent::CellShiftCommitted {
            site,
            id,
            phase,
            first_ts,
            seq,
            patch: canonical,
            snapshot: false,
        });
        if let Some(ack_ts) = last_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ack_ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok(())
    }

    fn record_paste_cells(
        &self,
        wm: &mut HostWatermark,
        site: u32,
        first_ts: u64,
        cells: &[sheetcore::cell_shift_patch::ShiftCell],
        phase: CellShiftPhase,
    ) {
        let ops = paste_cell_ops(site, first_ts, cells, phase);
        wm.record_ops(ops.iter());
        update_host_shared_ops(
            &self.state,
            &self.delta,
            &self.formula_keys,
            &self.clock,
            ops.into_iter().map(Arc::new),
        );
        self.clock.fetch_max(first_ts, Ordering::AcqRel);
        let forward = phase != CellShiftPhase::Undo;
        let mut by_sheet = BTreeMap::new();
        let mut cleared = Vec::new();
        for c in cells {
            if c.before_style != c.after_style {
                let st = if forward {
                    &c.after_style
                } else {
                    &c.before_style
                };
                if st.is_none() {
                    cleared.push((c.sheet, c.row, c.col));
                }
                by_sheet.entry(c.sheet).or_insert_with(Vec::new).push((
                    c.row,
                    c.col,
                    st.clone()
                        .unwrap_or_else(sheetcore::style::CellStyle::default_dark),
                ));
            }
        }
        for (sheet, items) in by_sheet {
            update_host_styles(&self.styles, &self.delta_styles, sheet, &items);
            wm.record_styles(sheet, &items);
        }
        // The delta retains the clear marker for snapshot projections. The live table
        // omits cleared styles to preserve row/column inheritance on authoritative repair.
        if !cleared.is_empty() {
            let mut styles = lock_unpoison(&self.styles);
            let values = Arc::make_mut(&mut styles);
            for key in cleared {
                values.remove_cow(&key);
            }
        }
    }

    pub(super) fn validate_and_commit_room_tx(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<RoomTxPatch>,
        conn: Option<u64>,
    ) -> Result<(), String> {
        if id == 0 || !patch.wire_valid() {
            return Err("无效的协作事务操作".into());
        }
        if matches!(*patch, RoomTxPatch::CellShift(_)) {
            return Err("局部单元格插删请使用标准位移通道".into());
        }
        let requires_full_overlay = matches!(
            *patch,
            RoomTxPatch::AxisPermute(_)
                | RoomTxPatch::SheetTab(_)
                | RoomTxPatch::Table(_)
                | RoomTxPatch::DeleteRowIntervals(_)
                | RoomTxPatch::AxisStructural(_)
                | RoomTxPatch::Subtotal(_)
        );
        let digest = fingerprint_room_tx(&patch)?;
        let (tx, rx) = channel();
        let observed = {
            let _order = lock_unpoison(&self.order);
            if lock_unpoison(&self.transactions)
                .latest
                .get(&site)
                .is_some_and(|receipt| {
                    receipt.id == id
                        && receipt.stamp.0 == phase
                        && receipt.request_digest == digest
                        && matches!(receipt.payload, CommittedPayload::RoomTx(_))
                })
            {
                return Ok(());
            }
            self.check_room_tx(site, conn, revision, requires_full_overlay, &patch)?;
            self.check_room_tx_locks(site, phase, &patch)?;
            let journal = lock_unpoison(&self.transactions);
            match (phase, journal.entries.get(&(site, id))) {
                (CellShiftPhase::Forward, None) => {}
                (CellShiftPhase::Undo, Some((original, (previous, ..))))
                    if *original == digest && *previous != CellShiftPhase::Undo => {}
                (CellShiftPhase::Redo, Some((original, (CellShiftPhase::Undo, ..))))
                    if *original == digest => {}
                _ => return Err("该协作历史步骤已处理或与宿主记录不一致".into()),
            }
            let seq = lock_unpoison(&self.wm).seq;
            self.events
                .send(NetEvent::CheckRoomTx {
                    site,
                    phase,
                    patch: patch.clone(),
                    reply: tx,
                })
                .map_err(|_| "宿主已关闭".to_string())?;
            seq
        };
        let canonical = rx
            .recv_timeout(Duration::from_secs(12))
            .map_err(|_| "宿主未能及时核对工作簿，请重试".to_string())??;
        let canonical_digest = fingerprint_room_tx(&canonical)?;
        if !canonical.wire_valid()
            || (phase != CellShiftPhase::Forward && canonical_digest != digest)
        {
            return Err("宿主历史与操作不匹配".into());
        }
        let canonical_requires_full_overlay = matches!(
            *canonical,
            RoomTxPatch::AxisPermute(_)
                | RoomTxPatch::SheetTab(_)
                | RoomTxPatch::Table(_)
                | RoomTxPatch::DeleteRowIntervals(_)
                | RoomTxPatch::AxisStructural(_)
                | RoomTxPatch::Subtotal(_)
        );
        let _order = lock_unpoison(&self.order);
        self.check_room_tx(site, conn, revision, canonical_requires_full_overlay, &canonical)?;
        self.check_room_tx_locks(site, phase, &canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            return Err("核对期间工作簿已有新编辑，请重新执行".into());
        }
        let forward = phase != CellShiftPhase::Undo;
        let mut first_ts = 0;
        let (seq, advances_coord_ack) = match &*canonical {
            RoomTxPatch::ConditionalPaste(p) => {
                first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                if first_ts + p.cells.len() as u64 > sheetcore::sync::MAX_LOGICAL_TS {
                    return Err("协作时钟超出范围".into());
                }
                self.record_paste_cells(&mut wm, site, first_ts, &p.cells, phase);
                for s in &p.sheets {
                    let mut comments = lock_unpoison(&self.threads);
                    for change in &s.threads {
                        let key = (s.sheet, change.row, change.col);
                        comments.remove(&key);
                        if let Some(thread) = if forward {
                            &change.after
                        } else {
                            &change.before
                        } {
                            comments.insert(key, HostComment::Thread(thread.clone()));
                        }
                    }
                    for change in &s.notes {
                        let key = (s.sheet, change.row, change.col);
                        if !matches!(comments.get(&key), Some(HostComment::Thread(_))) {
                            if let Some(note) = if forward {
                                &change.after
                            } else {
                                &change.before
                            } {
                                comments.insert(key, HostComment::Note(note.clone()));
                            } else {
                                comments.remove(&key);
                            }
                        }
                    }
                    drop(comments);
                    if let Some((old, new)) = &s.merges {
                        let (old, new) = if forward { (old, new) } else { (new, old) };
                        let before: BTreeSet<_> = old.iter().copied().collect();
                        let after: BTreeSet<_> = new.iter().copied().collect();
                        let mut merges = lock_unpoison(&self.merges);
                        for (rect, on) in before
                            .difference(&after)
                            .map(|r| (r, false))
                            .chain(after.difference(&before).map(|r| (r, true)))
                        {
                            merges.push_back((s.sheet, rect.0, rect.1, rect.2, rect.3, on));
                            wm.record_merge(s.sheet, *rect, on);
                        }
                        let evicted_merges = maybe_compact_delta_merges(&mut merges);
                        drop(merges);
                        if evicted_merges {
                            lock_unpoison(&self.base_hash).clear();
                        }
                    }
                    if !s.widths.is_empty() {
                        wm.record_sheet_meta(
                            s.sheet,
                            sheetcore::sync::SheetMetaKind::ColWidths(
                                s.widths
                                    .iter()
                                    .map(|(c, a, b)| (*c, if forward { *b } else { *a }))
                                    .collect(),
                            ),
                        );
                    }
                }
                (wm.bump(), false)
            }
            RoomTxPatch::DefinedNames(_) => (wm.bump(), false),
            RoomTxPatch::AxisPermute(ap) => {
                let (axis, eff_from, eff_n, eff_at) = ap.effective_move(forward);
                let names = lock_unpoison(&self.sheet_names).clone();
                permute_state(
                    &self.baseline,
                    &self.formula_keys,
                    &self.state,
                    &self.delta,
                    &self.base_hash,
                    &self.styles,
                    &self.delta_styles,
                    &self.locks,
                    &self.cursors,
                    &self.threads,
                    &self.merges,
                    &names,
                    ap.sheet,
                    axis,
                    eff_from,
                    eff_n,
                    eff_at,
                );
                let seq = wm.permute_axis(ap.sheet, axis, eff_from, eff_n, eff_at);
                (seq, true)
            }
            RoomTxPatch::CellShift(_) => {
                return Err("局部单元格插删请使用标准位移通道".into());
            }
            RoomTxPatch::SheetTab(st) => {
                let op_count = if forward { st.cell_op_count() } else { 0 };
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                }
                let seq = self.record_sheet_tab_patch_state(&mut wm, site, first_ts, st, forward);
                (seq, st.changes_sheet_topology())
            }
            RoomTxPatch::CanvasObjects(co) => {
                let op_count = co.cell_op_count_for_phase(forward);
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                    if let Some(op) = co.embed_cell_op(forward, site, first_ts) {
                        wm.record_ops(std::iter::once(&op));
                        update_host_shared_ops(
                            &self.state,
                            &self.delta,
                            &self.formula_keys,
                            &self.clock,
                            std::iter::once(Arc::new(op)),
                        );
                        self.clock.fetch_max(first_ts, Ordering::AcqRel);
                    }
                }
                (wm.bump(), false)
            }
            RoomTxPatch::Table(tp) => {
                let op_count = tp.cell_op_count_for_phase(forward);
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                    self.record_paste_cells(&mut wm, site, first_ts, tp.cells(), phase);
                }
                (wm.bump(), false)
            }
            RoomTxPatch::DeleteRowIntervals(dr) => {
                let names = lock_unpoison(&self.sheet_names).clone();
                let steps_rev = dr.structural_steps_rev();
                for op in &steps_rev {
                    shift_state(
                        &self.baseline,
                        &self.formula_keys,
                        &self.state,
                        &self.delta,
                        &self.base_hash,
                        &self.styles,
                        &self.delta_styles,
                        &self.locks,
                        &self.cursors,
                        &names,
                        dr.sheet(),
                        op,
                    );
                    shift_delta_merges(&self.merges, dr.sheet(), op);
                    shift_host_threads(&self.threads, dr.sheet(), op);
                }
                let seq = wm.shift_delete_row_intervals(dr.sheet(), &steps_rev);
                (seq, true)
            }
            RoomTxPatch::AxisStructural(ap) => {
                let op_count = ap.cell_op_count_for_phase(forward);
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                }
                let steps = [ap.effective_structural(forward)];
                let ops = if op_count > 0 {
                    ap.cell_ops(site, first_ts, phase)
                } else {
                    Vec::new()
                };
                let styles = ap.style_changes(forward);
                let axis_styles = ap.axis_style_changes(forward);
                let merges = ap.merge_changes(forward);
                let comments = ap.comment_changes(forward);
                let seq = self.record_reversible_structural_state(
                    &mut wm,
                    ap.sheet(),
                    &steps,
                    ops,
                    styles,
                    axis_styles,
                    merges,
                    comments,
                );
                (seq, true)
            }
            RoomTxPatch::Subtotal(sp) => {
                let op_count = sp.cell_op_count_for_phase(forward);
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                }
                let steps = sp.structural_steps_for_phase(forward);
                let ops = if op_count > 0 {
                    sp.cell_ops(site, first_ts, phase)
                } else {
                    Vec::new()
                };
                let styles = sp.style_changes(forward);
                let axis_styles = sp.axis_style_changes(forward);
                let merges = sp.merge_changes(forward);
                let comments = sp.comment_changes(forward);
                let seq = self.record_reversible_structural_state(
                    &mut wm,
                    sp.sheet(),
                    &steps,
                    ops,
                    styles,
                    axis_styles,
                    merges,
                    comments,
                );
                (seq, true)
            }
        };
        let accepted_ts = canonical
            .cell_op_count_for_phase(forward)
            .checked_sub(1)
            .map(|last| first_ts + last as u64);
        if let Some(ts) = accepted_ts {
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_default();
            *entry = (*entry).max(ts);
        }
        let mut journal = lock_unpoison(&self.transactions);
        journal.record_entry((site, id), canonical_digest, (phase, first_ts, seq));
        journal.seq = seq;
        journal.used_room_tx = true;
        journal.used_table_image_sync |= canonical.needs_table_image_sync();
        journal.used_validation_sync |= canonical.needs_validation_sync();
        journal.used_reorder_tx |= canonical.needs_record_move_sync();
        journal.used_dynamic_array_tx |= canonical.needs_dynamic_array_sync();
        journal.used_conditional_paste |= matches!(*canonical, RoomTxPatch::ConditionalPaste(_));
        journal.used_sheet_tab_tx |= matches!(*canonical, RoomTxPatch::SheetTab(_));
        journal.used_canvas_object_tx |= matches!(*canonical, RoomTxPatch::CanvasObjects(_));
        journal.used_table_tx |= matches!(*canonical, RoomTxPatch::Table(_));
        journal.used_delete_row_intervals_tx |=
            matches!(*canonical, RoomTxPatch::DeleteRowIntervals(_));
        journal.used_axis_structural_tx |= matches!(*canonical, RoomTxPatch::AxisStructural(_));
        journal.used_subtotal_tx |= matches!(*canonical, RoomTxPatch::Subtotal(_));
        if canonical_requires_full_overlay {
            journal.used_full_overlay_tx = true;
        }
        if advances_coord_ack {
            journal.coord_ack_seq = seq;
        }
        journal.record_latest(
            site,
            CommittedShift {
                id,
                stamp: (phase, first_ts, seq),
                request_digest: digest,
                payload: CommittedPayload::RoomTx(canonical.clone()),
                departed_at: None,
            },
            std::time::Instant::now(),
        );
        drop(journal);
        drop(wm);
        let msg = Msg::RoomTxCommitted {
            site,
            id,
            phase,
            first_ts,
            seq,
            patch: canonical.clone(),
        };
        queue_room_change(&self.cmd, &self.roster, None, RoomChange::Message(msg));
        let _ = self.events.send(NetEvent::RoomTxCommitted {
            site,
            id,
            phase,
            seq,
            first_ts,
            patch: canonical,
            snapshot: false,
        });
        if let Some(ts) = accepted_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_reversible_structural_state(
        &self,
        wm: &mut HostWatermark,
        sheet: usize,
        steps: &[sheetcore::structural::Structural],
        ops: Vec<Op>,
        style_changes: Vec<(usize, u32, u32, Option<sheetcore::style::CellStyle>)>,
        axis_styles: Option<AxisStylePatch>,
        merge_changes: Vec<(usize, u32, u32, u32, u32, bool)>,
        comment_changes: (
            Vec<(usize, u32, u32, Option<sheetcore::notes::Note>)>,
            Vec<(usize, u32, u32, Option<sheetcore::notes::ThreadedComment>)>,
        ),
    ) -> u64 {
        let names = lock_unpoison(&self.sheet_names).clone();
        for op in steps {
            shift_state(
                &self.baseline,
                &self.formula_keys,
                &self.state,
                &self.delta,
                &self.base_hash,
                &self.styles,
                &self.delta_styles,
                &self.locks,
                &self.cursors,
                &names,
                sheet,
                op,
            );
            shift_delta_merges(&self.merges, sheet, op);
            shift_host_threads(&self.threads, sheet, op);
        }
        wm.shift_structural_steps(sheet, steps);

        if !ops.is_empty() {
            wm.record_ops(ops.iter());
            if let Some(last_ts) = ops.iter().map(|o| o.ts).max() {
                self.clock.fetch_max(last_ts, Ordering::AcqRel);
            }
            update_host_shared_ops(
                &self.state,
                &self.delta,
                &self.formula_keys,
                &self.clock,
                ops.into_iter().map(Arc::new),
            );
        }

        if !style_changes.is_empty() {
            let mut by_sheet: BTreeMap<usize, Vec<(u32, u32, sheetcore::style::CellStyle)>> =
                BTreeMap::new();
            let mut cleared: Vec<(usize, u32, u32)> = Vec::new();
            for (sh, r, c, st) in style_changes {
                if let Some(style) = st {
                    by_sheet.entry(sh).or_default().push((r, c, style));
                } else {
                    cleared.push((sh, r, c));
                    by_sheet.entry(sh).or_default().push((
                        r,
                        c,
                        sheetcore::style::CellStyle::default_dark(),
                    ));
                }
            }
            for (sh, items) in by_sheet {
                update_host_styles(&self.styles, &self.delta_styles, sh, &items);
                wm.record_styles(sh, &items);
            }
            if !cleared.is_empty() {
                let mut styles = lock_unpoison(&self.styles);
                let values = Arc::make_mut(&mut styles);
                for key in cleared {
                    values.remove_cow(&key);
                }
            }
        }

        if let Some(ax) = axis_styles {
            wm.record_axis(sheet, &ax);
        }

        if !merge_changes.is_empty() {
            let mut merges = lock_unpoison(&self.merges);
            for (sh, r1, c1, r2, c2, on) in merge_changes {
                merges.push_back((sh, r1, c1, r2, c2, on));
                wm.record_merge(sh, (r1, c1, r2, c2), on);
            }
            let evicted_merges = maybe_compact_delta_merges(&mut merges);
            drop(merges);
            if evicted_merges {
                lock_unpoison(&self.base_hash).clear();
            }
        }

        let (notes, threads) = comment_changes;
        if !notes.is_empty() || !threads.is_empty() {
            let mut comments = lock_unpoison(&self.threads);
            for (sh, r, c, tc) in threads {
                let key = (sh, r, c);
                comments.remove(&key);
                if let Some(thread) = tc {
                    comments.insert(key, HostComment::Thread(thread));
                }
            }
            for (sh, r, c, note) in notes {
                let key = (sh, r, c);
                if !matches!(comments.get(&key), Some(HostComment::Thread(_))) {
                    if let Some(n) = note {
                        comments.insert(key, HostComment::Note(n));
                    } else {
                        comments.remove(&key);
                    }
                }
            }
        }

        wm.finalize_structural_barrier()
    }

    fn record_sheet_tab_patch_state(
        &self,
        wm: &mut HostWatermark,
        site: u32,
        first_ts: u64,
        patch: &sheetcore::tx::SheetTabPatch,
        forward: bool,
    ) -> u64 {
        use sheetcore::sync::{SheetMetaKind, SheetTabSync};
        use sheetcore::tx::SheetTabOp;

        let mut next_ts = first_ts;
        let push_meta = |sheet_idx: usize, kind: SheetMetaKind, wm: &mut HostWatermark| {
            let mut log = lock_unpoison(&self.meta_log);
            push_bounded_meta_log(&mut log, sheet_idx, kind.clone());
            wm.record_sheet_meta(sheet_idx, kind);
        };

        if forward {
            for op in &patch.ops {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        let idx = *index;
                        remap_host_sheets_insert(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            idx,
                            &sheet.name,
                        );
                        wm.remap_sheets_insert(idx, 1);

                        let ops = sheetcore::tx::SheetTabPatch::insert_cell_ops_for_op(
                            site,
                            &mut next_ts,
                            idx,
                            sheet,
                        );
                        if !ops.is_empty() {
                            wm.record_ops(ops.iter());
                            let last_ts = next_ts.saturating_sub(1);
                            update_host_shared_ops(
                                &self.state,
                                &self.delta,
                                &self.formula_keys,
                                &self.clock,
                                ops.into_iter().map(Arc::new),
                            );
                            self.clock.fetch_max(last_ts, Ordering::AcqRel);
                        }

                        let mut style_items = Vec::new();
                        for c in &sheet.cells {
                            if let Some(pidx) = c.style_idx
                                && let Some((st, _)) = sheet.style_palette.get(pidx as usize)
                            {
                                style_items.push((c.row, c.col, st.clone()));
                            }
                        }
                        if !style_items.is_empty() {
                            update_host_styles(&self.styles, &self.delta_styles, idx, &style_items);
                            wm.record_styles(idx, &style_items);
                        }

                        if !sheet.merges.is_empty() {
                            let mut merges = lock_unpoison(&self.merges);
                            for &rect in &sheet.merges {
                                merges.push_back((idx, rect.0, rect.1, rect.2, rect.3, true));
                                wm.record_merge(idx, rect, true);
                            }
                            let evicted_merges = maybe_compact_delta_merges(&mut merges);
                            drop(merges);
                            if evicted_merges {
                                lock_unpoison(&self.base_hash).clear();
                            }
                        }
                        if !sheet.col_widths.is_empty() {
                            push_meta(idx, SheetMetaKind::ColWidths(sheet.col_widths.clone()), wm);
                        }
                        if !sheet.row_heights.is_empty() {
                            push_meta(
                                idx,
                                SheetMetaKind::RowHeights(sheet.row_heights.clone()),
                                wm,
                            );
                        }
                        if let Some(frz) = sheet.freeze {
                            push_meta(idx, SheetMetaKind::Freeze(Some(frz)), wm);
                        }
                        if sheet.hidden || sheet.very_hidden {
                            push_meta(
                                idx,
                                SheetMetaKind::SheetTab(SheetTabSync::Visibility {
                                    name: sheet.name.clone(),
                                    hidden: sheet.hidden,
                                    very_hidden: sheet.very_hidden,
                                }),
                                wm,
                            );
                        }
                        let mut comments = lock_unpoison(&self.threads);
                        for c in &sheet.cells {
                            if let Some(tc) = &c.thread {
                                comments.insert(
                                    (idx, c.row, c.col),
                                    HostComment::Thread(tc.clone()),
                                );
                            } else if let Some(note) = &c.note {
                                comments.insert(
                                    (idx, c.row, c.col),
                                    HostComment::Note(note.clone()),
                                );
                            }
                            if let Some(link) = &c.hyperlink {
                                let target = if link.external {
                                    link.target.clone()
                                } else {
                                    format!("#{}", link.location)
                                };
                                push_meta(
                                    idx,
                                    SheetMetaKind::Hyperlink {
                                        row: c.row,
                                        col: c.col,
                                        target: Some(target),
                                        tooltip: link.tooltip.clone(),
                                    },
                                    wm,
                                );
                            }
                        }
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        remap_host_sheets_rename(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.sheet_names,
                            *index,
                            old_name,
                            new_name,
                        );
                    }
                    SheetTabOp::Delete { index, .. } => {
                        remap_host_sheets_delete_with_formulas(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            *index,
                        );
                        wm.remap_sheets_remove(*index, 1);
                    }
                    SheetTabOp::Move { from, to } => {
                        remap_host_sheets_reorder(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            *from,
                            *to,
                        );
                        wm.remap_sheets_reorder(*from, *to);
                    }
                    SheetTabOp::Duplicate {
                        from,
                        to,
                        new_name,
                        ..
                    } => {
                        remap_host_sheets_duplicate(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            *from,
                            *to,
                            new_name,
                        );
                        wm.remap_sheets_duplicate(*from, *to);
                    }
                    SheetTabOp::Visibility {
                        index,
                        name,
                        after_hidden,
                        after_very_hidden,
                        ..
                    } => {
                        push_meta(
                            *index,
                            SheetMetaKind::SheetTab(SheetTabSync::Visibility {
                                name: name.clone(),
                                hidden: *after_hidden,
                                very_hidden: *after_very_hidden,
                            }),
                            wm,
                        );
                    }
                }
            }
        } else {
            for op in patch.ops.iter().rev() {
                match op {
                    SheetTabOp::Insert { index, .. } => {
                        remap_host_sheets_delete_with_formulas(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            *index,
                        );
                        wm.remap_sheets_remove(*index, 1);
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        remap_host_sheets_rename(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.sheet_names,
                            *index,
                            new_name,
                            old_name,
                        );
                    }
                    SheetTabOp::Move { from, to } => {
                        remap_host_sheets_reorder(
                            &self.baseline,
                            &self.formula_keys,
                            &self.state,
                            &self.delta,
                            &self.base_hash,
                            &self.styles,
                            &self.delta_styles,
                            &self.locks,
                            &self.cursors,
                            &self.threads,
                            &self.merges,
                            &self.meta_log,
                            &self.structs,
                            &self.sheet_names,
                            *to,
                            *from,
                        );
                        wm.remap_sheets_reorder(*to, *from);
                    }
                    SheetTabOp::Visibility {
                        index,
                        name,
                        before_hidden,
                        before_very_hidden,
                        ..
                    } => {
                        push_meta(
                            *index,
                            SheetMetaKind::SheetTab(SheetTabSync::Visibility {
                                name: name.clone(),
                                hidden: *before_hidden,
                                very_hidden: *before_very_hidden,
                            }),
                            wm,
                        );
                    }
                    SheetTabOp::Delete { .. } | SheetTabOp::Duplicate { .. } => {}
                }
            }
        }

        let seq = wm.bump();
        if patch.changes_sheet_topology() {
            wm.log_floor_seq = seq;
            wm.meta_floor_seq = wm.meta_floor_seq.max(seq);
            wm.op_log.clear();
            wm.style_log.clear();
            Arc::make_mut(&mut wm.checkpoints).clear();
        }
        seq
    }

    fn check_pivot_sync_locks(
        &self,
        site: u32,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> Result<(), String> {
        if patch.cells.is_empty() && patch.recompute_targets.is_empty() {
            return Ok(());
        }
        let locks = lock_unpoison(&self.locks);
        let now = self.t0.elapsed().as_millis() as u64;
        for c in &patch.cells {
            let Some(pre_sh) = patch.map_post_sheet_to_pre(c.sheet) else {
                continue;
            };
            if let Some(holder) = locks.holder_other(pre_sh, c.row, c.col, site, now) {
                return Err(format!(
                    "{} 正在编辑 {}，请稍后再操作透视表",
                    holder.name,
                    sheetcore::model::cell_name(c.row, c.col)
                ));
            }
        }
        for t in &patch.recompute_targets {
            if let Some(old_rect) = t.old_rect
                && let Some(pre_sh) = patch.map_post_sheet_to_pre(t.old_sheet)
                && let Some(((r, c), holder)) = locks.conflicts_rect(
                    pre_sh,
                    old_rect.0,
                    old_rect.1,
                    old_rect.2,
                    old_rect.3,
                    site,
                    now,
                )
            {
                return Err(format!(
                    "{} 正在编辑 {}，请稍后再操作透视表",
                    holder.name,
                    sheetcore::model::cell_name(r, c)
                ));
            }
            if let Some(pid) = t.pivot_id
                && let Some(p) = patch.pivots.iter().find(|p| p.id == pid)
                && let Some(pre_sh) = patch.map_post_sheet_to_pre(p.target_sheet)
                && let Some(((r, c), holder)) = locks.conflicts_rect(
                    pre_sh,
                    p.rect.0,
                    p.rect.1,
                    p.rect.2,
                    p.rect.3,
                    site,
                    now,
                )
            {
                return Err(format!(
                    "{} 正在编辑 {}，请稍后再操作透视表",
                    holder.name,
                    sheetcore::model::cell_name(r, c)
                ));
            }
        }
        Ok(())
    }

    fn record_pivot_patch_state(
        &self,
        wm: &mut HostWatermark,
        site: u32,
        first_ts: u64,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> u64 {
        // 1. Apply sheet removals (descending) then insertions (ascending) matching `apply_to_workbook`.
        for &idx in patch.removed_sheets.iter().rev() {
            remap_host_sheets_remove(
                &self.baseline,
                &self.formula_keys,
                &self.state,
                &self.delta,
                &self.base_hash,
                &self.styles,
                &self.delta_styles,
                &self.locks,
                &self.cursors,
                &self.threads,
                &self.merges,
                &self.meta_log,
                &self.structs,
                &self.sheet_names,
                idx,
            );
            wm.remap_sheets_remove(idx, 1);
        }
        for ins in &patch.inserted_sheets {
            remap_host_sheets_insert(
                &self.baseline,
                &self.formula_keys,
                &self.state,
                &self.delta,
                &self.base_hash,
                &self.styles,
                &self.delta_styles,
                &self.locks,
                &self.cursors,
                &self.threads,
                &self.merges,
                &self.meta_log,
                &self.structs,
                &self.sheet_names,
                ins.index,
                &ins.name,
            );
            wm.remap_sheets_insert(ins.index, 1);
        }

        // 2. Record all cell ops (inserted sheets + existing sheet deltas).
        let ops = pivot_sync_ops(site, first_ts, patch);
        if !ops.is_empty() {
            wm.record_ops(ops.iter());
            let last_ts = first_ts.saturating_add(ops.len() as u64 - 1);
            update_host_shared_ops(
                &self.state,
                &self.delta,
                &self.formula_keys,
                &self.clock,
                ops.into_iter().map(Arc::new),
            );
            self.clock.fetch_max(last_ts, Ordering::AcqRel);
        }

        // 3. Record cell styles from inserted sheets and deltas.
        let mut by_sheet: BTreeMap<usize, Vec<(u32, u32, sheetcore::style::CellStyle)>> =
            BTreeMap::new();
        let mut cleared: Vec<(usize, u32, u32)> = Vec::new();
        for ins in &patch.inserted_sheets {
            for c in &ins.cells {
                if let Some(idx) = c.style_idx
                    && let Some((st, _)) = patch.style_palette.get(idx as usize)
                {
                    by_sheet
                        .entry(ins.index)
                        .or_default()
                        .push((c.row, c.col, st.clone()));
                }
            }
        }
        for c in &patch.cells {
            if let Some(idx) = c.style_idx
                && let Some((st, _)) = patch.style_palette.get(idx as usize)
            {
                by_sheet
                    .entry(c.sheet)
                    .or_default()
                    .push((c.row, c.col, st.clone()));
            } else {
                cleared.push((c.sheet, c.row, c.col));
                by_sheet.entry(c.sheet).or_default().push((
                    c.row,
                    c.col,
                    sheetcore::style::CellStyle::default_dark(),
                ));
            }
        }
        for (sheet, items) in by_sheet {
            update_host_styles(&self.styles, &self.delta_styles, sheet, &items);
            wm.record_styles(sheet, &items);
        }
        if !cleared.is_empty() {
            let mut styles = lock_unpoison(&self.styles);
            let values = Arc::make_mut(&mut styles);
            for key in cleared {
                values.remove_cow(&key);
            }
        }

        // 4. Record merges on newly inserted sheets.
        if patch.inserted_sheets.iter().any(|s| !s.merges.is_empty()) {
            let mut merges = lock_unpoison(&self.merges);
            for ins in &patch.inserted_sheets {
                for &rect in &ins.merges {
                    merges.push_back((ins.index, rect.0, rect.1, rect.2, rect.3, true));
                    wm.record_merge(ins.index, rect, true);
                }
            }
            let evicted_merges = maybe_compact_delta_merges(&mut merges);
            drop(merges);
            if evicted_merges {
                lock_unpoison(&self.base_hash).clear();
            }
        }

        // 5. Record column widths (inserted sheets & existing sheets).
        let mut widths_by_sheet: BTreeMap<usize, Vec<(u32, f32)>> = BTreeMap::new();
        for ins in &patch.inserted_sheets {
            for &(lo, hi, w) in &ins.col_spans {
                let count = hi.saturating_sub(lo).saturating_add(1);
                if count <= 256 {
                    let entry = widths_by_sheet.entry(ins.index).or_default();
                    for c in lo..=hi {
                        entry.push((c, w));
                    }
                }
            }
        }
        for &(sh, col, width) in &patch.col_widths {
            widths_by_sheet
                .entry(sh)
                .or_default()
                .push((col, width.unwrap_or(sheetcore::layout::DEFAULT_COL_W)));
        }
        if !widths_by_sheet.is_empty() {
            let mut meta_log = lock_unpoison(&self.meta_log);
            for (sh, items) in widths_by_sheet {
                if items.is_empty() {
                    continue;
                }
                let kind = sheetcore::sync::SheetMetaKind::ColWidths(items);
                push_bounded_meta_log(&mut meta_log, sh, kind.clone());
                wm.record_sheet_meta(sh, kind);
            }
        }

        // 6. Record relocation comments/threads if any.
        if let Some(ref rel) = patch.relocation {
            if !rel.threads.is_empty() || !rel.notes.is_empty() {
                let mut comments = lock_unpoison(&self.threads);
                for (si, r, c, tc) in &rel.threads {
                    let key = (*si, *r, *c);
                    comments.remove(&key);
                    if let Some(thread) = tc {
                        comments.insert(key, HostComment::Thread(thread.clone()));
                    }
                }
                for (si, r, c, note) in &rel.notes {
                    let key = (*si, *r, *c);
                    if !matches!(comments.get(&key), Some(HostComment::Thread(_))) {
                        if let Some(n) = note {
                            comments.insert(key, HostComment::Note(n.clone()));
                        } else {
                            comments.remove(&key);
                        }
                    }
                }
            }
        }

        // 7. Advance watermark & invalidate incremental resume floors when sheets changed.
        let seq = wm.bump();
        if patch.changes_sheets() {
            wm.log_floor_seq = seq;
            wm.meta_floor_seq = wm.meta_floor_seq.max(seq);
            wm.op_log.clear();
            wm.style_log.clear();
            Arc::make_mut(&mut wm.checkpoints).clear();
        }
        seq
    }

    fn broadcast_pivot_sync_to_peers(
        &self,
        site: u32,
        id: u64,
        first_ts: u64,
        seq: u64,
        patch: &Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) {
        let (pivot_peers, legacy_peers) = lock_unpoison(&self.roster).split_pivot_sync_senders(None);
        if !pivot_peers.is_empty() {
            let msg = Msg::PivotSyncCommitted {
                site,
                id,
                first_ts,
                seq,
                patch: patch.clone(),
            };
            let _ = self.cmd.send(Cmd::Deliver(pivot_peers, RoomChange::Message(msg)));
        }
        if !legacy_peers.is_empty() && !patch.changes_sheets() {
            // Graceful degradation for legacy `!pivot_sync` guests: deliver rendered cells, styles, and widths.
            let ops = pivot_sync_ops(site, first_ts, patch);
            if !ops.is_empty() {
                let _ = self.cmd.send(Cmd::Deliver(legacy_peers.clone(), RoomChange::Cells(ops)));
            }
            let mut by_sheet: BTreeMap<usize, Vec<(u32, u32, sheetcore::style::CellStyle)>> =
                BTreeMap::new();
            for c in &patch.cells {
                let st = c
                    .style_idx
                    .and_then(|idx| patch.style_palette.get(idx as usize))
                    .map(|(s, _)| s.clone())
                    .unwrap_or_else(sheetcore::style::CellStyle::default_dark);
                by_sheet.entry(c.sheet).or_default().push((c.row, c.col, st));
            }
            for (sheet, items) in by_sheet {
                for chunk in items.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
                    let msg = Msg::StyleOp {
                        site,
                        sheet,
                        ts: 0,
                        items: chunk.to_vec(),
                    };
                    let _ = self
                        .cmd
                        .send(Cmd::Deliver(legacy_peers.clone(), RoomChange::Message(msg)));
                }
            }
            if !patch.col_widths.is_empty() {
                let mut widths: BTreeMap<usize, Vec<(u32, f32)>> = BTreeMap::new();
                for &(sh, col, w) in &patch.col_widths {
                    widths
                        .entry(sh)
                        .or_default()
                        .push((col, w.unwrap_or(sheetcore::layout::DEFAULT_COL_W)));
                }
                for (sheet, items) in widths {
                    let msg = Msg::SheetMetaOp {
                        site,
                        sheet,
                        ts: 0,
                        kind: sheetcore::sync::SheetMetaKind::ColWidths(items),
                    };
                    let _ = self
                        .cmd
                        .send(Cmd::Deliver(legacy_peers.clone(), RoomChange::Message(msg)));
                }
            }
        }
    }

    /// Synchronous commit path for host-originated pivot operations (already applied to host `Workbook`).
    pub(super) fn commit_host_pivot_sync(
        &self,
        site: u32,
        id: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        fresh_overlay: Option<CellShiftOverlay>,
    ) -> Result<(u64, u64), String> {
        if id == 0 || !patch.wire_valid() {
            return Err("无效的透视表同步操作".into());
        }
        fingerprint_pivot_sync(&patch)?;
        let _order = lock_unpoison(&self.order);
        let revision = lock_unpoison(&self.structs).len();
        let mut wm = lock_unpoison(&self.wm);
        let op_count = patch.cell_op_count();
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        let seq = self.record_pivot_patch_state(&mut wm, site, first_ts, &patch);
        let accepted_ts = op_count
            .checked_sub(1)
            .map(|last| first_ts.saturating_add(last as u64));
        if let Some(ts) = accepted_ts {
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_default();
            *entry = (*entry).max(ts);
        }
        {
            let mut journal = lock_unpoison(&self.transactions);
            journal.seq = seq;
            if patch.changes_sheets() {
                journal.coord_ack_seq = seq;
                // Auto-ack host author so rapid sequential sheet-inserting pivot ops never self-fence.
                journal.acks.insert(site, (0, seq));
            }
        }
        if let Some(ov) = fresh_overlay {
            self.store_seeded_overlay(wm.overlay_rev, wm.save_gen, ov);
        }
        drop(wm);
        self.broadcast_pivot_sync_to_peers(site, id, first_ts, seq, &patch);
        if let Some(ts) = accepted_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok((first_ts, seq))
    }

    /// Guest-originated `PivotSyncRequest` validation & commit path on host.
    pub(super) fn validate_and_commit_pivot_sync(
        &self,
        site: u32,
        id: u64,
        revision: usize,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        conn: Option<u64>,
    ) -> Result<(), String> {
        if id == 0 || !patch.wire_valid() {
            return Err("无效的透视表同步操作".into());
        }
        fingerprint_pivot_sync(&patch)?;
        let (tx, rx) = channel();
        let observed = {
            let _order = lock_unpoison(&self.order);
            let roster = lock_unpoison(&self.roster);
            if conn.is_some_and(|cid| roster.peers.get(&site).is_none_or(|peer| peer.0 != cid)) {
                return Err("协作连接已更换，请重试".into());
            }
            drop(roster);
            if self.needs_ack(site, conn.unwrap_or(0)) {
                return Err("正在同步新的工作表位置，请稍后重试".into());
            }
            if revision != lock_unpoison(&self.structs).len() {
                return Err("工作表结构已变更，已自动同步最新状态".into());
            }
            self.check_pivot_sync_locks(site, &patch)?;
            let seq = lock_unpoison(&self.wm).seq;
            self.events
                .send(NetEvent::CheckPivotSync {
                    site,
                    patch: patch.clone(),
                    reply: tx,
                })
                .map_err(|_| "宿主已关闭".to_string())?;
            seq
        };
        let canonical = rx
            .recv_timeout(Duration::from_secs(12))
            .map_err(|_| "宿主未能及时核对透视表，请重试".to_string())??;
        if !canonical.wire_valid() {
            return Err("宿主核对后的透视表操作无效".into());
        }
        fingerprint_pivot_sync(&canonical)?;
        let _order = lock_unpoison(&self.order);
        {
            let roster = lock_unpoison(&self.roster);
            if conn.is_some_and(|cid| roster.peers.get(&site).is_none_or(|peer| peer.0 != cid)) {
                return Err("协作连接已更换，请重试".into());
            }
        }
        if self.needs_ack(site, conn.unwrap_or(0)) {
            return Err("正在同步新的工作表位置，请稍后重试".into());
        }
        if revision != lock_unpoison(&self.structs).len() {
            return Err("工作表结构已变更，已自动同步最新状态".into());
        }
        self.check_pivot_sync_locks(site, &canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            return Err("核对期间工作簿已有新编辑，已自动同步最新状态".into());
        }
        let op_count = canonical.cell_op_count();
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        let seq = self.record_pivot_patch_state(&mut wm, site, first_ts, &canonical);
        let accepted_ts = op_count
            .checked_sub(1)
            .map(|last| first_ts.saturating_add(last as u64));
        if let Some(ts) = accepted_ts {
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_default();
            *entry = (*entry).max(ts);
        }
        {
            let mut journal = lock_unpoison(&self.transactions);
            journal.seq = seq;
            if canonical.changes_sheets() {
                journal.coord_ack_seq = seq;
                // Auto-ack requesting author so sequential guest pivot ops never self-fence.
                journal.acks.insert(site, (conn.unwrap_or(0), seq));
            }
        }
        drop(wm);
        self.broadcast_pivot_sync_to_peers(site, id, first_ts, seq, &canonical);
        let _ = self.events.send(NetEvent::PivotSyncCommitted {
            site,
            id,
            first_ts,
            seq,
            patch: canonical,
        });
        if let Some(ts) = accepted_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok(())
    }

    /// Synchronize host shadow cell/style state after applying an oversize `recompute_targets` pivot patch.
    pub(super) fn sync_host_recomputed_cells(
        &self,
        ops: Vec<Op>,
        styles: Vec<(usize, u32, u32, Option<sheetcore::style::CellStyle>)>,
        fresh_overlay: Option<CellShiftOverlay>,
    ) {
        let _order = lock_unpoison(&self.order);
        let mut wm = lock_unpoison(&self.wm);
        if !ops.is_empty() {
            wm.record_ops(ops.iter());
            if let Some(max_ts) = ops.iter().map(|o| o.ts).max() {
                self.clock.fetch_max(max_ts, Ordering::AcqRel);
            }
            update_host_shared_ops(
                &self.state,
                &self.delta,
                &self.formula_keys,
                &self.clock,
                ops.into_iter().map(Arc::new),
            );
        }
        let mut by_sheet: BTreeMap<usize, Vec<(u32, u32, sheetcore::style::CellStyle)>> =
            BTreeMap::new();
        let mut cleared = Vec::new();
        for (sh, r, c, st) in styles {
            if let Some(style) = st {
                by_sheet.entry(sh).or_default().push((r, c, style));
            } else {
                cleared.push((sh, r, c));
                by_sheet
                    .entry(sh)
                    .or_default()
                    .push((r, c, sheetcore::style::CellStyle::default_dark()));
            }
        }
        for (sheet, items) in by_sheet {
            update_host_styles(&self.styles, &self.delta_styles, sheet, &items);
            wm.record_styles(sheet, &items);
        }
        if !cleared.is_empty() {
            let mut styles_guard = lock_unpoison(&self.styles);
            let values = Arc::make_mut(&mut styles_guard);
            for key in cleared {
                values.remove_cow(&key);
            }
        }
        wm.bump_overlay_rev();
        let (overlay_rev, save_gen) = (wm.overlay_rev, wm.save_gen);
        if let Some(ov) = fresh_overlay {
            self.store_seeded_overlay(overlay_rev, save_gen, ov);
        }
    }

    pub(super) fn note_sheet_filter_sync(&self) {
        lock_unpoison(&self.transactions).used_sheet_filter_sync = true;
    }

    pub(super) fn note_peer_eq_meta_sync(&self) {
        lock_unpoison(&self.transactions).used_peer_eq_meta_sync = true;
    }

    pub(super) fn capture_intro<'a>(
        &'a self,
        mut order: MutexGuard<'a, ()>,
        site: u32,
        caps: sheetcore::sync::ProtocolCapabilities,
    ) -> Result<(MutexGuard<'a, ()>, ShiftIntro), String> {
        // 最低协议代际检查（Gen >= PROTOCOL_GEN_MIN_SUPPORTED）已在入房握手前统一拦截；
        // 此处仅校验过渡代际（N - 1）成员对当前房间已发生事务的细粒度能力要求。
        for _ in 0..4 {
            let (seq, coord_ack_seq, used_room_tx, used_full_overlay_tx, receipt) = {
                let mut j = lock_unpoison(&self.transactions);
                j.prune_latest_at(std::time::Instant::now(), DEPARTED_SHIFT_RECEIPT_TTL);
                if j.used_table_image_sync && !caps.table_image_sync {
                    return Err("房间已使用表格或单元格图片同步，请升级客户端后加入".into());
                }
                if j.used_validation_sync && !caps.validation_sync {
                    return Err("房间已使用数据验证同步，请升级客户端后加入".into());
                }
                if j.used_dynamic_array_tx && !caps.supports_dynamic_array_tx() {
                    return Err("该房间已同步动态数组声明，请升级客户端后加入".into());
                }
                if j.used_reorder_tx && !caps.supports_full_reorder_tx() {
                    return Err("该房间已执行共享数据重排，请升级客户端后加入".into());
                }
                if j.used_conditional_paste && !caps.supports_conditional_paste_bundle() {
                    return Err("该房间已使用协作条件格式粘贴，请升级客户端后加入".into());
                }
                if j.used_sheet_tab_tx && !caps.supports_sheet_tab_tx() {
                    return Err("该房间已增删、改名或调整工作表，请升级客户端后加入".into());
                }
                if j.used_canvas_object_tx && !caps.supports_canvas_object_tx() {
                    return Err("该房间已编辑形状、图表或图片，请升级客户端后加入".into());
                }
                if j.used_sheet_filter_sync && !caps.supports_sheet_filter_sync() {
                    return Err("该房间已使用工作表筛选同步，请升级客户端后加入".into());
                }
                if j.used_peer_eq_meta_sync && !caps.supports_peer_eq_meta() {
                    return Err("该房间已使用新版工作表元数据或保护同步，请升级客户端后加入".into());
                }
                if j.used_table_tx && !caps.supports_peer_eq_meta() {
                    return Err("该房间已使用新版协作表格同步，请升级客户端后加入".into());
                }
                if j.used_delete_row_intervals_tx && !caps.supports_peer_eq_meta() {
                    return Err("该房间已使用协作批量删行同步，请升级客户端后加入".into());
                }
                if j.used_axis_structural_tx && !caps.supports_peer_eq_meta() {
                    return Err("该房间已使用新版可撤销行列增删同步，请升级客户端后加入".into());
                }
                if j.used_subtotal_tx && !caps.supports_peer_eq_meta() {
                    return Err("该房间已使用协作分类汇总同步，请升级客户端后加入".into());
                }
                let rec = j.latest.get_mut(&site).map(|receipt| {
                    receipt.departed_at = None;
                    let (phase, first_ts, rseq) = receipt.stamp;
                    match &receipt.payload {
                        CommittedPayload::CellShift(patch) => Msg::CellShiftReceipt {
                            site,
                            id: receipt.id,
                            phase,
                            first_ts,
                            seq: rseq,
                            patch: patch.clone(),
                        },
                        CommittedPayload::RoomTx(patch) => Msg::RoomTxReceipt {
                            site,
                            id: receipt.id,
                            phase,
                            first_ts,
                            seq: rseq,
                            patch: patch.clone(),
                        },
                    }
                });
                (
                    j.seq,
                    j.coord_ack_seq,
                    j.used_room_tx,
                    j.used_full_overlay_tx,
                    rec,
                )
            };
            if used_full_overlay_tx && !caps.full_tx_overlay {
                return Err("该房间已执行行列移动并依赖完整元数据快照，请升级客户端后加入".into());
            }
            if used_room_tx && !caps.room_tx {
                return Err("该房间已使用新版协作事务，请升级客户端后加入".into());
            }
            if coord_ack_seq != 0 && !caps.cell_shifts {
                return Err("该房间已使用局部插删，请升级客户端后加入".into());
            }
            let supports_current_overlay = caps.supports_current_overlay();
            let key = self.current_overlay_key(coord_ack_seq);
            let has_app = self.has_app.load(Ordering::Acquire);
            let app_tracks = self.app_tracks_overlay.load(Ordering::Acquire);

            let check_prepared = |prepared: &PreparedOverlayIntro| -> Result<(), String> {
                if !caps.table_image_sync && prepared.has_cell_images {
                    return Err("此工作簿含单元格图片，请升级客户端后加入".into());
                }
                if !supports_current_overlay
                    && let Some(err) = prepared.legacy_v190_err
                {
                    return Err(err.into());
                }
                Ok(())
            };

            if !has_app {
                let cached = lock_unpoison(&self.overlay_cache).cached.clone();
                let seed_fresh = cached.as_ref().is_some_and(|c| c.key == key);
                if seq == 0 || !caps.cell_shifts || seed_fresh {
                    let mut intro = ShiftIntro {
                        overlay: None,
                        receipt,
                    };
                    if let Some(prepared) = cached.as_ref() {
                        check_prepared(prepared)?;
                        if caps.cell_shifts && prepared.key == key {
                            #[cfg(test)]
                            self.overlay_cache_hits.fetch_add(1, Ordering::AcqRel);
                            intro.overlay = Some(prepared.clone());
                        }
                    }
                    return Ok((order, intro));
                }
            } else if app_tracks {
                let cached = lock_unpoison(&self.overlay_cache).cached.clone();
                if let Some(prepared) = cached.filter(|c| c.key == key) {
                    check_prepared(&prepared)?;
                    #[cfg(test)]
                    self.overlay_cache_hits.fetch_add(1, Ordering::AcqRel);
                    if !caps.cell_shifts {
                        return Ok((order, ShiftIntro::default()));
                    }
                    return Ok((
                        order,
                        ShiftIntro {
                            overlay: Some(prepared),
                            receipt,
                        },
                    ));
                }
            }

            // Cache miss (or raw `Net` authority test with `has_app && !app_tracks`):
            // Coalesce concurrent joiners into a single UI-thread capture (single-flight)
            // keyed by `OverlayCacheKey` so plain cell value edits never abort/retry joins.
            enum CaptureRole {
                Leader(Arc<InFlightOverlayCapture>),
                Follower(Arc<InFlightOverlayCapture>),
            }
            let role = {
                let mut cache = lock_unpoison(&self.overlay_cache);
                if let Some(existing) = cache.in_flight.as_ref().filter(|f| f.key == key) {
                    CaptureRole::Follower(existing.clone())
                } else {
                    let flight = InFlightOverlayCapture::new(key);
                    cache.in_flight = Some(flight.clone());
                    CaptureRole::Leader(flight)
                }
            };

            match role {
                CaptureRole::Follower(flight) => {
                    #[cfg(test)]
                    self.overlay_coalesced_waits.fetch_add(1, Ordering::AcqRel);
                    drop(order);
                    let res = flight.wait_timeout(Duration::from_secs(12));
                    order = lock_unpoison(&self.order);
                    let prepared = match res {
                        Ok(p) => p,
                        Err(e) if e == "房间持续更新，请稍后重试" => continue,
                        Err(e) => return Err(e),
                    };
                    let cur_coord_ack_seq = lock_unpoison(&self.transactions).coord_ack_seq;
                    if self.current_overlay_key(cur_coord_ack_seq) == key {
                        check_prepared(&prepared)?;
                        if !caps.cell_shifts {
                            return Ok((order, ShiftIntro::default()));
                        }
                        return Ok((
                            order,
                            ShiftIntro {
                                overlay: Some(prepared),
                                receipt,
                            },
                        ));
                    }
                }
                CaptureRole::Leader(flight) => {
                    struct FlightCleanup<'b> {
                        cache: &'b Mutex<OverlayCacheState>,
                        flight: Arc<InFlightOverlayCapture>,
                        resolved: bool,
                    }
                    impl Drop for FlightCleanup<'_> {
                        fn drop(&mut self) {
                            if !self.resolved {
                                let mut c = lock_unpoison(self.cache);
                                if c.in_flight
                                    .as_ref()
                                    .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
                                {
                                    c.in_flight = None;
                                }
                                self.flight.resolve(Err("无法取得宿主元数据快照，请重试".into()));
                            }
                        }
                    }

                    let mut cleanup = FlightCleanup {
                        cache: &self.overlay_cache,
                        flight: flight.clone(),
                        resolved: false,
                    };
                    let (tx, rx) = channel();
                    #[cfg(test)]
                    self.overlay_capture_requests.fetch_add(1, Ordering::AcqRel);
                    if self.events.send(NetEvent::CaptureCellShiftOverlay(tx)).is_err() {
                        let mut c = lock_unpoison(&self.overlay_cache);
                        if c.in_flight.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                            c.in_flight = None;
                        }
                        drop(c);
                        flight.resolve(Err("宿主已关闭".into()));
                        cleanup.resolved = true;
                        return Err("宿主已关闭".into());
                    }
                    drop(order);
                    let overlay = match rx.recv_timeout(Duration::from_secs(12)) {
                        Ok(ov) => ov,
                        Err(_) => {
                            let mut c = lock_unpoison(&self.overlay_cache);
                            if c.in_flight.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                                c.in_flight = None;
                            }
                            drop(c);
                            let err: String = "无法取得宿主元数据快照，请重试".into();
                            flight.resolve(Err(err.clone()));
                            cleanup.resolved = true;
                            return Err(err);
                        }
                    };
                    let prepared = Arc::new(PreparedOverlayIntro::from_overlay(key, overlay));
                    order = lock_unpoison(&self.order);
                    let cur_coord_ack_seq = lock_unpoison(&self.transactions).coord_ack_seq;
                    let cur_key = self.current_overlay_key(cur_coord_ack_seq);
                    {
                        let mut c = lock_unpoison(&self.overlay_cache);
                        if c.in_flight.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                            c.in_flight = None;
                        }
                        if cur_key == key && self.app_tracks_overlay.load(Ordering::Acquire) {
                            c.cached = Some(prepared.clone());
                        }
                    }
                    flight.resolve(Ok(prepared.clone()));
                    cleanup.resolved = true;
                    if cur_key == key {
                        check_prepared(&prepared)?;
                        if !caps.cell_shifts {
                            return Ok((order, ShiftIntro::default()));
                        }
                        return Ok((
                            order,
                            ShiftIntro {
                                overlay: Some(prepared),
                                receipt,
                            },
                        ));
                    }
                }
            }
        }
        Err("房间持续更新，请稍后重试".into())
    }
}

#[derive(Default)]
pub(super) struct ShiftIntro {
    overlay: Option<Arc<PreparedOverlayIntro>>,
    receipt: Option<Msg>,
}
impl ShiftIntro {
    pub(super) fn send(&self, tx: &std::sync::mpsc::SyncSender<IntroFrame>) -> bool {
        let Some(overlay) = &self.overlay else {
            return true;
        };
        let Some(parts) = overlay.encoded_parts() else {
            return false;
        };
        for frame in parts.iter() {
            if tx.send(IntroFrame::Prepared(Arc::clone(frame))).is_err() {
                return false;
            }
        }
        self.receipt.as_ref().is_none_or(|r| {
            tx.send(IntroFrame::Line(serde_json::to_string(r).unwrap()))
                .is_ok()
        })
    }
}

impl Net {
    pub(crate) fn finish_unconfirmed_axis_structure(&self) {
        if lock_unpoison(&self.shift_pending).is_none()
            && lock_unpoison(&self.room_tx_pending).is_none()
        {
            self.pending_structure.store(false, Ordering::Release);
        }
    }
    pub(crate) fn enable_cell_shift_authority(&self) {
        if let Some(host) = &self.shift_host {
            host.has_app.store(true, Ordering::Release);
        }
    }
    pub(crate) fn sync_app_overlay_state(&self, wb: &sheetcore::Workbook, manual_calc: bool) {
        if let Some(host) = &self.shift_host {
            host.sync_app_overlay_state(wb, manual_calc, false);
        }
    }
    pub(crate) fn note_app_overlay_captured(&self, wb: &sheetcore::Workbook, manual_calc: bool) {
        if let Some(host) = &self.shift_host {
            host.sync_app_overlay_state(wb, manual_calc, true);
        }
    }
    #[cfg(test)]
    pub(crate) fn overlay_cache_metrics_for_test(&self) -> (u64, u64, u64, u64) {
        let Some(host) = &self.shift_host else {
            return (0, 0, 0, 0);
        };
        let enc = lock_unpoison(&host.overlay_cache)
            .cached
            .as_ref()
            .map_or(0, |p| p.encode_calls());
        (
            host.overlay_capture_requests.load(Ordering::Acquire),
            host.overlay_cache_hits.load(Ordering::Acquire),
            host.overlay_coalesced_waits.load(Ordering::Acquire),
            enc,
        )
    }
    pub(super) fn host_shift_pending_ack(&self) -> bool {
        self.shift_host
            .as_ref()
            .is_some_and(|host| host.needs_ack(self.site, 0))
    }
    pub(crate) fn ack_cell_shift(&self, seq: u64) {
        if let Some(host) = &self.shift_host {
            host.ack(self.site, 0, seq);
            return;
        }

        if !self.hosting && self.is_live() && seq != 0 {
            let _ = self.cmd.send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                Msg::CellShiftAck {
                    site: self.site,
                    seq,
                },
            ));
        }
    }
    pub(crate) fn request_cell_shift(
        &self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<CellShiftPatch>,
    ) -> Result<(), String> {
        if !self.is_live() || !self.cell_shift_cap.load(Ordering::Acquire) {
            return Err("协作连接不可用或宿主版本不支持局部插删".into());
        }
        if id == 0 || !patch.wire_valid() {
            return Err("无效的单元格移动操作".into());
        }
        fingerprint(&patch)?;
        if self.pending_structure.swap(true, Ordering::AcqRel) {
            return Err("正在等待宿主确认上一项结构操作".into());
        }
        *lock_unpoison(&self.shift_pending) = Some((id, phase, patch.clone()));
        let revision = self.structure_seen();
        if let Some(host) = self.shift_host.clone() {
            let site = self.site;
            let pending = self.shift_pending.clone();
            spawn_collecting_thread(move || {
                if let Err(reason) =
                    host.validate_and_commit(site, id, phase, revision, patch, None)
                {
                    reject_pending_shift(&host.events, &pending, id, phase, reason);
                }
            });
            return Ok(());
        }
        let msg = Msg::CellShiftRequest {
            site: self.site,
            id,
            phase,
            revision,
            patch,
        };
        if self
            .cmd
            .send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                msg,
            ))
            .is_err()
        {
            self.finish_structure();
            return Err("协作发送队列已关闭".into());
        }
        Ok(())
    }

    pub(crate) fn ack_room_tx(&self, seq: u64) {
        if let Some(host) = &self.shift_host {
            host.ack(self.site, 0, seq);
            return;
        }
        if !self.hosting && self.is_live() && seq != 0 && self.room_tx_cap.load(Ordering::Acquire) {
            let _ = self.cmd.send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                Msg::RoomTxAck {
                    site: self.site,
                    seq,
                },
            ));
        }
    }

    pub(crate) fn request_room_tx(
        &self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
    ) -> Result<(), String> {
        if !self.is_live() || !self.room_tx_cap.load(Ordering::Acquire) {
            return Err("协作连接不可用或宿主版本不支持此协作事务".into());
        }
        if matches!(*patch, RoomTxPatch::AxisPermute(_))
            && !self.full_tx_overlay_cap.load(Ordering::Acquire)
        {
            return Err("协作宿主版本较旧，不支持完整元数据快照，请升级宿主后再移动行或列".into());
        }
        if id == 0 || !patch.wire_valid() {
            return Err("无效的协作事务操作".into());
        }
        if matches!(*patch, RoomTxPatch::ConditionalPaste(_)) && !self.supports_conditional_paste() {
            return Err("协作宿主版本较旧，请升级后再粘贴条件格式".into());
        }
        if patch.needs_table_image_sync() && !self.table_image_sync_cap.load(Ordering::Acquire) {
            return Err("协作宿主版本较旧，请升级后再同步表格和单元格图片".into());
        }
        if patch.needs_validation_sync() && !self.supports_validation_sync() {
            return Err("协作宿主版本较旧，请升级后再同步数据验证".into());
        }
        if matches!(*patch, RoomTxPatch::SheetTab(_)) && !self.supports_sheet_tab_tx() {
            return Err(
                "协作宿主或房间成员版本较旧，请所有成员升级后再增删、改名、移动、复制或隐藏工作表"
                    .into(),
            );
        }
        if matches!(*patch, RoomTxPatch::CanvasObjects(_)) && !self.supports_canvas_object_tx() {
            return Err(
                "协作宿主或房间成员版本较旧，请所有成员升级客户端后再编辑形状、图表或图片".into(),
            );
        }
        if patch.needs_dynamic_array_sync() && !self.supports_dynamic_array_tx() {
            return Err("协作成员版本较旧，无法同步动态数组声明。请所有成员升级后重试".into());
        }
        if patch.needs_peer_eq_gen6() && !self.supports_peer_eq_meta() {
            return Err(format!(
                "协作宿主或房间成员版本较旧，请所有成员升级客户端后再执行{}",
                patch.label()
            ));
        }
        fingerprint_room_tx(&patch)?;
        if self.pending_structure.swap(true, Ordering::AcqRel) {
            return Err("正在等待宿主确认上一项结构操作".into());
        }
        *lock_unpoison(&self.room_tx_pending) = Some((id, phase, patch.clone()));
        let revision = self.structure_seen();
        if let Some(host) = self.shift_host.clone() {
            let site = self.site;
            let pending = self.room_tx_pending.clone();
            spawn_collecting_thread(move || {
                if let Err(reason) =
                    host.validate_and_commit_room_tx(site, id, phase, revision, patch, None)
                {
                    reject_pending_room_tx(&host.events, &pending, id, phase, reason);
                }
            });
            return Ok(());
        }
        let msg = Msg::RoomTxRequest {
            site: self.site,
            id,
            phase,
            revision,
            patch,
        };
        if self
            .cmd
            .send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                msg,
            ))
            .is_err()
        {
            self.finish_structure();
            return Err("协作发送队列已关闭".into());
        }
        Ok(())
    }

    pub(crate) fn commit_host_pivot_sync(
        &self,
        id: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        fresh_overlay: Option<CellShiftOverlay>,
    ) -> Result<(u64, u64), String> {
        let Some(host) = &self.shift_host else {
            return Err("仅宿主可直接提交透视表同步".into());
        };
        host.commit_host_pivot_sync(self.site, id, patch, fresh_overlay)
    }

    pub(crate) fn sync_host_pivot_recompute_cells(
        &self,
        ops: Vec<Op>,
        styles: Vec<(usize, u32, u32, Option<sheetcore::style::CellStyle>)>,
        fresh_overlay: Option<CellShiftOverlay>,
    ) {
        if let Some(host) = &self.shift_host {
            host.sync_host_recomputed_cells(ops, styles, fresh_overlay);
        }
    }

    pub(crate) fn ack_pivot_sync(&self, seq: u64) {
        if let Some(host) = &self.shift_host {
            host.ack(self.site, 0, seq);
            return;
        }
        if !self.hosting && self.is_live() && seq != 0 && self.pivot_sync_cap.load(Ordering::Acquire) {
            let _ = self.cmd.send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                Msg::PivotSyncAck {
                    site: self.site,
                    seq,
                },
            ));
        }
    }

    pub(crate) fn request_pivot_sync(
        &self,
        id: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) -> Result<(), String> {
        if !self.is_live() || !self.pivot_sync_cap.load(Ordering::Acquire) {
            return Err("协作连接不可用或宿主不支持透视表同步".into());
        }
        if id == 0 || !patch.wire_valid() {
            return Err("无效的透视表同步操作".into());
        }
        fingerprint_pivot_sync(&patch)?;
        let revision = self.structure_seen();
        let msg = Msg::PivotSyncRequest {
            site: self.site,
            id,
            revision,
            patch,
        };
        if self
            .cmd
            .send(Cmd::GuestStructure(
                self.connection_generation.load(Ordering::Acquire),
                msg,
            ))
            .is_err()
        {
            return Err("协作发送队列已关闭".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod shift_journal_tests {
    use super::*;

    fn dummy_committed(id: u64, seq: u64) -> CommittedShift {
        let patch = Arc::new(RoomTxPatch::DefinedNames(
            sheetcore::tx::DefinedNamesPatch {
                sheet_names: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
            },
        ));
        CommittedShift {
            id,
            stamp: (CellShiftPhase::Forward, seq, seq),
            request_digest: [id as u8; 32],
            payload: CommittedPayload::RoomTx(patch),
            departed_at: None,
        }
    }

    #[test]
    fn shift_journal_entries_lru_cap_evicts_oldest_and_preserves_refreshed_entries() {
        let mut journal = ShiftJournal::default();
        let cap = 16usize;
        for seq in 1..=(cap as u64) {
            journal.record_entry_with_cap((2, seq), [seq as u8; 32], (CellShiftPhase::Forward, seq, seq), cap);
        }
        assert_eq!(journal.entries.len(), cap);
        // Refresh key (2, 1) with a newer Undo seq so it must survive eviction of older entries.
        journal.record_entry_with_cap((2, 1), [1u8; 32], (CellShiftPhase::Undo, 1, 100), cap);
        for i in 1..=10u64 {
            let seq = 100 + i;
            journal.record_entry_with_cap((3, i), [i as u8; 32], (CellShiftPhase::Forward, seq, seq), cap);
        }
        assert_eq!(journal.entries.len(), cap);
        assert!(journal.entries.contains_key(&(2, 1)), "refreshed entry must survive LRU eviction");
        assert!(!journal.entries.contains_key(&(2, 2)), "oldest unrefreshed entry must be evicted");
        assert!(journal.entries_floor_seq >= 2);
        assert!(journal.entry_order.len() <= cap * 2);
    }

    #[test]
    fn shift_journal_peer_left_evicts_bye_immediately_and_expires_abrupt_departures() {
        let mut journal = ShiftJournal::default();
        let t0 = std::time::Instant::now();
        journal.acks.insert(2, (10, 5));
        journal.acks.insert(3, (11, 5));
        journal.record_latest(2, dummy_committed(1, 5), t0);
        journal.record_latest(3, dummy_committed(2, 6), t0);

        // Graceful Msg::Bye immediately drops the retained receipt payload and stale ack.
        journal.on_peer_left_at(2, 10, true, t0);
        assert!(!journal.latest.contains_key(&2));
        assert!(!journal.acks.contains_key(&2));

        // Abrupt disconnect keeps the receipt for immediate reconnect within TTL...
        journal.on_peer_left_at(3, 11, false, t0);
        assert!(journal.latest.contains_key(&3));
        assert!(journal.latest.get(&3).unwrap().departed_at == Some(t0));
        assert!(!journal.acks.contains_key(&3));

        // ...and prunes it once DEPARTED_SHIFT_RECEIPT_TTL elapses.
        journal.prune_latest_at(t0 + DEPARTED_SHIFT_RECEIPT_TTL, DEPARTED_SHIFT_RECEIPT_TTL);
        assert!(!journal.latest.contains_key(&3));

        // Many abrupt departures within the TTL window stay capped at MAX_DEPARTED_SHIFT_LATEST.
        for idx in 0..(MAX_DEPARTED_SHIFT_LATEST as u32 + 10) {
            let site = 100 + idx;
            let at = t0 + Duration::from_millis(u64::from(idx));
            journal.record_latest(site, dummy_committed(u64::from(site), u64::from(site)), at);
            journal.on_peer_left_at(site, u64::from(site), false, at);
        }
        let departed = journal.latest.values().filter(|e| e.departed_at.is_some()).count();
        assert_eq!(departed, MAX_DEPARTED_SHIFT_LATEST);
        assert!(!journal.latest.contains_key(&100), "oldest departed receipt must be evicted first");
        assert!(journal.latest.contains_key(&(100 + MAX_DEPARTED_SHIFT_LATEST as u32 + 9)));
    }
}
