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

pub(crate) const BAND_DELETE_NEEDS_UPGRADE: &str =
    "房间中有旧版本客户端，请所有成员升级后再一次删除多段单元格";
pub(crate) const CELL_FLOAT_NEEDS_UPGRADE: &str =
    "房间中有旧版本客户端，请改用「提取为浮动图片（保留原格）」，或等所有成员升级后再转换";
pub(crate) const ATOMIC_XLINKS_NEEDS_UPGRADE: &str =
    "需所有协作成员升级后才能一起更新外部链接和引用";
pub(crate) const FILTER_TIME_NEEDS_UPGRADE: &str =
    "当前协作版本不支持时分秒筛选，请所有成员升级后重试";
pub(crate) const EXTENDED_LAYOUT_NEEDS_UPGRADE: &str =
    "当前协作版本不支持多区打印或扩展条件格式，请所有成员升级后重试";
pub(crate) const AXIS_INVERSE_NEEDS_UPGRADE: &str =
    "本次移动需要同时还原引用或对象，请所有成员升级客户端后再试";
pub(crate) const PASTE_ARRAYS_LINKS_NEEDS_UPGRADE: &str =
    "房间中有旧版本客户端，请所有成员升级后再覆盖数组公式、断开外部链接或新增带打印设置的工作表";
pub(crate) const NATIVE_SHIFT_NEEDS_UPGRADE: &str =
    "本次操作涉及单元格图片、手动计算结果或动态数组声明，请所有成员升级客户端后再试";
pub(crate) const PIVOT_DYNAMIC_NEEDS_UPGRADE: &str =
    "透视表操作涉及动态数组公式，请所有协作成员更新客户端后重试";
pub(crate) const MOVED_RULES_NEED_UPGRADE: &str =
    "有条件格式、数据验证或计算列引用了该透视表，请房间所有成员升级后再移动";
const LEGACY_PIVOT_SYNC_NEEDS_UPGRADE: &str =
    "房间中有旧版本客户端，请所有成员升级后再执行增删工作表或超大透视表同步";
/// Another edit landed while the host was checking this one. Nothing was written.
pub(crate) const ROOM_EDIT_RACED: &str = "核对期间工作簿已有新编辑，请重新执行";
const MAX_SHIFT_JOURNAL_ENTRIES: usize = 4_096;
const MAX_SHIFT_JOURNAL_LATEST: usize = 64;
const MAX_DEPARTED_SHIFT_LATEST: usize = 16;
const DEPARTED_SHIFT_RECEIPT_TTL: Duration = Duration::from_secs(120);

enum CommittedPayload {
    CellShift(Arc<CellShiftPatch>),
    RoomTx(Arc<RoomTxPatch>),
}

enum RoomTxCommitOutcome {
    Committed(Option<(u64, u64)>),
    AlreadyCommitted,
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
    /// The unchanged sheet prefix of the most recent duplicate, and its two coordinate epochs.
    copy_prefix: Option<(u64, u64, usize)>,
    /// Latest committed guest-originated `PivotSyncPatch` seq sent to Host UI.
    remote_pivot_seq: u64,
    /// Latest `remote_pivot_seq` confirmed applied to Host UI `self.wb`.
    host_applied_remote_pivot_seq: u64,
    /// Last `(top_undo_id, top_redo_id)` observed after a successful Host pivot commit,
    /// used to disambiguate failed Undo vs failed Redo vs fresh forward push on rollback.
    host_pivot_undo_boundary: (Option<u64>, Option<u64>),
    used_pivot_sheet_or_recompute: bool,
    used_room_tx: bool,
    used_conditional_paste: bool,
    used_reorder_tx: bool,
    used_dynamic_array_tx: bool,
    // Survives undo, departure and receipt eviction. Same lifetime as used_full_overlay_tx.
    min_axis_version: u16,
    used_table_image_sync: bool,
    used_validation_sync: bool,
    used_full_overlay_tx: bool,
    used_sheet_tab_tx: bool,
    used_canvas_object_tx: bool,
    used_chart_filter_sync: bool,
    used_filter_time: bool,
    used_sheet_filter_sync: bool,
    used_peer_eq_meta_sync: bool,
    used_table_tx: bool,
    used_delete_row_intervals_tx: bool,
    used_axis_structural_tx: bool,
    used_subtotal_tx: bool,
    used_band_delete_tx: bool,
    used_paste_arrays_links: bool,
    used_pivot_dynamic: bool,
    used_external_pivot: bool,
    // Not a Hello flag. The maximum generation required by committed document state
    // survives eviction of individual receipts (including an undo of the last image).
    min_content_gen: u16,
    // Independent of the native state requiring a full snapshot.
    min_layout_gen: u16,
    latest: HashMap<u32, CommittedShift>,
    acks: HashMap<u32, (u64, u64)>,
    #[cfg(test)]
    room_tx_json_serializations: u64,
    #[cfg(test)]
    pivot_sync_json_serializations: u64,
    #[cfg(test)]
    pivot_sync_length_checks: u64,
    #[cfg(test)]
    cell_shift_json_serializations: u64,
    #[cfg(test)]
    preencoded_room_deliveries: u64,
}

impl ShiftJournal {
    fn record_layout(&mut self, extended: bool) {
        if extended {
            self.min_layout_gen = self.min_layout_gen.max(sheetcore::sync::PROTOCOL_GEN_EXTENDED_LAYOUT);
        }
    }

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

struct EncodedOverlayParts {
    compact_v8: Arc<[Arc<sheetcore::wire::PreparedPayload>]>,
    legacy_hex: Option<Arc<[Arc<sheetcore::wire::PreparedPayload>]>>,
}

enum PreparedOverlayBody {
    Pending(Box<CellShiftOverlay>),
    Encoded(Option<EncodedOverlayParts>),
}

fn encode_legacy_overlay_part(
    seq: u64,
    index: u32,
    last: bool,
    raw_chunk: &[u8],
) -> Option<Arc<sheetcore::wire::PreparedPayload>> {
    let msg = Msg::CellShiftOverlayPart {
        seq,
        index,
        last,
        data: hex::encode(raw_chunk),
        raw_data: Vec::new(),
    };
    let line = serde_json::to_string(&msg).ok()?;
    Some(sheetcore::wire::prepare_payload(&line, true))
}

/// Asynchronous host-side media digest index completion latch for zero-I/O seeded overlays.
pub(super) struct PendingMediaIndex {
    done: Mutex<Option<BTreeMap<String, sheetcore::pic::MediaDigest>>>,
    cvar: std::sync::Condvar,
}

impl PendingMediaIndex {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(None),
            cvar: std::sync::Condvar::new(),
        })
    }

    pub(super) fn resolve(&self, digests: BTreeMap<String, sheetcore::pic::MediaDigest>) {
        let mut g = lock_unpoison(&self.done);
        if g.is_none() {
            *g = Some(digests);
            self.cvar.notify_all();
        }
    }

    pub(super) fn wait_timeout(
        &self,
        timeout: Duration,
    ) -> Option<BTreeMap<String, sheetcore::pic::MediaDigest>> {
        let deadline = std::time::Instant::now() + timeout;
        let mut g = lock_unpoison(&self.done);
        loop {
            if let Some(digests) = g.as_ref() {
                return Some(digests.clone());
            }
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (next, _) = self
                .cvar
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
    }
}

pub(super) struct PreparedOverlayIntro {
    pub(super) key: OverlayCacheKey,
    portable_native_slots: bool,
    pub(super) has_cell_images: bool,
    min_content_gen: u16,
    min_layout_gen: u16,
    pub(super) has_chart_filters: bool,
    pub(super) has_filter_time: bool,
    pub(super) legacy_v190_err: Option<&'static str>,
    pending_media_index: Option<Arc<PendingMediaIndex>>,
    body: Mutex<PreparedOverlayBody>,
    #[cfg(test)]
    encode_calls: AtomicU64,
    #[cfg(test)]
    legacy_encode_calls: AtomicU64,
}

impl PreparedOverlayIntro {
    pub(super) fn from_overlay(key: OverlayCacheKey, overlay: CellShiftOverlay) -> Self {
        Self::from_overlay_with_media_index(key, overlay, None)
    }

    pub(super) fn from_overlay_with_media_index(
        key: OverlayCacheKey,
        overlay: CellShiftOverlay,
        pending_media_index: Option<Arc<PendingMediaIndex>>,
    ) -> Self {
        let has_cell_images = overlay.has_cell_images();
        let has_chart_filters = overlay.has_chart_filters();
        let min_content_gen = if overlay.has_native_state() {
            sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT
        } else { 0 };
        let legacy_v190_err = overlay.check_legacy_v190_compatibility().err();
        Self {
            key,
            has_cell_images,
            has_chart_filters,
            has_filter_time: overlay.has_filter_time(),
            min_layout_gen: if overlay.has_extended_layout() {
                sheetcore::sync::PROTOCOL_GEN_EXTENDED_LAYOUT
            } else { 0 },
            min_content_gen,
            legacy_v190_err,
            pending_media_index,
            portable_native_slots: overlay.portable_native_slots(),
            body: Mutex::new(PreparedOverlayBody::Pending(Box::new(overlay))),
            #[cfg(test)]
            encode_calls: AtomicU64::new(0),
            #[cfg(test)]
            legacy_encode_calls: AtomicU64::new(0),
        }
    }

    pub(super) fn encoded_parts(
        &self,
        use_compact_v8: bool,
    ) -> Option<Arc<[Arc<sheetcore::wire::PreparedPayload>]>> {
        self.encoded_parts_waiting(use_compact_v8, Duration::from_secs(15))
    }

    pub(super) fn encoded_parts_waiting(
        &self, use_compact_v8: bool, timeout: Duration,
    ) -> Option<Arc<[Arc<sheetcore::wire::PreparedPayload>]>> {
        if !self.portable_native_slots {
            return None;
        }
        loop {
            let mut guard = lock_unpoison(&self.body);
            if let PreparedOverlayBody::Encoded(parts_opt) = &mut *guard {
                let parts = parts_opt.as_mut()?;
                if use_compact_v8 {
                    return Some(Arc::clone(&parts.compact_v8));
                }
                if let Some(legacy) = &parts.legacy_hex {
                    return Some(Arc::clone(legacy));
                }
                #[cfg(test)]
                self.legacy_encode_calls.fetch_add(1, Ordering::AcqRel);
                let mut legacy_frames = Vec::with_capacity(parts.compact_v8.len());
                let mut total_raw_bytes = 0usize;
                for frame in parts.compact_v8.iter() {
                    let raw_compact = frame.decode_compact_bytes()?;
                    let Msg::CellShiftOverlayPart {
                        seq,
                        index,
                        last,
                        raw_data,
                        ..
                    } = sheetcore::sync::decode_msg_compact(&raw_compact)?
                    else {
                        return None;
                    };
                    total_raw_bytes = total_raw_bytes.saturating_add(raw_data.len());
                    legacy_frames.push(encode_legacy_overlay_part(seq, index, last, &raw_data)?);
                }
                if total_raw_bytes >= 256 * 1024 {
                    crate::recalc_sched::collect_current_thread_heap();
                }
                let legacy = Arc::<[Arc<sheetcore::wire::PreparedPayload>]>::from(legacy_frames);
                parts.legacy_hex = Some(Arc::clone(&legacy));
                return Some(legacy);
            }
            let needs_media_wait = match &*guard {
                PreparedOverlayBody::Pending(overlay) => overlay.has_unresolved_media_manifest(),
                PreparedOverlayBody::Encoded(_) => unreachable!(),
            };
            let mut awaited_digests: Option<BTreeMap<String, sheetcore::pic::MediaDigest>> = None;
            if needs_media_wait && let Some(pending_idx) = &self.pending_media_index {
                let pending_idx = Arc::clone(pending_idx);
                // Release `self.body` WITHOUT mutating it so concurrent joiners also wait
                // on `pending_idx` or reuse the encoded cache instead of seeing `Encoded(None)`.
                drop(guard);
                let digests = pending_idx.wait_timeout(timeout);
                guard = lock_unpoison(&self.body);
                if matches!(&*guard, PreparedOverlayBody::Encoded(_)) {
                    drop(guard);
                    continue;
                }
                awaited_digests = digests;
            }
            let timed_out = needs_media_wait && self.pending_media_index.is_some() && awaited_digests.is_none();
            let mut overlay = if timed_out {
                let PreparedOverlayBody::Pending(original) = &*guard else { return None; };
                original.clone()
            } else {
                let previous = std::mem::replace(&mut *guard, PreparedOverlayBody::Encoded(None));
                let PreparedOverlayBody::Pending(original) = previous else { return None; };
                original
            };
            if overlay.has_unresolved_media_manifest() {
                if let Some(digests) = awaited_digests {
                    overlay.hydrate_media_manifest(&digests, true);
                } else {
                    overlay.hydrate_media_manifest(&BTreeMap::new(), true);
                }
            }
            #[cfg(test)]
            self.encode_calls.fetch_add(1, Ordering::AcqRel);
            let encoded = (|| {
                let bytes = serde_json::to_vec(&*overlay).ok()?;
                let byte_len = bytes.len();
                let chunks = bytes.chunks(sheetcore::sync::MAX_COMPACT_OVERLAY_PART_BYTES);
                let parts = chunks.len();
                if parts > 4096 {
                    return None;
                }
                let mut compact_frames = Vec::with_capacity(parts);
                let mut legacy_frames = (!use_compact_v8).then(|| Vec::with_capacity(parts));
                #[cfg(test)]
                if !use_compact_v8 {
                    self.legacy_encode_calls.fetch_add(1, Ordering::AcqRel);
                }
                for (n, buf) in chunks.enumerate() {
                    let index = n as u32;
                    let last = n + 1 == parts;
                    let raw_compact = sheetcore::sync::encode_overlay_part_compact(
                        self.key.coord_ack_seq,
                        index,
                        last,
                        buf,
                    );
                    compact_frames.push(sheetcore::wire::prepare_compact_payload_with_codec(
                        raw_compact,
                        sheetcore::wire::WireCompression::Lz4,
                    ));
                    if let Some(legacy) = legacy_frames.as_mut() {
                        legacy.push(encode_legacy_overlay_part(
                            self.key.coord_ack_seq,
                            index,
                            last,
                            buf,
                        )?);
                    }
                }
                drop(bytes);
                drop(overlay);
                if byte_len >= 256 * 1024 {
                    crate::recalc_sched::collect_current_thread_heap();
                }
                Some(EncodedOverlayParts {
                    compact_v8: Arc::<[Arc<sheetcore::wire::PreparedPayload>]>::from(compact_frames),
                    legacy_hex: legacy_frames
                        .map(Arc::<[Arc<sheetcore::wire::PreparedPayload>]>::from),
                })
            })();
            let result = encoded.as_ref().and_then(|parts| {
                if use_compact_v8 {
                    Some(Arc::clone(&parts.compact_v8))
                } else {
                    parts.legacy_hex.as_ref().map(Arc::clone)
                }
            });
            if !timed_out {
                *guard = PreparedOverlayBody::Encoded(encoded);
            }
            return result;
        }
    }

    #[cfg(test)]
    pub(super) fn encode_calls(&self) -> u64 {
        self.encode_calls.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn legacy_encode_calls(&self) -> u64 {
        self.legacy_encode_calls.load(Ordering::Acquire)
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
    legacy_cached: Option<Arc<PreparedOverlayIntro>>,
    legacy_in_flight: Option<Arc<InFlightOverlayCapture>>,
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

const MAX_FP_COLLECTION_ENTRIES: usize = 4096;

/// Compute a lightweight, zero-cell-scan, zero-allocation hash of every field captured by
/// `CellShiftOverlay::capture(wb)` (excluding `sh.styles.version()`, which is compared in place
/// via `AppOverlayFingerprint::matches`).
///
/// Returns `None` if any variable-sized metadata collection exceeds `MAX_FP_COLLECTION_ENTRIES`
/// (4096) or a literal-only chart series exceeds 4096 points — signaling an uncacheable workbook
/// that safely falls back to single-flight capture so mutations can never be missed.
pub(super) fn workbook_overlay_hash(
    wb: &sheetcore::Workbook,
    manual_calc: bool,
) -> Option<u64> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    if wb.names.len() > MAX_FP_COLLECTION_ENTRIES
        || wb.biff8_row_ops.len() > MAX_FP_COLLECTION_ENTRIES
        || wb.links.len() > MAX_FP_COLLECTION_ENTRIES
        || wb.sources.len() > MAX_FP_COLLECTION_ENTRIES
        || wb.cell_images.len() > MAX_FP_COLLECTION_ENTRIES
        || wb.cell_image_catalog.len() > MAX_FP_COLLECTION_ENTRIES
    {
        return None;
    }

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
    wb.try_shared_disk_digest_for_current_path().hash(&mut h);
    wb.biff8_row_ops.len().hash(&mut h);
    if !wb.biff8_row_ops.is_empty() {
        hash_debug(&mut h, &wb.biff8_row_ops);
    }
    wb.protection_dirty.hash(&mut h);
    wb.file_sharing_dirty.hash(&mut h);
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
    for link in &wb.links {
        link.index.hash(&mut h);
        link.part.hash(&mut h);
        link.target.hash(&mut h);
        link.abs.hash(&mut h);
        link.sheets.hash(&mut h);
        link.defined_names.hash(&mut h);
        link.refreshed.hash(&mut h);
        // ExternalCache is CoW Arc<BTreeMap<...>>: hash Arc pointer + len in O(1) instead
        // of formatting 100k+ cached external cells via Debug::fmt.
        (Arc::as_ptr(&link.cache.0) as usize).hash(&mut h);
        link.cache.0.len().hash(&mut h);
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
    let mut any_lazy_picture = false;
    wb.sheets.len().hash(&mut h);
    for sh in &wb.sheets {
        if sh.row_styles.span_count() > MAX_FP_COLLECTION_ENTRIES
            || sh.col_styles.span_count() > MAX_FP_COLLECTION_ENTRIES
            || sh.notes.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.threads.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.rich.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.rich_vm.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.hyperlinks.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.ignored_errors.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.row_levels.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.col_levels.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.arrays.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.spilled.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.dynamic_formula_declarations().len() > MAX_FP_COLLECTION_ENTRIES
            || sh.spill_shapes.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.cf.blocks.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.dv.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.tables.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.sparklines.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.scenarios.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.protected_ranges.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.charts.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.textboxes.len() > MAX_FP_COLLECTION_ENTRIES
            || sh.pictures.len() > MAX_FP_COLLECTION_ENTRIES
        {
            return None;
        }
        sh.identity.hash(&mut h);
        sh.name.hash(&mut h);
        sh.source_part.hash(&mut h);
        sh.display_style_revision().hash(&mut h);
        sh.coordinate_revision().hash(&mut h);
        sh.formula_revision().hash(&mut h);
        sh.merges.revision().hash(&mut h);
        sh.merges.len().hash(&mut h);
        sh.rows.revision().hash(&mut h);
        sh.auto_row_heights.revision().hash(&mut h);
        sh.cols.revision().hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.hidden_rows_user.revision().hash(&mut h);
        sh.hidden_cols.revision().hash(&mut h);
        sh.styles.len().hash(&mut h);
        sh.row_styles.len().hash(&mut h);
        sh.col_styles.len().hash(&mut h);
        if !sh.row_styles.is_empty() {
            sh.row_styles.spans().hash(&mut h);
        }
        if !sh.col_styles.is_empty() {
            sh.col_styles.spans().hash(&mut h);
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

        // Sparse order-independent metadata maps (already bounded <= 4096 above)
        sh.notes.len().hash(&mut h);
        if !sh.notes.is_empty() {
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
        }
        sh.threads.len().hash(&mut h);
        if !sh.threads.is_empty() {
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
        }
        sh.rich.len().hash(&mut h);
        if !sh.rich.is_empty() {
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
        }
        sh.rich_vm.len().hash(&mut h);
        if !sh.rich_vm.is_empty() {
            let (mut xor, mut sum) = (0u64, 0u64);
            for (k, v) in sh.rich_vm.iter() {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                xor ^= val;
                sum = sum.wrapping_add(val);
            }
            (xor, sum).hash(&mut h);
        }
        sh.hyperlinks.len().hash(&mut h);
        if !sh.hyperlinks.is_empty() {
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
        }
        sh.ignored_errors.len().hash(&mut h);
        if !sh.ignored_errors.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for &k in sh.ignored_errors.iter() {
                let mut eh = DefaultHasher::new();
                k.hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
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

        // Dynamic arrays, spilled coordinates, dynamic formula declarations & spill shapes (bounded <= 4096)
        sh.arrays.len().hash(&mut h);
        if !sh.arrays.is_empty() {
            sh.arrays.hash(&mut h);
        }
        sh.spilled.len().hash(&mut h);
        if !sh.spilled.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for &coord in sh.spilled.iter() {
                let mut eh = DefaultHasher::new();
                coord.hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }
        let dyn_decls = sh.dynamic_formula_declarations();
        dyn_decls.len().hash(&mut h);
        if !dyn_decls.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for &coord in dyn_decls.iter() {
                let mut eh = DefaultHasher::new();
                coord.hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
        }
        sh.spill_shapes.len().hash(&mut h);
        if !sh.spill_shapes.is_empty() {
            let (mut x, mut s) = (0u64, 0u64);
            for (&k, &v) in sh.spill_shapes.iter() {
                let mut eh = DefaultHasher::new();
                (k, v).hash(&mut eh);
                let val = eh.finish();
                x ^= val;
                s = s.wrapping_add(val);
            }
            (x, s).hash(&mut h);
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
            let allows_entries: usize = f.allows.values().map(std::collections::HashSet::len).sum();
            if allows_entries > MAX_FP_COLLECTION_ENTRIES {
                return None;
            }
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

        // Canvas objects: hash chart metadata + refs (and inline literal points ONLY when
        // the corresponding `*_ref` is empty, already bounded <= MAX_FP_COLLECTION_ENTRIES),
        // avoiding full `Chart::content_hash()` scans over 100k ref-backed series points.
        sh.charts.len().hash(&mut h);
        for ch in &sh.charts {
            ch.rotation.hash(&mut h);
            ch.picture_depth.hash(&mut h);
            std::mem::discriminant(&ch.kind).hash(&mut h);
            ch.title.hash(&mut h);
            ch.legend.hash(&mut h);
            ch.anchor.hash(&mut h);
            ch.placement.hash(&mut h);
            ch.lock_aspect.hash(&mut h);
            ch.legend_pos.hash(&mut h);
            ch.part.hash(&mut h);
            ch.drawing.hash(&mut h);
            ch.show_labels.hash(&mut h);
            hash_debug(&mut h, &ch.label_opts);
            ch.radar_style.hash(&mut h);
            ch.axis_x.hash(&mut h);
            ch.axis_y.hash(&mut h);
            ch.y_fmt.hash(&mut h);
            ch.y_min.map(f64::to_bits).hash(&mut h);
            ch.y_max.map(f64::to_bits).hash(&mut h);
            ch.subtitle.hash(&mut h);
            ch.source_range.hash(&mut h);
            ch.pivot_source.hash(&mut h);
            hash_debug(&mut h, &ch.style);
            hash_debug(&mut h, &ch.x_axis);
            hash_debug(&mut h, &ch.y_axis);
            hash_debug(&mut h, &ch.y2_axis);
            hash_debug(&mut h, &ch.ref_lines);
            hash_debug(&mut h, &ch.analytics);
            ch.is_chartex.hash(&mut h);
            if ch.hidden_categories.len() > MAX_FP_COLLECTION_ENTRIES {
                return None;
            }
            ch.hidden_categories.hash(&mut h);
            ch.series_name_mode.code().hash(&mut h);
            ch.cat_name_mode.code().hash(&mut h);
            ch.series.len().hash(&mut h);
            for s in &ch.series {
                if (s.val_ref.is_empty() && s.vals.len() > MAX_FP_COLLECTION_ENTRIES)
                    || (s.cat_ref.is_empty()
                        && (s.cats.len() > MAX_FP_COLLECTION_ENTRIES
                            || s.xv.len() > MAX_FP_COLLECTION_ENTRIES))
                    || (s.size_ref.is_empty() && s.sizes.len() > MAX_FP_COLLECTION_ENTRIES)
                {
                    return None;
                }
                s.name.hash(&mut h);
                s.name_ref.hash(&mut h);
                s.cat_ref.hash(&mut h);
                s.val_ref.hash(&mut h);
                s.size_ref.hash(&mut h);
                if s.cat_ref.is_empty() {
                    s.cats.hash(&mut h);
                    s.xv.len().hash(&mut h);
                    for &v in &s.xv {
                        v.to_bits().hash(&mut h);
                    }
                }
                if s.val_ref.is_empty() {
                    s.vals.len().hash(&mut h);
                    for &v in &s.vals {
                        v.to_bits().hash(&mut h);
                    }
                }
                if s.size_ref.is_empty() {
                    s.sizes.len().hash(&mut h);
                    for &v in &s.sizes {
                        v.to_bits().hash(&mut h);
                    }
                }
                s.color.hash(&mut h);
                s.kind.map(|k| std::mem::discriminant(&k)).hash(&mut h);
                s.secondary.hash(&mut h);
                s.smooth.hash(&mut h);
                s.stepped.hash(&mut h);
                hash_debug(&mut h, &s.marker);
                s.line_width.to_bits().hash(&mut h);
                hash_debug(&mut h, &s.dash);
                s.hidden.hash(&mut h);
                hash_debug(&mut h, &s.trendlines);
                hash_debug(&mut h, &s.error_bars);
                s.point_colors.hash(&mut h);
                s.raw_dpts.hash(&mut h);
                s.raw_dlbls.hash(&mut h);
                s.raw_dlbls_ext.hash(&mut h);
                s.raw_ser_ext.hash(&mut h);
            }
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
            pic.placement.hash(&mut h);
            pic.ext.hash(&mut h);
            pic.name.hash(&mut h);
            pic.rot_deg.to_bits().hash(&mut h);
            pic.flip_h.hash(&mut h);
            pic.flip_v.hash(&mut h);
            for v in pic.crop {
                v.to_bits().hash(&mut h);
            }
            if pic.data.is_none() {
                any_lazy_picture = true;
            }
            pic.data
                .as_ref()
                .map(|b| (Arc::as_ptr(b) as usize, b.len()))
                .hash(&mut h);
        }
    }

    // `CellShiftOverlay::capture` reads lazy `pic.data == None` bytes from `wb.path`.
    any_lazy_picture.hash(&mut h);
    if any_lazy_picture {
        wb.path.hash(&mut h);
    }

    Some(h.finish())
}

/// O(sheets) scalar-only stamp (~20 ns/sheet, zero Debug::fmt, zero pivots_digest, zero
/// chart/filter/link traversal) gating `sync_app_overlay_state` on idle/hover/scroll/paint frames.
fn workbook_fast_sync_stamp(
    wb: &sheetcore::Workbook,
    doc_gen: u64,
    wb_epoch: u64,
    manual_calc: bool,
) -> (u64, u64, bool, u64) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    wb.dirty.hash(&mut h);
    wb.calc_manual.hash(&mut h);
    (wb.date_system as u8).hash(&mut h);
    wb.compatibility_version.hash(&mut h);
    wb.precision_as_displayed.hash(&mut h);
    wb.calc_iterate.hash(&mut h);
    wb.calc_max_iterations.hash(&mut h);
    wb.calc_max_change.to_bits().hash(&mut h);
    wb.coord_epoch().hash(&mut h);
    wb.styles.len().hash(&mut h);
    wb.names.len().hash(&mut h);
    wb.names_dirty.hash(&mut h);
    wb.links.len().hash(&mut h);
    wb.links_removed.hash(&mut h);
    wb.sources.len().hash(&mut h);
    wb.pivots.len().hash(&mut h);
    wb.pivots_removed_parts.len().hash(&mut h);
    wb.pivot_calc_fields.len().hash(&mut h);
    wb.pivot_shifts.len().hash(&mut h);
    wb.cell_images.len().hash(&mut h);
    wb.cell_image_catalog.len().hash(&mut h);
    wb.biff8_source.hash(&mut h);
    wb.try_shared_disk_digest_for_current_path().hash(&mut h);
    wb.biff8_row_ops.len().hash(&mut h);
    wb.protection_dirty.hash(&mut h);
    wb.file_sharing_dirty.hash(&mut h);
    wb.protection.is_some().hash(&mut h);
    wb.file_sharing.is_some().hash(&mut h);
    wb.sheets.len().hash(&mut h);
    for sh in &wb.sheets {
        sh.identity.hash(&mut h);
        sh.display_style_revision().hash(&mut h);
        sh.coordinate_revision().hash(&mut h);
        sh.formula_revision().hash(&mut h);
        sh.merges.revision().hash(&mut h);
        sh.merges.len().hash(&mut h);
        sh.rows.revision().hash(&mut h);
        sh.auto_row_heights.revision().hash(&mut h);
        sh.cols.revision().hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.hidden_rows_user.revision().hash(&mut h);
        sh.hidden_cols.revision().hash(&mut h);
        sh.styles.len().hash(&mut h);
        sh.row_styles.span_count().hash(&mut h);
        sh.col_styles.span_count().hash(&mut h);
        sh.charts.len().hash(&mut h);
        sh.deleted_charts.len().hash(&mut h);
        sh.cf.blocks.len().hash(&mut h);
        sh.dv.len().hash(&mut h);
        sh.tables.len().hash(&mut h);
        sh.filter.is_some().hash(&mut h);
        sh.pictures.len().hash(&mut h);
        sh.textboxes.len().hash(&mut h);
        sh.notes.len().hash(&mut h);
        sh.threads.len().hash(&mut h);
        sh.rich.len().hash(&mut h);
        sh.rich_vm.len().hash(&mut h);
        sh.hyperlinks.len().hash(&mut h);
        sh.ignored_errors.len().hash(&mut h);
        sh.row_levels.len().hash(&mut h);
        sh.col_levels.len().hash(&mut h);
        sh.arrays.len().hash(&mut h);
        sh.spilled.len().hash(&mut h);
        sh.dynamic_formula_declarations().len().hash(&mut h);
        sh.spill_shapes.len().hash(&mut h);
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
    }
    (doc_gen, wb_epoch, manual_calc, h.finish())
}

pub(super) fn workbook_overlay_fingerprint(
    wb: &sheetcore::Workbook,
    manual_calc: bool,
) -> Option<AppOverlayFingerprint> {
    let hash = workbook_overlay_hash(wb, manual_calc)?;
    let style_versions = wb
        .sheets
        .iter()
        .map(|sh| sh.styles.version().clone())
        .collect();
    Some(AppOverlayFingerprint {
        hash,
        style_versions,
    })
}

/// Who wrote each cell last: the edit log first, then the authors its baseline kept.
struct LastWriters {
    cells: Arc<Grid<Op>>,
    base: Option<Arc<sheetcore::sync::BaselineBook>>,
}

impl LastWriters {
    fn get(&self, key: &(usize, u32, u32)) -> Option<u32> {
        match self.cells.get(key) {
            Some(op) => Some(op.site),
            None => self.base.as_ref()?.writers().get(*key),
        }
    }

    fn any_other(&self, sheet: usize, site: u32, inside: impl Fn(u32, u32) -> bool) -> bool {
        self.cells
            .range((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX))
            .any(|(&(_, r, c), op)| op.site != site && inside(r, c))
            || self.base.as_ref().is_some_and(|base| {
                base.writers().any_other(sheet, site, |r, c| {
                    inside(r, c) && self.cells.get(&(sheet, r, c)).is_none()
                })
            })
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
    pub(super) wm_overlay_tag: Arc<AtomicU64>,
    pub(super) cached_overlay_tag: AtomicU64,
    pub(super) has_app: AtomicBool,
    pub(super) app_tracks_overlay: AtomicBool,
    pub(super) app_overlay_uncacheable: AtomicBool,
    pub(super) app_overlay_rev: AtomicU64,
    pub(super) app_overlay_fp: Mutex<Option<AppOverlayFingerprint>>,
    pub(super) app_overlay_sync_stamp: Mutex<Option<(u64, u64, bool, u64)>>,
    #[cfg(test)]
    pub(super) overlay_capture_requests: AtomicU64,
    #[cfg(test)]
    pub(super) overlay_cache_hits: AtomicU64,
    #[cfg(test)]
    pub(super) overlay_coalesced_waits: AtomicU64,
    #[cfg(test)]
    pub(super) overlay_hash_runs: AtomicU64,
    #[cfg(test)]
    pub(super) bg_pivot_sync_json_serializations: Arc<AtomicU64>,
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

/// Zero-allocation streaming SHA-256 writer that aborts as soon as serialized JSON exceeds `limit`.
struct BoundedSha256Writer {
    hasher: Sha256,
    buf: [u8; 4096],
    buf_len: usize,
    written: usize,
    limit: usize,
    overflowed: bool,
}

impl BoundedSha256Writer {
    #[inline]
    fn new(limit: usize) -> Self {
        Self {
            hasher: Sha256::new(),
            buf: [0u8; 4096],
            buf_len: 0,
            written: 0,
            limit,
            overflowed: false,
        }
    }

    #[inline]
    fn flush_buf(&mut self) {
        if self.buf_len > 0 {
            self.hasher.update(&self.buf[..self.buf_len]);
            self.buf_len = 0;
        }
    }

    #[inline]
    fn finish(mut self) -> [u8; 32] {
        self.flush_buf();
        let digest = self.hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

impl std::io::Write for BoundedSha256Writer {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(data.len());
        if next > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wire json limit exceeded",
            ));
        }
        self.written = next;
        if data.len() >= self.buf.len() {
            self.flush_buf();
            self.hasher.update(data);
        } else {
            if self.buf_len + data.len() > self.buf.len() {
                self.flush_buf();
            }
            self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
            self.buf_len += data.len();
        }
        Ok(data.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf();
        Ok(())
    }
}

/// Bounded JSON byte buffer writer enforcing `payload_bytes <= limit` before extending.
struct BoundedBufWriter {
    out: Vec<u8>,
    written: usize,
    limit: usize,
    overflowed: bool,
}

impl BoundedBufWriter {
    #[inline]
    fn new(limit: usize) -> Self {
        Self {
            out: Vec::new(),
            written: 0,
            limit,
            overflowed: false,
        }
    }

    #[inline]
    fn with_prefix(prefix: Vec<u8>, limit: usize) -> Self {
        Self {
            out: prefix,
            written: 0,
            limit,
            overflowed: false,
        }
    }
}

impl std::io::Write for BoundedBufWriter {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(data.len());
        if next > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wire json limit exceeded",
            ));
        }
        self.written = next;
        self.out.extend_from_slice(data);
        Ok(data.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Zero-allocation byte-counting writer that aborts as soon as serialized JSON exceeds `limit`.
struct BoundedCountWriter {
    written: usize,
    limit: usize,
    overflowed: bool,
}

impl BoundedCountWriter {
    #[inline]
    fn new(limit: usize) -> Self {
        Self {
            written: 0,
            limit,
            overflowed: false,
        }
    }
}

impl std::io::Write for BoundedCountWriter {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(data.len());
        if next > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wire json limit exceeded",
            ));
        }
        self.written = next;
        Ok(data.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn check_bounded_json_len<T: serde::Serialize>(
    value: &T,
    limit: usize,
    too_large_msg: &'static str,
) -> Result<usize, String> {
    let mut writer = BoundedCountWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(writer.written),
        Err(_) if writer.overflowed => Err(too_large_msg.into()),
        Err(e) => Err(e.to_string()),
    }
}

fn serialize_bounded_json<T: serde::Serialize>(
    value: &T,
    limit: usize,
    too_large_msg: &'static str,
) -> Result<String, String> {
    let mut writer = BoundedBufWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => String::from_utf8(writer.out).map_err(|e| e.to_string()),
        Err(_) if writer.overflowed => Err(too_large_msg.into()),
        Err(e) => Err(e.to_string()),
    }
}

fn fingerprint_bounded_json<T: serde::Serialize>(
    value: &T,
    limit: usize,
    too_large_msg: &'static str,
) -> Result<[u8; 32], String> {
    let mut writer = BoundedSha256Writer::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(writer.finish()),
        Err(_) if writer.overflowed => Err(too_large_msg.into()),
        Err(e) => Err(e.to_string()),
    }
}

fn serialize_and_hash_bounded_json<T: serde::Serialize>(
    value: &T,
    limit: usize,
    too_large_msg: &'static str,
) -> Result<(String, [u8; 32]), String> {
    let mut writer = BoundedBufWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => {
            let digest = sha256_bytes(&writer.out);
            let json = String::from_utf8(writer.out).map_err(|e| e.to_string())?;
            Ok((json, digest))
        }
        Err(_) if writer.overflowed => Err(too_large_msg.into()),
        Err(e) => Err(e.to_string()),
    }
}

#[inline]
fn phase_wire_str(phase: CellShiftPhase) -> &'static str {
    match phase {
        CellShiftPhase::Forward => "Forward",
        CellShiftPhase::Undo => "Undo",
        CellShiftPhase::Redo => "Redo",
    }
}

/// Encode `Msg::RoomTxRequest` JSON directly in one pass while enforcing total wire line
/// bytes (`prefix + patch + "}"`) `<= limit.min(max_json_frame_bytes_for_tag("RoomTxRequest"))`.
pub(super) fn encode_room_tx_request_line_bounded(
    site: u32,
    id: u64,
    phase: CellShiftPhase,
    revision: usize,
    patch: &RoomTxPatch,
    limit: usize,
) -> Result<String, String> {
    use std::io::Write as _;
    let mut prefix = Vec::with_capacity(128);
    let _ = write!(
        prefix,
        r#"{{"t":"RoomTxRequest","site":{site},"id":{id},"phase":"{}","revision":{revision},"patch":"#,
        phase_wire_str(phase)
    );
    let total_limit =
        limit.min(sheetcore::sync::max_json_frame_bytes_for_tag("RoomTxRequest"));
    let Some(patch_limit) = total_limit.checked_sub(prefix.len().saturating_add(1)) else {
        return Err("协作事务操作超过单条消息上限".into());
    };
    let mut writer = BoundedBufWriter::with_prefix(prefix, patch_limit);
    match serde_json::to_writer(&mut writer, patch) {
        Ok(()) => {
            writer.out.push(b'}');
            String::from_utf8(writer.out).map_err(|e| e.to_string())
        }
        Err(_) if writer.overflowed => Err("协作事务操作超过单条消息上限".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Wrap pre-serialized `RoomTxPatch` JSON into the exact `Msg::RoomTxCommitted` wire line.
pub(super) fn encode_room_tx_committed_line(
    site: u32,
    id: u64,
    phase: CellShiftPhase,
    first_ts: u64,
    seq: u64,
    patch_json: &str,
) -> String {
    use std::fmt::Write as _;
    let mut line = String::with_capacity(patch_json.len().saturating_add(160));
    let _ = write!(
        line,
        r#"{{"t":"RoomTxCommitted","site":{site},"id":{id},"phase":"{}","first_ts":{first_ts},"seq":{seq},"patch":"#,
        phase_wire_str(phase)
    );
    line.push_str(patch_json);
    line.push('}');
    line
}

/// Encode `Msg::CellShiftRequest` JSON directly in one pass while enforcing total wire line
/// bytes (`prefix + patch + "}"`) `<= limit.min(max_json_frame_bytes_for_tag("CellShiftRequest"))`.
pub(super) fn encode_cell_shift_request_line_bounded(
    site: u32,
    id: u64,
    phase: CellShiftPhase,
    revision: usize,
    patch: &CellShiftPatch,
    limit: usize,
) -> Result<String, String> {
    use std::io::Write as _;
    let mut prefix = Vec::with_capacity(128);
    let _ = write!(
        prefix,
        r#"{{"t":"CellShiftRequest","site":{site},"id":{id},"phase":"{}","revision":{revision},"patch":"#,
        phase_wire_str(phase)
    );
    let total_limit =
        limit.min(sheetcore::sync::max_json_frame_bytes_for_tag("CellShiftRequest"));
    let Some(patch_limit) = total_limit.checked_sub(prefix.len().saturating_add(1)) else {
        return Err("局部插删操作超过协作单条消息上限".into());
    };
    let mut writer = BoundedBufWriter::with_prefix(prefix, patch_limit);
    match serde_json::to_writer(&mut writer, patch) {
        Ok(()) => {
            writer.out.push(b'}');
            String::from_utf8(writer.out).map_err(|e| e.to_string())
        }
        Err(_) if writer.overflowed => Err("局部插删操作超过协作单条消息上限".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Wrap pre-serialized `CellShiftPatch` JSON into the exact `Msg::CellShiftCommitted` wire line.
pub(super) fn encode_cell_shift_committed_line(
    site: u32,
    id: u64,
    phase: CellShiftPhase,
    first_ts: u64,
    seq: u64,
    patch_json: &str,
) -> String {
    use std::fmt::Write as _;
    let mut line = String::with_capacity(patch_json.len().saturating_add(160));
    let _ = write!(
        line,
        r#"{{"t":"CellShiftCommitted","site":{site},"id":{id},"phase":"{}","first_ts":{first_ts},"seq":{seq},"patch":"#,
        phase_wire_str(phase)
    );
    line.push_str(patch_json);
    line.push('}');
    line
}

/// Encode `Msg::PivotSyncRequest` JSON directly in one pass while enforcing total wire line
/// bytes (`prefix + patch + "}"`) `<= limit.min(max_json_frame_bytes_for_tag("PivotSyncRequest"))`.
pub(super) fn encode_pivot_sync_request_line_bounded(
    site: u32,
    id: u64,
    revision: usize,
    patch: &sheetcore::pivot_sync::PivotSyncPatch,
    limit: usize,
) -> Result<String, String> {
    use std::io::Write as _;
    let mut prefix = Vec::with_capacity(128);
    let _ = write!(
        prefix,
        r#"{{"t":"PivotSyncRequest","site":{site},"id":{id},"revision":{revision},"patch":"#
    );
    let total_limit =
        limit.min(sheetcore::sync::max_json_frame_bytes_for_tag("PivotSyncRequest"));
    let Some(patch_limit) = total_limit.checked_sub(prefix.len().saturating_add(1)) else {
        return Err("透视表同步操作超过单条消息上限".into());
    };
    let mut writer = BoundedBufWriter::with_prefix(prefix, patch_limit);
    match serde_json::to_writer(&mut writer, patch) {
        Ok(()) => {
            writer.out.push(b'}');
            String::from_utf8(writer.out).map_err(|e| e.to_string())
        }
        Err(_) if writer.overflowed => Err("透视表同步操作超过单条消息上限".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Wrap pre-serialized `PivotSyncPatch` JSON into the exact `Msg::PivotSyncCommitted` wire line.
pub(super) fn encode_pivot_sync_committed_line(
    site: u32,
    id: u64,
    first_ts: u64,
    seq: u64,
    patch_json: &str,
) -> String {
    use std::fmt::Write as _;
    let mut line = String::with_capacity(patch_json.len().saturating_add(160));
    let _ = write!(
        line,
        r#"{{"t":"PivotSyncCommitted","site":{site},"id":{id},"first_ts":{first_ts},"seq":{seq},"patch":"#
    );
    line.push_str(patch_json);
    line.push('}');
    line
}

fn fingerprint(patch: &CellShiftPatch) -> Result<[u8; 32], String> {
    fingerprint_bounded_json(
        patch,
        MAX_PLAIN_LINE - 1024,
        "局部插删操作超过协作单条消息上限",
    )
}

fn serialize_and_hash_cell_shift(patch: &CellShiftPatch) -> Result<(String, [u8; 32]), String> {
    serialize_and_hash_bounded_json(
        patch,
        MAX_PLAIN_LINE - 1024,
        "局部插删操作超过协作单条消息上限",
    )
}

fn fingerprint_room_tx(patch: &RoomTxPatch) -> Result<[u8; 32], String> {
    fingerprint_bounded_json(
        patch,
        MAX_PLAIN_LINE - 1024,
        "协作事务操作超过单条消息上限",
    )
}

fn serialize_and_hash_room_tx(patch: &RoomTxPatch) -> Result<(String, [u8; 32]), String> {
    serialize_and_hash_bounded_json(
        patch,
        MAX_PLAIN_LINE - 1024,
        "协作事务操作超过单条消息上限",
    )
}

#[inline]
fn value_wire_bit_eq(a: &sheetcore::sync::ValueWire, b: &sheetcore::sync::ValueWire) -> bool {
    match (a, b) {
        (sheetcore::sync::ValueWire::Number(x), sheetcore::sync::ValueWire::Number(y)) => {
            x.to_bits() == y.to_bits()
        }
        _ => a == b,
    }
}

#[inline]
fn opt_style_bit_eq(
    a: Option<&sheetcore::style::CellStyle>,
    b: Option<&sheetcore::style::CellStyle>,
) -> bool {
    match (a, b) {
        (Some(sa), Some(sb)) => sa.size.to_bits() == sb.size.to_bits(),
        (None, None) => true,
        _ => false,
    }
}

/// Returns `true` only when `a` and `b` are guaranteed to produce bit-for-bit identical
/// `serde_json` wire bytes (including signed-zero floats), allowing a no-op
/// `ConditionalPastePatch::canonical_forward` clone to reuse the pre-serialized JSON & digest.
fn conditional_paste_wire_identical(
    a: &sheetcore::cell_shift_patch::ConditionalPastePatch,
    b: &sheetcore::cell_shift_patch::ConditionalPastePatch,
) -> bool {
    if a != b {
        return false;
    }
    a.style_palette
        .iter()
        .zip(b.style_palette.iter())
        .all(|((sa, _), (sb, _))| sa.size.to_bits() == sb.size.to_bits())
        && a.cells.iter().zip(b.cells.iter()).all(|(ca, cb)| {
            value_wire_bit_eq(&ca.before.value, &cb.before.value)
                && value_wire_bit_eq(&ca.after.value, &cb.after.value)
                && opt_style_bit_eq(ca.before_style.as_ref(), cb.before_style.as_ref())
                && opt_style_bit_eq(ca.after_style.as_ref(), cb.after_style.as_ref())
        })
        && a.sheets.iter().zip(b.sheets.iter()).all(|(sa, sb)| {
            // Axis palettes can contain floating-point fields. Serialize the
            // canonical replacement separately instead of equating signed zeros.
            !sa.clears_axis_styles() && sa.widths.iter().zip(sb.widths.iter()).all(|(wa, wb)| {
                wa.0 == wb.0 && wa.1.to_bits() == wb.1.to_bits() && wa.2.to_bits() == wb.2.to_bits()
            }) && sa.row_heights.iter().zip(sb.row_heights.iter()).all(|(ha, hb)| {
                ha.1.0.to_bits() == hb.1.0.to_bits() && ha.2.0.to_bits() == hb.2.0.to_bits()
            })
        })
}

/// Returns `true` only when `a` and `b` are guaranteed to produce bit-for-bit identical
/// `serde_json` wire bytes (including signed-zero cell numbers and style sizes), allowing a
/// no-op `CellShiftPatch::canonical_forward` clone to reuse the pre-serialized JSON & digest.
fn cell_shift_wire_identical(a: &CellShiftPatch, b: &CellShiftPatch) -> bool {
    if a != b {
        return false;
    }
    a.style_palette
        .iter()
        .zip(b.style_palette.iter())
        .all(|((sa, _), (sb, _))| sa.size.to_bits() == sb.size.to_bits())
        && a.cells.iter().zip(b.cells.iter()).all(|(ca, cb)| {
            value_wire_bit_eq(&ca.before.value, &cb.before.value)
                && value_wire_bit_eq(&ca.after.value, &cb.after.value)
                && opt_style_bit_eq(ca.before_style.as_ref(), cb.before_style.as_ref())
                && opt_style_bit_eq(ca.after_style.as_ref(), cb.after_style.as_ref())
        })
}

#[inline]
fn pivot_sync_patch_json_limit() -> usize {
    sheetcore::sync::max_json_frame_bytes_for_tag("PivotSyncRequest")
        .min(sheetcore::sync::max_json_frame_bytes_for_tag("PivotSyncCommitted"))
        .min(MAX_PLAIN_LINE)
        .saturating_sub(256)
}

fn check_pivot_sync_wire_len(
    patch: &sheetcore::pivot_sync::PivotSyncPatch,
) -> Result<usize, String> {
    check_bounded_json_len(
        patch,
        pivot_sync_patch_json_limit(),
        "透视表同步操作超过单条消息上限",
    )
}

pub(super) fn serialize_pivot_sync_bounded(
    patch: &sheetcore::pivot_sync::PivotSyncPatch,
) -> Result<String, String> {
    serialize_bounded_json(
        patch,
        pivot_sync_patch_json_limit(),
        "透视表同步操作超过单条消息上限",
    )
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
        self.cached_overlay_tag.store(0, Ordering::Release);
        {
            let mut cache = lock_unpoison(&self.overlay_cache);
            cache.cached = None;
            cache.legacy_cached = None;
            if let Some(flight) = cache.in_flight.take() {
                flight.resolve(Err("宿主已关闭".into()));
            }
            if let Some(flight) = cache.legacy_in_flight.take() {
                flight.resolve(Err("宿主已关闭".into()));
            }
        }
        *lock_unpoison(&self.app_overlay_fp) = None;
        *lock_unpoison(&self.app_overlay_sync_stamp) = None;
        lock_unpoison(&self.transactions).clear_for_drop();
    }

    fn has_live_cached_overlay_fast(&self) -> bool {
        let cached_tag = self.cached_overlay_tag.load(Ordering::Acquire);
        cached_tag != 0 && cached_tag == self.wm_overlay_tag.load(Ordering::Acquire)
    }

    pub(super) fn store_seeded_overlay_with_wb(
        &self,
        overlay_rev: u64,
        save_gen: u64,
        overlay_tag: u64,
        overlay: CellShiftOverlay,
        workbook: &sheetcore::Workbook,
    ) {
        self.store_seeded_overlay_with_media(
            overlay_rev,
            save_gen,
            overlay_tag,
            overlay,
            None,
            None,
            workbook,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn store_seeded_overlay_with_media(
        &self,
        overlay_rev: u64,
        save_gen: u64,
        overlay_tag: u64,
        overlay: CellShiftOverlay,
        pending_media_index: Option<Arc<PendingMediaIndex>>,
        legacy_overlay: Option<CellShiftOverlay>,
        workbook: &sheetcore::Workbook,
    ) {
        let fp = workbook_overlay_fingerprint(workbook, workbook.calc_manual);
        let uncacheable = fp.is_none();
        self.app_overlay_uncacheable
            .store(uncacheable, Ordering::Release);
        *lock_unpoison(&self.app_overlay_fp) = fp;
        *lock_unpoison(&self.app_overlay_sync_stamp) = None;
        if uncacheable {
            self.cached_overlay_tag.store(0, Ordering::Release);
            let mut cache = lock_unpoison(&self.overlay_cache);
            cache.cached = None;
            cache.legacy_cached = None;
            if let Some(flight) = cache.in_flight.take() {
                flight.resolve(Err("房间持续更新，请稍后重试".into()));
            }
            if let Some(flight) = cache.legacy_in_flight.take() {
                flight.resolve(Err("房间持续更新，请稍后重试".into()));
            }
            return;
        }
        let coord_ack_seq = lock_unpoison(&self.transactions).coord_ack_seq;
        let app_overlay_rev = self.app_overlay_rev.load(Ordering::Acquire);
        let key = OverlayCacheKey {
            overlay_rev,
            save_gen,
            app_overlay_rev,
            coord_ack_seq,
        };
        let prepared = Arc::new(PreparedOverlayIntro::from_overlay_with_media_index(
            key,
            overlay,
            pending_media_index,
        ));
        let legacy_prepared = legacy_overlay
            .map(|ov| Arc::new(PreparedOverlayIntro::from_overlay(key, ov)));
        let mut cache = lock_unpoison(&self.overlay_cache);
        cache.cached = Some(prepared);
        cache.legacy_cached = legacy_prepared;
        self.cached_overlay_tag.store(overlay_tag, Ordering::Release);
        if let Some(flight) = cache.in_flight.take() {
            flight.resolve(Err("房间持续更新，请稍后重试".into()));
        }
        if let Some(flight) = cache.legacy_in_flight.take() {
            flight.resolve(Err("房间持续更新，请稍后重试".into()));
        }
    }

    pub(super) fn store_seeded_overlay(
        &self,
        overlay_rev: u64,
        save_gen: u64,
        overlay_tag: u64,
        overlay: CellShiftOverlay,
    ) {
        // Re-baseline `app_overlay_fp` on the next `sync_app_overlay_state` so seeding after
        // a host-applied pivot/recompute commit never self-invalidates the fresh cache.
        *lock_unpoison(&self.app_overlay_fp) = None;
        *lock_unpoison(&self.app_overlay_sync_stamp) = None;
        if self.app_overlay_uncacheable.load(Ordering::Acquire) {
            self.cached_overlay_tag.store(0, Ordering::Release);
            let mut cache = lock_unpoison(&self.overlay_cache);
            cache.cached = None;
            cache.legacy_cached = None;
            if let Some(flight) = cache.in_flight.take() {
                flight.resolve(Err("房间持续更新，请稍后重试".into()));
            }
            if let Some(flight) = cache.legacy_in_flight.take() {
                flight.resolve(Err("房间持续更新，请稍后重试".into()));
            }
            return;
        }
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
        cache.legacy_cached = None;
        self.cached_overlay_tag.store(overlay_tag, Ordering::Release);
        if let Some(flight) = cache.in_flight.take() {
            flight.resolve(Err("房间持续更新，请稍后重试".into()));
        }
        if let Some(flight) = cache.legacy_in_flight.take() {
            flight.resolve(Err("房间持续更新，请稍后重试".into()));
        }
    }

    fn current_overlay_key_and_tag(&self, coord_ack_seq: u64) -> (OverlayCacheKey, u64) {
        let g = lock_unpoison(&self.wm);
        (
            OverlayCacheKey {
                overlay_rev: g.overlay_rev,
                save_gen: g.save_gen,
                app_overlay_rev: self.app_overlay_rev.load(Ordering::Acquire),
                coord_ack_seq,
            },
            g.current_overlay_tag(),
        )
    }

    pub(super) fn sync_app_overlay_state(
        &self,
        wb: &sheetcore::Workbook,
        manual_calc: bool,
        is_capture_point: bool,
    ) {
        self.sync_app_overlay_state_with_stamp(wb, None, manual_calc, is_capture_point);
    }

    pub(super) fn sync_app_overlay_state_with_stamp(
        &self,
        wb: &sheetcore::Workbook,
        stamp_keys: Option<(u64, u64)>,
        manual_calc: bool,
        is_capture_point: bool,
    ) {
        // O(1) lock-free short-circuit: if `app_tracks_overlay` is already armed and the overlay
        // cache is empty or already invalidated by a `Net` broadcast, skip workbook hashing.
        if !is_capture_point
            && self.app_tracks_overlay.load(Ordering::Acquire)
            && !self.has_live_cached_overlay_fast()
        {
            return;
        }
        let stamp = stamp_keys.map(|(doc_gen, wb_epoch)| {
            workbook_fast_sync_stamp(wb, doc_gen, wb_epoch, manual_calc)
        });
        if !is_capture_point
            && let Some(cur_stamp) = stamp
            && self.app_tracks_overlay.load(Ordering::Acquire)
            && *lock_unpoison(&self.app_overlay_sync_stamp) == Some(cur_stamp)
        {
            return;
        }
        #[cfg(test)]
        self.overlay_hash_runs.fetch_add(1, Ordering::AcqRel);
        let Some(hash) = workbook_overlay_hash(wb, manual_calc) else {
            self.app_tracks_overlay.store(true, Ordering::Release);
            self.app_overlay_uncacheable.store(true, Ordering::Release);
            self.cached_overlay_tag.store(0, Ordering::Release);
            *lock_unpoison(&self.app_overlay_fp) = None;
            *lock_unpoison(&self.app_overlay_sync_stamp) = stamp;
            {
                let mut cache = lock_unpoison(&self.overlay_cache);
                cache.cached = None;
                cache.legacy_cached = None;
            }
            if !is_capture_point {
                self.app_overlay_rev.fetch_add(1, Ordering::AcqRel);
            }
            return;
        };
        self.app_overlay_uncacheable.store(false, Ordering::Release);
        let mut prev_guard = lock_unpoison(&self.app_overlay_fp);
        let first_sync = prev_guard.is_none();
        let unchanged = prev_guard.as_ref().is_some_and(|prev| {
            prev.hash == hash
                && prev.style_versions.len() == wb.sheets.len()
                && prev
                    .style_versions
                    .iter()
                    .zip(&wb.sheets)
                    .all(|(pv, sh)| *pv == *sh.styles.version())
        });
        let changed = !first_sync && !unchanged;
        if first_sync || changed {
            let style_versions = wb
                .sheets
                .iter()
                .map(|sh| sh.styles.version().clone())
                .collect();
            *prev_guard = Some(AppOverlayFingerprint {
                hash,
                style_versions,
            });
        }
        drop(prev_guard);
        *lock_unpoison(&self.app_overlay_sync_stamp) = stamp;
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
                    && cache
                        .legacy_cached
                        .as_ref()
                        .is_none_or(|c| c.key.overlay_rev != wm_ov || c.key.save_gen != save_gen)
            };
            if !suppress_bump {
                self.cached_overlay_tag.store(0, Ordering::Release);
                {
                    let mut cache = lock_unpoison(&self.overlay_cache);
                    cache.cached = None;
                    cache.legacy_cached = None;
                }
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

    pub(super) fn position_current(&self, site: u32, conn: u64, sheet: usize) -> bool {
        let journal = lock_unpoison(&self.transactions);
        let current = journal.coord_ack_seq;
        let ack = journal.acks.get(&site);
        current == 0 || ack == Some(&(conn, current)) ||
            journal.copy_prefix.is_some_and(|(previous, next, first)| {
                current == next && sheet < first && (previous == 0 || ack == Some(&(conn, previous)))
            })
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
        let required = patch.required_axis_version();
        if required != 0 && !roster.all_peers_have_cap(|c| c.supports_axis_version(required)) {
            if required >= sheetcore::sync::AXIS_INVERSE_VERSION {
                return Err(AXIS_INVERSE_NEEDS_UPGRADE.into());
            }
            return Err("当前成员版本不支持同步插入边框，请重试行列插入".into());
        }
        if patch.needs_dynamic_array_sync() && !roster.all_peers_have_cap(|c| c.supports_dynamic_array_tx()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再移动动态数组公式".into());
        }
        if patch.needs_peer_eq_gen6() && !roster.all_peers_have_cap(|c| c.supports_peer_eq_meta()) {
            return Err(
                "房间中有旧版本客户端，请所有成员升级后再执行该新版协作操作".into(),
            );
        }
        if patch.needs_band_delete_gen10()
            && !roster.all_peers_have_cap(|c| c.supports_band_delete_tx())
        {
            return Err(BAND_DELETE_NEEDS_UPGRADE.into());
        }
        if patch.needs_atomic_xlinks()
            && !roster.all_peers_have_cap(|c| c.supports_atomic_xlinks())
        {
            return Err(ATOMIC_XLINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_arrays_links_gen13()
            && !roster.all_peers_have_cap(|c| c.supports_paste_arrays_links())
        {
            return Err(PASTE_ARRAYS_LINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_extended_layout() && !roster.all_peers_have_cap(|c| c.supports_extended_layout()) {
            return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
        }
        if patch.needs_native_shift() && !roster.all_peers_have_cap(|c| c.supports_native_shift()) {
            return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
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
        if patch.needs_filter_time() && !roster.supports_filter_time() {
            return Err(FILTER_TIME_NEEDS_UPGRADE.into());
        }
        if patch.needs_chart_filter_sync() && !roster.all_peers_have_cap(|c| c.supports_chart_filter_sync()) {
            return Err(
                "房间中有旧版本客户端，请所有成员升级客户端后再使用或修改图表筛选".into(),
            );
        }
        if patch.needs_cell_float() && !roster.all_peers_have_cap(|c| c.supports_cell_float()) {
            return Err(CELL_FLOAT_NEEDS_UPGRADE.into());
        }
        if patch.needs_table_image_sync() && !roster.all_peers_have_cap(|c| c.supports_table_image_bundle()) {
            return Err("房间中有旧版本客户端，请所有成员升级后再同步表格和单元格图片".into());
        }
        if patch.needs_conditional_axis_styles()
            && !roster.all_peers_have_cap(|c| c.supports_conditional_axis_styles())
        {
            return Err("房间中有旧版客户端，无法在同一笔编辑中清除行列默认格式，请升级后重试".into());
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

    /// Last author of a cell, also when a save has folded its edit into the baseline.
    fn writers(&self) -> LastWriters {
        let base = lock_unpoison(&self.baseline).clone();
        LastWriters { cells: lock_unpoison(&self.state).clone(), base }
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
                let writers = self.writers();
                for c in &p.cells {
                    if locks
                        .holder_other(c.sheet, c.row, c.col, site, now)
                        .is_some()
                    {
                        return Err("关联单元格正由其他成员编辑".into());
                    }
                    // Without an entry nobody has written the cell since the room started, as
                    // after a step from before sharing. Its content is compared separately.
                    if phase != CellShiftPhase::Forward
                        && writers.get(&(c.sheet, c.row, c.col)).is_some_and(|by| by != site)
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
                for g in ap.formula_repairs() {
                    let (r,c) = if phase == CellShiftPhase::Undo {
                        (g.after_row,g.after_col)
                    } else { (g.before_row,g.before_col) };
                    if locks.holder_other(g.sheet,r,c,site,now).is_some() {
                        return Err("引用该区域的单元格正由其他成员编辑".into());
                    }
                }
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
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                let writers = self.writers();
                for (sheet, row, col) in co.cell_coords() {
                    if let Some(holder) = locks.holder_other(sheet, row, col, site, now) {
                        return Err(format!(
                            "{} 正在编辑 {}，无法{}",
                            holder.name,
                            sheetcore::cell_name(row, col),
                            co.label()
                        ));
                    }
                    if phase != CellShiftPhase::Forward
                        && writers.get(&(sheet, row, col)) != Some(site)
                    {
                        return Err("图片所在单元格已由其他成员更改，已保留历史记录".into());
                    }
                }
                Ok(())
            }
            RoomTxPatch::Table(tp) => {
                let forward = phase != CellShiftPhase::Undo;
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
                let writers = self.writers();
                for c in tp.cells() {
                    if locks
                        .holder_other(c.sheet, c.row, c.col, site, now)
                        .is_some()
                    {
                        return Err("关联单元格正由其他成员编辑".into());
                    }
                    if phase != CellShiftPhase::Forward
                        && writers.get(&(c.sheet, c.row, c.col)) != Some(site)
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
                    let writers = self.writers();
                    let sheet = ap.sheet();
                    if writers.any_other(sheet, site, |r, c| ap.in_inserted_slice(sheet, r, c)) {
                        return Err("插入的行列已有其他成员修改，无法撤销，已保留历史记录".into());
                    }
                    for coord in ap.affected_band_cells_for_undo_lww() {
                        if writers.get(&coord).is_some_and(|by| by != site) {
                            return Err(
                                "插入的行列已有其他成员修改，无法撤销，已保留历史记录".into(),
                            );
                        }
                    }
                }
                Ok(())
            }
            RoomTxPatch::DeleteBandRows(bd) => {
                let forward = phase != CellShiftPhase::Undo;
                let locks = lock_unpoison(&self.locks);
                let now = self.t0.elapsed().as_millis() as u64;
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
                    let sheet = sp.sheet();
                    if self.writers().any_other(sheet, site, |r, _| sp.in_inserted_rows(sheet, r)) {
                        return Err("分类汇总行已有其他成员修改，无法撤销，已保留历史记录".into());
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
        if patch.needs_extended_layout()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_extended_layout())
        {
            return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
        }
        if patch.needs_native_shift()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_native_shift())
        {
            return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
        }
        let locks = lock_unpoison(&self.locks);
        let now = self.t0.elapsed().as_millis() as u64;
        let writers = self.writers();
        for c in &patch.cells {
            if locks
                .holder_other(c.sheet, c.row, c.col, site, now)
                .is_some()
            {
                return Err("关联单元格正由其他成员编辑".into());
            }
            if phase != CellShiftPhase::Forward
                && writers.get(&(c.sheet, c.row, c.col)) != Some(site)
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
        self.validate_and_commit_cached(site, id, phase, revision, patch, conn, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_and_commit_cached(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<CellShiftPatch>,
        conn: Option<u64>,
        precomputed: Option<([u8; 32], Option<String>)>,
    ) -> Result<(), String> {
        if id == 0 || (precomputed.is_none() && !patch.wire_valid()) {
            return Err("无效的单元格移动操作".into());
        }
        let (digest, precomputed_json) = match precomputed {
            Some((d, json)) => (d, json),
            None => {
                let has_peers = !lock_unpoison(&self.roster).peers.is_empty();
                if has_peers {
                    let (json, d) = serialize_and_hash_cell_shift(&patch)?;
                    #[cfg(test)]
                    {
                        lock_unpoison(&self.transactions).cell_shift_json_serializations += 1;
                    }
                    (d, Some(json))
                } else {
                    (fingerprint(&patch)?, None)
                }
            }
        };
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
        let same_as_request = Arc::ptr_eq(&canonical, &patch)
            || cell_shift_wire_identical(&canonical, &patch);
        let canonical = if same_as_request { patch } else { canonical };
        let (canonical_digest, canonical_json) = if same_as_request {
            (digest, precomputed_json)
        } else {
            drop(precomputed_json);
            let has_peers = !lock_unpoison(&self.roster).peers.is_empty();
            if has_peers {
                let (json, d) = serialize_and_hash_cell_shift(&canonical)?;
                #[cfg(test)]
                {
                    lock_unpoison(&self.transactions).cell_shift_json_serializations += 1;
                }
                (d, Some(json))
            } else {
                (fingerprint(&canonical)?, None)
            }
        };
        if (!same_as_request && !canonical.wire_valid())
            || (phase != CellShiftPhase::Forward && canonical_digest != digest)
        {
            return Err("宿主历史与操作不匹配".into());
        }
        let _order = self.events.host_commit_order(&self.order)
            .ok_or_else(|| "主持人正在结束共享".to_string())?;
        self.check_room(site, conn, revision)?;
        self.check_cells(site, phase, &canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            return Err(ROOM_EDIT_RACED.into());
        }
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts + canonical.cells.len() as u64 > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        self.record_paste_cells(
            &mut wm,
            site,
            first_ts,
            &canonical.cells,
            &canonical.style_palette,
            phase,
        );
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
        journal.record_layout(canonical.needs_extended_layout());
        if canonical.needs_native_shift() {
            journal.min_content_gen = journal.min_content_gen.max(sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT);
        }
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
        #[cfg(test)]
        if canonical_json.is_some() {
            journal.preencoded_room_deliveries += 1;
        }
        drop(journal);
        drop(wm);
        let room_change = if let Some(patch_json) = canonical_json {
            RoomChange::PreEncodedLine(encode_cell_shift_committed_line(
                site,
                id,
                phase,
                first_ts,
                seq,
                &patch_json,
            ))
        } else {
            RoomChange::Message(Msg::CellShiftCommitted {
                site,
                id,
                phase,
                first_ts,
                seq,
                patch: canonical.clone(),
            })
        };
        queue_room_change(&self.cmd, &self.roster, None, room_change);
        let _ = self.events.send(NetEvent::CellShiftCommitted {
            acked_op_ts: 0,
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
        style_palette: &[sheetcore::cell_shift_patch::ShiftStylePaletteEntry],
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
        // Build a compact palette + `(row, col, pal_idx)` per sheet and call
        // `update_host_palette_styles` so 50k-cell table/paste patches intern each unique
        // `CellStyle` once instead of cloning 50k full styles.
        let mut palette: Vec<sheetcore::style::CellStyle> = Vec::new();
        let mut palette_idx_map: Vec<Option<u16>> = vec![None; style_palette.len()];
        let mut inline_by_hash: HashMap<u64, Vec<u16>> = HashMap::new();
        let mut default_clear_idx: Option<u16> = None;
        let intern_inline = |st: &sheetcore::style::CellStyle,
                                 pal: &mut Vec<sheetcore::style::CellStyle>,
                                 buckets: &mut HashMap<u64, Vec<u16>>|
         -> Option<u16> {
            let h = sheetcore::sync::cell_style_hash(st);
            if let Some(bucket) = buckets.get(&h) {
                for &idx in bucket {
                    if &pal[idx as usize] == st {
                        return Some(idx);
                    }
                }
            }
            let idx = u16::try_from(pal.len()).ok()?;
            pal.push(st.clone());
            buckets.entry(h).or_default().push(idx);
            Some(idx)
        };
        let mut by_sheet: BTreeMap<usize, Vec<(u32, u32, u16)>> = BTreeMap::new();
        let mut overflow_inline: BTreeMap<usize, Vec<(u32, u32, sheetcore::style::CellStyle)>> =
            BTreeMap::new();
        let mut cleared = Vec::new();
        for c in cells {
            if !c.changes_style_with_palette(style_palette) {
                continue;
            }
            let raw_idx = if forward {
                c.after_style_idx
            } else {
                c.before_style_idx
            };
            let (target_st, target_pal_idx) = if let Some(pi) = raw_idx {
                if let Some(slot) = palette_idx_map.get_mut(pi as usize) {
                    if let Some(mapped) = *slot {
                        (None, Some(mapped))
                    } else if let Some((st, _)) = style_palette.get(pi as usize) {
                        if let Some(mapped) = intern_inline(st, &mut palette, &mut inline_by_hash) {
                            *slot = Some(mapped);
                            (None, Some(mapped))
                        } else {
                            (Some(st.clone()), None)
                        }
                    } else {
                        cleared.push((c.sheet, c.row, c.col));
                        let idx = match default_clear_idx {
                            Some(i) => Some(i),
                            None => {
                                let d = sheetcore::style::CellStyle::default_dark();
                                let m = intern_inline(&d, &mut palette, &mut inline_by_hash);
                                default_clear_idx = m;
                                m
                            }
                        };
                        (idx.is_none().then(sheetcore::style::CellStyle::default_dark), idx)
                    }
                } else {
                    continue;
                }
            } else {
                let st_opt = if forward {
                    &c.after_style
                } else {
                    &c.before_style
                };
                match st_opt {
                    Some(st) => {
                        if let Some(mapped) = intern_inline(st, &mut palette, &mut inline_by_hash) {
                            (None, Some(mapped))
                        } else {
                            (Some(st.clone()), None)
                        }
                    }
                    None => {
                        cleared.push((c.sheet, c.row, c.col));
                        let idx = match default_clear_idx {
                            Some(i) => Some(i),
                            None => {
                                let d = sheetcore::style::CellStyle::default_dark();
                                let m = intern_inline(&d, &mut palette, &mut inline_by_hash);
                                default_clear_idx = m;
                                m
                            }
                        };
                        (idx.is_none().then(sheetcore::style::CellStyle::default_dark), idx)
                    }
                }
            };
            if let Some(mapped) = target_pal_idx {
                by_sheet.entry(c.sheet).or_default().push((c.row, c.col, mapped));
            } else if let Some(st) = target_st {
                overflow_inline
                    .entry(c.sheet)
                    .or_default()
                    .push((c.row, c.col, st));
            }
        }
        for (sheet, items) in by_sheet {
            update_host_palette_styles(&self.styles, &self.delta_styles, sheet, &palette, &items);
            wm.record_style_coords(sheet, items.iter().map(|&(r, c, _)| (r, c)));
        }
        for (sheet, items) in overflow_inline {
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
        self.validate_and_commit_room_tx_cached(site, id, phase, revision, patch, conn, None)
            .map(|_| ())
    }

    fn replay_committed_room_tx_ack(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        digest: [u8; 32],
        conn: Option<u64>,
    ) -> bool {
        let committed = {
            let journal = lock_unpoison(&self.transactions);
            journal
                .latest
                .get(&site)
                .filter(|receipt| {
                    receipt.id == id
                        && receipt.stamp.0 == phase
                        && receipt.request_digest == digest
                })
                .and_then(|receipt| match &receipt.payload {
                    CommittedPayload::RoomTx(patch) => Some((receipt.stamp, patch.clone())),
                    CommittedPayload::CellShift(_) => None,
                })
        };
        let Some(((r_phase, first_ts, seq), committed_patch)) = committed else {
            return false;
        };
        if let Some(conn_id) = conn {
            let sender = lock_unpoison(&self.roster)
                .peers
                .get(&site)
                .filter(|(cid, _, _)| *cid == conn_id)
                .map(|(_, ptx, _)| ptx.clone());
            if let Some(tx) = sender {
                let _ = self.cmd.send(Cmd::Deliver(
                    vec![tx],
                    RoomChange::Message(Msg::RoomTxCommitted {
                        site,
                        id,
                        phase: r_phase,
                        first_ts,
                        seq,
                        patch: committed_patch,
                    }),
                ));
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_and_commit_room_tx_cached(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<RoomTxPatch>,
        conn: Option<u64>,
        precomputed: Option<([u8; 32], Option<String>)>,
    ) -> Result<RoomTxCommitOutcome, String> {
        // A duplicate reads the source at commit. If a write came in during UI validation,
        // repeat the full check on the updated source, including names, locks and permissions.
        let copy = phase == CellShiftPhase::Forward && matches!(&*patch,
            RoomTxPatch::SheetTab(st) if st.unchanged_copy_prefix().is_some());
        let mut result = self.try_commit_room_tx(site, id, phase, revision, patch.clone(), conn, precomputed, None);
        for _ in 0..3 {
            if !copy || result.as_ref().err().map(String::as_str) != Some(ROOM_EDIT_RACED) {
                break;
            }
            result = self.try_commit_room_tx(site, id, phase, revision, patch.clone(), conn, None, None);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn try_commit_room_tx(
        &self,
        site: u32,
        id: u64,
        phase: CellShiftPhase,
        revision: usize,
        patch: Arc<RoomTxPatch>,
        conn: Option<u64>,
        precomputed: Option<([u8; 32], Option<String>)>,
        checked_host_seq: Option<u64>,
    ) -> Result<RoomTxCommitOutcome, String> {
        if id == 0 || (precomputed.is_none() && !patch.wire_valid()) {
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
                | RoomTxPatch::DeleteBandRows(_)
        );
        let (digest, precomputed_json) = match precomputed {
            Some((d, json)) => (d, json),
            None => {
                let has_peers = !lock_unpoison(&self.roster).peers.is_empty();
                if has_peers {
                    let (json, d) = serialize_and_hash_room_tx(&patch)?;
                    #[cfg(test)]
                    {
                        lock_unpoison(&self.transactions).room_tx_json_serializations += 1;
                    }
                    (d, Some(json))
                } else {
                    (fingerprint_room_tx(&patch)?, None)
                }
            }
        };
        let (tx, rx) = channel();
        let observed = {
            let _order = if checked_host_seq.is_some() {
                self.order.try_lock().map_err(|_| ROOM_EDIT_RACED.to_string())?
            } else {
                lock_unpoison(&self.order)
            };
            if self.replay_committed_room_tx_ack(site, id, phase, digest, conn) {
                return Ok(RoomTxCommitOutcome::AlreadyCommitted);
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
            if let Some(checked) = checked_host_seq {
                // The caller just validated its own workbook. An intervening accepted
                // write invalidates that validation even before the UI sees the write.
                if checked != seq || self.events.has_pending_writes() {
                    return Err(ROOM_EDIT_RACED.into());
                }
            } else {
                self.events
                    .send(NetEvent::CheckRoomTx {
                        site,
                        phase,
                        patch: patch.clone(),
                        reply: tx,
                    })
                    .map_err(|_| "宿主已关闭".to_string())?;
            }
            seq
        };
        let canonical = if checked_host_seq.is_some() {
            patch.clone()
        } else {
            rx.recv_timeout(Duration::from_secs(12))
                .map_err(|_| "宿主未能及时核对工作簿，请重试".to_string())??
        };
        let same_as_request = Arc::ptr_eq(&canonical, &patch)
            || match (&*canonical, &*patch) {
                (RoomTxPatch::ConditionalPaste(a), RoomTxPatch::ConditionalPaste(b)) => {
                    conditional_paste_wire_identical(a, b)
                }
                (RoomTxPatch::DefinedNames(a), RoomTxPatch::DefinedNames(b)) => a == b,
                (RoomTxPatch::AxisPermute(a), RoomTxPatch::AxisPermute(b)) => a == b,
                (RoomTxPatch::DeleteRowIntervals(a), RoomTxPatch::DeleteRowIntervals(b)) => a == b,
                (RoomTxPatch::DeleteBandRows(a), RoomTxPatch::DeleteBandRows(b)) => a == b,
                _ => false,
            };
        let canonical = if same_as_request { patch } else { canonical };
        let (canonical_digest, canonical_json) = if same_as_request {
            (digest, precomputed_json)
        } else {
            drop(precomputed_json);
            let has_peers = !lock_unpoison(&self.roster).peers.is_empty();
            if has_peers {
                let (json, d) = serialize_and_hash_room_tx(&canonical)?;
                #[cfg(test)]
                {
                    lock_unpoison(&self.transactions).room_tx_json_serializations += 1;
                }
                (d, Some(json))
            } else {
                (fingerprint_room_tx(&canonical)?, None)
            }
        };
        if (!same_as_request && !canonical.wire_valid())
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
                | RoomTxPatch::DeleteBandRows(_)
        );
        let _order = if checked_host_seq.is_some() {
            // A synchronous host command must never wait for its own close dialog.
            let order = self.order.try_lock().map_err(|_| ROOM_EDIT_RACED.to_string())?;
            if self.events.close_requested.load(Ordering::Acquire) || self.events.closing.load(Ordering::Acquire) {
                return Err("主持人正在结束共享".into());
            }
            order
        } else {
            self.events.host_commit_order(&self.order)
                .ok_or_else(|| "主持人正在结束共享".to_string())?
        };
        self.check_room_tx(site, conn, revision, canonical_requires_full_overlay, &canonical)?;
        self.check_room_tx_locks(site, phase, &canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            drop(wm);
            if self.replay_committed_room_tx_ack(site, id, phase, digest, conn) {
                return Ok(RoomTxCommitOutcome::AlreadyCommitted);
            }
            return Err(ROOM_EDIT_RACED.into());
        }
        let forward = phase != CellShiftPhase::Undo;
        let mut first_ts = 0;
        let (seq, advances_coord_ack) = match &*canonical {
            RoomTxPatch::ConditionalPaste(p) => {
                first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                if first_ts + p.cells.len() as u64 > sheetcore::sync::MAX_LOGICAL_TS {
                    return Err("协作时钟超出范围".into());
                }
                self.record_paste_cells(&mut wm, site, first_ts, &p.cells, &p.style_palette, phase);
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
                    if let Some(styles) = s.axis_style_update(forward) {
                        wm.record_axis_spans(s.sheet, &styles);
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
                    if !s.row_heights.is_empty() {
                        wm.record_sheet_meta(
                            s.sheet,
                            sheetcore::sync::SheetMetaKind::RowHeightsAuto(
                                s.row_heights
                                    .iter()
                                    .map(|&(r, a, b)| {
                                        let (height, auto) = if forward { b } else { a };
                                        (r, height, auto)
                                    })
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
                    ap,
                    forward,
                );
                let mut seq = wm.permute_axis(ap.sheet, axis, eff_from, eff_n, eff_at);
                if !forward && !ap.inverse_merges().is_empty() {
                    let mut log = lock_unpoison(&self.merges);
                    for &(rect, on) in ap.inverse_merges() {
                        log.push_back((ap.sheet, rect.0, rect.1, rect.2, rect.3, on));
                        wm.record_merge(ap.sheet, rect, on);
                    }
                    maybe_compact_delta_merges(&mut log);
                    // permute_state already invalidated base_hash. No delta
                    // may resume halfway through this compound watermark.
                    seq = wm.finalize_structural_barrier();
                }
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
                    let ops = co.cell_ops(forward, site, first_ts);
                    wm.record_ops(ops.iter());
                    update_host_shared_ops(
                        &self.state,
                        &self.delta,
                        &self.formula_keys,
                        &self.clock,
                        ops.into_iter().map(Arc::new),
                    );
                    self.clock.fetch_max(first_ts + op_count as u64 - 1, Ordering::AcqRel);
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
                    self.record_paste_cells(&mut wm, site, first_ts, tp.cells(), &tp.style_palette, phase);
                }
                (wm.bump(), false)
            }
            RoomTxPatch::DeleteRowIntervals(dr) => {
                let names = lock_unpoison(&self.sheet_names).clone();
                let batch = sheetcore::sync::StructuralBatch::from_delete_row_intervals(
                    dr.intervals(),
                );
                shift_state_batch(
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
                    &batch,
                );
                shift_delta_merges_batch(&self.merges, dr.sheet(), &batch);
                shift_host_threads_batch(&self.threads, dr.sheet(), &batch);
                let seq = wm.shift_delete_row_intervals_batch(dr.sheet(), &batch);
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
                let axis_styles = ap.axis_style_span_changes(forward);
                let merges = ap.merge_changes(forward);
                let comments = ap.comment_changes(forward);
                let seq = self.record_reversible_structural_state(
                    &mut wm,
                    ap.sheet(),
                    &sheetcore::sync::StructuralBatch::from_steps(&steps),
                    ops,
                    ap.style_palette(),
                    ap.phase_cells(forward),
                    false,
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
                let axis_styles = sp.axis_style_span_changes(forward);
                let merges = sp.merge_changes(forward);
                let comments = sp.comment_changes(forward);
                let seq = self.record_reversible_structural_state(
                    &mut wm,
                    sp.sheet(),
                    &sheetcore::sync::StructuralBatch::from_steps(&steps),
                    ops,
                    sp.style_palette(),
                    sp.phase_cells(forward),
                    forward,
                    axis_styles,
                    merges,
                    comments,
                );
                (seq, true)
            }
            RoomTxPatch::DeleteBandRows(bd) => {
                let op_count = bd.cell_op_count_for_phase(forward);
                if op_count > 0 {
                    first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
                    if first_ts.saturating_add(op_count as u64) > sheetcore::sync::MAX_LOGICAL_TS {
                        return Err("协作时钟超出范围".into());
                    }
                }
                let seq = self.record_reversible_structural_state(
                    &mut wm,
                    bd.target_sheet(),
                    &bd.structural_batch(forward),
                    bd.cell_ops(site, first_ts, phase),
                    &bd.style_palette,
                    bd.restored_cells(forward),
                    false,
                    bd.axis_style_span_changes(forward),
                    bd.merge_changes(forward),
                    bd.comment_changes(forward),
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
        journal.min_axis_version = journal.min_axis_version.max(canonical.required_axis_version());
        journal.used_dynamic_array_tx |= canonical.needs_dynamic_array_sync();
        journal.used_conditional_paste |= matches!(*canonical, RoomTxPatch::ConditionalPaste(_));
        journal.used_sheet_tab_tx |= matches!(*canonical, RoomTxPatch::SheetTab(_));
        journal.used_canvas_object_tx |= matches!(*canonical, RoomTxPatch::CanvasObjects(_));
        journal.used_chart_filter_sync |= canonical.needs_chart_filter_sync();
        journal.used_filter_time |= canonical.needs_filter_time();
        journal.used_table_tx |= matches!(*canonical, RoomTxPatch::Table(_));
        journal.used_delete_row_intervals_tx |=
            matches!(*canonical, RoomTxPatch::DeleteRowIntervals(_));
        journal.used_axis_structural_tx |= matches!(*canonical, RoomTxPatch::AxisStructural(_));
        journal.used_subtotal_tx |= matches!(*canonical, RoomTxPatch::Subtotal(_));
        journal.used_band_delete_tx |= canonical.needs_band_delete_gen10();
        journal.used_paste_arrays_links |= canonical.needs_arrays_links_gen13();
        journal.record_layout(canonical.needs_extended_layout());
        if canonical.needs_native_shift() {
            journal.min_content_gen = journal.min_content_gen.max(sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT);
        }
        if canonical_requires_full_overlay {
            journal.used_full_overlay_tx = true;
        }
        if advances_coord_ack {
            journal.copy_prefix = match &*canonical {
                RoomTxPatch::SheetTab(st) if forward => st.unchanged_copy_prefix()
                    .map(|first| (journal.coord_ack_seq, seq, first)),
                _ => None,
            };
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
        #[cfg(test)]
        if canonical_json.is_some() {
            journal.preencoded_room_deliveries += 1;
        }
        drop(journal);
        drop(wm);
        let room_change = if let Some(patch_json) = canonical_json {
            RoomChange::RoomTxCommittedPreEncoded {
                site,
                id,
                phase,
                first_ts,
                seq,
                patch_json,
            }
        } else {
            RoomChange::Message(Msg::RoomTxCommitted {
                site,
                id,
                phase,
                first_ts,
                seq,
                patch: canonical.clone(),
            })
        };
        queue_room_change(&self.cmd, &self.roster, None, room_change);
        if checked_host_seq.is_none() {
            let _ = self.events.send(NetEvent::RoomTxCommitted {
                acked_op_ts: 0,
                site,
                id,
                phase,
                seq,
                first_ts,
                patch: canonical,
                snapshot: false,
            });
        }
        if let Some(ts) = accepted_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok(RoomTxCommitOutcome::Committed(checked_host_seq.map(|_| (seq, first_ts))))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_reversible_structural_state(
        &self,
        wm: &mut HostWatermark,
        sheet: usize,
        batch: &sheetcore::sync::StructuralBatch,
        ops: Vec<Op>,
        style_palette: &[(
            sheetcore::style::CellStyle,
            sheetcore::cell_shift_patch::StyleExtras,
        )],
        phase_cells: &[sheetcore::axis_structural_sync::PortableAxisCell],
        skip_none_styles: bool,
        axis_styles: Option<sheetcore::sync::AxisStyleSpanPatch>,
        merge_changes: Vec<(usize, u32, u32, u32, u32, bool)>,
        comment_changes: (
            Vec<(usize, u32, u32, Option<sheetcore::notes::Note>)>,
            Vec<(usize, u32, u32, Option<sheetcore::notes::ThreadedComment>)>,
        ),
    ) -> u64 {
        let names = lock_unpoison(&self.sheet_names).clone();
        shift_state_batch(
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
            batch,
        );
        shift_delta_merges_batch(&self.merges, sheet, batch);
        shift_host_threads_batch(&self.threads, sheet, batch);
        wm.shift_structural_batch(sheet, batch);

        if !ops.is_empty() {
            wm.record_ops_for_barrier(ops.iter());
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

        if !phase_cells.is_empty() {
            let applied_styles = update_host_palette_cells_styles(
                &self.styles,
                &self.delta_styles,
                style_palette,
                phase_cells,
                skip_none_styles,
            );
            if applied_styles > 0 {
                let pal_len = style_palette.len();
                let restyled = |c: &&sheetcore::axis_structural_sync::PortableAxisCell| {
                    !c.keeps_style
                        && (!skip_none_styles
                            || c.style_idx.is_some_and(|i| (i as usize) < pal_len))
                };
                wm.record_style_keys_for_barrier(
                    applied_styles,
                    phase_cells.iter().filter(restyled).map(|c| (c.sheet, c.row, c.col)),
                );
            }
        }

        if let Some(ax) = axis_styles {
            wm.record_axis_spans(sheet, &ax);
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
                            if sheet.auto_row_heights.is_empty() {
                                push_meta(
                                    idx,
                                    SheetMetaKind::RowHeights(sheet.row_heights.clone()),
                                    wm,
                                );
                            } else {
                                let auto_items: Vec<(u32, f32, bool)> = sheet
                                    .row_heights
                                    .iter()
                                    .map(|&(r, h)| {
                                        let is_auto = sheet
                                            .auto_row_heights
                                            .binary_search_by(|&(lo, hi)| {
                                                if r < lo {
                                                    std::cmp::Ordering::Greater
                                                } else if r > hi {
                                                    std::cmp::Ordering::Less
                                                } else {
                                                    std::cmp::Ordering::Equal
                                                }
                                            })
                                            .is_ok();
                                        (r, h, is_auto)
                                    })
                                    .collect();
                                push_meta(idx, SheetMetaKind::RowHeightsAuto(auto_items), wm);
                            }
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

        if patch.changes_sheet_topology() {
            wm.finalize_structural_barrier()
        } else {
            wm.bump()
        }
    }

    fn check_pivot_sync_locks(
        &self,
        site: u32,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> Result<(), String> {
        if patch.cells.is_empty()
            && patch.external.is_none()
            && patch.recompute_targets.is_empty()
            && patch.removed_sheets.is_empty()
        {
            return Ok(());
        }
        let locks = lock_unpoison(&self.locks);
        let now = self.t0.elapsed().as_millis() as u64;
        if let Some(e) = &patch.external {
            let (a,b,c,d) = e.rect;
            if locks.conflicts_rect(e.sheet,a,b,c,d,site,now).is_some() {
                return Err("外部透视表区域正由其他成员编辑，请稍后重试".into());
            }
        }
        for &pre_sh in &patch.removed_sheets {
            if let Some(((r, c), holder)) = locks.conflicts_sheet(pre_sh, site, now) {
                return Err(format!(
                    "{} 正在编辑待移除工作表的 {}，请等其结束编辑后再操作透视表",
                    holder.name,
                    sheetcore::model::cell_name(r, c)
                ));
            }
        }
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
        if patch.inserted_sheets.iter().any(|s| !s.merges.is_empty()) || patch.external.is_some() {
            let mut merges = lock_unpoison(&self.merges);
            if let Some(e) = &patch.external {
                for &rect in &e.merges {
                    merges.push_back((e.sheet, rect.0, rect.1, rect.2, rect.3, e.restore));
                    wm.record_merge(e.sheet, rect, e.restore);
                }
            }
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
        if patch.changes_sheets() {
            wm.finalize_structural_barrier()
        } else {
            wm.bump()
        }
    }

    fn has_pivot_sync_peers(&self) -> bool {
        let roster = lock_unpoison(&self.roster);
        roster.peers.iter().any(|(&peer_site, &(conn_id, ..))| {
            roster.peer_has_cap(peer_site, conn_id, |c| c.pivot_sync)
        })
    }

    fn deliver_pivot_sync_to_peers(
        &self,
        site: u32,
        id: u64,
        first_ts: u64,
        seq: u64,
        patch: &Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        patch_json: Option<String>,
    ) {
        let (pivot_peers, legacy_peers) = lock_unpoison(&self.roster).split_pivot_sync_senders(None);
        if !pivot_peers.is_empty() {
            let change = if let Some(json) = patch_json {
                #[cfg(test)]
                {
                    lock_unpoison(&self.transactions).preencoded_room_deliveries += 1;
                }
                RoomChange::PreEncodedLine(encode_pivot_sync_committed_line(
                    site, id, first_ts, seq, &json,
                ))
            } else {
                RoomChange::Message(Msg::PivotSyncCommitted {
                    site,
                    id,
                    first_ts,
                    seq,
                    patch: patch.clone(),
                })
            };
            let _ = self.cmd.send(Cmd::Deliver(pivot_peers, change));
        }
        if !legacy_peers.is_empty() && !patch.changes_sheets() {
            self.deliver_pivot_sync_legacy_peers(legacy_peers, site, first_ts, patch);
        }
    }

    fn deliver_pivot_sync_legacy_peers(
        &self,
        legacy_peers: Vec<LiveSender>,
        site: u32,
        first_ts: u64,
        patch: &Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) {
        if legacy_peers.is_empty() || patch.changes_sheets() {
            return;
        }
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

    /// Synchronous commit path for host-originated pivot operations (already applied to host `Workbook`).
    /// Offloads `serialize_pivot_sync_bounded` onto the `HostDispatchQueue` worker thread when peers
    /// are connected so the Host UI thread never blocks on multi-MB JSON serialization.
    /// A cell which this patch covers and which holds input the room has accepted but the host's
    /// own workbook has not shown yet. The caller holds the room order.
    fn input_not_shown_yet(
        &self,
        site: u32,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
        seen: &sheetcore::sync::Peer,
    ) -> Option<(u32, u32)> {
        if !self.events.has_pending_writes() {
            return None;
        }
        let state = lock_unpoison(&self.state).clone();
        let new = |key: &(usize, u32, u32), op: &Op| {
            op.site != site
                && (op.formula.is_some() || op.value != sheetcore::sync::ValueWire::Empty)
                && seen.cells.get(key).is_none_or(|old| old.ts < op.ts)
        };
        let written = patch.cells.iter().find_map(|c| {
            let key = (patch.map_post_sheet_to_pre(c.sheet)?, c.row, c.col);
            state.get(&key).filter(|op| new(&key, op)).map(|_| (c.row, c.col))
        });
        written.or_else(|| {
            let mut areas: Vec<_> = patch
                .pivots
                .iter()
                .filter_map(|p| Some((patch.map_post_sheet_to_pre(p.target_sheet)?, p.rect)))
                .collect();
            if let Some(e) = &patch.external { areas.push((e.sheet,e.rect)); }
            state.into_iter().find_map(|(key, op)| {
                let &(sheet, row, col) = key;
                let covered = areas.iter().any(|&(s, r)| {
                    s == sheet && (r.0..=r.2).contains(&row) && (r.1..=r.3).contains(&col)
                });
                (covered && new(key, op)).then_some((row, col))
            })
        })
    }

    pub(super) fn commit_host_pivot_sync(
        &self,
        site: u32,
        id: u64,
        expected_applied_seq: Option<u64>,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        fresh_overlay: Option<CellShiftOverlay>,
        seen: Option<&sheetcore::sync::Peer>,
    ) -> Result<(u64, u64), String> {
        if id == 0 {
            return Err("无效的透视表同步操作".into());
        }
        let has_pivot_peers = self.has_pivot_sync_peers();
        let sendable = if !patch.wire_valid() {
            Err("无效的透视表同步操作".into())
        } else if has_pivot_peers {
            Ok(())
        } else {
            #[cfg(test)]
            {
                lock_unpoison(&self.transactions).pivot_sync_length_checks += 1;
            }
            check_pivot_sync_wire_len(&patch).map(|_| ())
        };
        let _order = lock_unpoison(&self.order);
        // Nobody receives this patch while the host is alone, and later guests load the workbook
        // as it then is. The limits on one message must not cost a single user a large report.
        if !lock_unpoison(&self.roster).peers.is_empty() {
            sendable?;
        }
        {
            let journal = lock_unpoison(&self.transactions);
            if journal.remote_pivot_seq > journal.host_applied_remote_pivot_seq {
                return Err("其他成员的透视表改动正在同步，已回滚本次修改，请稍后重试".into());
            }
            if journal.coord_ack_seq != 0
                && (expected_applied_seq.is_some_and(|s| s < journal.coord_ack_seq)
                    || journal.acks.get(&site) != Some(&(0, journal.coord_ack_seq)))
            {
                return Err("其他成员的工作表结构改动正在同步，已回滚本次修改，请稍后重试".into());
            }
        }
        self.check_pivot_sync_locks(site, &patch)?;
        self.check_moved_rules_support(&patch)?;
        if let Some((row, col)) = seen.and_then(|peer| self.input_not_shown_yet(site, &patch, peer)) {
            return Err(format!(
                "其他成员刚在 {} 输入了内容，已撤回本次透视表改动，请核对后重试",
                sheetcore::cell_name(row, col)
            ));
        }
        let (pivot_peers, legacy_peers) = lock_unpoison(&self.roster).split_pivot_sync_senders(None);
        let has_recompute = !patch.recompute_targets.is_empty();
        if !legacy_peers.is_empty() && (patch.changes_sheets() || has_recompute) {
            return Err(LEGACY_PIVOT_SYNC_NEEDS_UPGRADE.into());
        }
        let revision = lock_unpoison(&self.structs).len();
        let mut wm = lock_unpoison(&self.wm);
        let op_count = patch.cell_op_count();
        let ts_slots = (op_count as u64).saturating_add(u64::from(has_recompute));
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts.saturating_add(ts_slots) > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        let seq = self.record_pivot_patch_state(&mut wm, site, first_ts, &patch);
        let accepted_ts = ts_slots
            .checked_sub(1)
            .map(|last| first_ts.saturating_add(last));
        if let Some(ts) = accepted_ts {
            self.clock.fetch_max(ts, Ordering::AcqRel);
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_default();
            *entry = (*entry).max(ts);
        }
        {
            let mut journal = lock_unpoison(&self.transactions);
            journal.seq = seq;
            journal.record_layout(patch.needs_extended_layout());
            journal.used_paste_arrays_links |= patch.needs_moved_rules_gen13();
            journal.used_pivot_dynamic |= patch.needs_pivot_dynamic();
            journal.used_external_pivot |= patch.external.is_some();
            journal.used_pivot_sheet_or_recompute |= patch.changes_sheets() || has_recompute;
            if patch.changes_sheets() {
                journal.coord_ack_seq = seq;
                // Auto-ack host author so rapid sequential sheet-inserting pivot ops never self-fence.
                journal.acks.insert(site, (0, seq));
            }
        }
        if let Some(ov) = fresh_overlay {
            self.store_seeded_overlay(wm.overlay_rev, wm.save_gen, wm.current_overlay_tag(), ov);
        }
        drop(wm);
        if !pivot_peers.is_empty() {
            #[cfg(test)]
            {
                lock_unpoison(&self.transactions).preencoded_room_deliveries += 1;
            }
            let _ = self.cmd.send(Cmd::Deliver(
                pivot_peers,
                RoomChange::HostPivotSync {
                    site,
                    id,
                    first_ts,
                    seq,
                    patch: patch.clone(),
                    #[cfg(test)]
                    ser_counter: Arc::clone(&self.bg_pivot_sync_json_serializations),
                },
            ));
        }
        if !legacy_peers.is_empty() && !patch.changes_sheets() {
            self.deliver_pivot_sync_legacy_peers(legacy_peers, site, first_ts, &patch);
        }
        if let Some(ts) = accepted_ts {
            emit_room_watermark_ack(&self.cmd, &self.roster, seq, revision, site, ts);
        } else {
            emit_room_watermark(&self.cmd, &self.roster, seq, revision);
        }
        Ok((first_ts, seq))
    }

    pub(super) fn note_host_pivot_sync_applied(&self, seq: u64) {
        if seq == 0 {
            return;
        }
        let mut journal = lock_unpoison(&self.transactions);
        journal.host_applied_remote_pivot_seq = journal.host_applied_remote_pivot_seq.max(seq);
    }

    fn check_legacy_pivot_sync_support(
        &self,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> Result<(), String> {
        if (patch.changes_sheets() || !patch.recompute_targets.is_empty())
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.pivot_sync)
        {
            return Err(LEGACY_PIVOT_SYNC_NEEDS_UPGRADE.into());
        }
        Ok(())
    }

    fn check_moved_rules_support(
        &self,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> Result<(), String> {
        if patch.external.is_some()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_pivot_dynamic() && c.pivot_wire_version >= 2)
        {
            return Err("请所有成员升级客户端后再操作外部透视表".into());
        }
        if patch.needs_extended_layout()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_extended_layout())
        {
            return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
        }
        if patch.needs_pivot_dynamic()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_pivot_dynamic())
        {
            return Err(PIVOT_DYNAMIC_NEEDS_UPGRADE.into());
        }
        if patch.needs_moved_rules_gen13()
            && !lock_unpoison(&self.roster).all_peers_have_cap(|c| c.supports_paste_arrays_links())
        {
            return Err(MOVED_RULES_NEED_UPGRADE.into());
        }
        Ok(())
    }

    /// Remember a step from before the room, so that it can be replayed like a room edit.
    fn seed_room_history(
        &self,
        site: u32,
        id: u64,
        patch: &RoomTxPatch,
        undone: bool,
    ) -> Result<(), String> {
        let digest = fingerprint_room_tx(patch)?;
        let _order = lock_unpoison(&self.order);
        let seq = lock_unpoison(&self.wm).seq;
        let phase = if undone { CellShiftPhase::Undo } else { CellShiftPhase::Forward };
        lock_unpoison(&self.transactions).record_entry((site, id), digest, (phase, 0, seq));
        Ok(())
    }

    /// Guest-originated `PivotSyncRequest` validation & commit path on host. An edit that lands
    /// during the check only makes it stale, so check again against the current workbook. Real
    /// conflicts still fail there.
    pub(super) fn validate_and_commit_pivot_sync(
        &self,
        site: u32,
        id: u64,
        revision: usize,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        conn: Option<u64>,
    ) -> Result<(), String> {
        for _ in 0..3 {
            if self.try_commit_pivot_sync(site, id, revision, patch.clone(), conn)? {
                return Ok(());
            }
        }
        Err("核对期间工作簿已有新编辑，已自动同步最新状态".into())
    }

    /// Returns `Ok(false)` when another edit landed between the check and the commit.
    fn try_commit_pivot_sync(
        &self,
        site: u32,
        id: u64,
        revision: usize,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        conn: Option<u64>,
    ) -> Result<bool, String> {
        if id == 0 || !patch.wire_valid() {
            return Err("无效的透视表同步操作".into());
        }
        let pre_patch_json = if self.has_pivot_sync_peers() {
            let json = serialize_pivot_sync_bounded(&patch)?;
            #[cfg(test)]
            {
                lock_unpoison(&self.transactions).pivot_sync_json_serializations += 1;
            }
            Some(json)
        } else {
            check_pivot_sync_wire_len(&patch)?;
            #[cfg(test)]
            {
                lock_unpoison(&self.transactions).pivot_sync_length_checks += 1;
            }
            None
        };
        let (tx, rx) = channel();
        // Saving can permanently remove an external report's backing parts.
        // Do not allow a new save between validation and applying its commit.
        let external_write = if patch.external.is_some() {
            self.events.hold_pending_host_write()
        } else {
            None
        };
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
            self.check_moved_rules_support(&patch)?;
            self.check_legacy_pivot_sync_support(&patch)?;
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
        let same_as_request = Arc::ptr_eq(&canonical, &patch);
        if !same_as_request && !canonical.wire_valid() {
            return Err("宿主核对后的透视表操作无效".into());
        }
        let canonical_json = if same_as_request {
            pre_patch_json
        } else {
            drop(pre_patch_json);
            if self.has_pivot_sync_peers() {
                let json = serialize_pivot_sync_bounded(&canonical)?;
                #[cfg(test)]
                {
                    lock_unpoison(&self.transactions).pivot_sync_json_serializations += 1;
                }
                Some(json)
            } else {
                check_pivot_sync_wire_len(&canonical)?;
                #[cfg(test)]
                {
                    lock_unpoison(&self.transactions).pivot_sync_length_checks += 1;
                }
                None
            }
        };
        let _order = if external_write.is_some() {
            // A close waits for outstanding writes. Never wait for that close
            // while holding a reservation for a not-yet-committed operation.
            let order = lock_unpoison(&self.order);
            if self.events.closing.load(Ordering::Acquire) || self.events.close_requested.load(Ordering::Acquire) {
                return Err("共享正在结束，未提交外部透视表操作".into());
            }
            order
        } else {
            self.events.host_commit_order(&self.order)
                .ok_or_else(|| "主持人正在结束共享".to_string())?
        };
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
        self.check_moved_rules_support(&canonical)?;
        self.check_legacy_pivot_sync_support(&canonical)?;
        let mut wm = lock_unpoison(&self.wm);
        if wm.seq != observed {
            return Ok(false);
        }
        let op_count = canonical.cell_op_count();
        let has_recompute = !canonical.recompute_targets.is_empty();
        let ts_slots = (op_count as u64).saturating_add(u64::from(has_recompute));
        let first_ts = self.clock.load(Ordering::Acquire).max(1) + 1;
        if first_ts.saturating_add(ts_slots) > sheetcore::sync::MAX_LOGICAL_TS {
            return Err("协作时钟超出范围".into());
        }
        let seq = self.record_pivot_patch_state(&mut wm, site, first_ts, &canonical);
        let accepted_ts = ts_slots
            .checked_sub(1)
            .map(|last| first_ts.saturating_add(last));
        if let Some(ts) = accepted_ts {
            self.clock.fetch_max(ts, Ordering::AcqRel);
            let mut acks = lock_unpoison(&self.acked_ts);
            let entry = acks.entry(site).or_default();
            *entry = (*entry).max(ts);
        }
        {
            let mut journal = lock_unpoison(&self.transactions);
            journal.seq = seq;
            journal.remote_pivot_seq = seq;
            journal.record_layout(canonical.needs_extended_layout());
            journal.used_paste_arrays_links |= canonical.needs_moved_rules_gen13();
            journal.used_pivot_dynamic |= canonical.needs_pivot_dynamic();
            journal.used_external_pivot |= canonical.external.is_some();
            journal.used_pivot_sheet_or_recompute |= canonical.changes_sheets() || has_recompute;
            if canonical.changes_sheets() {
                journal.coord_ack_seq = seq;
                // Auto-ack requesting author so sequential guest pivot ops never self-fence.
                journal.acks.insert(site, (conn.unwrap_or(0), seq));
            }
        }
        drop(wm);
        self.deliver_pivot_sync_to_peers(site, id, first_ts, seq, &canonical, canonical_json);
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
        Ok(true)
    }

    /// Synchronize host shadow cell/style state after applying an oversize `recompute_targets` pivot patch.
    pub(super) fn sync_host_recomputed_cells(
        &self,
        pivot_seq: u64,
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
            // The UI may consume the pivot notification after a newer style mutation.
            if wm.style_seqs.get(&(sh, r, c)).is_some_and(|&seq| seq > pivot_seq) {
                continue;
            }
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
        let (overlay_rev, save_gen, overlay_tag) =
            (wm.overlay_rev, wm.save_gen, wm.current_overlay_tag());
        if let Some(ov) = fresh_overlay {
            self.store_seeded_overlay(overlay_rev, save_gen, overlay_tag, ov);
        }
    }

    pub(super) fn note_filter_time(&self) {
        lock_unpoison(&self.transactions).used_filter_time = true;
    }
    pub(super) fn note_sheet_filter_sync(&self) {
        lock_unpoison(&self.transactions).used_sheet_filter_sync = true;
    }

    pub(super) fn note_peer_eq_meta_sync(&self, extended: bool) {
        let mut j = lock_unpoison(&self.transactions);
        j.used_peer_eq_meta_sync = true;
        j.record_layout(extended);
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
                if !caps.supports_axis_version(j.min_axis_version) {
                    if j.min_axis_version >= sheetcore::sync::AXIS_INVERSE_VERSION {
                        return Err("该房间已使用行列移动恢复记录，请升级客户端后加入".into());
                    }
                    return Err("房间已使用插入边框同步，请升级客户端后加入".into());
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
                if j.min_layout_gen > caps.protocol_gen {
                    return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
                }
                if j.used_filter_time && !caps.supports_filter_time() {
                    return Err("该房间已使用时分秒筛选，请升级客户端后加入".into());
                }
                if j.used_chart_filter_sync && !caps.supports_chart_filter_sync() {
                    return Err("该房间已使用图表筛选同步，请升级客户端后加入".into());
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
                if j.used_band_delete_tx && !caps.supports_band_delete_tx() {
                    return Err("该房间已使用多段单元格删除同步，请升级客户端后加入".into());
                }
                if j.used_external_pivot && (!caps.supports_pivot_dynamic() || caps.pivot_wire_version < 2) {
                    return Err("该房间已同步外部透视表，请升级客户端后加入".into());
                }
                if j.used_pivot_dynamic && !caps.supports_pivot_dynamic() {
                    return Err(PIVOT_DYNAMIC_NEEDS_UPGRADE.into());
                }
                if j.used_paste_arrays_links && !caps.supports_paste_arrays_links() {
                    return Err("该房间已同步数组公式覆盖或断开外部链接，请升级客户端后加入".into());
                }
                if j.min_content_gen >= sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT && !caps.supports_native_shift() {
                    return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
                }
                if j.used_pivot_sheet_or_recompute && !caps.pivot_sync {
                    return Err("该房间已同步增删工作表或超大透视表，请升级客户端后加入".into());
                }
                // Full and delta snapshots use the negotiated, ordinary axis style encoding.
                // Only an outstanding receipt for this site embeds the v2 transaction.
                if !caps.supports_conditional_axis_styles() && j.latest.get(&site).is_some_and(|receipt|
                    matches!(&receipt.payload, CommittedPayload::RoomTx(p) if p.needs_conditional_axis_styles()))
                {
                    return Err("该站点仍有整笔清除行列默认格式的回执，请升级客户端后重连".into());
                }
                if !caps.supports_atomic_xlinks() && j.latest.get(&site).is_some_and(|receipt|
                    matches!(&receipt.payload, CommittedPayload::RoomTx(p) if p.needs_atomic_xlinks()))
                {
                    return Err(ATOMIC_XLINKS_NEEDS_UPGRADE.into());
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
            let want_media_channel = caps.supports_media_channel();
            let (key, overlay_tag) = self.current_overlay_key_and_tag(coord_ack_seq);
            let has_app = self.has_app.load(Ordering::Acquire);
            let app_tracks = self.app_tracks_overlay.load(Ordering::Acquire);
            let uncacheable = self.app_overlay_uncacheable.load(Ordering::Acquire);

            let check_prepared = |prepared: &PreparedOverlayIntro| -> Result<(), String> {
                if !prepared.portable_native_slots {
                    return Err("主持人新导入的单元格图片尚未就绪，请在对方保存并重新打开后再加入".into());
                }
                if prepared.min_layout_gen > caps.protocol_gen
                    || (!caps.supports_extended_layout()
                        && lock_unpoison(&self.transactions).min_layout_gen > caps.protocol_gen)
                {
                    return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
                }
                if prepared.min_content_gen >= sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT && !caps.supports_native_shift() {
                    return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
                }
                if !caps.table_image_sync && prepared.has_cell_images {
                    return Err("此工作簿含单元格图片，请升级客户端后加入".into());
                }
                if !caps.supports_filter_time()
                    && (prepared.has_filter_time
                        || lock_unpoison(&self.transactions).used_filter_time)
                {
                    return Err("此工作簿含时分秒筛选，请升级客户端后加入".into());
                }
                if !caps.supports_chart_filter_sync() && prepared.has_chart_filters {
                    return Err("此工作簿含图表筛选配置，请升级客户端后加入".into());
                }
                if !supports_current_overlay
                    && let Some(err) = prepared.legacy_v190_err
                {
                    return Err(err.into());
                }
                Ok(())
            };

            let read_cached = || -> Option<Arc<PreparedOverlayIntro>> {
                let cache = lock_unpoison(&self.overlay_cache);
                if want_media_channel {
                    cache.cached.clone()
                } else {
                    cache
                        .legacy_cached
                        .clone()
                        .or_else(|| (!has_app).then(|| cache.cached.clone()).flatten())
                }
            };

            if !has_app {
                let cached = read_cached();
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
            } else if app_tracks && !uncacheable {
                let cached = read_cached();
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
                let slot = if want_media_channel {
                    &mut cache.in_flight
                } else {
                    &mut cache.legacy_in_flight
                };
                if let Some(existing) = slot.as_ref().filter(|f| f.key == key) {
                    CaptureRole::Follower(existing.clone())
                } else {
                    let flight = InFlightOverlayCapture::new(key);
                    *slot = Some(flight.clone());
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
                    if self.current_overlay_key_and_tag(cur_coord_ack_seq).0 == key {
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
                        want_media_channel: bool,
                        flight: Arc<InFlightOverlayCapture>,
                        resolved: bool,
                    }
                    impl Drop for FlightCleanup<'_> {
                        fn drop(&mut self) {
                            if !self.resolved {
                                let mut c = lock_unpoison(self.cache);
                                let slot = if self.want_media_channel {
                                    &mut c.in_flight
                                } else {
                                    &mut c.legacy_in_flight
                                };
                                if slot
                                    .as_ref()
                                    .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
                                {
                                    *slot = None;
                                }
                                self.flight.resolve(Err("无法取得宿主元数据快照，请重试".into()));
                            }
                        }
                    }

                    let mut cleanup = FlightCleanup {
                        cache: &self.overlay_cache,
                        want_media_channel,
                        flight: flight.clone(),
                        resolved: false,
                    };
                    let (tx, rx) = channel();
                    #[cfg(test)]
                    self.overlay_capture_requests.fetch_add(1, Ordering::AcqRel);
                    let cap_event = if want_media_channel {
                        NetEvent::CaptureCellShiftOverlay(tx)
                    } else {
                        NetEvent::CaptureLegacyInlineOverlay(tx)
                    };
                    if self.events.send(cap_event).is_err() {
                        let mut c = lock_unpoison(&self.overlay_cache);
                        let slot = if want_media_channel {
                            &mut c.in_flight
                        } else {
                            &mut c.legacy_in_flight
                        };
                        if slot.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                            *slot = None;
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
                            let slot = if want_media_channel {
                                &mut c.in_flight
                            } else {
                                &mut c.legacy_in_flight
                            };
                            if slot.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                                *slot = None;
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
                    let (cur_key, cur_tag) = self.current_overlay_key_and_tag(cur_coord_ack_seq);
                    {
                        let mut c = lock_unpoison(&self.overlay_cache);
                        let slot = if want_media_channel {
                            &mut c.in_flight
                        } else {
                            &mut c.legacy_in_flight
                        };
                        if slot.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                            *slot = None;
                        }
                        if cur_key == key
                            && cur_tag == overlay_tag
                            && self.app_tracks_overlay.load(Ordering::Acquire)
                            && !self.app_overlay_uncacheable.load(Ordering::Acquire)
                        {
                            if want_media_channel {
                                c.cached = Some(prepared.clone());
                            } else {
                                c.legacy_cached = Some(prepared.clone());
                            }
                            self.cached_overlay_tag.store(cur_tag, Ordering::Release);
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
    pub(super) fn needs_native_snapshot(&self) -> bool {
        self.overlay
            .as_ref()
            .is_some_and(|o| o.min_content_gen >= sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT)
    }

    pub(super) fn send(
        &self,
        tx: &std::sync::mpsc::SyncSender<IntroFrame>,
        use_compact_v8: bool,
    ) -> bool {
        let Some(overlay) = &self.overlay else {
            return true;
        };
        let Some(parts) = overlay.encoded_parts(use_compact_v8) else {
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
    pub(crate) fn sync_app_overlay_state_stamped(
        &self,
        wb: &sheetcore::Workbook,
        doc_gen: u64,
        wb_epoch: u64,
        manual_calc: bool,
    ) {
        if let Some(host) = &self.shift_host {
            host.sync_app_overlay_state_with_stamp(
                wb,
                Some((doc_gen, wb_epoch)),
                manual_calc,
                false,
            );
        }
    }
    pub(crate) fn note_app_overlay_captured(&self, wb: &sheetcore::Workbook, manual_calc: bool) {
        if let Some(host) = &self.shift_host {
            host.sync_app_overlay_state(wb, manual_calc, true);
        }
    }
    #[cfg(test)]
    pub(crate) fn overlay_hash_runs_for_test(&self) -> u64 {
        self.shift_host
            .as_ref()
            .map_or(0, |h| h.overlay_hash_runs.load(Ordering::Acquire))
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
    pub(crate) fn host_shift_pending_ack(&self) -> bool {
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
        if patch.needs_extended_layout() && !self.supports_extended_layout() {
            return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
        }
        if patch.needs_native_shift() && !self.supports_native_shift() {
            return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
        }
        if let Some(host) = self.shift_host.clone() {
            if self.pending_structure.swap(true, Ordering::AcqRel) {
                return Err("正在等待宿主确认上一项结构操作".into());
            }
            *lock_unpoison(&self.shift_pending) = Some((id, phase, patch.clone()));
            let revision = self.structure_seen();
            let site = self.site;
            let pending = self.shift_pending.clone();
            spawn_collecting_thread(move || {
                let precomputed = {
                    let has_peers = !lock_unpoison(&host.roster).peers.is_empty();
                    if has_peers {
                        serialize_and_hash_cell_shift(&patch).map(|(json, digest)| {
                            #[cfg(test)]
                            {
                                lock_unpoison(&host.transactions).cell_shift_json_serializations += 1;
                            }
                            (digest, Some(json))
                        })
                    } else {
                        fingerprint(&patch).map(|digest| (digest, None))
                    }
                };
                match precomputed {
                    Ok(pre) => {
                        if let Err(reason) = host.validate_and_commit_cached(
                            site,
                            id,
                            phase,
                            revision,
                            patch,
                            None,
                            Some(pre),
                        ) {
                            reject_pending_shift(&host.events, &pending, id, phase, reason);
                        }
                    }
                    Err(reason) => {
                        reject_pending_shift(&host.events, &pending, id, phase, reason);
                    }
                }
            });
            return Ok(());
        }
        let revision = self.structure_seen();
        if self.pending_structure.swap(true, Ordering::AcqRel) {
            return Err("正在等待宿主确认上一项结构操作".into());
        }
        *lock_unpoison(&self.shift_pending) = Some((id, phase, patch.clone()));
        if self
            .cmd
            .send(Cmd::GuestCellShiftRequest {
                conn_gen: self.connection_generation.load(Ordering::Acquire),
                site: self.site,
                id,
                phase,
                revision,
                patch,
            })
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

    fn check_room_tx_submission(&self, id: u64, patch: &RoomTxPatch) -> Result<(), String> {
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
        if patch.needs_conditional_axis_styles() && !self.supports_conditional_axis_styles() {
            return Err("协作成员版本较旧，无法同时清除行列默认格式，已取消整笔编辑".into());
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
        if patch.needs_extended_layout() && !self.supports_extended_layout() {
            return Err(EXTENDED_LAYOUT_NEEDS_UPGRADE.into());
        }
        if patch.needs_filter_time() && !self.supports_filter_time() {
            return Err(FILTER_TIME_NEEDS_UPGRADE.into());
        }
        if patch.needs_chart_filter_sync() && !self.supports_chart_filter_sync() {
            return Err(
                "协作宿主或房间成员版本较旧，请所有成员升级客户端后再使用图表筛选".into(),
            );
        }
        if patch.needs_cell_float() && !self.supports_cell_float() {
            return Err(CELL_FLOAT_NEEDS_UPGRADE.into());
        }
        if !self.supports_axis_version(patch.required_axis_version()) {
            if patch.required_axis_version() >= sheetcore::sync::AXIS_INVERSE_VERSION {
                return Err(AXIS_INVERSE_NEEDS_UPGRADE.into());
            }
            return Err("当前协作版本不支持同步插入边框，请重新连接".into());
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
        if patch.needs_band_delete_gen10() && !self.supports_band_delete_tx() {
            return Err(BAND_DELETE_NEEDS_UPGRADE.into());
        }
        if patch.needs_atomic_xlinks() && !self.supports_atomic_xlinks() {
            return Err(ATOMIC_XLINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_arrays_links_gen13() && !self.supports_paste_arrays_links() {
            return Err(PASTE_ARRAYS_LINKS_NEEDS_UPGRADE.into());
        }
        if patch.needs_native_shift() && !self.supports_native_shift() {
            return Err(NATIVE_SHIFT_NEEDS_UPGRADE.into());
        }
        Ok(())
    }

    /// A local undo can return its receipt directly when the host has validated the
    /// current workbook. Larger payloads stay on the normal background encoder.
    pub(crate) fn commit_host_rich_replay(
        &self,
        id: u64,
        patch: Arc<RoomTxPatch>,
        (observed, revision): (u64, usize),
    ) -> Result<Option<(u64, u64)>, String> {
        let Some(host) = self.shift_host.as_ref() else { return Ok(None) };
        if !matches!(&*patch, RoomTxPatch::ConditionalPaste(p) if p.rich_edit) {
            return Ok(None);
        }
        self.check_room_tx_submission(id, &patch)?;
        let Ok((json, digest)) = serialize_and_hash_bounded_json(
            &patch, sheetcore::sync::MAX_COMPACT_TEXT_BYTES, "超出同步编辑大小",
        ) else { return Ok(None) };
        if self.pending_structure.swap(true, Ordering::AcqRel) {
            return Err("正在等待宿主确认上一项结构操作".into());
        }
        let result = host.try_commit_room_tx(
            self.site, id, CellShiftPhase::Forward, revision, patch, None,
            Some((digest, Some(json))), Some(observed),
        );
        match result {
            Ok(RoomTxCommitOutcome::Committed(Some(pair))) => Ok(Some(pair)),
            Ok(_) => {
                self.pending_structure.store(false, Ordering::Release);
                Err("该协作历史步骤已处理，请核对工作簿".into())
            }
            Err(err) => {
                self.pending_structure.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    pub(crate) fn request_room_tx(
        &self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
    ) -> Result<(), String> {
        self.check_room_tx_submission(id, &patch)?;
        if let Some(host) = self.shift_host.clone() {
            if self.pending_structure.swap(true, Ordering::AcqRel) {
                return Err("正在等待宿主确认上一项结构操作".into());
            }
            *lock_unpoison(&self.room_tx_pending) = Some((id, phase, patch.clone()));
            let revision = self.structure_seen();
            let site = self.site;
            let shift_pending = self.shift_pending.clone();
            let pending = self.room_tx_pending.clone();
            let pending_structure = self.pending_structure.clone();
            spawn_collecting_thread(move || {
                let precomputed = {
                    let has_peers = !lock_unpoison(&host.roster).peers.is_empty();
                    if has_peers {
                        serialize_and_hash_room_tx(&patch).map(|(json, digest)| {
                            #[cfg(test)]
                            {
                                lock_unpoison(&host.transactions).room_tx_json_serializations += 1;
                            }
                            (digest, Some(json))
                        })
                    } else {
                        fingerprint_room_tx(&patch).map(|digest| (digest, None))
                    }
                };
                match precomputed {
                    Ok(pre) => match host.validate_and_commit_room_tx_cached(
                        site,
                        id,
                        phase,
                        revision,
                        patch,
                        None,
                        Some(pre),
                    ) {
                        Ok(RoomTxCommitOutcome::Committed(_)) => {}
                        Ok(RoomTxCommitOutcome::AlreadyCommitted) => {
                            let shift = lock_unpoison(&shift_pending);
                            let mut entry = lock_unpoison(&pending);
                            if entry
                                .as_ref()
                                .is_some_and(|(expected, mode, _)| *expected == id && *mode == phase)
                            {
                                entry.take();
                                if shift.is_none() {
                                    pending_structure.store(false, Ordering::Release);
                                }
                            }
                        }
                        Err(reason) => {
                            reject_pending_room_tx(&host.events, &pending, id, phase, reason);
                        }
                    },
                    Err(reason) => {
                        reject_pending_room_tx(&host.events, &pending, id, phase, reason);
                    }
                }
            });
            return Ok(());
        }
        let revision = self.structure_seen();
        if self.pending_structure.swap(true, Ordering::AcqRel) {
            return Err("正在等待宿主确认上一项结构操作".into());
        }
        *lock_unpoison(&self.room_tx_pending) = Some((id, phase, patch.clone()));
        if self
            .cmd
            .send(Cmd::GuestRoomTxRequest {
                conn_gen: self.connection_generation.load(Ordering::Acquire),
                site: self.site,
                id,
                phase,
                revision,
                patch,
            })
            .is_err()
        {
            self.finish_structure();
            return Err("协作发送队列已关闭".into());
        }
        Ok(())
    }

    pub(crate) fn pivot_recompute_ts(
        first_ts: u64,
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> Option<u64> {
        if patch.recompute_targets.is_empty() {
            None
        } else {
            Some(first_ts.saturating_add(patch.cell_op_count() as u64))
        }
    }

    pub(crate) fn pivot_sync_patch_fits_wire_limit(
        patch: &sheetcore::pivot_sync::PivotSyncPatch,
    ) -> bool {
        check_pivot_sync_wire_len(patch).is_ok()
    }

    pub(crate) fn note_host_pivot_sync_applied(&self, seq: u64) {
        if let Some(host) = &self.shift_host {
            host.note_host_pivot_sync_applied(seq);
        }
    }

    pub(crate) fn record_host_pivot_undo_boundary(
        &self,
        top_undo: Option<u64>,
        top_redo: Option<u64>,
    ) {
        if let Some(host) = &self.shift_host {
            lock_unpoison(&host.transactions).host_pivot_undo_boundary = (top_undo, top_redo);
        }
    }

    pub(crate) fn host_pivot_undo_boundary(&self) -> (Option<u64>, Option<u64>) {
        self.shift_host
            .as_ref()
            .map_or((None, None), |host| {
                lock_unpoison(&host.transactions).host_pivot_undo_boundary
            })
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
        host.commit_host_pivot_sync(self.site, id, None, patch, fresh_overlay, None)
    }

    /// Answer the host's own pivot edits as if another member's were still on the way.
    #[cfg(test)]
    pub(crate) fn refuse_host_pivots_for_test(&self, refuse: bool) {
        let host = self.shift_host.as_ref().expect("hosting");
        lock_unpoison(&host.transactions).remote_pivot_seq = if refuse { u64::MAX } else { 0 };
    }

    pub(crate) fn commit_host_pivot_sync_checked(
        &self,
        id: u64,
        expected_applied_seq: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        fresh_overlay: Option<CellShiftOverlay>,
        seen: Option<&sheetcore::sync::Peer>,
    ) -> Result<(u64, u64), String> {
        let Some(host) = &self.shift_host else {
            return Err("仅宿主可直接提交透视表同步".into());
        };
        host.commit_host_pivot_sync(
            self.site,
            id,
            Some(expected_applied_seq),
            patch,
            fresh_overlay,
            seen,
        )
    }

    /// See [`sheetcore::undo::UndoStack::begin_host_history_with_links`].
    pub(crate) fn seed_room_history(&self, step: &sheetcore::undo::CarriedRoomStep) {
        if let Some(host) = &self.shift_host {
            let patch = RoomTxPatch::from((*step.patch).clone());
            if let Err(reason) =
                host.seed_room_history(self.site, step.transaction, &patch, step.undone)
            {
                eprintln!("[room] step from before sharing cannot be replayed: {reason}");
            }
        }
    }

    pub(crate) fn sync_host_pivot_recompute_cells(
        &self,
        pivot_seq: u64,
        ops: Vec<Op>,
        styles: Vec<(usize, u32, u32, Option<sheetcore::style::CellStyle>)>,
        fresh_overlay: Option<CellShiftOverlay>,
    ) {
        if let Some(host) = &self.shift_host {
            host.sync_host_recomputed_cells(pivot_seq, ops, styles, fresh_overlay);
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

    #[cfg(test)]
    pub(crate) fn set_pivot_sync_cap_for_test(&self, enabled: bool) {
        self.pivot_sync_cap.store(enabled, Ordering::Release);
    }

    pub(crate) fn request_pivot_sync(
        &self,
        id: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) -> Result<(), String> {
        self.request_pivot_sync_checked(id, patch)
            .map_err(|(_, reason)| reason)
    }

    /// Submit a guest `PivotSyncRequest`, returning `Err((true, reason))` for permanent
    /// invalid/oversize payload rejections and `Err((false, reason))` for transient
    /// disconnect / unsupported-host failures.
    pub(crate) fn request_pivot_sync_checked(
        &self,
        id: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    ) -> Result<(), (bool, String)> {
        if id == 0 || !patch.wire_valid() {
            return Err((true, "无效的透视表同步操作".into()));
        }
        if let Err(reason) = check_pivot_sync_wire_len(&patch) {
            return Err((true, reason));
        }
        if !self.is_live() || !self.pivot_sync_cap.load(Ordering::Acquire) {
            return Err((false, "协作连接不可用或宿主不支持透视表同步".into()));
        }
        if patch.external.is_some() && (!self.supports_pivot_dynamic() || self.pivot_wire_cap.load(Ordering::Acquire) < 2) {
            return Err((true, "请主持人升级客户端后再操作外部透视表".into()));
        }
        if patch.needs_pivot_dynamic() && !self.supports_pivot_dynamic() {
            return Err((true, PIVOT_DYNAMIC_NEEDS_UPGRADE.into()));
        }
        if patch.needs_extended_layout() && !self.supports_extended_layout() {
            return Err((false, EXTENDED_LAYOUT_NEEDS_UPGRADE.into()));
        }
        let revision = self.structure_seen();
        if self
            .cmd
            .send(Cmd::GuestPivotSyncRequest {
                conn_gen: self.connection_generation.load(Ordering::Acquire),
                site: self.site,
                id,
                revision,
                patch,
            })
            .is_err()
        {
            return Err((false, "协作发送队列已关闭".into()));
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

    #[test]
    fn workbook_overlay_fingerprint_soundness_and_seed_rebaseline() {
        // 1. Same-count spilled coordinate changes must change the hash.
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].spilled.insert(sheetcore::CellRef::new(1, 1));
        let h1 = workbook_overlay_hash(&wb, false).expect("small workbook cacheable");
        wb.sheets[0].spilled.remove(&sheetcore::CellRef::new(1, 1));
        wb.sheets[0].spilled.insert(sheetcore::CellRef::new(1, 2));
        let h2 = workbook_overlay_hash(&wb, false).expect("small workbook cacheable");
        assert_ne!(h1, h2, "same-count spilled coordinate change must alter fingerprint");

        // 2. Lazy picture (`data: None`) binds `wb.path` into the fingerprint.
        wb.path = Some(std::path::PathBuf::from("a.xlsx"));
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: None,
            ext: "png".into(),
            name: "Pic1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        let hp1 = workbook_overlay_hash(&wb, false).unwrap();
        wb.path = Some(std::path::PathBuf::from("b.xlsx"));
        let hp2 = workbook_overlay_hash(&wb, false).unwrap();
        assert_ne!(hp1, hp2, "wb.path change with lazy picture must alter fingerprint");

        // 3. Large (> 4096) metadata maps must bail out to `None` (uncacheable, never stale).
        let mut big_notes = sheetcore::Workbook::new_blank();
        for r in 0..4097u32 {
            big_notes.sheets[0].notes.insert(
                sheetcore::CellRef::new(r, 0),
                sheetcore::notes::Note {
                    r,
                    c: 0,
                    text: format!("n{r}"),
                    author: String::new(),
                },
            );
        }
        assert!(
            workbook_overlay_hash(&big_notes, false).is_none(),
            "notes.len() > 4096 must bail out to uncacheable"
        );

        let mut uniform_row_styles = sheetcore::Workbook::new_blank();
        for r in 0..4097u32 {
            uniform_row_styles.sheets[0].row_styles.insert(r, 1);
        }
        assert!(
            workbook_overlay_hash(&uniform_row_styles, false).is_some(),
            "contiguous uniform row_styles (span_count == 1) must stay cacheable"
        );

        let mut big_row_styles = sheetcore::Workbook::new_blank();
        for r in 0..4097u32 {
            big_row_styles.sheets[0].row_styles.insert(r * 2, 1);
        }
        assert!(
            workbook_overlay_hash(&big_row_styles, false).is_none(),
            "row_styles.span_count() > 4096 must bail out to uncacheable"
        );

        let mut big_lit_chart = sheetcore::Workbook::new_blank();
        let mut ch = sheetcore::charts::Chart::default();
        let mut ser = sheetcore::charts::Series::default();
        ser.vals = vec![1.0; 4097];
        ch.series.push(ser);
        big_lit_chart.sheets[0].charts.push(ch);
        assert!(
            workbook_overlay_hash(&big_lit_chart, false).is_none(),
            "literal-only chart series > 4096 points must bail out to uncacheable"
        );
        // Cell-backed chart series > 4096 points uses content_hash() + refs and stays cacheable.
        big_lit_chart.sheets[0].charts[0].series[0].val_ref = "Sheet1!$A$1:$A$4097".into();
        let hc1 = workbook_overlay_hash(&big_lit_chart, false)
            .expect("cell-backed chart must stay cacheable");
        big_lit_chart.sheets[0].charts[0].title = "Updated Title".into();
        let hc2 = workbook_overlay_hash(&big_lit_chart, false).unwrap();
        assert_ne!(hc1, hc2, "chart title change must alter fingerprint");
        big_lit_chart.sheets[0].charts[0].hidden_categories = vec![1, 3];
        let hc3 = workbook_overlay_hash(&big_lit_chart, false).unwrap();
        assert_ne!(hc2, hc3, "chart hidden_categories change must alter fingerprint");
        big_lit_chart.sheets[0].charts[0].series_name_mode =
            sheetcore::charts::ChartNameSource::None;
        let hc4 = workbook_overlay_hash(&big_lit_chart, false).unwrap();
        assert_ne!(hc3, hc4, "chart series_name_mode change must alter fingerprint");
        big_lit_chart.sheets[0].charts[0].cat_name_mode =
            sheetcore::charts::ChartNameSource::None;
        let hc5 = workbook_overlay_hash(&big_lit_chart, false).unwrap();
        assert_ne!(hc4, hc5, "chart cat_name_mode change must alter fingerprint");
        big_lit_chart.sheets[0].charts[0].hidden_categories = (0..4097).collect();
        assert!(
            workbook_overlay_hash(&big_lit_chart, false).is_none(),
            "chart hidden_categories > 4096 must bail out to uncacheable"
        );

        // 4. `store_seeded_overlay` followed by `sync_app_overlay_state` must re-baseline
        //    cleanly without self-invalidating the freshly seeded cache.
        let (host_net, _port) = crate::net::host_for_test(1, "Host", "rebaseline", "pw");
        let host = host_net.shift_host.as_ref().unwrap();
        let mut wb_seed = sheetcore::Workbook::new_blank();
        let mut peer = sheetcore::sync::Peer::new(1);
        peer.seed_workbook(&wb_seed);
        host_net.seed_snapshot(
            &peer,
            &wb_seed,
            sheetcore::sync::Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        host.sync_app_overlay_state(&wb_seed, false, false);
        assert!(host.has_live_cached_overlay_fast());
        let rev_before = host.app_overlay_rev.load(Ordering::Acquire);

        // Simulate host-applied pivot/recompute commit updating wb + calling `store_seeded_overlay`.
        wb_seed.sheets[0].merges.push((3, 0, 3, 2));
        let (ov_rev, save_gen, ov_tag) = {
            let mut wm = lock_unpoison(&host.wm);
            wm.bump_overlay_rev();
            (wm.overlay_rev, wm.save_gen, wm.current_overlay_tag())
        };
        host.store_seeded_overlay(
            ov_rev,
            save_gen,
            ov_tag,
            CellShiftOverlay::capture(&wb_seed),
        );
        assert!(host.has_live_cached_overlay_fast());

        // Next frame's `sync_app_overlay_state` must NOT bump `app_overlay_rev` or drop the cache.
        host.sync_app_overlay_state(&wb_seed, false, false);
        assert_eq!(
            host.app_overlay_rev.load(Ordering::Acquire),
            rev_before,
            "re-baseline after store_seeded_overlay must not self-invalidate cache"
        );
        assert!(host.has_live_cached_overlay_fast());

        // Subsequent local-only edit AFTER re-baseline MUST invalidate immediately.
        wb_seed.sheets[0].charts.push(sheetcore::charts::Chart {
            title: "PostSeed".into(),
            ..Default::default()
        });
        host.sync_app_overlay_state(&wb_seed, false, false);
        assert_eq!(host.app_overlay_rev.load(Ordering::Acquire), rev_before + 1);
        assert!(!host.has_live_cached_overlay_fast());
        host_net.shutdown();
    }

    #[test]
    fn bounded_sha256_writer_matches_serde_to_vec_and_enforces_exact_wire_limits() {
        use std::io::Write as _;
        use sheetcore::sync::MAX_ROOM_TX_WIRE_JSON_BYTES;

        // 1. Direct exact-boundary streaming test at MAX_ROOM_TX_WIRE_JSON_BYTES & +1!
        let chunk = vec![b'x'; 64 * 1024];
        let mut ok_writer = BoundedSha256Writer::new(MAX_ROOM_TX_WIRE_JSON_BYTES);
        let mut ref_hasher = Sha256::new();
        let mut remaining = MAX_ROOM_TX_WIRE_JSON_BYTES;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            ok_writer.write_all(&chunk[..take]).unwrap();
            ref_hasher.update(&chunk[..take]);
            remaining -= take;
        }
        assert!(!ok_writer.overflowed);
        assert_eq!(ok_writer.written, MAX_ROOM_TX_WIRE_JSON_BYTES);
        let mut expected_exact = [0u8; 32];
        expected_exact.copy_from_slice(&ref_hasher.finalize());
        assert_eq!(ok_writer.finish(), expected_exact);

        let mut fail_writer = BoundedSha256Writer::new(MAX_ROOM_TX_WIRE_JSON_BYTES);
        let mut rem2 = MAX_ROOM_TX_WIRE_JSON_BYTES;
        while rem2 > 0 {
            let take = rem2.min(chunk.len());
            fail_writer.write_all(&chunk[..take]).unwrap();
            rem2 -= take;
        }
        assert!(fail_writer.write_all(&[b'y']).is_err());
        assert!(fail_writer.overflowed);

        // 2. Bit-for-bit parity vs serde_json::to_vec across small & multi-block RoomTxPatch payloads.
        let mut big_names = Vec::new();
        for i in 0..300u32 {
            big_names.push((
                format!("Range_{i:04}"),
                None,
                format!("Sheet1!$A${}:$Z${} /* 中文摘要测试 #{i} */", i + 1, i + 100),
            ));
        }
        let patches: Vec<RoomTxPatch> = vec![
            RoomTxPatch::DefinedNames(sheetcore::tx::DefinedNamesPatch {
                sheet_names: vec![(0, "Sheet1".into())],
                before: Vec::new(),
                after: big_names,
            }),
            RoomTxPatch::DeleteRowIntervals(
                sheetcore::room_tx::DeleteRowIntervalsPatch::prepare(
                    &{
                        let mut wb = sheetcore::Workbook::new_blank();
                        for r in 0..40u32 {
                            wb.sheets[0].set(
                                r,
                                0,
                                sheetcore::Cell {
                                    value: sheetcore::Value::Number(r as f64),
                                    formula: None,
                                },
                            );
                        }
                        wb
                    },
                    0,
                    vec![(2, 3), (10, 12), (25, 25)],
                    None,
                )
                .unwrap(),
            ),
        ];

        for patch in &patches {
            let vec_bytes = serde_json::to_vec(patch).unwrap();
            assert!(
                vec_bytes.len() > 4096 || matches!(patch, RoomTxPatch::DeleteRowIntervals(_)),
                "exercise multi-4KiB buffer flushes"
            );
            let expected_digest = sha256_bytes(&vec_bytes);
            assert_eq!(fingerprint_room_tx(patch).unwrap(), expected_digest);

            let (cached_json, cached_digest) = serialize_and_hash_room_tx(patch).unwrap();
            assert_eq!(cached_json.as_bytes(), vec_bytes.as_slice());
            assert_eq!(cached_digest, expected_digest);

            // Exact boundary accept (`limit == len`) and reject (`limit == len - 1`).
            assert_eq!(
                fingerprint_bounded_json(patch, vec_bytes.len(), "too big").unwrap(),
                expected_digest
            );
            assert_eq!(
                fingerprint_bounded_json(patch, vec_bytes.len() - 1, "too big").unwrap_err(),
                "too big"
            );
            assert_eq!(
                serialize_and_hash_bounded_json(patch, vec_bytes.len(), "too big").unwrap(),
                (cached_json, expected_digest)
            );
            assert_eq!(
                serialize_and_hash_bounded_json(patch, vec_bytes.len() - 1, "too big").unwrap_err(),
                "too big"
            );
        }
    }

    #[test]
    fn pre_encoded_room_tx_wire_lines_are_bit_identical_to_serde_msg() {
        let patch = Arc::new(RoomTxPatch::DefinedNames(
            sheetcore::tx::DefinedNamesPatch {
                sheet_names: vec![(0, "Sheet1".into()), (1, "汇总表".into())],
                before: Vec::new(),
                after: vec![("TaxRate".into(), Some(0), "\"含引号与\\反斜杠\"".into())],
            },
        ));
        let (patch_json, _) = serialize_and_hash_room_tx(&patch).unwrap();

        for phase in [CellShiftPhase::Forward, CellShiftPhase::Undo, CellShiftPhase::Redo] {
            let req_expected = serde_json::to_string(&Msg::RoomTxRequest {
                site: 7,
                id: 42,
                phase,
                revision: 13,
                patch: patch.clone(),
            })
            .unwrap();
            let req_fast = encode_room_tx_request_line_bounded(
                7,
                42,
                phase,
                13,
                &patch,
                req_expected.len(),
            )
            .unwrap();
            assert_eq!(req_fast, req_expected, "RoomTxRequest mismatch for {phase:?}");
            assert!(
                encode_room_tx_request_line_bounded(
                    7,
                    42,
                    phase,
                    13,
                    &patch,
                    req_expected.len() - 1,
                )
                .is_err(),
                "RoomTxRequest must reject encoded wire line > limit"
            );

            let com_expected = serde_json::to_string(&Msg::RoomTxCommitted {
                site: 7,
                id: 42,
                phase,
                first_ts: 1001,
                seq: 88,
                patch: patch.clone(),
            })
            .unwrap();
            let com_fast = encode_room_tx_committed_line(7, 42, phase, 1001, 88, &patch_json);
            assert_eq!(com_fast, com_expected, "RoomTxCommitted mismatch for {phase:?}");
        }
    }

    #[test]
    fn stage25_off_ui_request_room_tx_and_conditional_paste_noop_cache_parity() {
        let _env = crate::test_env::TestEnv::new("stage25-off-ui-room-tx");
        let (host, port) = crate::net::tests::host_for_test(1, "Host", "doc", "pw");

        let mut wb = sheetcore::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(10.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(20.0),
                formula: None,
            },
        );
        let mut peer = sheetcore::sync::Peer::new(1);
        peer.seed_workbook(&wb);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );

        let guest = crate::net::join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .expect("guest connect");
        let wait_evt = |net: &Net, pred: fn(&NetEvent) -> bool| -> NetEvent {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let e = net
                    .events
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("timed out waiting for expected NetEvent");
                if pred(&e) {
                    return e;
                }
            }
        };
        let _ = wait_evt(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
        let _ = wait_evt(&guest, |e| {
            matches!(
                e,
                NetEvent::SnapshotDone
                    | NetEvent::PreparedSnapshotDone(_)
                    | NetEvent::DeltaSnapshotDone(_)
            )
        });

        // 1. AxisStructural Forward + Undo + Redo via off-UI `request_room_tx` (with peer connected -> PreEncoded wire path!).
        let axis_patch = Arc::new(RoomTxPatch::AxisStructural(
            sheetcore::room_tx::AxisStructuralPatch::prepare(
                &wb,
                0,
                sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 },
            )
            .expect("prepare delete row"),
        ));
        for (phase, expected_forward) in [
            (CellShiftPhase::Forward, true),
            (CellShiftPhase::Undo, false),
            (CellShiftPhase::Redo, true),
        ] {
            host.request_room_tx(9001, phase, axis_patch.clone())
                .expect("off-UI request_room_tx should accept immediately");
            let NetEvent::CheckRoomTx { patch, reply, .. } =
                wait_evt(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
            else {
                unreachable!()
            };
            assert!(Arc::ptr_eq(&patch, &axis_patch));
            reply.send(Ok(patch)).unwrap();
            let NetEvent::RoomTxCommitted {
                id: h_id,
                phase: h_phase,
                seq: h_seq,
                patch: h_patch,
                ..
            } = wait_evt(&host, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
            else {
                unreachable!()
            };
            assert_eq!((h_id, h_phase), (9001, phase));
            assert!(Arc::ptr_eq(&h_patch, &axis_patch));
            host.finish_structure();
            host.ack_room_tx(h_seq);

            let NetEvent::RoomTxCommitted {
                id: g_id,
                phase: g_phase,
                seq: g_seq,
                patch: g_patch,
                ..
            } = wait_evt(&guest, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
            else {
                unreachable!()
            };
            assert_eq!((g_id, g_phase), (9001, phase));
            assert_eq!(g_seq, h_seq);
            assert_eq!(*g_patch, *axis_patch, "guest decoded PreEncoded mismatch for {phase:?}");
            guest.ack_room_tx(g_seq);
            assert!(axis_patch.apply(&mut wb, expected_forward));
            // Give the guest's RoomTxAck TCP frame a brief moment to reach host before next phase.
            std::thread::sleep(Duration::from_millis(30));
        }

        // 2. ConditionalPaste no-op canonical_forward returning a FRESH Arc must reuse precomputed digest/JSON
        //    via `conditional_paste_wire_identical` AND distinguish signed-zero floats (-0.0 vs +0.0)!
        let mut after_cp = wb.clone();
        after_cp.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(0.0),
                formula: None,
            },
        );
        let cp_pos = sheetcore::cell_shift_patch::ConditionalPastePatch::between(
            &wb, &after_cp, 0, true, false,
        )
        .expect("cp_pos");
        let mut cp_neg = cp_pos.clone();
        cp_neg.cells[0].after.value = sheetcore::sync::ValueWire::Number(-0.0);
        assert_eq!(cp_pos, cp_neg, "Rust PartialEq treats +0.0 == -0.0");
        assert!(
            !conditional_paste_wire_identical(&cp_pos, &cp_neg),
            "wire-identical guard must reject +0.0 vs -0.0"
        );
        assert!(conditional_paste_wire_identical(&cp_pos, &cp_pos.clone()));

        let cp_arc = Arc::new(RoomTxPatch::ConditionalPaste(cp_pos.clone()));
        host.request_room_tx(9002, CellShiftPhase::Forward, cp_arc.clone())
            .expect("submit conditional paste");
        let NetEvent::CheckRoomTx { reply, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            unreachable!()
        };
        // Deliberately wrap a fresh cloned Arc (NOT Arc::ptr_eq!) just like `canonical_forward`.
        let fresh_clone_arc = Arc::new(RoomTxPatch::ConditionalPaste(cp_pos));
        assert!(!Arc::ptr_eq(&fresh_clone_arc, &cp_arc));
        reply.send(Ok(fresh_clone_arc)).unwrap();
        let NetEvent::RoomTxCommitted {
            id: h_id,
            patch: h_patch,
            ..
        } = wait_evt(&host, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(h_id, 9002);
        // Same-as-request path reuses the original request Arc!
        assert!(Arc::ptr_eq(&h_patch, &cp_arc));
        host.finish_structure();

        let NetEvent::RoomTxCommitted {
            id: g_id,
            patch: g_patch,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(g_id, 9002);
        assert_eq!(*g_patch, *cp_arc);

        guest.shutdown();
        host.shutdown();
    }

    #[test]
    fn prepared_overlay_refuses_local_vm_before_compact_or_legacy_encoding() {
        use crate::{data_reorder::vm05, test_env::TestEnv};
        let env = TestEnv::new("vm05-no-ephemeral-intro");
        let book = vm05::source(&env.path("vm.xlsx"), vm05::Seed::Rows);
        assert!(book.shared_disk_digest_for_current_path().is_some());
        let good = CellShiftOverlay::capture_deferred_media(&book, &BTreeMap::new());
        assert!(good.wire_valid() && good.allows_native_intro(&book, Some(&book.sheets)));
        let key = OverlayCacheKey {
            overlay_rev: 3,
            save_gen: 1,
            app_overlay_rev: 2,
            coord_ack_seq: 42,
        };
        // Keep the *same* document digest and the same error cell. Change one slot.
        let mut doc = serde_json::to_value(&good).unwrap();
        let first = &mut doc["sheets"][0]["native_vm"][0][1];
        assert_eq!(first.as_u64(), Some(1));
        *first = serde_json::json!(0x8000_0001u32);
        let bad: CellShiftOverlay = serde_json::from_value(doc).unwrap();
        assert!(!bad.wire_valid());
        assert!(!bad.allows_native_intro(&book, Some(&book.sheets)));
        let pending = PreparedOverlayIntro::from_overlay(key, bad);
        for compact in [false, true] {
            assert!(pending.encoded_parts(compact).is_none());
        }
        assert_eq!(pending.encode_calls(), 0);
        let ok = PreparedOverlayIntro::from_overlay(key, good);
        for compact in [true, false] {
            assert!(ok.encoded_parts(compact).is_some());
        }
        assert_eq!(ok.encode_calls(), 1);
    }

    #[test]
    fn overlay_intro_v8_compact_binary_eliminates_hex_bloat_and_falls_back_for_gen7() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].merges.push((0, 0, 0, 3));
        wb.names
            .push(("SalesTotal".into(), None, "Sheet1!$A$1:$D$100".into()));
        let filler = "财务核对明细数据".repeat(20);
        for r in 0..1200u32 {
            wb.sheets[0].notes.insert(
                sheetcore::CellRef::new(r, 0),
                sheetcore::notes::Note {
                    r,
                    c: 0,
                    text: format!("批注内容-{r:04}-{filler}"),
                    author: "Auditor".into(),
                },
            );
        }
        let overlay = CellShiftOverlay::capture(&wb);
        let expected_raw = serde_json::to_vec(&overlay).unwrap();
        assert!(
            expected_raw.len() > sheetcore::sync::MAX_COMPACT_OVERLAY_PART_BYTES,
            "test overlay should span multiple 512 KiB chunks (got {} bytes)",
            expected_raw.len()
        );
        let key = OverlayCacheKey {
            overlay_rev: 3,
            save_gen: 1,
            app_overlay_rev: 2,
            coord_ack_seq: 42,
        };
        let prepared = Arc::new(PreparedOverlayIntro::from_overlay(key, overlay.clone()));

        // 1. Gen 8 compact binary path: zero hex encode, LZ4 compressed, cached on repeat calls.
        let v8_parts_1 = prepared.encoded_parts(true).expect("v8 compact parts");
        let v8_parts_2 = prepared.encoded_parts(true).expect("v8 cached parts");
        assert!(Arc::ptr_eq(&v8_parts_1, &v8_parts_2));
        assert_eq!(prepared.encode_calls(), 1);
        assert_eq!(
            prepared.legacy_encode_calls(),
            0,
            "Gen 8-only joiners must never trigger legacy hex JSON encoding"
        );
        assert!(v8_parts_1.len() >= 2);

        let mut v8_reassembled = Vec::with_capacity(expected_raw.len());
        let mut v8_uncompressed_total = 0usize;
        for (idx, frame) in v8_parts_1.iter().enumerate() {
            assert!(frame.is_compact_bin(), "v8 overlay frame must be compact binary");
            assert_eq!(
                frame.compression(),
                sheetcore::wire::WireCompression::Lz4,
                "compressible v8 overlay chunk must use LZ4"
            );
            let raw_compact = frame
                .decode_compact_bytes()
                .expect("decode v8 compact frame");
            v8_uncompressed_total += raw_compact.len();
            assert_eq!(raw_compact[0], sheetcore::sync::COMPACT_TAG_OVERLAY_PART);
            let Some(Msg::CellShiftOverlayPart {
                seq,
                index,
                last,
                data,
                raw_data,
            }) = sheetcore::sync::decode_msg_compact(&raw_compact)
            else {
                panic!("expected decoded CellShiftOverlayPart");
            };
            assert_eq!(seq, 42);
            assert_eq!(index, idx as u32);
            assert_eq!(last, idx + 1 == v8_parts_1.len());
            assert!(data.is_empty(), "compact v8 overlay part must carry zero hex string");
            v8_reassembled.extend_from_slice(&raw_data);
        }
        assert_eq!(v8_reassembled, expected_raw);
        let parsed_v8: CellShiftOverlay = serde_json::from_slice(&v8_reassembled).unwrap();
        assert!(parsed_v8.wire_valid());

        // 2. Lazy Gen 7 fallback: transcodes from cached compact parts once and caches hex JSON.
        let v7_parts_1 = prepared.encoded_parts(false).expect("v7 legacy parts");
        let v7_parts_2 = prepared.encoded_parts(false).expect("v7 cached parts");
        assert!(Arc::ptr_eq(&v7_parts_1, &v7_parts_2));
        assert_eq!(
            prepared.encode_calls(),
            1,
            "lazy Gen 7 fallback must not re-serialize CellShiftOverlay"
        );
        assert_eq!(prepared.legacy_encode_calls(), 1);
        assert_eq!(v7_parts_1.len(), v8_parts_1.len());

        let mut v7_reassembled = Vec::with_capacity(expected_raw.len());
        let mut v7_uncompressed_total = 0usize;
        for (idx, frame) in v7_parts_1.iter().enumerate() {
            assert!(!frame.is_compact_bin(), "Gen 7 overlay frame must be JSON text");
            assert_ne!(
                frame.compression(),
                sheetcore::wire::WireCompression::Lz4,
                "Gen 7 overlay frame must never emit LZ4"
            );
            let plain = frame.decode_plain_bytes().expect("decode v7 plain frame");
            v7_uncompressed_total += plain.len();
            let Msg::CellShiftOverlayPart {
                seq,
                index,
                last,
                data,
                raw_data,
            } = serde_json::from_slice::<Msg>(&plain).expect("parse Gen 7 JSON overlay part")
            else {
                panic!("expected JSON CellShiftOverlayPart");
            };
            assert_eq!(seq, 42);
            assert_eq!(index, idx as u32);
            assert_eq!(last, idx + 1 == v7_parts_1.len());
            assert!(raw_data.is_empty(), "Gen 7 JSON must omit raw_data");
            let decoded_chunk = hex::decode(&data).expect("valid hex chunk");
            v7_reassembled.extend_from_slice(&decoded_chunk);
        }
        assert_eq!(v7_reassembled, expected_raw);
        assert!(
            v8_uncompressed_total * 100 < v7_uncompressed_total * 55,
            "compact binary 0x0A ({v8_uncompressed_total} B) must eliminate 2x hex bloat vs legacy JSON ({v7_uncompressed_total} B)"
        );

        // 3. ShiftIntro::send routes matching cached PreparedPayload frames for v8 vs Gen 7.
        let intro = ShiftIntro {
            overlay: Some(Arc::clone(&prepared)),
            receipt: None,
        };
        for (use_compact_v8, expected_parts) in [(true, &v8_parts_1), (false, &v7_parts_1)] {
            let (tx, rx) = std::sync::mpsc::sync_channel::<IntroFrame>(32);
            assert!(intro.send(&tx, use_compact_v8));
            drop(tx);
            let sent: Vec<_> = rx.iter().collect();
            assert_eq!(sent.len(), expected_parts.len());
            for (frame, expected) in sent.iter().zip(expected_parts.iter()) {
                let IntroFrame::Prepared(p) = frame else {
                    panic!("expected IntroFrame::Prepared");
                };
                assert!(Arc::ptr_eq(p, expected));
            }
        }

        // 4. Gen-7-first join order also builds both cleanly with a single overlay serialization.
        let prepared_v7_first = Arc::new(PreparedOverlayIntro::from_overlay(key, overlay));
        let first_v7 = prepared_v7_first.encoded_parts(false).unwrap();
        let then_v8 = prepared_v7_first.encoded_parts(true).unwrap();
        assert_eq!(prepared_v7_first.encode_calls(), 1);
        assert_eq!(prepared_v7_first.legacy_encode_calls(), 1);
        assert_eq!(first_v7.len(), then_v8.len());
        assert!(then_v8.iter().all(|f| f.is_compact_bin()));
        assert!(first_v7.iter().all(|f| !f.is_compact_bin()));
    }

    #[test]
    fn pivot_sync_and_cell_shift_preencoded_lines_match_serde_json_byte_for_byte() {
        // 1. PivotSyncRequest & PivotSyncCommitted byte-for-byte parity + bounded size checks.
        let pivot_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "刷新\"透视表\\汇总\"".into(),
            style_palette: vec![(
                sheetcore::style::CellStyle::default_dark(),
                sheetcore::cell_shift_patch::StyleExtras::default(),
            )],
            cells: vec![
                sheetcore::pivot_sync::PivotCellPatch {
                    sheet: 0,
                    row: 5,
                    col: 0,
                    value: sheetcore::cell_shift_patch::ShiftValue {
                        value: sheetcore::sync::ValueWire::Number(123.5),
                        formula: None,
                    },
                    style_idx: Some(0),
                },
                sheetcore::pivot_sync::PivotCellPatch {
                    sheet: 0,
                    row: 5,
                    col: 1,
                    value: sheetcore::cell_shift_patch::ShiftValue {
                        value: sheetcore::sync::ValueWire::Text("合计\"A\\B\"".into()),
                        formula: None,
                    },
                    style_idx: None,
                },
            ],
            col_widths: vec![(0, 0, Some(96.0)), (0, 1, None)],
            base_pivots_digest: Some([0x5A; 32]),
            ..Default::default()
        });
        assert!(pivot_patch.wire_valid());

        let pivot_json = serialize_pivot_sync_bounded(&pivot_patch).unwrap();
        let pivot_expected_json = serde_json::to_string(&*pivot_patch).unwrap();
        assert_eq!(pivot_json, pivot_expected_json);
        assert_eq!(
            check_bounded_json_len(&*pivot_patch, pivot_json.len(), "too big").unwrap(),
            pivot_json.len()
        );
        assert_eq!(
            check_bounded_json_len(&*pivot_patch, pivot_json.len() - 1, "too big").unwrap_err(),
            "too big"
        );
        assert_eq!(
            serialize_bounded_json(&*pivot_patch, pivot_json.len() - 1, "too big").unwrap_err(),
            "too big"
        );

        let pivot_req_expected = serde_json::to_string(&Msg::PivotSyncRequest {
            site: 7,
            id: 42,
            revision: 13,
            patch: pivot_patch.clone(),
        })
        .unwrap();
        let pivot_req_fast = encode_pivot_sync_request_line_bounded(
            7,
            42,
            13,
            &pivot_patch,
            pivot_req_expected.len(),
        )
        .unwrap();
        assert_eq!(pivot_req_fast, pivot_req_expected);
        assert_eq!(
            encode_pivot_sync_request_line_bounded(
                7,
                42,
                13,
                &pivot_patch,
                pivot_req_expected.len() - 1,
            )
            .unwrap_err(),
            "透视表同步操作超过单条消息上限"
        );

        let pivot_com_expected = serde_json::to_string(&Msg::PivotSyncCommitted {
            site: 7,
            id: 42,
            first_ts: 1001,
            seq: 88,
            patch: pivot_patch.clone(),
        })
        .unwrap();
        let pivot_com_fast = encode_pivot_sync_committed_line(7, 42, 1001, 88, &pivot_json);
        assert_eq!(pivot_com_fast, pivot_com_expected);

        // 2. CellShiftRequest & CellShiftCommitted byte-for-byte parity across all 3 phases.
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(0.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("含引号\"与\\斜杠".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            2,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(0.0),
                formula: Some("=A1+1".into()),
            },
        );
        let shift_patch = Arc::new(
            CellShiftPatch::prepare(
                &wb,
                0,
                sheetcore::structural::CellShift::new(
                    (0, 0, 1, 0),
                    sheetcore::cells::Shift::Vertical,
                    true,
                ),
            )
            .expect("prepare cell shift patch"),
        );
        assert!(shift_patch.wire_valid());

        let (shift_json, shift_digest) = serialize_and_hash_cell_shift(&shift_patch).unwrap();
        assert_eq!(shift_json, serde_json::to_string(&*shift_patch).unwrap());
        assert_eq!(shift_digest, fingerprint(&shift_patch).unwrap());

        for phase in [
            CellShiftPhase::Forward,
            CellShiftPhase::Undo,
            CellShiftPhase::Redo,
        ] {
            let cs_req_expected = serde_json::to_string(&Msg::CellShiftRequest {
                site: 7,
                id: 55,
                phase,
                revision: 9,
                patch: shift_patch.clone(),
            })
            .unwrap();
            let cs_req_fast = encode_cell_shift_request_line_bounded(
                7,
                55,
                phase,
                9,
                &shift_patch,
                cs_req_expected.len(),
            )
            .unwrap();
            assert_eq!(cs_req_fast, cs_req_expected, "CellShiftRequest mismatch for {phase:?}");
            assert_eq!(
                encode_cell_shift_request_line_bounded(
                    7,
                    55,
                    phase,
                    9,
                    &shift_patch,
                    cs_req_expected.len() - 1,
                )
                .unwrap_err(),
                "局部插删操作超过协作单条消息上限"
            );

            let cs_com_expected = serde_json::to_string(&Msg::CellShiftCommitted {
                site: 7,
                id: 55,
                phase,
                first_ts: 2002,
                seq: 99,
                patch: shift_patch.clone(),
            })
            .unwrap();
            let cs_com_fast =
                encode_cell_shift_committed_line(7, 55, phase, 2002, 99, &shift_json);
            assert_eq!(cs_com_fast, cs_com_expected, "CellShiftCommitted mismatch for {phase:?}");
        }

        // 3. `cell_shift_wire_identical` preserves signed-zero float fidelity.
        let mut neg_zero = (*shift_patch).clone();
        let zero_cell = neg_zero
            .cells
            .iter_mut()
            .find(|c| matches!(c.before.value, sheetcore::sync::ValueWire::Number(n) if n == 0.0))
            .expect("cell with 0.0");
        zero_cell.before.value = sheetcore::sync::ValueWire::Number(-0.0);
        assert_eq!(*shift_patch, neg_zero);
        assert!(!cell_shift_wire_identical(&shift_patch, &neg_zero));
        assert!(cell_shift_wire_identical(&shift_patch, &(*shift_patch).clone()));
    }

    #[test]
    fn guest_to_host_room_tx_and_pivot_sync_avoid_redundant_json_serialization() {
        let _env = crate::test_env::TestEnv::new("claim3-avoid-redundant-json");
        let (host, port) = crate::net::tests::host_for_test(1, "Host", "doc", "pw");

        let mut wb = sheetcore::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(10.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(20.0),
                formula: None,
            },
        );
        let mut peer = sheetcore::sync::Peer::new(1);
        peer.seed_workbook(&wb);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );

        let metrics = |net: &Net| -> (u64, u64, u64, u64, u64) {
            let host = net.shift_host.as_ref().unwrap();
            let j = lock_unpoison(&host.transactions);
            (
                j.room_tx_json_serializations,
                j.pivot_sync_json_serializations
                    + host.bg_pivot_sync_json_serializations.load(Ordering::Acquire),
                j.pivot_sync_length_checks,
                j.cell_shift_json_serializations,
                j.preencoded_room_deliveries,
            )
        };

        let pivot_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "刷新透视表".into(),
            cells: vec![sheetcore::pivot_sync::PivotCellPatch {
                sheet: 0,
                row: 5,
                col: 0,
                value: sheetcore::cell_shift_patch::ShiftValue {
                    value: sheetcore::sync::ValueWire::Number(88.5),
                    formula: None,
                },
                style_idx: None,
            }],
            ..Default::default()
        });

        // 1. Solo host `commit_host_pivot_sync` must use zero-alloc length check (0 JSON String allocs).
        host.commit_host_pivot_sync(
            7001,
            pivot_patch.clone(),
            Some(CellShiftOverlay::capture(&wb)),
        )
        .expect("solo host pivot commit");
        assert_eq!(
            metrics(&host),
            (0, 0, 1, 0, 0),
            "solo host pivot sync must check bounded length without serializing JSON String"
        );

        // 2. Connect Gen 8 guest and wait for snapshot completion.
        let guest = crate::net::join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .expect("guest connect");
        let wait_evt = |net: &Net, pred: fn(&NetEvent) -> bool| -> NetEvent {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let e = net
                    .events
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("timed out waiting for expected NetEvent");
                if pred(&e) {
                    return e;
                }
                if let NetEvent::Denied(reason)
                | NetEvent::StructuralRejected(reason)
                | NetEvent::PivotSyncRejected { reason, .. } = &e
                {
                    panic!("unexpected rejection while waiting for event: {reason}");
                }
            }
        };
        let _ = wait_evt(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
        let _ = wait_evt(&guest, |e| {
            matches!(
                e,
                NetEvent::SnapshotDone
                    | NetEvent::PreparedSnapshotDone(_)
                    | NetEvent::DeltaSnapshotDone(_)
            )
        });

        // 3. Host `commit_host_pivot_sync` with pivot peer: exactly 1 JSON serialization -> PreEncodedLine.
        host.commit_host_pivot_sync(7002, pivot_patch.clone(), None)
            .expect("host pivot commit with peer");
        let NetEvent::PivotSyncCommitted {
            id: gp_id,
            patch: gp_patch,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::PivotSyncCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(gp_id, 7002);
        assert_eq!(*gp_patch, *pivot_patch);
        assert_eq!(
            metrics(&host),
            (0, 1, 1, 0, 1),
            "host pivot sync with peer must serialize once and emit PreEncodedLine"
        );

        // 4. Guest -> Host `PivotSyncRequest` -> `validate_and_commit_pivot_sync`: 1x JSON (reused via Arc::ptr_eq).
        guest
            .request_pivot_sync(7003, pivot_patch.clone())
            .expect("guest request_pivot_sync");
        let NetEvent::CheckPivotSync { patch, reply, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::CheckPivotSync { .. }))
        else {
            unreachable!()
        };
        reply.send(Ok(patch)).unwrap();
        let NetEvent::PivotSyncCommitted { id: hp_id, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::PivotSyncCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(hp_id, 7003);
        let NetEvent::PivotSyncCommitted {
            id: gp_id2,
            patch: gp_patch2,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::PivotSyncCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(gp_id2, 7003);
        assert_eq!(*gp_patch2, *pivot_patch);
        assert_eq!(
            metrics(&host),
            (0, 2, 1, 0, 2),
            "guest->host pivot sync must serialize once (no redundant request/canonical/broadcast re-encode)"
        );

        // 5. Guest -> Host `RoomTxRequest` (DefinedNames & ConditionalPaste with fresh cloned Arc): 1x JSON each.
        let dn_patch = Arc::new(RoomTxPatch::DefinedNames(sheetcore::tx::DefinedNamesPatch {
            sheet_names: vec![(0, "Sheet1".into())],
            before: Vec::new(),
            after: vec![("Rate".into(), None, "=0.13".into())],
        }));
        guest
            .request_room_tx(7004, CellShiftPhase::Forward, dn_patch.clone())
            .expect("guest request_room_tx DefinedNames");
        let NetEvent::CheckRoomTx { patch, reply, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            unreachable!()
        };
        // Mimic `canonical_forward` returning a fresh equal Arc.
        reply.send(Ok(Arc::new((*patch).clone()))).unwrap();
        let NetEvent::RoomTxCommitted { id: h_dn_id, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(h_dn_id, 7004);
        let NetEvent::RoomTxCommitted {
            id: g_dn_id,
            patch: g_dn_patch,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(g_dn_id, 7004);
        assert_eq!(*g_dn_patch, *dn_patch);
        guest.finish_structure();
        assert_eq!(
            metrics(&host),
            (1, 2, 1, 0, 3),
            "guest->host DefinedNames RoomTx must serialize once and emit RoomTxCommittedPreEncoded"
        );

        let mut after_cp = wb.clone();
        after_cp.sheets[0].set(
            0,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Number(99.0),
                formula: None,
            },
        );
        let cp_patch = Arc::new(RoomTxPatch::ConditionalPaste(
            sheetcore::cell_shift_patch::ConditionalPastePatch::between(
                &wb, &after_cp, 0, true, false,
            )
            .expect("conditional paste patch"),
        ));
        guest
            .request_room_tx(7005, CellShiftPhase::Forward, cp_patch.clone())
            .expect("guest request_room_tx ConditionalPaste");
        let NetEvent::CheckRoomTx { patch, reply, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            unreachable!()
        };
        reply.send(Ok(Arc::new((*patch).clone()))).unwrap();
        let NetEvent::RoomTxCommitted { id: h_cp_id, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(h_cp_id, 7005);
        let NetEvent::RoomTxCommitted {
            id: g_cp_id,
            patch: g_cp_patch,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::RoomTxCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(g_cp_id, 7005);
        assert_eq!(*g_cp_patch, *cp_patch);
        guest.finish_structure();
        assert_eq!(
            metrics(&host),
            (2, 2, 1, 0, 4),
            "guest->host ConditionalPaste RoomTx must serialize once via conditional_paste_wire_identical"
        );

        // 6. Guest -> Host `CellShiftRequest` with fresh cloned Arc: 1x JSON -> PreEncodedLine.
        let shift_patch = Arc::new(
            CellShiftPatch::prepare(
                &wb,
                0,
                sheetcore::structural::CellShift::new(
                    (0, 0, 1, 0),
                    sheetcore::cells::Shift::Vertical,
                    true,
                ),
            )
            .expect("prepare cell shift"),
        );
        guest
            .request_cell_shift(7006, CellShiftPhase::Forward, shift_patch.clone())
            .expect("guest request_cell_shift");
        let NetEvent::CheckCellShift { patch, reply, .. } =
            wait_evt(&host, |e| matches!(e, NetEvent::CheckCellShift { .. }))
        else {
            unreachable!()
        };
        reply.send(Ok(Arc::new((*patch).clone()))).unwrap();
        let NetEvent::CellShiftCommitted {
            id: h_cs_id,
            seq: h_cs_seq,
            ..
        } = wait_evt(&host, |e| matches!(e, NetEvent::CellShiftCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(h_cs_id, 7006);
        let NetEvent::CellShiftCommitted {
            id: g_cs_id,
            seq: g_cs_seq,
            patch: g_cs_patch,
            ..
        } = wait_evt(&guest, |e| matches!(e, NetEvent::CellShiftCommitted { .. }))
        else {
            unreachable!()
        };
        assert_eq!(g_cs_id, 7006);
        assert_eq!(g_cs_seq, h_cs_seq);
        assert_eq!(*g_cs_patch, *shift_patch);
        guest.finish_structure();
        guest.ack_cell_shift(g_cs_seq);
        host.ack_cell_shift(h_cs_seq);
        assert_eq!(
            metrics(&host),
            (2, 2, 1, 1, 5),
            "guest->host CellShift must serialize once via cell_shift_wire_identical and emit PreEncodedLine"
        );

        drop(guest);
        drop(host);
    }

    #[test]
    fn prepared_overlay_concurrent_waiters_share_hydrated_media_manifest_without_none_race() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            part: "xl/media/concurrent_pic.png".into(),
            data: None,
            ext: "png".into(),
            name: "并发图片".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        let overlay = CellShiftOverlay::capture_deferred_media(&wb, &BTreeMap::new());
        assert!(overlay.has_unresolved_media_manifest());
        let pending_idx = PendingMediaIndex::new();
        let key = OverlayCacheKey {
            overlay_rev: 1,
            coord_ack_seq: 0,
            save_gen: 0,
            app_overlay_rev: 0,
        };
        let prepared = Arc::new(PreparedOverlayIntro::from_overlay_with_media_index(
            key,
            overlay,
            Some(Arc::clone(&pending_idx)),
        ));

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let p = Arc::clone(&prepared);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                p.encoded_parts(true)
            }));
        }
        barrier.wait();
        // Let all 3 joiners enter `encoded_parts` and block on `pending_idx` concurrently.
        std::thread::sleep(Duration::from_millis(25));
        let mut digests = BTreeMap::new();
        let digest = sheetcore::pic::MediaDigest::of_bytes(b"concurrent-image-bytes");
        digests.insert("xl/media/concurrent_pic.png".to_string(), digest);
        pending_idx.resolve(digests);

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("worker join").expect("concurrent joiner must NOT get None"))
            .collect();
        assert_eq!(results.len(), 3);
        assert!(Arc::ptr_eq(&results[0], &results[1]));
        assert!(Arc::ptr_eq(&results[0], &results[2]));
        assert_eq!(
            prepared.encode_calls(),
            1,
            "concurrent waiters must serialize the hydrated overlay exactly once"
        );
        // Decode the compact overlay parts and verify the media manifest was hydrated.
        let mut raw_json = Vec::new();
        for frame in results[0].iter() {
            let raw_compact = frame.decode_compact_bytes().expect("compact bytes");
            let Msg::CellShiftOverlayPart { raw_data, .. } =
                sheetcore::sync::decode_msg_compact(&raw_compact).expect("decode overlay part")
            else {
                panic!("expected CellShiftOverlayPart");
            };
            raw_json.extend_from_slice(&raw_data);
        }
        let decoded: CellShiftOverlay =
            serde_json::from_slice(&raw_json).expect("decode hydrated overlay");
        let manifest = decoded
            .picture_media_manifest()
            .expect("hydrated manifest must be present");
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].sha256, digest.sha256);
    }

    #[test]
    fn idle_host_overlay_stamp_skips_rehash_until_generation_changes() {
        let _env = crate::test_env::TestEnv::new("idle-overlay-stamp");
        let (host, _port) = host_for_test(1, "Host", "StampDoc", "pw-stamp");
        let mut wb = sheetcore::Workbook::new_blank();
        let peer = sheetcore::sync::Peer::new(1);
        host.seed_snapshot(
            &peer,
            &wb,
            sheetcore::sync::Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        let before = host.overlay_hash_runs_for_test();
        // First stamped sync establishes the fingerprint & stamp.
        host.sync_app_overlay_state_stamped(&wb, 10, 1, false);
        let after_first = host.overlay_hash_runs_for_test();
        assert_eq!(after_first, before + 1);
        // 500 subsequent idle frames with unchanged (doc_gen, wb_epoch, manual_calc) do ZERO hashing.
        for _ in 0..500 {
            host.sync_app_overlay_state_stamped(&wb, 10, 1, false);
        }
        assert_eq!(
            host.overlay_hash_runs_for_test(),
            after_first,
            "idle frames must perform zero workbook overlay hashing"
        );
        // Mutating doc_gen without changing overlay metadata re-checks once and keeps cache live.
        host.sync_app_overlay_state_stamped(&wb, 11, 1, false);
        assert_eq!(host.overlay_hash_runs_for_test(), after_first + 1);
        // Un-stamped sync_app_overlay_state must NEVER falsely short-circuit when overlay metadata
        // (such as sheet name) mutates without a stamped doc_gen/wb_epoch.
        wb.sheets[0].name = "RenamedUnstamped".into();
        host.sync_app_overlay_state(&wb, false);
        assert_eq!(
            host.overlay_hash_runs_for_test(),
            after_first + 2,
            "un-stamped sync_app_overlay_state must rehash and detect sheet rename"
        );
        // Once invalidated by the rename above, subsequent frames short-circuit in O(1).
        host.sync_app_overlay_state_stamped(&wb, 12, 1, false);
        assert_eq!(host.overlay_hash_runs_for_test(), after_first + 2);
    }

    #[test]
    fn h6_bounded_request_encoders_subtract_wrapper_overhead_and_enforce_pivot_32mib_cap() {
        let rt_patch = RoomTxPatch::DefinedNames(sheetcore::tx::DefinedNamesPatch {
            sheet_names: vec![(0, "Sheet1".into())],
            before: Vec::new(),
            after: vec![("TaxRate".into(), None, "=0.13".into())],
        });
        let full_rt = encode_room_tx_request_line_bounded(
            2,
            10,
            CellShiftPhase::Forward,
            0,
            &rt_patch,
            MAX_PLAIN_LINE,
        )
        .expect("room_tx fits normal limit");
        // Exact total length passes; 1 byte tighter MUST fail (proving wrapper prefix + `}` is accounted for).
        assert!(encode_room_tx_request_line_bounded(
            2,
            10,
            CellShiftPhase::Forward,
            0,
            &rt_patch,
            full_rt.len(),
        )
        .is_ok());
        assert!(encode_room_tx_request_line_bounded(
            2,
            10,
            CellShiftPhase::Forward,
            0,
            &rt_patch,
            full_rt.len() - 1,
        )
        .is_err());

        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(1.0), formula: None });
        let cs_patch = CellShiftPatch::prepare(
            &wb,
            0,
            sheetcore::structural::CellShift::new(
                (0, 0, 0, 0),
                sheetcore::cells::Shift::Vertical,
                true,
            ),
        )
        .expect("prepare CellShiftPatch");
        let full_cs = encode_cell_shift_request_line_bounded(
            2,
            11,
            CellShiftPhase::Forward,
            0,
            &cs_patch,
            MAX_PLAIN_LINE,
        )
        .expect("cell_shift fits normal limit");
        assert!(encode_cell_shift_request_line_bounded(
            2,
            11,
            CellShiftPhase::Forward,
            0,
            &cs_patch,
            full_cs.len(),
        )
        .is_ok());
        assert!(encode_cell_shift_request_line_bounded(
            2,
            11,
            CellShiftPhase::Forward,
            0,
            &cs_patch,
            full_cs.len() - 1,
        )
        .is_err());

        let pv_patch = sheetcore::pivot_sync::PivotSyncPatch {
            label: "刷新透视表".into(),
            ..Default::default()
        };
        let full_pv = encode_pivot_sync_request_line_bounded(2, 12, 0, &pv_patch, MAX_PLAIN_LINE)
            .expect("pivot_sync fits normal limit");
        assert!(encode_pivot_sync_request_line_bounded(2, 12, 0, &pv_patch, full_pv.len()).is_ok());
        assert!(
            encode_pivot_sync_request_line_bounded(2, 12, 0, &pv_patch, full_pv.len() - 1).is_err()
        );

        // Verify pivot sync committed line ceiling is strictly <= 32 MiB decode cap.
        let committed_cap = sheetcore::sync::max_json_frame_bytes_for_tag("PivotSyncCommitted");
        let req_cap = sheetcore::sync::max_json_frame_bytes_for_tag("PivotSyncRequest");
        assert_eq!(committed_cap, 32 * 1024 * 1024);
        assert_eq!(req_cap, 32 * 1024 * 1024);
        let max_wrapper_sample = encode_pivot_sync_committed_line(u32::MAX, u64::MAX, u64::MAX, u64::MAX, "");
        assert!(
            pivot_sync_patch_json_limit() + max_wrapper_sample.len() <= committed_cap,
            "PivotSyncCommitted total wire line must never exceed 32 MiB decode cap"
        );
    }

    #[test]
    fn h9_check_pivot_sync_locks_rejects_active_lock_on_removed_sheet() {
        let _env = crate::test_env::TestEnv::new("h9-pivot-removed-sheet-lock");
        let (host, _port) = host_for_test(1, "Host", "LockDoc", "pw-lock");
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets.push(sheetcore::Sheet::new("PivotSheet"));
        let peer = sheetcore::sync::Peer::new(1);
        host.seed_snapshot(
            &peer,
            &wb,
            sheetcore::sync::Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        // Simulate site 2 holding an active edit lease on sheet 1 (`PivotSheet`).
        let shift_host = host.shift_host.as_ref().expect("host shift_host");
        {
            let now = shift_host.t0.elapsed().as_millis() as u64;
            let mut locks = lock_unpoison(&shift_host.locks);
            locks.request(1, 3, 2, 2, "GuestB", now);
        }
        // Empty `cells` and `recompute_targets` — ONLY `removed_sheets: [1]`!
        let remove_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "撤销新建透视表".into(),
            removed_sheets: vec![1],
            removed_sheet_digests: vec![[1u8; 32]],
            ..Default::default()
        });
        let err = host
            .commit_host_pivot_sync(9001, remove_patch.clone(), None)
            .expect_err("must reject removing a sheet with an active remote cell lock");
        assert!(
            err.contains("GuestB") && err.contains("C4"),
            "unexpected lock rejection reason: {err}"
        );
        // Release the lock -> commit now succeeds!
        {
            let mut locks = lock_unpoison(&shift_host.locks);
            locks.release(1, 3, 2, 2);
        }
        host.commit_host_pivot_sync(9002, remove_patch, None)
            .expect("must allow removing sheet after lock is released");
    }

    #[test]
    fn h10_pivot_sync_moved_rules_sets_gen13_flag_and_rejects_legacy_sheet_or_recompute_peers() {
        let _env = crate::test_env::TestEnv::new("h10-pivot-gen12-and-legacy");
        let (host, _port) = host_for_test(1, "Host", "H10Doc", "pw-h10");
        let wb = sheetcore::Workbook::new_blank();
        let peer = sheetcore::sync::Peer::new(1);
        host.seed_snapshot(
            &peer,
            &wb,
            sheetcore::sync::Cursor {
                site: 1,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        let shift_host = host.shift_host.as_ref().expect("host shift_host");

        // 1. Register a synthetic legacy `!pivot_sync` peer in roster.
        let mut legacy_caps = sheetcore::sync::ProtocolCapabilities::from_welcome_fields(
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            0, 0, 0, 0, 0,
            true, true, true, true, true, true, true, true,
            false, // pivot_sync = false!
            true, true, true, true, true, false, false,
        );
        legacy_caps.pivot_sync = false;
        let queue = PeerLiveQueue::new(64, 128, 1024 * 1024, Duration::from_secs(5), false);
        let (legacy_sender, _low_prio) = LiveSender::new(queue, Arc::new(AtomicBool::new(false)));
        {
            let mut roster = lock_unpoison(&shift_host.roster);
            roster.peers.insert(2, (100, legacy_sender, Weak::new()));
            roster.set_peer_caps(2, 100, legacy_caps);
            roster.refresh_senders_snapshot();
        }

        // 1a. Sheet-changing pivot patch MUST be rejected with upgrade message and NOT advance coord_ack_seq!
        let ins_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "新建透视表工作表".into(),
            inserted_sheets: vec![sheetcore::pivot_sync::PortableNewSheet::capture(
                1,
                &sheetcore::Sheet::new("透视表1"),
                |id| id,
            )],
            ..Default::default()
        });
        let err_sheet = host
            .commit_host_pivot_sync(9101, ins_patch.clone(), None)
            .expect_err("must reject sheet-changing pivot sync when !pivot_sync peer is present");
        assert_eq!(err_sheet, LEGACY_PIVOT_SYNC_NEEDS_UPGRADE);
        assert_eq!(
            lock_unpoison(&shift_host.transactions).coord_ack_seq,
            0,
            "rejected patch must not wedge legacy peer via coord_ack_seq"
        );

        // 1b. Oversize `recompute_targets` pivot patch MUST also be rejected while `!pivot_sync` peer is present!
        let recomp_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "超大透视表刷新".into(),
            recompute_targets: vec![sheetcore::pivot_sync::PivotRecomputeTarget {
                pivot_id: None,
                old_sheet: 0,
                old_rect: Some((0, 0, 5, 5)),
            }],
            ..Default::default()
        });
        let err_recomp = host
            .commit_host_pivot_sync(9102, recomp_patch.clone(), None)
            .expect_err("must reject recompute_targets pivot sync when !pivot_sync peer is present");
        assert_eq!(err_recomp, LEGACY_PIVOT_SYNC_NEEDS_UPGRADE);

        // 1c. Normal same-sheet `cells` pivot patch still degrades cleanly for legacy peer!
        let cell_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "同表刷新".into(),
            cells: vec![sheetcore::pivot_sync::PivotCellPatch {
                sheet: 0,
                row: 1,
                col: 1,
                value: sheetcore::cell_shift_patch::ShiftValue {
                    value: sheetcore::sync::ValueWire::Number(42.0),
                    formula: None,
                },
                style_idx: None,
            }],
            ..Default::default()
        });
        host.commit_host_pivot_sync(9103, cell_patch, None)
            .expect("same-sheet cell pivot patch still allowed with legacy peer");

        // 2. Remove legacy peer; commit sheet-changing patch + Gen 13 `moved_rules` patch.
        {
            let mut roster = lock_unpoison(&shift_host.roster);
            roster.peers.remove(&2);
            roster.peer_caps.remove(&2);
            roster.refresh_senders_snapshot();
        }
        host.commit_host_pivot_sync(9104, ins_patch, None)
            .expect("sheet-changing pivot sync succeeds without legacy peer");
        assert!(lock_unpoison(&shift_host.transactions).used_pivot_sheet_or_recompute);

        let moved_rules_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
            label: "移动透视表及规则".into(),
            relocation: Some(sheetcore::pivot_sync::PortablePivotRelocation {
                rules: vec![sheetcore::pivot_sync::MovedSheetRules {
                    sheet: 0,
                    formats: None,
                    validations: None,
                    columns: vec![(
                        "Table1".into(),
                        "Col1".into(),
                        "=A1".into(),
                        "=B1".into(),
                    )],
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(moved_rules_patch.needs_moved_rules_gen13());
        host.commit_host_pivot_sync(9105, moved_rules_patch, None)
            .expect("moved_rules pivot sync succeeds with no Gen 12 peers");
        assert!(
            lock_unpoison(&shift_host.transactions).used_paste_arrays_links,
            "H10: commit_host_pivot_sync must set journal.used_paste_arrays_links for Gen 13 moved_rules"
        );

        // 3. Late-joining Gen 12 peer (`supports_paste_arrays_links() == false`) and `!pivot_sync` peer
        //    must both be rejected by `capture_intro`!
        let gen12_caps = sheetcore::sync::ProtocolCapabilities::from_welcome_fields(
            12,
            1, 1, 1, 1, 1,
            true, true, true, true, true, true, true, true,
            true, true, true, true, true, true, true, true,
        );
        assert!(!gen12_caps.supports_paste_arrays_links());
        let order = lock_unpoison(&shift_host.order);
        let gen12_err = match shift_host.capture_intro(order, 3, gen12_caps) {
            Ok(_) => panic!("Gen 12 peer must be rejected after Gen 13 pivot moved_rules commit"),
            Err(e) => e,
        };
        assert!(gen12_err.contains("升级"), "unexpected gen12 error: {gen12_err}");
    }

    #[test]
    fn gen15_atomic_link_payload_is_guarded_but_ordinary_room_edits_remain_available() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::cell_shift_patch::ConditionalPastePatch;
        use sheetcore::sync::{Cursor, ProtocolCapabilities};
        let _env = crate::test_env::TestEnv::new("atomic-link-generation");
        let wb = sheetcore::Workbook::new_blank();
        let (host, _) = crate::net::tests::host_for_test(1, "Local", "Links", "synthetic");
        host.seed_snapshot(&sheetcore::sync::Peer::new(1), &wb, Cursor {
            site: 1, name: "Local".into(), color: 1, sheet: 0,
            row: 0, col: 0, end_row: None, end_col: None,
        });
        let shift = host.shift_host.as_ref().unwrap();
        let mut after = wb.clone();
        after.fixture_sheet_mut(0).set(0,0,sheetcore::Cell {
            value: sheetcore::Value::Number(5.0), ..Default::default()
        });
        let build = |draft: &sheetcore::Workbook| RoomTxPatch::ConditionalPaste(
            ConditionalPastePatch::between(&wb, draft, 0, false, false).unwrap()
        );
        let plain = build(&after);
        assert!(!plain.needs_atomic_xlinks());
        assert!(serde_json::to_string(&plain).unwrap().find("atomic_links").is_none());
        after.links.push(sheetcore::xlinks::ExternalBook {
            index: 1, target: "Prices.xlsx".into(), sheets: vec!["Prices".into()], ..Default::default()
        });
        after.fixture_sheet_mut(0).set(0,0,sheetcore::Cell {
            formula: Some("=[1]Prices!$A$1".into()), ..Default::default()
        });
        let linked = build(&after);
        assert!(linked.needs_atomic_xlinks() && linked.wire_valid());
        let current = ProtocolCapabilities::current_with_transport(true, true);
        let mut prev = current;
        prev.protocol_gen = 14;
        let queue = PeerLiveQueue::new(64, 128, 1024 * 1024, Duration::from_secs(5), false);
        let (sender, _low_prio) = LiveSender::new(queue, Arc::new(AtomicBool::new(false)));
        {
            let mut r = lock_unpoison(&shift.roster);
            r.peers.insert(2, (100, sender, Weak::new()));
            r.set_peer_caps(2, 100, prev);
            r.refresh_senders_snapshot();
        }
        let initial = lock_unpoison(&shift.wm).seq;
        shift.check_room_tx(2, Some(100), 0, true, &plain).unwrap();
        assert_eq!(shift.check_room_tx(2, Some(100), 0, true, &linked).unwrap_err(), ATOMIC_XLINKS_NEEDS_UPGRADE);
        for phase in [CellShiftPhase::Forward, CellShiftPhase::Undo, CellShiftPhase::Redo] {
            assert_eq!(host.request_room_tx(851, phase, Arc::new(linked.clone())).unwrap_err(), ATOMIC_XLINKS_NEEDS_UPGRADE);
            assert_eq!(lock_unpoison(&shift.wm).seq, initial);
            assert!(!host.pending_structure.load(Ordering::Acquire));
        }
        lock_unpoison(&shift.roster).set_peer_caps(2,100,current);
        assert!(host.supports_atomic_xlinks());
        shift.check_room_tx(2, Some(100), 0, true, &linked).unwrap();
        // A previous-generation member may read a clean overlay. Simulate an
        // outstanding per-site receipt using the existing journal fixture.
        let mut record = dummy_committed(851, 1);
        record.payload = CommittedPayload::RoomTx(Arc::new(linked));
        lock_unpoison(&shift.transactions).record_latest(3, record, std::time::Instant::now());
        let intro = |site, caps| shift.capture_intro(lock_unpoison(&shift.order),site,caps)
            .map(|(_, view)| view.receipt);
        assert_eq!(intro(3,prev).err().as_deref(), Some(ATOMIC_XLINKS_NEEDS_UPGRADE));
        assert!(intro(4,prev).unwrap().is_none());
        assert!(matches!(intro(3,current).unwrap(),Some(Msg::RoomTxReceipt { id:851, .. })));
    }

    #[test]
    fn extended_layout_checks_seed_live_roster_and_late_join() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::cf::{CfBlock, CfKind, CfRule};
        use sheetcore::room_tx::SheetTabPatch;
        use sheetcore::sync::{Cursor, ProtocolCapabilities, SheetMetaKind};
        let _env = crate::test_env::TestEnv::new("layout-generation");
        fn seed(wb: &sheetcore::Workbook) -> Net {
            let (host, _) = crate::net::tests::host_for_test(1, "Local", "Layout", "synthetic");
            host.seed_snapshot(&sheetcore::sync::Peer::new(1), wb, Cursor {
                site: 1, name: "Local".into(), color: 1, sheet: 0,
                row: 0, col: 0, end_row: None, end_col: None,
            });
            host
        }
        let current = ProtocolCapabilities::current_with_transport(true, true);
        let mut old = current;
        old.protocol_gen = 13;
        for case in ["basic", "union", "average"] {
            let mut wb = sheetcore::Workbook::new_blank();
            let sh = wb.fixture_sheet_mut(0);
            sh.page.print_area = Some((0, 0, 1, 1));
            if case == "union" {
                sh.page.print_area_union = vec![(0, 0, 1, 1), (4, 0, 5, 1)];
            }
            sh.cf.dxfs.push(Default::default());
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 1, 1)],
                rules: vec![CfRule { stop: false, priority: 1, kind: CfKind::Avg {
                    above: true, dxf: 0, equal: case == "average", std_dev: 0,
                }}],
                ..Default::default()
            });
            let host = seed(&wb);
            let shift = host.shift_host.as_ref().unwrap();
            for caps in [old, current, old] {
                let allowed = case == "basic" || caps.protocol_gen >= 14;
                let order = lock_unpoison(&shift.order);
                match shift.capture_intro(order, 3, caps) {
                    Ok((_, intro)) => assert!(allowed && intro.overlay.is_some()),
                    Err(e) => assert!(!allowed && e.contains("多区打印"), "{case}: {e}"),
                }
            }
        }
        let dst = sheetcore::Workbook::new_blank();
        let host = seed(&dst);
        let shift = host.shift_host.as_ref().unwrap();
        let queue = PeerLiveQueue::new(64, 128, 1024 * 1024, Duration::from_secs(5), false);
        let (sender, _low_prio) = LiveSender::new(queue, Arc::new(AtomicBool::new(false)));
        {
            let mut r = lock_unpoison(&shift.roster);
            r.peers.insert(2, (100, sender, Weak::new()));
            r.set_peer_caps(2, 100, old);
            r.refresh_senders_snapshot();
        }
        let mut src = sheetcore::Workbook::new_blank();
        let sh = src.fixture_sheet_mut(0);
        sh.name = "LayoutSource".into();
        sh.page.print_area = Some((0, 0, 1, 1));
        let plain = sh.page.clone();
        sh.page.print_area_union = vec![(0, 0, 1, 1), (4, 0, 5, 1)];
        let extended = sh.page.clone();
        let insert = RoomTxPatch::SheetTab(SheetTabPatch::prepare_insert_sheet(
            &dst, &src, src.sheet(0), dst.sheets.len(),
        ).unwrap());
        assert!(insert.wire_valid() && insert.needs_arrays_links_gen13());
        let initial = lock_unpoison(&shift.wm).seq;
        assert!(host.request_room_tx(821, CellShiftPhase::Forward, Arc::new(insert.clone()))
            .unwrap_err().contains("多区打印"));
        assert!(!host.pending_structure.load(Ordering::Acquire));
        assert!(shift.check_room_tx(2, Some(100), 0, true, &insert)
            .unwrap_err().contains("多区打印"));
        for (before, after) in [(&plain, &extended), (&extended, &plain)] {
            let meta = SheetMetaKind::PageSetup {
                before: Box::new(before.clone()), after: Box::new(after.clone()),
            };
            assert!(meta.valid(0));
            assert!(!host.can_send_peer_eq_meta(0, &meta));
            assert!(!host.broadcast_sheet_meta(0, meta.clone()));
            assert!(!host.publish_peer_eq_meta(0, None, Some(meta), true, false));
        }
        assert_eq!(lock_unpoison(&shift.wm).seq, initial);
        assert_eq!(lock_unpoison(&shift.transactions).min_layout_gen, 0);
        assert!(host.broadcast_sheet_meta(0, SheetMetaKind::PageSetup {
            before: Default::default(), after: Box::new(plain.clone()),
        }));
        assert_eq!(lock_unpoison(&shift.wm).seq, initial + 1);
        assert_eq!(lock_unpoison(&shift.transactions).min_layout_gen, 0);
        lock_unpoison(&shift.roster).set_peer_caps(2, 100, current);
        shift.check_room_tx(2, Some(100), 0, true, &insert).unwrap();
        assert!(host.broadcast_sheet_meta(0, SheetMetaKind::PageSetup {
            before: Box::new(plain), after: Box::new(extended),
        }));
        assert_eq!(lock_unpoison(&shift.wm).seq, initial + 2);
        assert_eq!(lock_unpoison(&shift.transactions).min_layout_gen, sheetcore::sync::PROTOCOL_GEN_EXTENDED_LAYOUT);
        let order = lock_unpoison(&shift.order);
        let denied = shift.capture_intro(order, 3, old).err().expect("old member after live change");
        assert!(denied.contains("多区打印"), "{denied}");
    }

    #[test]
    fn timed_filter_join_and_mixed_publication_reject_before_watermark() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::sort_filter::{DateClock, DateGroupItem, Filter};
        use sheetcore::sync::{Cursor, ProtocolCapabilities, SheetMetaKind};

        fn seed(filter: Option<Filter>) -> Net {
            let (host, _) = crate::net::tests::host_for_test(1, "Local", "TimeFilter", "synthetic");
            let mut wb = sheetcore::Workbook::new_blank();
            wb.fixture_sheet_mut(0).filter = filter;
            host.seed_snapshot(
                &sheetcore::sync::Peer::new(1),
                &wb,
                Cursor {
                    site: 1,
                    name: "Local".into(),
                    color: 1,
                    sheet: 0,
                    row: 0,
                    col: 0,
                    end_row: None,
                    end_col: None,
                },
            );
            host
        }
        let _env = crate::test_env::TestEnv::new("m2-time-filter-journal");
        let mut gen13 = ProtocolCapabilities::current_with_transport(true, true);
        gen13.protocol_gen = 13;
        assert!(gen13.supports_sheet_filter_sync());
        assert!(!gen13.supports_filter_time());
        let mut day = Filter::new(0, 0, 4, 1);
        day.date_groups.insert(
            0,
            vec![DateGroupItem {
                year: 2024,
                month: Some(1),
                day: Some(1),
                clock: DateClock::Unspecified,
            }],
        );
        let mut timed = day.clone();
        timed.date_groups.get_mut(&0).unwrap()[0].clock = DateClock::Second(9, 0, 30);

        // Unedited source file: the portable overlay itself governs admission, even at seq 0.
        for (criteria, allowed) in [(day.clone(), true), (timed.clone(), false)] {
            let host = seed(Some(criteria));
            let shift = host.shift_host.as_ref().unwrap();
            assert!(!lock_unpoison(&shift.transactions).used_filter_time);
            let order = lock_unpoison(&shift.order);
            let result = shift.capture_intro(order, 3, gen13);
            match result {
                Ok((_, intro)) => {
                    assert!(allowed);
                    assert!(
                        intro.overlay.is_some(),
                        "positive case must actually have an overlay"
                    );
                }
                Err(e) => assert!(!allowed && e.contains("时分秒"), "{e}"),
            }
        }

        let host = seed(None);
        let shift = host.shift_host.as_ref().unwrap();
        // Normal live sender + synthetic roster, no forged messages or changes to the host model.
        let queue = PeerLiveQueue::new(64, 128, 1024 * 1024, Duration::from_secs(5), false);
        let (sender, _low_prio) = LiveSender::new(queue, Arc::new(AtomicBool::new(false)));
        {
            let mut r = lock_unpoison(&shift.roster);
            r.peers.insert(2, (100, sender, Weak::new()));
            r.set_peer_caps(2, 100, gen13);
            r.refresh_senders_snapshot();
        }
        assert!(host.supports_sheet_filter_sync());
        assert!(!host.supports_filter_time());
        let original = lock_unpoison(&shift.wm).seq;
        let set = SheetMetaKind::sheet_filter(None, Some(&timed));
        let clear = SheetMetaKind::table_filter("Records", timed.range, Some(&timed), None);
        assert!(!host.broadcast_sheet_meta(0, set.clone()));
        assert!(!host.publish_sheet_filter(0, None, Some(set), true));
        assert!(!host.publish_table_filter(0, None, Some(clear), true));
        assert_eq!(lock_unpoison(&shift.wm).seq, original);
        assert!(!lock_unpoison(&shift.transactions).used_filter_time);
        assert!(host.publish_sheet_filter(
            0,
            None,
            Some(SheetMetaKind::sheet_filter(None, Some(&day))),
            true
        ));
        assert_eq!(lock_unpoison(&shift.wm).seq, original + 1);
        assert!(!lock_unpoison(&shift.transactions).used_filter_time);
    }

    #[test]
    fn gen14_timed_redo_payload_in_a_mixed_roster_is_refused_and_remains_retryable() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::model::{Cell, Value};
        use sheetcore::sort_filter::{DateClock, DateGroupItem, Filter};
        use sheetcore::sync::{Cursor, ProtocolCapabilities, SheetMetaKind};

        // This is a payload-level counterfactual. Opening an actual room clears
        // offline filter history. We do not alter that boundary to manufacture an undo.
        let _env = crate::test_env::TestEnv::new("m2-legacy-and-modern-time-redo-payload");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::Workbook::new_blank();
        let stamp = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd hh:mm:ss".into(), ..Default::default()
        });
        let sh = app.wb.fixture_sheet_mut(0);
        let cell = |v| Cell { value: v, formula: None };
        sh.set(0, 0, cell(Value::Text("Date".into())));
        for (row, seconds) in [(1, 32430.0), (2, 32440.0), (3, 32430.0)] {
            sh.set(row, 0, cell(Value::Number(45292.0 + seconds / 86400.0)));
            // Equal General numbers are not dates. Only the first two rows
            // should participate in date-group matching.
            if row != 3 {
                sh.set_style(row, 0, stamp);
            }
        }
        let mut timed = Filter::new(0, 0, 3, 0);
        timed.date_groups.insert(0, vec![DateGroupItem {
            year: 2024, month: Some(1), day: Some(1), clock: DateClock::Second(9, 0, 30),
        }]);
        let dirty = app.wb.sheet(0).filter_dirty;
        let (old, hidden, _) = app.wb.apply_filter_for_range(0, timed.range, Some(timed.clone())).unwrap();
        assert!(app.record_filter_undo_for_range("test clock", old, hidden, dirty, false, timed.range));
        assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows.contains(&3));
        assert!(app.apply_undo(false));
        assert!((1..=3).all(|row| !app.wb.sheet(0).hidden_rows.contains(&row)));
        assert!(app.wb.sheet(0).ordinary_filter().is_none());
        let redo = app.undo.top_redo_id().unwrap();
        let before = (app.doc_gen, app.undo.depth(), app.wb.dirty, app.is_edit_blocked(),
            app.wb.sheet(0).filter_dirty, app.wb.sheet(0).hidden_rows.clone());
        let kind = SheetMetaKind::sheet_filter(None, Some(&timed));
        let (host, _) = crate::net::tests::host_for_test(1, "Local", "Dates", "synthetic");
        host.seed_snapshot(&sheetcore::sync::Peer::new(1), &app.wb, Cursor {
            site: 1, name: "Local".into(), color: 1, sheet: 0,
            row: 0, col: 0, end_row: None, end_col: None,
        });
        let shift = host.shift_host.as_ref().unwrap();
        let install = |conn, generation| {
            let mut caps = ProtocolCapabilities::current_with_transport(true, true);
            caps.protocol_gen = generation;
            let queue = PeerLiveQueue::new(64, 128, 1024 * 1024, Duration::from_secs(5), false);
            let (sender, _low_prio) = LiveSender::new(queue.clone(), Arc::new(AtomicBool::new(false)));
            let mut r = lock_unpoison(&shift.roster);
            r.peers.insert(2, (conn, sender, Weak::new()));
            r.set_peer_caps(2, conn, caps);
            r.refresh_senders_snapshot();
            queue
        };
        let legacy = install(100, 13);
        let wm = host.current_watermark_cursor().unwrap();
        assert!(host.supports_sheet_filter_sync() && !host.supports_filter_time());
        let uid = app.doc_uid;
        assert!(!app.doc.collab.send_ordered_sheet_meta(uid, &host, 0, kind.clone()));
        assert_eq!(host.current_watermark_cursor(), Some(wm));
        assert!(app.doc.collab.outbox.is_empty());
        assert_eq!(app.undo.top_redo_id(), Some(redo));
        assert_eq!((app.doc_gen, app.undo.depth(), app.wb.dirty, app.is_edit_blocked(),
            app.wb.sheet(0).filter_dirty, app.wb.sheet(0).hidden_rows.clone()), before);
        assert!(app.wb.sheet(0).ordinary_filter().is_none());
        assert!(!lock_unpoison(&shift.transactions).used_filter_time);
        let _new = install(101, sheetcore::sync::PROTOCOL_GEN_CURRENT);
        assert!(host.supports_filter_time());
        assert!(app.doc.collab.send_ordered_sheet_meta(uid, &host, 0, kind));
        assert!(lock_unpoison(&shift.transactions).used_filter_time);
        assert_eq!(host.current_watermark_cursor(), Some((wm.0 + 1, wm.1)));
        let older = ProtocolCapabilities { protocol_gen: 13,
            ..ProtocolCapabilities::current_with_transport(true, true) };
        match shift.capture_intro(lock_unpoison(&shift.order), 3, older) {
            Err(e) => assert!(e.contains("时分秒"), "{e}"),
            Ok(_) => panic!("a prior time publication must be visible to the admission guard"),
        }
        let q = lock_unpoison(&legacy.state.0);
        assert!(q.queue.is_empty() && q.priority.is_empty());
        drop(q);
        // Still offline: prove the local entry that supplied this payload is reusable.
        assert!(app.apply_undo(true));
        assert_eq!(app.undo.top_undo_id(), Some(redo));
        assert!(app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&3));
    }
}

#[cfg(test)]
#[path = "net/m5p2d_overlay.rs"]
pub(super) mod m5p2d_overlay;
